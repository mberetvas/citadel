//! Whether a web Origin is reached through an HTTP proxy, and through which one.
//!
//! The connection itself is made by reqwest, so this module gives the same answer reqwest
//! gives for the same environment variables, its corner cases included. It only decides: it
//! opens no connection. It does not see the operating system's own proxy settings, which
//! reqwest also reads by default on macOS and Windows.

use std::fmt;
use std::net::IpAddr;

// The URI type reqwest parses these variables with, so both accept the same values.
use axum::http::Uri;
use url::{Host, Url};

/// The proxy variables, parsed.
///
/// A proxy URL can hold credentials, so it must never reach a log or an answer to a client.
/// `Debug` leaves the credentials out.
#[derive(Clone, Default)]
pub(crate) struct ProxySettings {
    http: Option<Url>,
    https: Option<Url>,
    no_proxy: Vec<NoProxyEntry>,
}

impl ProxySettings {
    /// Read `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY` from the environment;
    /// the upper-case name wins over the lower-case one.
    // Used from Task 5 of the security-hardening plan, which removes this attribute.
    #[allow(dead_code)]
    pub(crate) fn from_env() -> Self {
        Self::from_reader(|name| std::env::var(name).ok())
    }

    fn from_reader(read: impl Fn(&str) -> Option<String>) -> Self {
        // A CGI server passes a request's `Proxy` header on as `HTTP_PROXY`, so reqwest
        // trusts no proxy variable when `REQUEST_METHOD` is set.
        if read("REQUEST_METHOD").is_some() {
            return Self::default();
        }
        let either = |upper: &str, lower: &str| read(upper).or_else(|| read(lower));
        Self::from_values(
            either("HTTP_PROXY", "http_proxy").as_deref(),
            either("HTTPS_PROXY", "https_proxy").as_deref(),
            either("ALL_PROXY", "all_proxy").as_deref(),
            either("NO_PROXY", "no_proxy").as_deref(),
        )
    }

    /// Build the settings from the variables' values. A blank or unusable proxy value counts
    /// as unset, so `all` applies in its place.
    pub(crate) fn from_values(
        http: Option<&str>,
        https: Option<&str>,
        all: Option<&str>,
        no_proxy: Option<&str>,
    ) -> Self {
        let all = all.and_then(parse_proxy);
        Self {
            http: http.and_then(parse_proxy).or_else(|| all.clone()),
            https: https.and_then(parse_proxy).or(all),
            no_proxy: no_proxy
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(NoProxyEntry::parse)
                .collect(),
        }
    }

    /// The proxy a request to `url` goes through, `None` when it connects directly.
    ///
    /// The returned URL keeps the proxy's credentials: never log it.
    // Used from Task 5 of the security-hardening plan, which removes this attribute.
    #[allow(dead_code)]
    pub(crate) fn proxy_for(&self, url: &Url) -> Option<Url> {
        let proxy = match url.scheme() {
            "http" => self.http.as_ref(),
            "https" => self.https.as_ref(),
            _ => None,
        }?;
        let host = url.host()?;
        if self.no_proxy.iter().any(|entry| entry.matches(&host)) {
            return None;
        }
        Some(proxy.clone())
    }
}

impl fmt::Debug for ProxySettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxySettings")
            .field("http", &self.http.as_ref().map(without_credentials))
            .field("https", &self.https.as_ref().map(without_credentials))
            .field("no_proxy", &self.no_proxy)
            .finish()
    }
}

/// `proxy` as `scheme://host[:port]`.
fn without_credentials(proxy: &Url) -> String {
    let host = proxy.host_str().unwrap_or_default();
    match proxy.port() {
        Some(port) => format!("{}://{host}:{port}", proxy.scheme()),
        None => format!("{}://{host}", proxy.scheme()),
    }
}

/// Parse a proxy variable: `http://` is assumed without a scheme, and a path is dropped.
///
/// The value is not trimmed, because reqwest ignores one with surrounding spaces. A value
/// with an invalid port is unusable here, while reqwest would try it and fail to connect.
fn parse_proxy(value: &str) -> Option<Url> {
    let uri: Uri = value.parse().ok()?;
    let scheme = uri.scheme_str().unwrap_or("http");
    if !matches!(
        scheme,
        "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
    ) {
        return None;
    }
    Url::parse(&format!("{scheme}://{}/", uri.authority()?)).ok()
}

/// One entry of `NO_PROXY`.
#[derive(Debug, Clone)]
enum NoProxyEntry {
    /// `*`: every host name. Like reqwest, it does not cover IP-literal hosts.
    AnyName,
    /// A host name, which also covers its sub-domains.
    Name(String),
    /// Every address sharing the first `prefix` bits; a single address is a full prefix.
    Network { address: IpAddr, prefix: u32 },
}

impl NoProxyEntry {
    /// An entry that is neither an address nor a network is a name, whatever it looks like.
    fn parse(entry: &str) -> Self {
        if entry == "*" {
            return Self::AnyName;
        }
        if let Some((address, prefix)) = parse_network(entry) {
            return Self::Network { address, prefix };
        }
        let name = entry.strip_prefix('.').unwrap_or(entry);
        Self::Name(name.to_ascii_lowercase())
    }

    fn matches(&self, host: &Host<&str>) -> bool {
        let ip = match *host {
            Host::Domain(domain) => {
                return match self {
                    Self::AnyName => true,
                    Self::Name(name) => domain
                        .to_ascii_lowercase()
                        .strip_suffix(name.as_str())
                        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.')),
                    Self::Network { .. } => false,
                }
            }
            Host::Ipv4(ip) => IpAddr::V4(ip),
            Host::Ipv6(ip) => IpAddr::V6(ip),
        };
        matches!(self, Self::Network { address, prefix } if in_network(ip, *address, *prefix))
    }
}

/// Parse `address` or `address/prefix`.
fn parse_network(entry: &str) -> Option<(IpAddr, u32)> {
    let (address, prefix) = match entry.split_once('/') {
        Some((address, prefix)) => (address, Some(prefix)),
        None => (entry, None),
    };
    let address: IpAddr = address.parse().ok()?;
    let bits = if address.is_ipv4() { 32 } else { 128 };
    let prefix = match prefix {
        // `parse` alone would also take a leading `+`.
        Some(digits) if digits.bytes().all(|b| b.is_ascii_digit()) => digits.parse().ok()?,
        Some(_) => return None,
        None => bits,
    };
    (prefix <= bits).then_some((address, prefix))
}

fn in_network(ip: IpAddr, network: IpAddr, prefix: u32) -> bool {
    // A shift by the full width (prefix 0) overflows to `None` on both sides: all match.
    match (ip, network) {
        (IpAddr::V4(ip), IpAddr::V4(net)) => {
            let host_bits = 32 - prefix;
            ip.to_bits().checked_shr(host_bits) == net.to_bits().checked_shr(host_bits)
        }
        (IpAddr::V6(ip), IpAddr::V6(net)) => {
            let host_bits = 128 - prefix;
            ip.to_bits().checked_shr(host_bits) == net.to_bits().checked_shr(host_bits)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(
        http: Option<&str>,
        https: Option<&str>,
        all: Option<&str>,
        no: Option<&str>,
    ) -> ProxySettings {
        ProxySettings::from_values(http, https, all, no)
    }

    fn via(s: &ProxySettings, url: &str) -> Option<String> {
        s.proxy_for(&Url::parse(url).expect("url"))
            .map(|u| u.to_string())
    }

    /// Settings read from `vars` instead of the process environment.
    fn read(vars: &[(&str, &str)]) -> ProxySettings {
        ProxySettings::from_reader(|name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        })
    }

    #[test]
    fn no_proxy_set_means_direct() {
        assert_eq!(
            via(&ProxySettings::default(), "https://docs.example.com/"),
            None
        );
        assert_eq!(
            via(&p(Some("  "), None, None, None), "http://docs.example.com/"),
            None
        );
    }

    #[test]
    fn picks_the_proxy_by_scheme_and_falls_back_to_all() {
        let s = p(
            Some("http://p1:3128"),
            Some("http://p2:3128"),
            Some("http://p3:3128"),
            None,
        );
        assert_eq!(
            via(&s, "http://a.example/").as_deref(),
            Some("http://p1:3128/")
        );
        assert_eq!(
            via(&s, "https://a.example/").as_deref(),
            Some("http://p2:3128/")
        );
        let s = p(None, None, Some("http://p3:3128"), None);
        assert_eq!(
            via(&s, "https://a.example/").as_deref(),
            Some("http://p3:3128/")
        );
    }

    #[test]
    fn accepts_a_proxy_without_a_scheme_and_with_credentials() {
        let s = p(Some("proxy.corp:8080"), None, None, None);
        assert_eq!(
            via(&s, "http://a.example/").as_deref(),
            Some("http://proxy.corp:8080/")
        );
        let s = p(None, Some("http://user:pw@proxy.corp:8080"), None, None);
        assert_eq!(
            via(&s, "https://a.example/").as_deref(),
            Some("http://user:pw@proxy.corp:8080/")
        );
    }

    #[test]
    fn an_unparsable_proxy_value_counts_as_unset() {
        assert_eq!(
            via(
                &p(Some("http://[bad"), None, None, None),
                "http://a.example/"
            ),
            None
        );
    }

    #[test]
    fn an_unusable_proxy_value_falls_back_to_all() {
        // Each of these is a value reqwest ignores too.
        for unusable in ["", " http://p1:1", "p1:1/", "ftp://p1:1", "http://[bad"] {
            let s = p(Some(unusable), None, Some("http://p3:3"), None);
            assert_eq!(
                via(&s, "http://a.example/").as_deref(),
                Some("http://p3:3/"),
                "{unusable:?}"
            );
        }
    }

    #[test]
    fn keeps_a_socks_proxy_and_drops_the_path_of_a_proxy_url() {
        let s = p(
            Some("socks5://p1:1080"),
            Some("https://p2:3128/path?q"),
            None,
            None,
        );
        assert_eq!(
            via(&s, "http://a.example/").as_deref(),
            Some("socks5://p1:1080/")
        );
        assert_eq!(
            via(&s, "https://a.example/").as_deref(),
            Some("https://p2:3128/")
        );
    }

    #[test]
    fn no_proxy_entries_make_a_host_direct() {
        let s = p(
            Some("http://p:1"),
            Some("http://p:1"),
            None,
            Some(" .corp.example , intra.test,10.0.0.0/8, 192.168.1.7 ,fd00::/8"),
        );
        for direct in [
            "http://wiki.corp.example/",
            "http://corp.example/",
            "https://INTRA.TEST/",
            "http://10.2.3.4/",
            "http://192.168.1.7:8080/",
            "http://[fd00::1]/",
        ] {
            assert_eq!(via(&s, direct), None, "{direct}");
        }
        for proxied in [
            "http://notcorp.example/",
            "http://xintra.test/",
            "http://11.0.0.1/",
            "http://192.168.1.8/",
        ] {
            assert!(via(&s, proxied).is_some(), "{proxied}");
        }
        assert_eq!(
            via(
                &p(Some("http://p:1"), None, None, Some("*")),
                "http://a.example/"
            ),
            None
        );
    }

    #[test]
    fn a_no_proxy_star_covers_names_but_not_ip_literals() {
        // reqwest compares an IP-literal host with the IP entries only.
        let s = p(Some("http://p:1"), None, None, Some("*"));
        assert!(via(&s, "http://203.0.113.5/").is_some());
        assert!(via(&s, "http://[2001:db8::1]/").is_some());
        let s = p(Some("http://p:1"), None, None, Some("0.0.0.0/0,::/0"));
        assert_eq!(via(&s, "http://203.0.113.5/"), None);
        assert_eq!(via(&s, "http://[2001:db8::1]/"), None);
        assert!(via(&s, "http://a.example/").is_some());
    }

    #[test]
    fn no_proxy_forms_reqwest_does_not_understand_match_nothing() {
        for (entry, url) in [
            ("*.corp.example", "http://wiki.corp.example/"),
            ("corp.example:8080", "http://corp.example:8080/"),
            ("[fd00::1]", "http://[fd00::1]/"),
            ("10.0.0.0/33", "http://10.0.0.1/"),
            ("10.0.0.0/+8", "http://10.0.0.1/"),
        ] {
            let s = p(Some("http://p:1"), None, None, Some(entry));
            assert!(via(&s, url).is_some(), "{entry}");
        }
    }

    #[test]
    fn the_upper_case_variable_wins_over_the_lower_case_one() {
        let s = read(&[
            ("HTTP_PROXY", "http://upper:1"),
            ("http_proxy", "http://lower:1"),
            ("https_proxy", "http://lower:2"),
            ("NO_PROXY", "upper.example"),
            ("no_proxy", "lower.example"),
        ]);
        assert_eq!(
            via(&s, "http://a.example/").as_deref(),
            Some("http://upper:1/")
        );
        assert_eq!(
            via(&s, "https://a.example/").as_deref(),
            Some("http://lower:2/")
        );
        assert_eq!(via(&s, "http://upper.example/"), None);
        assert!(via(&s, "http://lower.example/").is_some());

        let s = read(&[("all_proxy", "http://lower:3"), ("no_proxy", "b.example")]);
        assert_eq!(
            via(&s, "http://a.example/").as_deref(),
            Some("http://lower:3/")
        );
        assert_eq!(via(&s, "http://b.example/"), None);
    }

    #[test]
    fn an_empty_upper_case_variable_still_hides_the_lower_case_one() {
        let s = read(&[("HTTP_PROXY", ""), ("http_proxy", "http://lower:1")]);
        assert_eq!(via(&s, "http://a.example/"), None);
    }

    #[test]
    fn proxies_are_ignored_in_a_cgi_process() {
        // There `HTTP_PROXY` can come from a request's `Proxy` header.
        let s = read(&[("REQUEST_METHOD", "GET"), ("HTTP_PROXY", "http://p:1")]);
        assert_eq!(via(&s, "http://a.example/"), None);
    }

    #[test]
    fn debug_output_hides_proxy_credentials() {
        let s = p(
            Some("http://alice:s3cret@proxy.corp:8080"),
            None,
            None,
            None,
        );
        let printed = format!("{s:?}");
        assert!(printed.contains("http://proxy.corp:8080"), "{printed}");
        assert!(!printed.contains("alice"), "{printed}");
        assert!(!printed.contains("s3cret"), "{printed}");
    }
}
