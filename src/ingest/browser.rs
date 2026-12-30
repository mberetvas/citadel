//! Per-crawl headless browser for `render_js` web Sources.
//!
//! spider launches Chrome without a profile directory, so every launch shares one
//! `$TMPDIR/chromiumoxide-runner` profile and a second concurrent launch fails on its lock.
//! Citadel instead launches its own Chrome with a private, temporary profile for each crawl and
//! hands spider the browser's DevTools address, so concurrent Syncs (daemon, CLI, UI) never
//! collide and a missing browser surfaces as one actionable error.

use std::ffi::OsStr;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use spider::chromiumoxide::error::CdpError;
use spider::chromiumoxide::{Browser, BrowserConfig};
use spider::tokio_stream::StreamExt;
use tempfile::TempDir;
use url::Url;

use crate::error::{Result, VaultError};
use crate::sources::origin::OriginRoute;

/// How long to wait for Chrome to start and expose its DevTools endpoint.
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Browser executable names searched on `PATH`, in order. chromey (as built by spider) only
/// checks the `CHROME` env var and a few fixed install paths, so Debian's `/usr/bin/chromium`
/// (container image, apt installs) would otherwise never be found.
const BROWSER_NAMES: &[&str] = &[
    "chromium",
    "chromium-browser",
    "google-chrome-stable",
    "google-chrome",
    "chrome",
];

/// Cap on each step of closing the browser (close request, kill, process exit, profile deletion).
const SHUTDOWN_STEP_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a thread of its own keeps trying to delete a profile the drop could not. Windows was
/// seen to take 73 seconds to let go of a killed browser while every processor was busy.
const PROFILE_LINGER: Duration = Duration::from_secs(180);

/// How long to wait before trying again to delete a profile.
const PROFILE_RETRY: Duration = Duration::from_millis(20);

/// The same for the thread, which nothing waits for.
const PROFILE_LINGER_RETRY: Duration = Duration::from_millis(500);

/// Environment variable spider reads to reach an already-running browser.
pub(crate) const CHROME_URL_ENV: &str = "CHROME_URL";

/// The Sync warning for a rendered crawl in a browser Citadel cannot pin (see [`route_args`]).
pub(crate) const CHROME_URL_UNPINNED_WARNING: &str = "render_js uses the browser at CHROME_URL: only the pre-Sync check protects it against private addresses";

/// Environment variable that launches Chrome without its sandbox when set to `1` or `true`.
/// Explicit opt-out only: Citadel never drops the sandbox on its own outside a container.
pub(crate) const CHROME_NO_SANDBOX_ENV: &str = "CITADEL_CHROME_NO_SANDBOX";

pub(crate) const NO_BROWSER_ERROR: &str = "render_js needs a Chrome or Chromium browser, but none could be launched or reached: install Google Chrome or Chromium, or set CHROME_URL to a running instance (e.g. http://127.0.0.1:9222)";

/// Chrome's own guide to the AppArmor restriction on unprivileged user namespaces.
const APPARMOR_USERNS_DOC: &str = "https://chromium.googlesource.com/chromium/src/+/main/docs/security/apparmor-userns-restrictions.md";

/// Whether [`CHROME_URL_ENV`] names a running browser to use instead of launching one.
pub(crate) fn chrome_url_set() -> bool {
    std::env::var_os(CHROME_URL_ENV).is_some()
}

/// Chrome's network arguments for a crawl of `origin`: the one place that puts the route the
/// Origin gate decided on the browser. Chrome has a network stack of its own, which resolves
/// names and picks a proxy without asking Citadel (on macOS it ignores the proxy variables).
///
/// | Route | Arguments |
/// |---|---|
/// | `Direct`, a host name | `--no-proxy-server` and the name pinned to the first checked address |
/// | `Direct`, an IP literal | `--no-proxy-server` |
/// | `Proxied` | `--proxy-server=<scheme>://<host>[:<port>]` |
/// | `Private` | none |
fn route_args(origin: &Url, route: &OriginRoute) -> Result<Vec<String>> {
    match route {
        OriginRoute::Private => Ok(Vec::new()),
        OriginRoute::Proxied { proxy } => Ok(vec![proxy_arg(proxy)?]),
        OriginRoute::Direct { addresses } => {
            let mut args = vec!["--no-proxy-server".to_string()];
            if let Some(host) = origin.domain() {
                args.extend(pin_arg(host, addresses)?);
            }
            Ok(args)
        }
    }
}

/// The argument that makes Chrome use `proxy`, for every host but the loopback and link-local
/// ones it always reaches itself. No error shows any part of the proxy's URL, which can hold
/// credentials.
fn proxy_arg(proxy: &Url) -> Result<String> {
    if !proxy.username().is_empty() || proxy.password().is_some() {
        return Err(VaultError::Other(format!(
            "render_js cannot use a proxy with credentials: they would be visible on the \
             browser's command line. Set HTTP_PROXY or HTTPS_PROXY to a proxy that needs none, \
             list the origin's host in NO_PROXY, or set {CHROME_URL_ENV} to a browser that \
             already uses the proxy"
        )));
    }
    // Chrome reads these characters as syntax, and connects directly when the result names no
    // proxy for the Origin's scheme.
    let host = proxy
        .host_str()
        .filter(|host| !host.contains([',', ';', '=']))
        .ok_or_else(|| {
            VaultError::Other(
                "render_js cannot use this proxy: its host name is not valid in a browser".into(),
            )
        })?;
    let port = proxy.port().map(|port| format!(":{port}"));
    Ok(format!(
        "--proxy-server={}://{host}{}",
        proxy.scheme(),
        port.unwrap_or_default()
    ))
}

/// The resolver rule that leads Chrome to the address the gate checked for `host`, the domain of
/// a parsed URL. `None` without an address, which the gate allows on `add` only.
fn pin_arg(host: &str, addresses: &[IpAddr]) -> Result<Option<String>> {
    // A URL's domain holds no space, so it cannot add a rule. It can hold a comma, where Chrome
    // splits rules: the pin would silently do nothing.
    if host.contains(',') {
        return Err(VaultError::Other(format!(
            "host name '{host}' cannot be pinned for render_js because it contains a comma"
        )));
    }
    Ok(addresses.first().map(|address| {
        let address = match address {
            IpAddr::V4(ip) => ip.to_string(),
            IpAddr::V6(ip) => format!("[{ip}]"),
        };
        format!("--host-resolver-rules=MAP {host} {address}")
    }))
}

#[cfg(test)]
tokio::task_local! {
    /// More arguments for every Chrome launched inside the scope.
    pub(super) static EXTRA_CHROME_ARGS: Vec<String>;
}

/// One permit per Chrome a test launches: at most two browsers run at once, so they do not
/// starve timing-sensitive tests running in parallel (CI runners have 3 to 4 vCPUs).
#[cfg(test)]
static CHROME_TEST_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// Wait for `browsers` Chrome slots; hold the returned permit for the whole test.
#[cfg(test)]
pub(super) async fn chrome_slots(browsers: u32) -> tokio::sync::SemaphorePermit<'static> {
    CHROME_TEST_SLOTS
        .acquire_many(browsers)
        .await
        .expect("CHROME_TEST_SLOTS is never closed")
}

/// Chrome's private profile folder. The browser and its helper processes let go of their files
/// some time after they are killed, on a busy computer many seconds later, so deleting it is
/// retried: the drop blocks for `bound` at most, then leaves the rest to a thread.
struct Profile {
    path: PathBuf,
    /// `None` once the folder is deleted.
    dir: Option<TempDir>,
    bound: Duration,
}

impl Profile {
    fn new(bound: Duration) -> std::io::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("citadel-chrome-")
            .tempdir()?;
        Ok(Self {
            path: dir.path().to_path_buf(),
            dir: Some(dir),
            bound,
        })
    }

    /// Delete the folder without blocking the runtime, for `bound` at most.
    async fn remove(&mut self) {
        let deadline = Instant::now() + self.bound;
        while self.dir.is_some() {
            if tokio::fs::remove_dir_all(&self.path).await.is_ok() || !self.path.exists() {
                self.dir = None;
            } else if Instant::now() >= deadline {
                break;
            } else {
                tokio::time::sleep(PROFILE_RETRY).await;
            }
        }
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let Some(dir) = self.dir.take() else {
            return;
        };
        if removed_within(dir.path(), self.bound, PROFILE_RETRY) {
            return;
        }
        // A plain thread: the drop may run without a runtime, or while one shuts down. A program
        // that exits ends it.
        let path = self.path.clone();
        let spawned = std::thread::Builder::new().spawn(move || {
            if !removed_within(dir.path(), PROFILE_LINGER, PROFILE_LINGER_RETRY) {
                tracing::warn!(path = %dir.path().display(), "could not delete Chrome's profile");
            }
        });
        if let Err(err) = spawned {
            tracing::warn!(error = %err, path = %path.display(), "could not delete Chrome's profile");
        }
    }
}

/// Delete the folder `path`, trying again every `pause` until `limit` is over. Whether it is gone.
fn removed_within(path: &Path, limit: Duration, pause: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if std::fs::remove_dir_all(path).is_ok() || !path.exists() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(pause);
    }
}

/// A headless Chrome owned by one crawl. Close it with [`RenderBrowser::shutdown`]; dropping it
/// without shutting down still ends Chrome and removes the profile directory.
pub(crate) struct RenderBrowser {
    browser: Browser,
    handler: tokio::task::JoinHandle<()>,
    // Dropped after `browser`, whose processes hold files in it.
    profile: Profile,
    /// How long the drop may block, for the browser and its profile together.
    drop_wait: Duration,
}

impl RenderBrowser {
    /// Launch a headless Chrome with a private profile, or return [`NO_BROWSER_ERROR`] when no
    /// browser executable is installed or it fails to start. A start that fails because Chrome's
    /// sandbox is unavailable (AppArmor, root) returns an error naming those fixes instead.
    /// Chrome reaches `origin` on `route` only (see [`route_args`]); an error when it cannot.
    pub(crate) async fn launch(origin: &Url, route: &OriginRoute) -> Result<Self> {
        let route_args = route_args(origin, route)?;
        // Made before the browser starts, so a launch that is cut short cleans up too.
        let profile = Profile::new(SHUTDOWN_STEP_TIMEOUT).map_err(VaultError::Io)?;
        let mut builder = BrowserConfig::builder();
        // An explicit `CHROME` path is honoured by chromey itself; otherwise search `PATH`.
        if std::env::var_os("CHROME").is_none()
            && let Some(executable) = find_browser_on_path(std::env::var_os("PATH").as_deref())
        {
            builder = builder.chrome_executable(executable);
        }
        let in_container = crate::update::is_running_in_container();
        let opt_out = std::env::var(CHROME_NO_SANDBOX_ENV).ok();
        if !chrome_sandbox_enabled(in_container, opt_out.as_deref()) {
            if !in_container {
                tracing::warn!(
                    "{CHROME_NO_SANDBOX_ENV} is set: launching Chrome for render_js without its sandbox"
                );
            }
            builder = builder.no_sandbox();
        }
        builder = builder.args(route_args);
        #[cfg(test)]
        if let Ok(extra) = EXTRA_CHROME_ARGS.try_with(Clone::clone) {
            builder = builder.args(extra);
        }
        let config = builder
            .user_data_dir(&profile.path)
            .launch_timeout(LAUNCH_TIMEOUT)
            .build()
            .map_err(|err| browser_error(&err))?;
        let (browser, mut handler) = Browser::launch(config)
            .await
            .map_err(|err| browser_error(&err))?;
        let handler = tokio::spawn(async move {
            // Keep driving the connection through ordinary protocol errors: once this loop ends
            // no command (including the final close) is ever answered. Only a dead connection
            // or browser process ends it.
            while let Some(event) = handler.next().await {
                if let Err(
                    CdpError::Ws(_)
                    | CdpError::LaunchExit(_, _)
                    | CdpError::LaunchTimeout(_)
                    | CdpError::LaunchIo(_, _),
                ) = event
                {
                    break;
                }
            }
        });
        Ok(Self {
            browser,
            handler,
            profile,
            drop_wait: SHUTDOWN_STEP_TIMEOUT,
        })
    }

    /// DevTools WebSocket address that spider connects to.
    pub(crate) fn websocket_url(&self) -> String {
        self.browser.websocket_address().clone()
    }

    /// Close Chrome, wait for its process to exit and delete its profile.
    pub(crate) async fn shutdown(mut self) {
        // Every step is bounded: an unresponsive browser must not hang the Sync. A browser that
        // outlives them all is killed again when `self` is dropped.
        let closed = tokio::time::timeout(SHUTDOWN_STEP_TIMEOUT, self.browser.close()).await;
        if !matches!(closed, Ok(Ok(_))) {
            let _ = tokio::time::timeout(SHUTDOWN_STEP_TIMEOUT, self.browser.kill()).await;
        }
        let exited = tokio::time::timeout(SHUTDOWN_STEP_TIMEOUT, self.browser.wait()).await;
        if !matches!(exited, Ok(Ok(_))) {
            let _ = tokio::time::timeout(SHUTDOWN_STEP_TIMEOUT, self.browser.kill()).await;
        }
        self.handler.abort();
        self.profile.remove().await;
        // The waiting is over, and the drop of `self` runs on a worker of the runtime.
        self.drop_wait = Duration::ZERO;
    }
}

impl Drop for RenderBrowser {
    /// End a Chrome that still runs; the drop of the profile deletes it. After a crawl that is
    /// cut short, which never reaches [`RenderBrowser::shutdown`], this blocks on purpose,
    /// because the program often exits right after; `drop_wait` bounds the whole. After
    /// `shutdown` it is zero: nothing is waited for.
    fn drop(&mut self) {
        self.handler.abort();
        let deadline = Instant::now() + self.drop_wait;
        if matches!(self.browser.try_wait(), Ok(None)) {
            if let Some(child) = self.browser.get_mut_child()
                && let Err(err) = child.inner.start_kill()
            {
                tracing::warn!(error = %err, "failed to kill the headless browser");
            }
            while matches!(self.browser.try_wait(), Ok(None)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        // What the browser took is not there for the profile.
        self.profile.bound = deadline.saturating_duration_since(Instant::now());
    }
}

/// First executable from [`BROWSER_NAMES`] found on the given `PATH` value. On Windows only
/// absolute folders are searched: an empty or relative entry means the current folder, which may
/// be a repository somebody else wrote.
fn find_browser_on_path(path: Option<&OsStr>) -> Option<PathBuf> {
    let dirs: Vec<PathBuf> = std::env::split_paths(path?)
        .filter(|dir| !cfg!(windows) || dir.is_absolute())
        .collect();
    BROWSER_NAMES.iter().find_map(|name| {
        dirs.iter()
            .flat_map(|dir| crate::programs::candidates(&dir.join(name)))
            .find(|candidate| is_program(candidate) && is_executable(candidate))
    })
}

/// Whether the file's name can be a browser's: on Windows a script such as `chrome.cmd` is none.
fn is_program(path: &Path) -> bool {
    !cfg!(windows)
        || path.extension().is_some_and(|extension| {
            extension.eq_ignore_ascii_case("exe") || extension.eq_ignore_ascii_case("com")
        })
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Whether Chrome keeps its own sandbox. Native installs do unless the user opts out through
/// [`CHROME_NO_SANDBOX_ENV`] (`no_sandbox_env` is its raw value); inside an OCI container
/// Chrome's sandbox cannot start as a non-root user (no user namespaces), and the container is
/// the isolation boundary instead.
fn chrome_sandbox_enabled(in_container: bool, no_sandbox_env: Option<&str>) -> bool {
    !in_container && !crate::config::parse_flag(no_sandbox_env)
}

/// For a launch that failed because Chrome's sandbox could not start: Chrome's own phrase for
/// the failure and the fixes. `None` when the failure has another cause. Matched on the whole
/// cause: chromey puts Chrome's stderr on the same line, after the exit status.
fn sandbox_failure(cause: &str) -> Option<(&'static str, String)> {
    if cause.contains("No usable sandbox") {
        Some((
            "No usable sandbox!",
            format!(
                "render_js could not start Chrome because its sandbox is unavailable (Ubuntu 23.10+ and other distros restrict unprivileged user namespaces through AppArmor). Fix: give this browser an AppArmor profile or allow user namespaces ({APPARMOR_USERNS_DOC}), use Google Chrome's .deb or the Chromium snap (both ship a profile), set {CHROME_URL_ENV} to a running instance, or set {CHROME_NO_SANDBOX_ENV}=1 to run Chrome without its sandbox (less isolation from crawled pages)"
            ),
        ))
    } else if cause.contains("Running as root without --no-sandbox") {
        Some((
            "Running as root without --no-sandbox is not supported",
            format!(
                "render_js could not start Chrome because Chrome refuses to run as root with its sandbox. Fix: run Citadel as a non-root user, set {CHROME_URL_ENV} to a running instance, or set {CHROME_NO_SANDBOX_ENV}=1 to run Chrome without its sandbox (less isolation from crawled pages)"
            ),
        ))
    } else {
        None
    }
}

fn browser_error(cause: &dyn std::fmt::Display) -> VaultError {
    let cause = cause.to_string();
    tracing::warn!(error = %cause, "failed to launch headless browser for render_js");
    // A sandbox failure keeps only Chrome's phrase as the cause: the full launch output (exit
    // status, Chrome's stderr with its own copy of the AppArmor link) stays in the log above.
    if let Some((phrase, hint)) = sandbox_failure(&cause) {
        return VaultError::Other(format!("{hint} (cause: {phrase})"));
    }
    let summary = cause
        .lines()
        .next()
        .unwrap_or_default()
        .trim_start_matches(|c: char| !c.is_alphanumeric());
    VaultError::Other(format!("{NO_BROWSER_ERROR} (cause: {summary})"))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Command;
    use std::time::{Duration, Instant};

    use url::Url;

    use super::{
        CHROME_NO_SANDBOX_ENV, RenderBrowser, browser_error, chrome_sandbox_enabled, chrome_slots,
        find_browser_on_path, route_args,
    };
    use crate::sources::origin::OriginRoute;

    /// The arguments for `origin` on `route`, or the error's text.
    fn args_for(origin: &str, route: &OriginRoute) -> Result<Vec<String>, String> {
        let origin = Url::parse(origin).expect("origin");
        route_args(&origin, route).map_err(|err| err.to_string())
    }

    fn direct(addresses: &[&str]) -> OriginRoute {
        OriginRoute::Direct {
            addresses: addresses.iter().map(|a| a.parse().expect("ip")).collect(),
        }
    }

    fn proxied(proxy: &str) -> OriginRoute {
        OriginRoute::Proxied {
            proxy: Url::parse(proxy).expect("proxy URL"),
        }
    }

    #[test]
    fn each_route_decides_the_browsers_network_arguments() {
        let named = "https://docs.example.com/";
        let no_proxy = "--no-proxy-server";
        let v4 = "--host-resolver-rules=MAP docs.example.com 93.184.216.34";
        let v6 = "--host-resolver-rules=MAP docs.example.com [2001:db8::1]";
        let via = "--proxy-server=http://proxy.example:3128";
        for (origin, route, expected) in [
            // The first checked address is pinned.
            (
                named,
                direct(&["93.184.216.34", "93.184.216.35"]),
                vec![no_proxy, v4],
            ),
            (named, direct(&["2001:db8::1"]), vec![no_proxy, v6]),
            (named, direct(&[]), vec![no_proxy]),
            (
                "https://93.184.216.34/",
                direct(&["93.184.216.34"]),
                vec![no_proxy],
            ),
            (
                "https://[2606:2800::1]/",
                direct(&["2606:2800::1"]),
                vec![no_proxy],
            ),
            (named, proxied("http://proxy.example:3128"), vec![via]),
            (
                "https://93.184.216.34/",
                proxied("http://proxy.example:3128"),
                vec![via],
            ),
            (named, OriginRoute::Private, vec![]),
            // No pin is wanted, so the comma does not matter.
            ("https://a,b.example/", OriginRoute::Private, vec![]),
            (
                "https://a,b.example/",
                proxied("http://proxy.example:3128"),
                vec![via],
            ),
        ] {
            let expected = expected.into_iter().map(String::from).collect();
            assert_eq!(
                args_for(origin, &route),
                Ok(expected),
                "{origin} on {route:?}"
            );
        }
        assert_eq!(
            args_for("https://a,b.example/", &direct(&["93.184.216.34"])),
            Err(
                "host name 'a,b.example' cannot be pinned for render_js because it contains a comma"
                    .to_string()
            )
        );
    }

    #[test]
    fn the_proxy_argument_holds_the_scheme_host_and_port_only() {
        for (proxy, expected) in [
            // Without a port Chrome uses the scheme's default, as the HTTP clients do.
            ("http://proxy.example/", "http://proxy.example"),
            ("http://proxy.example:80/", "http://proxy.example"),
            ("https://proxy.example/", "https://proxy.example"),
            ("https://proxy.example:8443/", "https://proxy.example:8443"),
            ("http://10.0.0.9:3128/", "http://10.0.0.9:3128"),
            ("http://[fd00::1]:3128/", "http://[fd00::1]:3128"),
            ("http://[fd00::1]/", "http://[fd00::1]"),
        ] {
            assert_eq!(
                args_for("https://docs.example.com/", &proxied(proxy)),
                Ok(vec![format!("--proxy-server={expected}")]),
                "{proxy}"
            );
        }
    }

    #[test]
    fn a_proxy_with_credentials_is_refused_without_showing_them() {
        for proxy in [
            "http://user:s3cret@proxy.example:3128/",
            "http://user@proxy.example:3128/",
            "http://:s3cret@proxy.example:3128/",
        ] {
            let err = args_for("https://docs.example.com/", &proxied(proxy)).unwrap_err();
            assert!(
                err.contains("proxy with credentials") && err.contains("render_js"),
                "{err}"
            );
            for secret in ["user", "s3cret", "proxy.example", "3128"] {
                assert!(!err.contains(secret), "`{secret}` leaked: {err}");
            }
        }
    }

    /// Chrome reads `,`, `;` and `=` in the argument as syntax: `http://a=b:3128` makes it
    /// connect directly.
    #[test]
    fn a_proxy_host_chrome_would_misread_is_refused() {
        for proxy in ["http://a=b:3128/", "http://a;b:3128/", "http://a,b:3128/"] {
            let err = args_for("https://docs.example.com/", &proxied(proxy)).unwrap_err();
            assert!(err.contains("proxy"), "{proxy}: {err}");
        }
    }

    fn fake_executable(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        let path = dir.join(if cfg!(windows) {
            format!("{name}.exe")
        } else {
            name.to_string()
        });
        fs::write(&path, "#!/bin/sh\n").expect("write fake browser");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        path
    }

    #[test]
    fn finds_debian_chromium_on_path() {
        let empty = tempfile::tempdir().expect("tempdir");
        let bin = tempfile::tempdir().expect("tempdir");
        let chromium = fake_executable(bin.path(), "chromium");
        let path = std::env::join_paths([empty.path(), bin.path()]).expect("join");

        assert_eq!(find_browser_on_path(Some(&path)), Some(chromium));
    }

    #[test]
    fn ignores_non_executable_files_and_missing_path() {
        let bin = tempfile::tempdir().expect("tempdir");
        fs::write(bin.path().join("google-chrome"), "not executable").expect("write");
        let path = std::env::join_paths([bin.path()]).expect("join");

        assert_eq!(find_browser_on_path(Some(&path)), None);
        assert_eq!(find_browser_on_path(None), None);
    }

    /// An empty or relative `PATH` entry means the current folder, which may be a cloned
    /// repository. The test runs itself again in a scratch folder to have one with a browser.
    #[cfg(windows)]
    #[test]
    fn never_finds_a_browser_from_the_current_folder() {
        const CHILD: &str = "BROWSER_TEST_IN_SCRATCH_FOLDER";
        if std::env::var_os(CHILD).is_some() {
            for path in ["", ";", ".", "sub", r".\sub"] {
                let found = find_browser_on_path(Some(path.as_ref()));
                assert_eq!(found, None, "PATH `{path}`");
            }
            return;
        }
        let scratch = tempfile::tempdir().expect("tempdir");
        fake_executable(scratch.path(), "chrome");
        fs::create_dir(scratch.path().join("sub")).expect("sub");
        fake_executable(&scratch.path().join("sub"), "chrome");
        let (_, module) = module_path!().split_once("::").expect("crate name");
        let out = std::process::Command::new(std::env::current_exe().expect("current exe"))
            .args(["--exact", "--nocapture"])
            .arg(format!(
                "{module}::never_finds_a_browser_from_the_current_folder"
            ))
            .env(CHILD, "1")
            .current_dir(scratch.path())
            .output()
            .expect("run the test again");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && text.contains("1 passed"),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_script_is_no_browser() {
        let scripts = tempfile::tempdir().expect("tempdir");
        let bin = tempfile::tempdir().expect("tempdir");
        for name in ["chrome.cmd", "chrome.bat"] {
            fs::write(scripts.path().join(name), "").expect("write script");
        }
        let chrome = fake_executable(bin.path(), "chrome");
        let path = std::env::join_paths([scripts.path(), bin.path()]).expect("join");

        assert_eq!(find_browser_on_path(Some(&path)), Some(chrome));
    }

    #[test]
    fn chrome_sandbox_is_kept_natively_unless_opted_out_and_dropped_in_containers() {
        for (in_container, opt_out, expected) in [
            (false, None, true),
            (false, Some("0"), true),
            (false, Some(""), true),
            (false, Some("1"), false),
            (false, Some("true"), false),
            (true, None, false),
            (true, Some("1"), false),
        ] {
            assert_eq!(
                chrome_sandbox_enabled(in_container, opt_out),
                expected,
                "in_container={in_container} {CHROME_NO_SANDBOX_ENV}={opt_out:?}"
            );
        }
    }

    /// How chromey reports a browser that exits during launch: stderr is `{:?}`-formatted, so
    /// Chrome's whole output sits on one line with escaped newlines.
    fn launch_exit_cause(stderr: &str) -> String {
        format!(
            "Browser process exited with status ExitStatus(unix_wait_status(1280)) before websocket URL could be resolved, stderr: BrowserStderr({stderr:?})"
        )
    }

    #[test]
    fn sandbox_launch_error_names_the_fixes() {
        let cause = launch_exit_cause(
            "[4821:4821:1123/101010.123456:FATAL:zygote_host_impl_linux.cc:144] No usable sandbox! If you are running on Ubuntu 23.10+ or another Linux distro that has disabled unprivileged user namespaces with AppArmor, see https://chromium.googlesource.com/chromium/src/+/main/docs/security/apparmor-userns-restrictions.md\n",
        );
        let message = browser_error(&cause).to_string();
        assert!(message.contains("CITADEL_CHROME_NO_SANDBOX=1"), "{message}");
        assert_eq!(
            message.matches("apparmor-userns-restrictions.md").count(),
            1,
            "the AppArmor guide once, not again from Chrome's stderr: {message}"
        );
        assert!(message.contains("CHROME_URL"), "{message}");
        assert!(message.contains("(cause: No usable sandbox!)"), "{message}");
        assert!(
            !message.contains("Browser process exited"),
            "the hint replaces chromey's raw launch output: {message}"
        );
        assert!(
            !message.contains("install Google Chrome"),
            "the browser is installed; do not tell the user to install it: {message}"
        );
    }

    #[test]
    fn root_launch_error_names_the_fixes() {
        let cause = launch_exit_cause(
            "[77:77:1123/101010.123456:ERROR:zygote_host_impl_linux.cc:100] Running as root without --no-sandbox is not supported. See https://crbug.com/638180.\n",
        );
        let message = browser_error(&cause).to_string();
        assert!(message.contains("non-root"), "{message}");
        assert!(message.contains("CITADEL_CHROME_NO_SANDBOX=1"), "{message}");
        assert!(
            message.contains("(cause: Running as root without --no-sandbox is not supported)"),
            "{message}"
        );
        assert!(!message.contains("Browser process exited"), "{message}");
        assert!(!message.contains("install Google Chrome"), "{message}");
    }

    /// How long a busy computer may take to end a browser and let go of its files.
    const CLEAN_UP_LIMIT: Duration = super::PROFILE_LINGER;

    fn process_listed(pid: u32) -> bool {
        #[cfg(windows)]
        {
            let output = Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
                .output()
                .expect("tasklist");
            assert!(output.status.success(), "{output:?}");
            String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
        }
        #[cfg(unix)]
        {
            Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(std::process::Stdio::null())
                .status()
                .expect("kill")
                .success()
        }
    }

    async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + CLEAN_UP_LIMIT;
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// A stopped server or a cancelled request drops the crawl, and `shutdown` never runs.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dropped_browser_leaves_no_profile_behind() {
        let _chrome = chrome_slots(1).await;
        let origin = Url::parse("http://127.0.0.1:1/").expect("origin");
        let mut browser = RenderBrowser::launch(&origin, &OriginRoute::Private)
            .await
            .expect("launch");
        let child = browser.browser.get_mut_child().expect("a launched browser");
        let pid = child.inner.id().expect("a running browser");
        let profile = browser.profile.path.clone();
        assert!(profile.exists(), "{}", profile.display());
        assert!(process_listed(pid), "browser {pid} is not listed");

        drop(browser);

        wait_until("the browser is still running", || !process_listed(pid)).await;
        wait_until("the profile is still there", || !profile.exists()).await;
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_profile_held_longer_than_the_drop_waits_is_deleted_later() {
        use std::os::windows::fs::OpenOptionsExt;

        use super::Profile;

        let profile = Profile::new(Duration::from_millis(100)).expect("profile");
        let path = profile.path.clone();
        fs::write(path.join("held"), "x").expect("write");
        // Shared with nobody, so Windows refuses to delete it.
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path.join("held"))
            .expect("open");

        drop(profile);
        assert!(path.exists(), "{}", path.display());

        drop(held);
        wait_until("the profile is still there", || !path.exists()).await;
    }

    /// After `shutdown` the drop runs on a worker of the runtime, which it must not block.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_drop_with_no_time_to_wait_leaves_the_profile_to_its_thread() {
        use std::os::windows::fs::OpenOptionsExt;

        let _chrome = chrome_slots(1).await;
        let origin = Url::parse("http://127.0.0.1:1/").expect("origin");
        let mut browser = RenderBrowser::launch(&origin, &OriginRoute::Private)
            .await
            .expect("launch");
        browser.drop_wait = Duration::ZERO;
        let path = browser.profile.path.clone();
        fs::write(path.join("held"), "x").expect("write");
        // Shared with nobody, so Windows refuses to delete it.
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path.join("held"))
            .expect("open");

        let started = Instant::now();
        drop(browser);
        let blocked = started.elapsed();
        assert!(blocked < Duration::from_millis(2500), "blocked {blocked:?}");
        assert!(path.exists(), "{}", path.display());

        drop(held);
        wait_until("the profile is still there", || !path.exists()).await;
    }

    #[test]
    fn launch_error_keeps_the_fix_hint_and_the_cause() {
        let message =
            browser_error(&"Could not auto detect a chrome executable\nmore detail").to_string();
        assert!(message.contains("CHROME_URL"), "{message}");
        assert!(message.contains("install Google Chrome"), "{message}");
        assert!(!message.contains(CHROME_NO_SANDBOX_ENV), "{message}");
        assert!(
            message.contains("Could not auto detect a chrome executable"),
            "{message}"
        );
        assert!(
            !message.contains("more detail"),
            "only the first line of the cause: {message}"
        );
    }
}
