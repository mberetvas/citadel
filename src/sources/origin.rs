//! Origin classification and the Private-origin rule.
//!
//! This is the only place that decides whether an Origin is a Private origin.
//! The Source lifecycle applies it through [`OriginGate`] on `add` and before every web
//! Sync, to the Origin's text and to the addresses its host name resolves to; the
//! crawler's redirect guard reuses [`is_private_host`].

use std::fmt;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use url::{Host, Url};

use super::proxy::ProxySettings;
use crate::config::{ALLOW_PRIVATE_ORIGINS_ENV, VaultConfig};
use crate::error::{Result, VaultError};
use crate::ingest::{SourceKind, canonicalize_local_dir};

/// How long the gate waits for a host name to resolve.
pub(crate) const ORIGIN_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// A host name lookup, in flight.
pub(crate) type LookupFuture<'a> =
    Pin<Box<dyn Future<Output = std::io::Result<Vec<IpAddr>>> + Send + 'a>>;

/// Resolves host names; tests use `MapLookup`.
pub(crate) trait HostLookup: fmt::Debug + Send + Sync {
    fn lookup<'a>(&'a self, host: &'a str) -> LookupFuture<'a>;
}

/// The operating system's resolver.
#[derive(Debug)]
pub(crate) struct SystemLookup;

impl HostLookup for SystemLookup {
    fn lookup<'a>(&'a self, host: &'a str) -> LookupFuture<'a> {
        Box::pin(async move {
            let addresses = tokio::net::lookup_host((host, 0)).await?;
            Ok(addresses.map(|address| address.ip()).collect())
        })
    }
}

/// How a Sync reaches an Origin the gate accepted.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum OriginRoute {
    /// A Private origin the vault allows: no connect-time protection.
    Private,
    /// A proxy resolves the name: text check only. The URL can hold credentials, so `Debug`
    /// leaves it out.
    Proxied { proxy: Url },
    /// Citadel connects itself to these checked public addresses: full protection. Empty
    /// only on `add`, for a name that did not resolve.
    Direct { addresses: Vec<IpAddr> },
}

impl fmt::Debug for OriginRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Private => f.write_str("Private"),
            Self::Proxied { .. } => f.debug_struct("Proxied").finish_non_exhaustive(),
            Self::Direct { addresses } => f
                .debug_struct("Direct")
                .field("addresses", addresses)
                .finish(),
        }
    }
}

/// When the gate runs: a name that does not resolve may be registered, but not synced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GateMoment {
    Add,
    Sync,
}

/// The Private-origin rule applied to a web Origin and to what its host name resolves to.
#[derive(Debug, Clone)]
pub(crate) struct OriginGate {
    pub(crate) allow_private_origins: bool,
    pub(crate) lookup: Arc<dyn HostLookup>,
    pub(crate) proxy: ProxySettings,
}

impl OriginGate {
    pub(crate) fn from_config(config: &VaultConfig) -> Self {
        Self {
            allow_private_origins: config.allow_private_origins,
            lookup: Arc::new(SystemLookup),
            proxy: ProxySettings::from_env(),
        }
    }

    /// Refuse a Private origin the vault does not allow; otherwise say how `origin` is reached.
    pub(crate) async fn check(&self, origin: &str, moment: GateMoment) -> Result<OriginRoute> {
        let url = parse_web_origin(origin)?;
        check_private_origin(url.as_str(), self.allow_private_origins)?;
        if is_private_host(&url) {
            return Ok(OriginRoute::Private);
        }
        if let Some(proxy) = self.proxy.proxy_for(&url) {
            return Ok(OriginRoute::Proxied { proxy });
        }
        let host = match url.host() {
            Some(Host::Ipv4(ip)) => {
                return Ok(OriginRoute::Direct {
                    addresses: vec![ip.into()],
                });
            }
            Some(Host::Ipv6(ip)) => {
                return Ok(OriginRoute::Direct {
                    addresses: vec![ip.into()],
                });
            }
            Some(Host::Domain(host)) => host,
            // `parse_web_origin` already refused this; fail closed.
            None => {
                return Err(VaultError::Validation(format!(
                    "origin URL '{url}' must include a valid host"
                )));
            }
        };

        let addresses = match self.resolve(host).await {
            Ok(addresses) => addresses,
            Err(_) if moment == GateMoment::Add => Vec::new(),
            Err(cause) => {
                return Err(VaultError::Other(format!(
                    "could not resolve origin host '{host}': {cause}"
                )));
            }
        };
        match addresses.iter().find(|ip| is_private_ip(**ip)) {
            None => Ok(OriginRoute::Direct { addresses }),
            Some(_) if self.allow_private_origins => Ok(OriginRoute::Private),
            Some(ip) => Err(VaultError::Validation(format!(
                "origin URL '{url}' resolves to a private address ({ip}) and is a private \
                 origin; set {ALLOW_PRIVATE_ORIGINS_ENV}=1 to allow it"
            ))),
        }
    }

    /// [`check`](Self::check) an Origin about to be registered, as the user wrote it. Does
    /// nothing for a local folder path.
    pub(crate) async fn check_new(&self, raw_origin: &str) -> Result<()> {
        if looks_like_url(raw_origin.trim()) {
            self.check(raw_origin, GateMoment::Add).await?;
        }
        Ok(())
    }

    /// The addresses of `host`, at least one, or why there are none.
    async fn resolve(&self, host: &str) -> std::result::Result<Vec<IpAddr>, String> {
        match tokio::time::timeout(ORIGIN_LOOKUP_TIMEOUT, self.lookup.lookup(host)).await {
            Ok(Ok(addresses)) if addresses.is_empty() => Err("no address found".to_string()),
            Ok(Ok(addresses)) => Ok(addresses),
            Ok(Err(err)) => Err(err.to_string()),
            Err(_) => Err(format!(
                "timed out after {} s",
                ORIGIN_LOOKUP_TIMEOUT.as_secs()
            )),
        }
    }
}

/// Classify a raw Origin as a web URL or a local Markdown folder and normalize it.
///
/// Anything with a scheme (`://`, or `http:`, `https:`, `file:`, `ftp:`) is parsed as a
/// URL and must be `http(s)://` with a host and no credentials; everything else must be
/// an existing directory, returned canonicalized.
pub(crate) fn classify_origin(raw_origin: &str) -> Result<(SourceKind, String)> {
    let trimmed = raw_origin.trim();
    if trimmed.is_empty() {
        return Err(VaultError::Validation(
            "origin must not be empty; pass an http(s):// URL or local directory path".into(),
        ));
    }

    if looks_like_url(trimmed) {
        return Ok((SourceKind::Web, parse_web_origin(trimmed)?.into()));
    }

    let canon = canonicalize_local_dir(Path::new(trimmed))?;
    let canon_str = dunce::simplified(&canon).to_str().ok_or_else(|| {
        VaultError::Validation(format!(
            "local origin directory '{}' contains non-UTF-8 characters",
            canon.display()
        ))
    })?;
    Ok((SourceKind::Local, canon_str.to_string()))
}

/// A folder Origin in the one spelling to compare by. Up to 0.12.1 Windows Origins were stored as
/// `\\?\C:\docs`, and a path Windows accepts only in the
/// long form still is.
pub(crate) fn comparable_folder(origin: &str) -> &Path {
    match origin.strip_prefix(r"\\?\") {
        Some(plain) if !plain.starts_with(r"UNC\") => Path::new(plain),
        _ => Path::new(origin),
    }
}

/// Refuse a web Origin that is a Private origin unless the vault allows them.
pub(crate) fn check_private_origin(origin: &str, allow_private_origins: bool) -> Result<()> {
    let url = parse_web_origin(origin)?;
    if !allow_private_origins && is_private_host(&url) {
        return Err(VaultError::Validation(format!(
            "origin URL '{origin}' is a private origin (loopback, private network, link-local \
             or local hostname); set {ALLOW_PRIVATE_ORIGINS_ENV}=1 to allow it"
        )));
    }
    Ok(())
}

/// Whether `url`'s host is a Private origin: loopback, private, link-local, CGNAT,
/// unspecified, multicast, broadcast, or a local hostname.
pub(crate) fn is_private_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => is_blocked_ipv4(ip),
        Some(Host::Ipv6(ip)) => is_blocked_ipv6(ip),
        Some(Host::Domain(domain)) => is_private_domain(domain),
        None => false,
    }
}

fn parse_web_origin(raw: &str) -> Result<Url> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed)
        .map_err(|err| VaultError::Validation(format!("invalid origin URL '{trimmed}': {err}")))?;

    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(VaultError::Validation(format!(
            "origin URL '{trimmed}' must use http:// or https:// (rejected scheme '{}')",
            parsed.scheme()
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(VaultError::Validation(
            "origin URL must not contain embedded user credentials".into(),
        ));
    }
    let mut parsed = match parsed.host_str() {
        Some(host) if !host.trim_end_matches('.').is_empty() => parsed,
        _ => {
            return Err(VaultError::Validation(format!(
                "origin URL '{trimmed}' must include a valid host"
            )));
        }
    };
    // `#fragment` never reaches a server, and `example.com.` names the same host as
    // `example.com`: drop both so one Origin has one spelling. `?query` is kept.
    parsed.set_fragment(None);
    let dotless = match parsed.host() {
        Some(Host::Domain(domain)) if domain.ends_with('.') => {
            Some(domain.trim_end_matches('.').to_string())
        }
        _ => None,
    };
    if let Some(domain) = dotless {
        parsed.set_host(Some(&domain)).map_err(|err| {
            VaultError::Validation(format!("invalid origin URL host '{trimmed}': {err}"))
        })?;
    }
    Ok(parsed)
}

/// The part of the web a web Origin covers, for comparing two Sources' coverage:
/// `(host, non_default_port, path_prefix, has_residual_percent_escape)`.
///
/// Spellings of one location give one key: the scheme (`http`/`https`), the default ports
/// `80` and `443`, a trailing domain `.`, the query and the fragment are ignored (both default
/// ports fold under either scheme, so `http://h:443/` and `https://h:80/` match `h`: a
/// conservative over-match, never an under-match, for the posture floor);
/// percent-escapes of unreserved ASCII are decoded, the path's ASCII is folded to lowercase,
/// runs of `/` collapse to one, and the path always ends in `/` so `/doc` never prefixes
/// `/docs`. A `%` left in the path (a reserved or non-ASCII escape) sets the last field: such
/// a path cannot be compared reliably, so the posture floor then compares the whole host.
pub(crate) fn origin_coverage_key(url: &Url) -> (String, Option<u16>, String, bool) {
    let host = match url.host() {
        Some(Host::Domain(domain)) => domain.trim_end_matches('.').to_ascii_lowercase(),
        Some(Host::Ipv4(ip)) => ip.to_string(),
        Some(Host::Ipv6(ip)) => format!("[{ip}]"),
        None => String::new(),
    };
    let port = url.port().filter(|port| !matches!(port, 80 | 443));

    let decoded = decode_unreserved(url.path()).to_ascii_lowercase();
    let mut path = String::with_capacity(decoded.len() + 2);
    for ch in decoded.chars() {
        if ch == '/' && path.ends_with('/') {
            continue;
        }
        path.push(ch);
    }
    if !path.starts_with('/') {
        path.insert(0, '/');
    }
    if !path.ends_with('/') {
        path.push('/');
    }
    let has_residual_percent_escape = path.contains('%');
    (host, port, path, has_residual_percent_escape)
}

/// Decode `%XX` escapes of unreserved ASCII (`A-Z a-z 0-9 - . _ ~`); leave every other
/// escape as written.
fn decode_unreserved(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = String::with_capacity(path.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3])
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok());
            if let Some(byte) = hex.filter(|b| b.is_ascii_alphanumeric() || b"-._~".contains(b)) {
                out.push(char::from(byte));
                i += 3;
                continue;
            }
        }
        // Push the whole (possibly multi-byte) character starting here.
        let ch_len = path[i..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&path[i..i + ch_len]);
        i += ch_len;
    }
    out
}

fn looks_like_url(origin: &str) -> bool {
    let lower = origin.to_ascii_lowercase();
    lower.contains("://")
        || lower.starts_with("http:")
        || lower.starts_with("https:")
        || lower.starts_with("file:")
        || lower.starts_with("ftp:")
}

fn is_private_domain(domain: &str) -> bool {
    let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
    if normalized == "localhost"
        || normalized == "local"
        || normalized.ends_with(".localhost")
        || normalized.ends_with(".local")
    {
        return true;
    }
    let unbracketed = normalized.trim_start_matches('[').trim_end_matches(']');
    unbracketed.parse::<IpAddr>().is_ok_and(is_private_ip)
}

/// Whether an address a host name resolved to is private, by the ranges of
/// [`is_private_host`]. An IPv6 address that embeds an IPv4 one (IPv4-mapped, NAT64, 6to4)
/// counts as that IPv4 address.
pub(crate) fn is_private_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_this_network = octets[0] == 0;
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;

    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || is_this_network
        || is_cgnat
}

fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    let seg = ip.segments();
    let is_unique_local = (seg[0] & 0xfe00) == 0xfc00;
    let is_link_local = (seg[0] & 0xffc0) == 0xfe80;
    let is_ipv4_mapped = seg[0..6] == [0, 0, 0, 0, 0, 0xffff];
    let is_ipv4_compat = seg[0..6] == [0, 0, 0, 0, 0, 0];

    let is_nat64 = seg[0..6] == [0x64, 0xff9b, 0, 0, 0, 0];
    let is_6to4 = seg[0] == 0x2002;

    // A gateway forwards a NAT64 or 6to4 address to the IPv4 address inside it. The prefixes
    // themselves stay allowed: DNS64 networks use them for public sites.
    let embedded_v4 = if is_ipv4_compat || is_nat64 {
        Some(ipv4_from_segments(seg[6], seg[7]))
    } else if is_6to4 {
        Some(ipv4_from_segments(seg[1], seg[2]))
    } else {
        None
    };

    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_unique_local
        || is_link_local
        || is_ipv4_mapped
        || embedded_v4.is_some_and(is_blocked_ipv4)
}

fn ipv4_from_segments(high: u16, low: u16) -> Ipv4Addr {
    Ipv4Addr::from_bits(u32::from(high) << 16 | u32::from(low))
}

#[cfg(test)]
pub(crate) use map_lookup::MapLookup;

#[cfg(test)]
mod map_lookup {
    use std::collections::HashMap;
    use std::net::IpAddr;
    use std::sync::{Arc, Mutex};

    use super::{HostLookup, LookupFuture};

    /// A test lookup over a fixed table; a host outside it is not found. Clones share the
    /// record of calls.
    #[derive(Debug, Clone)]
    pub(crate) struct MapLookup {
        hosts: HashMap<String, Vec<IpAddr>>,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl MapLookup {
        pub(crate) fn new(hosts: &[(&str, &[&str])]) -> Self {
            let hosts = hosts
                .iter()
                .map(|(host, ips)| {
                    let ips = ips.iter().map(|ip| ip.parse().expect("ip")).collect();
                    (host.to_string(), ips)
                })
                .collect();
            Self {
                hosts,
                calls: Arc::default(),
            }
        }

        /// The hosts looked up so far.
        pub(crate) fn calls(&self) -> Vec<String> {
            self.calls.lock().expect("calls lock").clone()
        }
    }

    impl HostLookup for MapLookup {
        fn lookup<'a>(&'a self, host: &'a str) -> LookupFuture<'a> {
            self.calls
                .lock()
                .expect("calls lock")
                .push(host.to_string());
            let answer =
                self.hosts.get(host).cloned().ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::NotFound, "unknown host")
                });
            Box::pin(std::future::ready(answer))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn a_folder_origin_compares_without_the_long_path_prefix() {
        for (stored, plain) in [
            (r"\\?\C:\docs", r"C:\docs"),
            (r"C:\docs", r"C:\docs"),
            (r"\\?\UNC\server\share\docs", r"\\?\UNC\server\share\docs"),
            ("/home/me/docs", "/home/me/docs"),
        ] {
            assert_eq!(comparable_folder(stored), Path::new(plain));
        }
    }

    fn gate(
        allow_private_origins: bool,
        lookup: impl HostLookup + 'static,
        proxy: ProxySettings,
    ) -> OriginGate {
        OriginGate {
            allow_private_origins,
            lookup: Arc::new(lookup),
            proxy,
        }
    }

    fn direct(addresses: &[&str]) -> OriginRoute {
        OriginRoute::Direct {
            addresses: addresses.iter().map(|ip| ip.parse().expect("ip")).collect(),
        }
    }

    #[tokio::test]
    async fn gate_refuses_names_resolving_private() {
        for ip in [
            "127.0.0.1",
            "10.0.0.5",
            "192.168.1.9",
            "169.254.169.254",
            "100.64.0.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:5",
        ] {
            let g = gate(
                false,
                MapLookup::new(&[("docs.test", &[ip])]),
                ProxySettings::default(),
            );
            let err = g
                .check("http://docs.test/", GateMoment::Sync)
                .await
                .unwrap_err();
            assert!(matches!(err, VaultError::Validation(_)), "{ip}: {err:?}");
            let err = err.to_string();
            assert!(err.contains("resolves to a private address"), "{ip}: {err}");
            assert!(
                err.contains(ip) && err.contains("CITADEL_ALLOW_PRIVATE_ORIGINS=1"),
                "{ip}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn gate_judges_a_mapped_answer_as_the_ipv4_address_it_carries() {
        let lookup = MapLookup::new(&[("docs.test", &["::ffff:93.184.216.34"])]);
        let g = gate(false, lookup, ProxySettings::default());
        assert_eq!(
            g.check("https://docs.test/", GateMoment::Sync)
                .await
                .unwrap(),
            direct(&["::ffff:93.184.216.34"])
        );
    }

    #[test]
    fn an_ipv6_address_that_embeds_an_ipv4_one_is_judged_by_it() {
        for (address, private) in [
            // NAT64: 10.0.0.5, 127.0.0.1, 93.184.216.34.
            ("64:ff9b::a00:5", true),
            ("64:ff9b::7f00:1", true),
            ("64:ff9b::5db8:d822", false),
            // 6to4: 10.0.0.5, 192.168.1.1, 93.184.216.34.
            ("2002:0a00:0005::1", true),
            ("2002:c0a8:0101::1", true),
            ("2002:5db8:d822::1", false),
        ] {
            let ip: IpAddr = address.parse().expect("ip");
            assert_eq!(is_private_ip(ip), private, "{address}");
            // The same rule holds for an address written in a URL.
            let url = Url::parse(&format!("http://[{address}]/")).expect("url");
            assert_eq!(is_private_host(&url), private, "{url}");
        }
    }

    #[tokio::test]
    async fn gate_refuses_a_mixed_public_and_private_answer() {
        let g = gate(
            false,
            MapLookup::new(&[("docs.test", &["93.184.216.34", "10.0.0.5"])]),
            ProxySettings::default(),
        );
        assert!(
            g.check("https://docs.test/", GateMoment::Add)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn gate_routes() {
        let lookup = MapLookup::new(&[
            ("pub.test", &["93.184.216.34"]),
            ("intra.test", &["10.0.0.5"]),
        ]);
        let strict = gate(false, lookup.clone(), ProxySettings::default());
        for origin in ["https://pub.test/", "https://93.184.216.34/"] {
            assert_eq!(
                strict.check(origin, GateMoment::Sync).await.unwrap(),
                direct(&["93.184.216.34"]),
                "{origin}"
            );
        }
        let allow = gate(true, lookup.clone(), ProxySettings::default());
        for origin in ["http://intra.test/", "http://127.0.0.1:8080/"] {
            assert_eq!(
                allow.check(origin, GateMoment::Sync).await.unwrap(),
                OriginRoute::Private,
                "{origin}"
            );
        }
        assert_eq!(
            allow
                .check("https://pub.test/", GateMoment::Sync)
                .await
                .unwrap(),
            direct(&["93.184.216.34"])
        );
        // Only names are looked up, never an address.
        assert_eq!(lookup.calls(), ["pub.test", "intra.test", "pub.test"]);
    }

    #[tokio::test]
    async fn gate_stands_down_behind_a_proxy_but_keeps_the_text_check() {
        let proxy = ProxySettings::from_values(
            Some("http://p:3128"),
            Some("http://p:3128"),
            None,
            Some("intra.test"),
        );
        let lookup = MapLookup::new(&[("intra.test", &["10.0.0.5"])]);
        let g = gate(false, lookup.clone(), proxy);
        assert_eq!(
            g.check("https://pub.test/", GateMoment::Sync)
                .await
                .unwrap(),
            OriginRoute::Proxied {
                proxy: Url::parse("http://p:3128").expect("proxy")
            }
        );
        assert!(lookup.calls().is_empty(), "the proxy resolves the name");
        // A private literal is still refused, and a NO_PROXY name is direct, so checked.
        assert!(
            g.check("http://127.0.0.1/", GateMoment::Sync)
                .await
                .is_err()
        );
        assert!(
            g.check("http://intra.test/", GateMoment::Sync)
                .await
                .is_err()
        );
        assert_eq!(lookup.calls(), ["intra.test"]);
    }

    #[tokio::test]
    async fn gate_resolution_failure_registers_on_add_and_fails_a_sync() {
        let lookup = MapLookup::new(&[("empty.test", &[])]);
        let g = gate(false, lookup, ProxySettings::default());
        for host in ["nowhere.test", "empty.test"] {
            let origin = format!("https://{host}/");
            assert_eq!(
                g.check(&origin, GateMoment::Add).await.unwrap(),
                direct(&[])
            );
            let err = g.check(&origin, GateMoment::Sync).await.unwrap_err();
            assert!(matches!(err, VaultError::Other(_)), "{err:?}");
            assert!(
                err.to_string()
                    .contains(&format!("could not resolve origin host '{host}': ")),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn gate_times_out_a_lookup_that_never_answers() {
        #[derive(Debug)]
        struct NeverAnswers;
        impl HostLookup for NeverAnswers {
            fn lookup<'a>(&'a self, _host: &'a str) -> LookupFuture<'a> {
                Box::pin(std::future::pending())
            }
        }

        tokio::time::pause();
        let g = gate(false, NeverAnswers, ProxySettings::default());
        let err = g
            .check("https://slow.test/", GateMoment::Sync)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("could not resolve origin host 'slow.test': timed out after 5 s"),
            "{err}"
        );
        assert_eq!(
            g.check("https://slow.test/", GateMoment::Add)
                .await
                .unwrap(),
            direct(&[])
        );
    }

    #[test]
    fn a_route_never_prints_its_proxy() {
        let route = OriginRoute::Proxied {
            proxy: Url::parse("http://user:pw@p:3128").expect("proxy"),
        };
        let printed = format!("{route:?}");
        assert!(printed.contains("Proxied"), "{printed}");
        for part in ["user", "pw", "3128"] {
            assert!(!printed.contains(part), "`{part}` leaked: {printed}");
        }
        assert_eq!(
            format!("{:?}", direct(&["93.184.216.34"])),
            "Direct { addresses: [93.184.216.34] }"
        );
    }

    fn validate_web(raw: &str) -> Result<String> {
        match classify_origin(raw)? {
            (SourceKind::Web, origin) => {
                check_private_origin(&origin, false)?;
                Ok(origin)
            }
            (SourceKind::Local, origin) => Err(VaultError::Validation(format!(
                "expected a web origin, got local folder {origin}"
            ))),
        }
    }

    #[test]
    fn blocks_private_origins_and_bad_schemes() {
        let blocked = [
            "",
            "file:///etc/passwd",
            "ftp://example.com/archive.tar.gz",
            "javascript:alert(1)",
            "https://user:pass@docs.example.com",
            "http://127.0.0.1",
            "http://127.0.0.1:8080/docs",
            "http://127.1/docs",
            "http://localhost",
            "http://localhost.",
            "http://localhost:3000",
            "http://sub.localhost/docs",
            "http://printer.local/docs",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1",
            "http://172.16.0.1",
            "http://172.31.255.255",
            "http://192.168.1.1",
            "http://100.64.0.1",
            "http://100.127.255.254",
            "http://0.0.0.0",
            "http://0.1.2.3",
            "http://224.0.0.1",
            "http://255.255.255.255",
            "http://[::1]",
            "http://[::1]:4317",
            "http://[::]",
            "http://[fc00::1]",
            "http://[fd12:3456::1]",
            "http://[fe80::1]",
            "http://[ff02::1]",
            "http://[::ffff:127.0.0.1]",
            "http://[::ffff:169.254.169.254]",
            "http://[::ffff:8.8.8.8]",
            "http://[::127.0.0.1]",
        ];

        for target in blocked {
            let err = validate_web(target).expect_err(&format!(
                "expected private-origin/scheme rejection for {target}"
            ));
            assert!(
                matches!(err, VaultError::Validation(_)),
                "expected Validation error for {target}, got {err:?}"
            );
        }

        let allowed = [
            "https://docs.example.com",
            "https://docs.example.com/guide/intro",
            "http://172.15.0.1/docs",
            "http://172.32.0.1/docs",
            "https://[2606:4700:4700::1111]/docs",
        ];

        for target in allowed {
            let origin =
                validate_web(target).unwrap_or_else(|e| panic!("expected {target} ok: {e}"));
            assert!(origin.starts_with("http"));
        }
    }

    #[test]
    fn private_origins_pass_when_allowed() {
        for target in [
            "http://127.0.0.1:8080/docs",
            "http://printer.local/",
            "http://[::1]/",
        ] {
            check_private_origin(target, true)
                .unwrap_or_else(|e| panic!("expected {target} allowed: {e}"));
        }
    }

    #[test]
    fn parse_web_origin_strips_fragment_and_trailing_domain_dot_but_keeps_query() {
        let url = parse_web_origin("https://Docs.Example.com./guide/?v=2#intro").expect("parse");
        assert_eq!(url.as_str(), "https://docs.example.com/guide/?v=2");
        // An IP host never loses anything; only `Host::Domain` is trimmed.
        let ip = parse_web_origin("http://8.8.8.8/docs#x").expect("parse ip");
        assert_eq!(ip.as_str(), "http://8.8.8.8/docs");
        let (_, origin) = classify_origin("https://example.com./docs#top").expect("classify");
        assert_eq!(origin, "https://example.com/docs");
    }

    fn key(raw: &str) -> (String, Option<u16>, String, bool) {
        origin_coverage_key(&Url::parse(raw).expect("url"))
    }

    #[test]
    fn coverage_key_ignores_scheme_default_ports_dot_query_and_fragment() {
        let base = key("https://docs.example.com/guide/");
        assert_eq!(
            base,
            ("docs.example.com".into(), None, "/guide/".into(), false)
        );
        for same in [
            "http://docs.example.com/guide/",
            "https://docs.example.com:443/guide/",
            "http://docs.example.com:80/guide/",
            "http://docs.example.com:443/guide/",
            "https://docs.example.com./guide/",
            "https://docs.example.com/guide/?lang=en",
            "https://docs.example.com/guide/#top",
            "https://DOCS.example.com/GUIDE/",
            "https://docs.example.com//guide//",
            "https://docs.example.com/%67uide/",
            "https://docs.example.com/guide",
        ] {
            assert_eq!(key(same), base, "{same} covers the same prefix");
        }
        assert_eq!(key("https://docs.example.com:8443/guide/").1, Some(8443));
    }

    #[test]
    fn coverage_key_keeps_path_boundaries_and_flags_residual_escapes() {
        assert_eq!(key("https://e.com/doc").2, "/doc/");
        assert_eq!(key("https://e.com/docs").2, "/docs/");
        assert!(
            !key("https://e.com/docs")
                .2
                .starts_with(&key("https://e.com/doc").2)
        );
        assert_eq!(key("https://e.com").2, "/");
        assert_eq!(key("https://e.com/a%7Eb/").2, "/a~b/");
        let escaped = key("https://e.com/a%2Fb/");
        assert_eq!(escaped.2, "/a%2fb/");
        assert!(escaped.3, "a reserved escape stays and flags the key");
        assert!(key("https://e.com/caf%C3%A9/").3);
        assert!(!key("https://e.com/plain/").3);
        assert_eq!(key("http://[2606:4700::1111]:80/x").0, "[2606:4700::1111]");
    }

    #[test]
    fn classifies_local_directories() {
        let dir = tempdir().expect("tempdir");
        let file_path = dir.path().join("note.md");
        std::fs::write(&file_path, "# Hi\n").expect("write note");

        let (kind, canon) = classify_origin(&dir.path().to_string_lossy()).expect("valid dir");
        assert_eq!(kind, SourceKind::Local);
        assert!(Path::new(&canon).is_dir());
        assert!(classify_origin(&file_path.to_string_lossy()).is_err());
        assert!(classify_origin("/nonexistent/path/citadel-check").is_err());
    }
}
