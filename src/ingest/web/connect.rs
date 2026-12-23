//! The HTTP clients of a web Sync, built for the route the Origin gate decided.
//!
//! The gate checks an Origin before the Sync; these clients check again on every connection,
//! because a name can resolve to something else a moment later (DNS rebinding) and a page can
//! redirect anywhere. reqwest connects to an IP-literal host without asking a resolver, so
//! [`PublicOnlyResolver`] covers host names and the redirect policies cover literals.

use std::fmt;
use std::io::{Error as IoError, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use spider::website::Website;
use url::Url;

use super::{SEED_FETCH_TIMEOUT_SECS, USER_AGENT, WebAccess};
use crate::config::ALLOW_PRIVATE_ORIGINS_ENV;
use crate::error::{Result, VaultError};
use crate::sources::origin::{HostLookup, OriginRoute, is_private_host, is_private_ip};

/// The Sync warning for an Origin behind a proxy. It never names the proxy, whose URL can hold
/// credentials.
pub(crate) const PROXIED_WARNING: &str = "origin is reached through an HTTP proxy, which resolves names itself: Citadel cannot check \
     them against the Private-origin rule";

/// Redirects Citadel's own client follows for one request.
const MAX_SEED_REDIRECTS: usize = 5;
const REDIRECT_REFUSED: &str = "redirect to a private address refused";

/// What a client refused to connect to because it is a private address. The HTTP clients keep
/// only a generic error text, so the Sync reports this one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Refusal {
    /// A host name with a private address among its answers.
    Name { host: String, address: IpAddr },
    /// The scheme, host and port a redirect pointed at. Never its path or query, which can carry
    /// a token.
    Redirect { target: String },
}

impl Refusal {
    fn redirect(url: &Url) -> Self {
        let port = url.port().map(|port| format!(":{port}"));
        Self::Redirect {
            target: format!(
                "{}://{}{}",
                url.scheme(),
                url.host_str().unwrap_or_default(),
                port.unwrap_or_default()
            ),
        }
    }

    /// Whether both refuse the same host or redirect target; a name's answers can change.
    fn same_target(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Name { host: a, .. }, Self::Name { host: b, .. }) => a == b,
            _ => self == other,
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Name { host, address } => {
                write!(f, "host '{host}' resolved to a private address ({address})")?;
            }
            Self::Redirect { target } => {
                write!(f, "a redirect pointed at a private address ('{target}')")?;
            }
        }
        // "as a Source origin": the setting never lets a public Origin lead to a private one.
        write!(
            f,
            ", which is a private origin; set {ALLOW_PRIVATE_ORIGINS_ENV}=1 to allow it as a \
             Source origin"
        )
    }
}

impl std::error::Error for Refusal {}

/// The refusals of one Sync, each host or redirect target once. Clones share the record, so
/// both clients of every crawl write to the one [`WebAccess`] holds.
#[derive(Debug, Clone, Default)]
pub(super) struct Refusals(Arc<Mutex<Vec<Refusal>>>);

impl Refusals {
    pub(super) fn record(&self, refusal: Refusal) {
        let mut refusals = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if !refusals.iter().any(|known| known.same_target(&refusal)) {
            refusals.push(refusal);
        }
    }

    /// Every refusal so far, oldest first.
    pub(super) fn list(&self) -> Vec<Refusal> {
        let refusals = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        refusals.clone()
    }
}

/// Addresses of `host` when all are public; `PermissionDenied` naming the host and the address
/// otherwise.
pub(crate) async fn resolve_public(
    lookup: &dyn HostLookup,
    host: &str,
) -> std::io::Result<Vec<IpAddr>> {
    let addresses = lookup.lookup(host).await?;
    if addresses.is_empty() {
        return Err(IoError::new(
            ErrorKind::NotFound,
            format!("no address found for host '{host}'"),
        ));
    }
    match addresses.iter().find(|ip| is_private_ip(**ip)) {
        None => Ok(addresses),
        Some(ip) => Err(IoError::new(
            ErrorKind::PermissionDenied,
            Refusal::Name {
                host: host.to_string(),
                address: *ip,
            },
        )),
    }
}

/// Resolves host names for an HTTP client, and fails for a name with any private address.
#[derive(Debug, Clone)]
pub(crate) struct PublicOnlyResolver {
    lookup: Arc<dyn HostLookup>,
    refusals: Refusals,
}

impl PublicOnlyResolver {
    fn new(access: &WebAccess) -> Self {
        Self {
            lookup: Arc::clone(&access.lookup),
            refusals: access.refusals.clone(),
        }
    }

    /// The addresses to connect to. Port 0 stands for the port of the request.
    async fn socket_addresses(self, host: String) -> std::io::Result<Vec<SocketAddr>> {
        let addresses = resolve_public(self.lookup.as_ref(), &host)
            .await
            .inspect_err(|err| {
                // Only Citadel's own refusal: a lookup can fail with `PermissionDenied` itself.
                let cause = err.get_ref().and_then(|cause| cause.downcast_ref());
                if let Some(refusal) = cause.cloned() {
                    self.refusals.record(refusal);
                }
            })?;
        Ok(addresses
            .into_iter()
            .map(|ip| SocketAddr::new(ip, 0))
            .collect())
    }
}

/// Citadel's own client (reqwest 0.12).
impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let addresses = self.clone().socket_addresses(name.as_str().to_string());
        Box::pin(async move {
            let addresses: reqwest::dns::Addrs = Box::new(addresses.await?.into_iter());
            Ok(addresses)
        })
    }
}

/// The crawler's client (spider's reqwest 0.13).
impl spider::client::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: spider::client::dns::Name) -> spider::client::dns::Resolving {
        let addresses = self.clone().socket_addresses(name.as_str().to_string());
        Box::pin(async move {
            let addresses: spider::client::dns::Addrs = Box::new(addresses.await?.into_iter());
            Ok(addresses)
        })
    }
}

/// Whether a redirect to `url` is refused on a route that is not [`OriginRoute::Private`]. Both
/// clients' redirect policies ask it for every hop.
fn refuses_redirect_to(url: &Url) -> bool {
    is_private_host(url)
}

/// Fail a Sync whose Origin is behind a proxy the clients cannot speak to: they are built
/// without SOCKS support, and would fail each request without a clear reason.
pub(crate) fn check_proxy_scheme(access: &WebAccess) -> Result<()> {
    match &access.route {
        OriginRoute::Proxied { proxy } if !matches!(proxy.scheme(), "http" | "https") => {
            Err(VaultError::Other(format!(
                "the proxy for this origin uses the unsupported scheme '{}'; set HTTP_PROXY or \
                 HTTPS_PROXY to an http:// or https:// proxy, or list the origin's host in \
                 NO_PROXY",
                proxy.scheme()
            )))
        }
        _ => Ok(()),
    }
}

/// Citadel's own client (llms.txt, sitemaps, rendered-failure confirmation) for this route.
pub(crate) fn seed_client(
    access: &WebAccess,
) -> std::result::Result<reqwest::Client, reqwest::Error> {
    let allow_private = access.allows_private_hosts();
    let refusals = access.refusals.clone();
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > MAX_SEED_REDIRECTS {
            return attempt.error("too many redirects");
        }
        if !allow_private && refuses_redirect_to(attempt.url()) {
            refusals.record(Refusal::redirect(attempt.url()));
            return attempt.error(REDIRECT_REFUSED);
        }
        attempt.follow()
    });
    let builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(SEED_FETCH_TIMEOUT_SECS))
        .user_agent(USER_AGENT)
        .redirect(policy);

    match &access.route {
        OriginRoute::Private => builder,
        OriginRoute::Proxied { proxy } => {
            let proxy = reqwest::Proxy::all(proxy.clone()).map_err(reqwest::Error::without_url)?;
            builder.no_proxy().proxy(proxy)
        }
        OriginRoute::Direct { .. } => builder
            .no_proxy()
            .dns_resolver(Arc::new(PublicOnlyResolver::new(access))),
    }
    .build()
}

/// The crawler's client for this route; `None` for [`OriginRoute::Private`] (spider builds its
/// own). It keeps spider's settings, its redirect rules and hop limit included.
pub(crate) fn crawler_client(
    website: &Website,
    access: &WebAccess,
) -> Result<Option<spider::Client>> {
    // `without_url`: the error must not show the proxy URL, which can hold credentials.
    let failed = |err: spider::client::Error| {
        VaultError::Other(format!(
            "could not build the crawler's HTTP client: {}",
            err.without_url()
        ))
    };
    let builder = match &access.route {
        OriginRoute::Private => return Ok(None),
        OriginRoute::Proxied { proxy } => website
            .configure_http_client_builder()
            .no_proxy()
            .proxy(spider::client::Proxy::all(proxy.clone()).map_err(failed)?),
        OriginRoute::Direct { .. } => website
            .configure_http_client_builder()
            .no_proxy()
            .dns_resolver(Arc::new(PublicOnlyResolver::new(access))),
    };

    let refusals = access.refusals.clone();
    let spider_policy = website.setup_redirect_policy();
    let policy = spider::client::redirect::Policy::custom(move |attempt| {
        if refuses_redirect_to(attempt.url()) {
            refusals.record(Refusal::redirect(attempt.url()));
            return attempt.error(REDIRECT_REFUSED);
        }
        spider_policy.redirect(attempt)
    });
    builder.redirect(policy).build().map(Some).map_err(failed)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::{IpAddr, SocketAddr};
    use std::sync::{Arc, Mutex};

    use spider::website::Website;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use url::Url;

    use super::super::{WebAccess, WebScope, configure_website};
    use super::{
        MAX_SEED_REDIRECTS, REDIRECT_REFUSED, Refusal, Refusals, check_proxy_scheme,
        crawler_client, refuses_redirect_to, resolve_public, seed_client,
    };
    use crate::sources::origin::{HostLookup, LookupFuture, MapLookup, OriginRoute};

    fn access(route: OriginRoute) -> WebAccess {
        WebAccess::new(route, Arc::new(MapLookup::new(&[])))
    }

    fn direct() -> WebAccess {
        direct_with(MapLookup::new(&[]))
    }

    fn direct_with(lookup: impl HostLookup + 'static) -> WebAccess {
        let route = OriginRoute::Direct { addresses: vec![] };
        WebAccess::new(route, Arc::new(lookup))
    }

    fn proxied(proxy: &str) -> WebAccess {
        let proxy = Url::parse(proxy).expect("proxy URL");
        access(OriginRoute::Proxied { proxy })
    }

    /// The site as `run_website_crawl` receives it.
    fn website(access: &WebAccess) -> Website {
        let origin = Url::parse("http://pub.test/docs/").expect("origin");
        let scope = WebScope::new(&origin, &[], &[]).expect("scope");
        configure_website(&origin, &scope, access, 10, 1, false)
    }

    /// The crawler's client, usable outside a crawl: spider connects on a background runtime
    /// that a crawl starts.
    fn crawler(access: &WebAccess) -> spider::Client {
        spider::utils::connect::init_background_runtime();
        crawler_client(&website(access), access)
            .expect("crawler client")
            .expect("a client for a protected route")
    }

    /// An error with its causes, as text.
    fn chain(err: &dyn std::error::Error) -> String {
        let mut text = err.to_string();
        let mut source = err.source();
        while let Some(cause) = source {
            text.push_str(&format!(": {cause}"));
            source = cause.source();
        }
        text
    }

    /// A server that answers a request target listed in `redirects` with a redirect to the URL
    /// beside it, anything else with 200, and keeps the head of every request. It plays the
    /// Origin (targets are paths) or an HTTP proxy (targets are whole URLs).
    async fn spawn_redirector(redirects: &[(&str, &str)]) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
        let redirects: HashMap<String, String> = redirects
            .iter()
            .map(|(target, to)| ((*target).to_string(), (*to).to_string()))
            .collect();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let heads = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&heads);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                let target = head.split_whitespace().nth(1).unwrap_or("").to_string();
                seen.lock().expect("heads lock").push(head);
                let reply = match redirects.get(&target) {
                    Some(to) => format!("302 Found\r\nLocation: {to}"),
                    None => "200 OK".to_string(),
                };
                let reply =
                    format!("HTTP/1.1 {reply}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        (addr, heads)
    }

    fn targets(heads: &Mutex<Vec<String>>) -> Vec<String> {
        let heads = heads.lock().expect("heads lock");
        heads
            .iter()
            .map(|head| head.split_whitespace().nth(1).unwrap_or("").to_string())
            .collect()
    }

    #[tokio::test]
    async fn resolve_public_refuses_any_private_address() {
        let l = MapLookup::new(&[
            ("pub.test", &["93.184.216.34"]),
            ("mix.test", &["93.184.216.34", "10.0.0.5"]),
            ("cg.test", &["100.64.0.1"]),
            ("empty.test", &[]),
        ]);
        assert_eq!(
            resolve_public(&l, "pub.test").await.unwrap(),
            vec!["93.184.216.34".parse::<IpAddr>().unwrap()]
        );
        for (host, ip) in [("mix.test", "10.0.0.5"), ("cg.test", "100.64.0.1")] {
            let err = resolve_public(&l, host).await.unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
            let err = err.to_string();
            assert!(err.contains(host) && err.contains(ip), "{err}");
        }
        assert!(resolve_public(&l, "nowhere.test").await.is_err());
        assert!(resolve_public(&l, "empty.test").await.is_err());
    }

    #[test]
    fn redirect_rule_refuses_private_literals_spider_misses() {
        for url in [
            "http://100.64.0.1/",
            "http://224.0.0.1/",
            "http://127.0.0.1/",
            "http://[::1]/",
            "http://localhost/",
        ] {
            assert!(refuses_redirect_to(&Url::parse(url).unwrap()), "{url}");
        }
        assert!(!refuses_redirect_to(
            &Url::parse("https://docs.example.com/").unwrap()
        ));
    }

    /// reqwest lists a client's proxies, the environment's and the system's included, in its
    /// `Debug` output, and leaves the field out for a client that has none.
    #[test]
    fn only_a_direct_route_switches_every_proxy_off() {
        let lists_proxies =
            |client: &dyn std::fmt::Debug| format!("{client:?}").contains("proxies");

        assert!(!lists_proxies(&seed_client(&direct()).unwrap()));
        assert!(!lists_proxies(&crawler(&direct())));

        let via_proxy = proxied("http://proxy.test:3128/");
        assert!(lists_proxies(&seed_client(&via_proxy).unwrap()));
        assert!(lists_proxies(&crawler(&via_proxy)));

        let private = WebAccess::private();
        assert!(lists_proxies(&seed_client(&private).unwrap()));
        assert!(
            crawler_client(&website(&private), &private)
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn seed_client_follows_a_private_redirect_only_on_a_private_route() {
        let (addr, heads) = spawn_redirector(&[("/llms.txt", "/moved.txt")]).await;
        let url = format!("http://{addr}/llms.txt");

        let client = seed_client(&WebAccess::private()).unwrap();
        let response = client.get(&url).send().await.expect("redirect followed");
        assert_eq!(response.url().path(), "/moved.txt");
        assert_eq!(targets(&heads), ["/llms.txt", "/moved.txt"]);

        heads.lock().unwrap().clear();
        let client = seed_client(&direct()).unwrap();
        let err = client.get(&url).send().await.unwrap_err();
        assert!(chain(&err).contains(REDIRECT_REFUSED), "{}", chain(&err));
        assert_eq!(targets(&heads), ["/llms.txt"]);
    }

    /// Hops spider's own guard lets through, so a refusal shows which policy the client has.
    #[tokio::test]
    async fn protected_clients_refuse_private_hops_spider_would_follow() {
        for hop in ["http://100.64.0.1/", "http://224.0.0.1/"] {
            let (addr, heads) = spawn_redirector(&[("/a", hop), ("http://pub.test/a", hop)]).await;
            for (access, url, target) in [
                (direct(), format!("http://{addr}/a"), "/a"),
                (
                    proxied(&format!("http://{addr}/")),
                    "http://pub.test/a".to_string(),
                    "http://pub.test/a",
                ),
            ] {
                heads.lock().unwrap().clear();
                let err = crawler(&access).get(&url).send().await.unwrap_err();
                let seed_err = seed_client(&access).unwrap().get(&url).send().await;
                for text in [chain(&err), chain(&seed_err.unwrap_err())] {
                    assert!(text.contains(REDIRECT_REFUSED), "{hop} {access:?}: {text}");
                }
                assert_eq!(targets(&heads), [target, target], "{hop} {access:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_name_refused_many_times_leaves_one_record() {
        let (addr, heads) = spawn_redirector(&[]).await;
        let access = direct_with(MapLookup::new(&[("docs.test", &["127.0.0.1"])]));
        let seed = seed_client(&access).unwrap();
        let refused = [Refusal::Name {
            host: "docs.test".to_string(),
            address: "127.0.0.1".parse().unwrap(),
        }];

        let url = format!("http://docs.test:{}/llms.txt", addr.port());
        assert!(seed.get(&url).send().await.is_err());
        assert_eq!(access.refusals.list(), refused);

        let sitemap = format!("http://docs.test:{}/sitemap.xml", addr.port());
        assert!(seed.get(sitemap).send().await.is_err());
        assert!(crawler(&access).get(&url).send().await.is_err());
        assert_eq!(access.refusals.list(), refused);
        assert_eq!(targets(&heads), [""; 0]);
        assert_eq!(
            refused[0].to_string(),
            "host 'docs.test' resolved to a private address (127.0.0.1), which is a private \
             origin; set CITADEL_ALLOW_PRIVATE_ORIGINS=1 to allow it as a Source origin"
        );
    }

    #[test]
    fn a_name_is_recorded_once_even_when_its_answer_changes() {
        let refusals = Refusals::default();
        for (host, address) in [
            ("a.test", "10.0.0.1"),
            ("a.test", "10.0.0.2"),
            ("b.test", "10.0.0.1"),
        ] {
            refusals.record(Refusal::Name {
                host: host.to_string(),
                address: address.parse().unwrap(),
            });
        }
        let list: Vec<String> = refusals.list().iter().map(Refusal::to_string).collect();
        assert_eq!(list.len(), 2, "{list:?}");
        assert!(list[0].contains("'a.test'") && list[0].contains("10.0.0.1"));
        assert!(list[1].contains("'b.test'"));
    }

    #[tokio::test]
    async fn a_refused_redirect_is_recorded_without_its_path_query_or_userinfo() {
        let hop = "http://user:pw@100.64.0.1:8080/callback?token=s3cret#part";
        let (addr, _) = spawn_redirector(&[("/a", hop)]).await;
        let url = format!("http://{addr}/a");
        let refused = [Refusal::Redirect {
            target: "http://100.64.0.1:8080".to_string(),
        }];

        let by_seed = direct();
        assert!(
            seed_client(&by_seed)
                .unwrap()
                .get(&url)
                .send()
                .await
                .is_err()
        );
        assert_eq!(by_seed.refusals.list(), refused);

        let by_crawler = direct();
        assert!(crawler(&by_crawler).get(&url).send().await.is_err());
        assert_eq!(by_crawler.refusals.list(), refused);
        assert_eq!(
            refused[0].to_string(),
            "a redirect pointed at a private address ('http://100.64.0.1:8080'), which is a \
             private origin; set CITADEL_ALLOW_PRIVATE_ORIGINS=1 to allow it as a Source origin"
        );
    }

    /// A lookup the operating system refuses, with the error kind Citadel's own refusal has.
    #[derive(Debug)]
    struct DeniedLookup;

    impl HostLookup for DeniedLookup {
        fn lookup<'a>(&'a self, _host: &'a str) -> LookupFuture<'a> {
            let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
            Box::pin(std::future::ready(Err(denied)))
        }
    }

    #[tokio::test]
    async fn a_failed_lookup_or_an_allowed_private_hop_leaves_no_record() {
        for access in [direct(), direct_with(DeniedLookup)] {
            let url = "http://nowhere.test/";
            let seed = seed_client(&access).unwrap();
            assert!(seed.get(url).send().await.is_err());
            assert!(crawler(&access).get(url).send().await.is_err());
            assert_eq!(access.refusals.list(), []);
        }

        let (addr, _) = spawn_redirector(&[("/a", "/b")]).await;
        let private = WebAccess::private();
        let client = seed_client(&private).unwrap();
        assert!(client.get(format!("http://{addr}/a")).send().await.is_ok());
        assert_eq!(private.refusals.list(), []);
    }

    #[tokio::test]
    async fn protected_clients_stop_at_their_hop_limit() {
        let url = "http://pub.test/loop";
        let (addr, heads) = spawn_redirector(&[(url, url)]).await;
        let access = proxied(&format!("http://{addr}/"));

        assert!(seed_client(&access).unwrap().get(url).send().await.is_err());
        assert_eq!(targets(&heads).len(), MAX_SEED_REDIRECTS + 1);

        heads.lock().unwrap().clear();
        assert!(crawler(&access).get(url).send().await.is_err());
        let limit = website(&access).configuration.redirect_limit;
        assert_eq!(targets(&heads).len(), limit + 1);
    }

    #[tokio::test]
    async fn proxy_credentials_reach_the_proxy_as_a_header() {
        let (addr, heads) = spawn_redirector(&[]).await;
        let access = proxied(&format!("http://user:p%40w@{addr}/"));
        let url = "http://pub.test/llms.txt";
        seed_client(&access).unwrap().get(url).send().await.unwrap();
        crawler(&access).get(url).send().await.unwrap();

        let heads = heads.lock().unwrap();
        assert_eq!(heads.len(), 2);
        for head in heads.iter() {
            let head = head.to_ascii_lowercase();
            assert!(head.starts_with("get http://pub.test/llms.txt "), "{head}");
            assert!(head.contains("\r\nhost: pub.test\r\n"), "{head}");
            // base64 of `user:p@w`, lower-cased with the rest of the head.
            let auth = "\r\nproxy-authorization: basic dxnlcjpwqhc=\r\n";
            assert!(head.contains(auth), "{head}");
        }
    }

    #[tokio::test]
    async fn an_unreachable_proxy_error_never_shows_its_credentials() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let closed = listener.local_addr().expect("local_addr");
        drop(listener);
        let access = proxied(&format!("http://user:s3cret@{closed}/"));
        for url in ["http://pub.test/", "https://pub.test/"] {
            let seed = seed_client(&access).unwrap().get(url).send().await;
            let seed = seed.unwrap_err();
            let crawl = crawler(&access).get(url).send().await.unwrap_err();
            for text in [
                chain(&seed),
                format!("{seed:?}"),
                chain(&crawl),
                format!("{crawl:?}"),
            ] {
                assert!(!text.contains("s3cret") && !text.contains("user"), "{text}");
            }
        }
    }

    #[test]
    fn a_socks_proxy_is_refused_by_scheme_without_its_url() {
        for scheme in ["socks4", "socks4a", "socks5", "socks5h"] {
            let access = proxied(&format!("{scheme}://user:s3cret@proxy.test:1080/"));
            let err = check_proxy_scheme(&access).unwrap_err().to_string();
            assert!(err.contains(&format!("'{scheme}'")), "{err}");
            for secret in ["user", "s3cret", "proxy.test"] {
                assert!(!err.contains(secret), "{err}");
            }
        }
        for proxy in ["http://proxy.test/", "https://proxy.test/"] {
            assert!(check_proxy_scheme(&proxied(proxy)).is_ok());
        }
        assert!(check_proxy_scheme(&direct()).is_ok());
        assert!(check_proxy_scheme(&WebAccess::private()).is_ok());
    }
}
