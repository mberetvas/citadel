//! Coverage gaps: the URLs a web Source's Pages link to that the vault has no Page for.
//! Read-only and offline: it reads stored Markdown and never fetches.
#![allow(dead_code)]

use pulldown_cmark::{Event, LinkType, Options, Parser, Tag};
use url::Url;

/// The host an older version of the converter resolved relative links against.
const PLACEHOLDER_HOST: &str = "example.net";

/// The http(s) URLs a Page's Markdown links to, without fragments. pulldown-cmark reads no
/// link inside code, and an image is not a link.
fn page_links(page_uri: &str, markdown: &str) -> Vec<Url> {
    let Ok(page) = Url::parse(page_uri) else {
        return Vec::new();
    };
    // Frontmatter is metadata, not page text.
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    Parser::new_ext(markdown, options)
        .filter_map(|event| match event {
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                ..
            }) if link_type != LinkType::Email => page.join(&dest_url).ok(),
            _ => None,
        })
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .filter(|url| url.host_str() != Some(PLACEHOLDER_HOST) || page.host_str() == url.host_str())
        .map(|mut url| {
            url.set_fragment(None);
            url
        })
        .collect()
}

/// The key under which URLs count as one Page: `http` as `https`, without a fragment, a
/// trailing slash, an `index` segment or the `.md` of a Markdown twin.
fn coverage_key(url: &Url) -> String {
    let path = url.path().trim_end_matches('/');
    let path = path.strip_suffix(".md").unwrap_or(path);
    let path = ["/index.html", "/index.htm", "/index"]
        .iter()
        .find_map(|suffix| path.strip_suffix(suffix))
        .unwrap_or(path);
    let host = url.host_str().unwrap_or_default();
    // `port` is `None` for the scheme's default, so 80 and 443 read alike.
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    let query = url.query().map(|q| format!("?{q}")).unwrap_or_default();
    format!("{host}{port}{path}{query}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn links(uri: &str, md: &str) -> Vec<String> {
        page_links(uri, md).iter().map(Url::to_string).collect()
    }

    fn key(url: &str) -> String {
        coverage_key(&Url::parse(url).expect("url"))
    }

    #[test]
    fn inline_reference_and_autolinks_resolve_against_the_page() {
        let md = "[a](a#top) [r][ref] <https://x.io/auto> [root](/root)\n\n[ref]: ../ref \"t\"\n";
        assert_eq!(
            links("https://ex.com/docs/page", md),
            [
                "https://ex.com/docs/a",
                "https://ex.com/ref",
                "https://x.io/auto",
                "https://ex.com/root",
            ]
        );
    }

    #[test]
    fn images_mail_other_schemes_code_and_frontmatter_are_not_links() {
        let md = "---\nsee: <https://x.io/front>\n---\n![i](/img) <a@ex.com> \
                  [m](mailto:a@ex.com) [j](javascript:1) [f](ftp://x.io/f)\n\n\
                  `[c](/code)`\n\n```\n[c](/fence)\n```\n\n    [c](/indent)\n\n\
                  [![logo](/logo.png)](/home)\n";
        assert_eq!(links("https://ex.com/", md), ["https://ex.com/home"]);
    }

    #[test]
    fn placeholder_host_is_ignored_from_pages_on_another_host() {
        let md = "[p](https://example.net/x)";
        assert!(links("https://ex.com/", md).is_empty());
        assert_eq!(links("https://example.net/", md), ["https://example.net/x"]);
    }

    #[test]
    fn one_key_for_the_spellings_of_one_page() {
        let base = key("https://ex.com/a/b");
        for same in [
            "http://ex.com/a/b",
            "https://EX.com:443/a/b/",
            "https://ex.com/a/b/index.html",
            "https://ex.com/a/b/index.htm",
            "https://ex.com/a/b/index",
            "https://ex.com/a/b.md",
            "https://ex.com/a/b/index.md",
            "https://ex.com/a/b#frag",
        ] {
            assert_eq!(key(same), base, "{same}");
        }
        for other in [
            "https://ex.com/a/b?v=1",
            "https://ex.com:8443/a/b",
            "https://other.com/a/b",
            "https://ex.com/a/bindex",
        ] {
            assert_ne!(key(other), base, "{other}");
        }
        assert_eq!(key("https://ex.com/"), key("http://ex.com/index.html"));
    }
}
