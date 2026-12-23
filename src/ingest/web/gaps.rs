//! Coverage gaps: the URLs a web Source's Pages link to that the vault has no Page for.
//! Read-only and offline: it reads stored Markdown and never fetches.

use std::collections::{BTreeSet, HashMap, HashSet};

use pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd};
use rusqlite::Connection;
use serde::Serialize;
use url::Url;

use super::{WebScope, markdown_twin_urls, trim_index, web_origin_and_scope};
use crate::config::VaultConfig;
use crate::error::{Result, VaultError};
use crate::ingest::normalize::split_yaml_frontmatter;
use crate::ingest::{
    SourceKind, SourceRecord, all_sources, find_source_by_name, read_vault, stored_count,
};
use crate::plural;
use crate::sources::MAX_ALLOWED_PAGES;

/// The host an older version of the converter resolved relative links against.
const PLACEHOLDER_HOST: &str = "example.net";

/// One link of a Page's Markdown, under every URL it can have meant.
struct Link {
    /// The link resolved against the Page's URI: what the report shows.
    url: Url,
    /// The link resolved against the addresses a Markdown twin of the Page can have had. A
    /// Sync stores a twin's text, relative links and all, under the HTML page's URI. Only a
    /// relative link reads differently there.
    twin_readings: Vec<Url>,
}

/// The http(s) links of a Page's Markdown, without fragments or credentials. pulldown-cmark
/// reads no link inside code. An image is not a link, and its alt text is plain text
/// (CommonMark), so nothing in it is one either.
fn page_links(page_uri: &str, markdown: &str) -> Vec<Link> {
    let Ok(page) = Url::parse(page_uri) else {
        return Vec::new();
    };
    let twins = markdown_twin_urls(&page);
    // Only a block at the very start is frontmatter: pulldown-cmark's own metadata option
    // takes any pair of `---` lines, and the links between them with it.
    let body = split_yaml_frontmatter(markdown).map_or(markdown, |fm| &markdown[fm.body_start..]);
    let options = Options::ENABLE_TABLES | Options::ENABLE_FOOTNOTES;
    // How many images the parser is inside: alt text may hold images of its own.
    let mut images = 0_usize;
    Parser::new_ext(body, options)
        .filter_map(|event| match event {
            Event::Start(Tag::Image { .. }) => {
                images += 1;
                None
            }
            Event::End(TagEnd::Image) => {
                images -= 1;
                None
            }
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                ..
            }) if images == 0 && link_type != LinkType::Email => {
                let url = page.join(&dest_url).ok()?;
                let twin_readings = twins
                    .iter()
                    .filter_map(|twin| twin.join(&dest_url).ok())
                    .collect();
                Some(Link { url, twin_readings })
            }
            _ => None,
        })
        .filter(|link| matches!(link.url.scheme(), "http" | "https"))
        .filter(|link| {
            link.url.host_str() != Some(PLACEHOLDER_HOST) || page.host_str() == link.url.host_str()
        })
        .map(|mut link| {
            link.url.set_fragment(None);
            // Credentials name no other Page, and have no place in the output. An http(s)
            // URL has a host, so clearing them cannot fail.
            let _ = link.url.set_username("");
            let _ = link.url.set_password(None);
            link
        })
        .collect()
}

/// The coverage keys of every Page that would cover `link`: one at any of its readings, or,
/// for a reading with a query, at that URL without it.
fn covering_keys(link: &Link) -> BTreeSet<String> {
    std::iter::once(&link.url)
        .chain(&link.twin_readings)
        .flat_map(|url| {
            let mut bare = url.clone();
            bare.set_query(None);
            [coverage_key(url), coverage_key(&bare)]
        })
        .collect()
}

/// The keys a stored Page covers: that of its URI, and those of the links to it as the
/// converter writes them and [`page_links`] reads them back. The converter percent-decodes
/// every `href` once, so `a%2Fb` is written `a/b`, and `h%23z` as `h` with a fragment. It
/// writes an absolute `href` as decoded, and a root-relative one after parsing it. It adds no
/// escape, only angle brackets, so an unbalanced `)` cuts the link short.
fn page_keys(uri: &str) -> Vec<String> {
    let decoded = decode_once(uri);
    let parsed = Url::parse(&decoded).map(String::from).unwrap_or_default();
    let linked = [decoded, parsed].into_iter().flat_map(|destination| {
        // As fast_html2md chooses between the two forms of a destination. Control characters
        // count too: at safety level `none` the stored Markdown keeps them.
        let written = if destination
            .bytes()
            .any(|b| b.is_ascii_control() || b == b' ')
        {
            format!("[](<{destination}>)")
        } else {
            format!("[]({destination})")
        };
        page_links(uri, &written).into_iter().map(|link| link.url)
    });
    Url::parse(uri)
        .into_iter()
        .chain(linked)
        .map(|url| coverage_key(&url))
        .collect()
}

/// `text` percent-decoded once, as fast_html2md decodes an `href`: invalid UTF-8 becomes
/// U+FFFD, and a `%` that starts no escape stays.
fn decode_once(text: &str) -> String {
    let mut pieces = text.split('%');
    let mut out = pieces.next().unwrap_or_default().as_bytes().to_vec();
    for piece in pieces {
        match escaped_byte(piece) {
            Some(byte) => {
                out.push(byte);
                out.extend_from_slice(&piece.as_bytes()[2..]);
            }
            None => {
                out.push(b'%');
                out.extend_from_slice(piece.as_bytes());
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The byte escaped at the start of `piece`, the text after a `%`.
fn escaped_byte(piece: &str) -> Option<u8> {
    piece
        .get(..2)
        .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .and_then(|hex| u8::from_str_radix(hex, 16).ok())
}

/// The key under which URLs count as one Page: the host, port, path as [`page_path`] names
/// it, and query. No scheme, credentials, fragment or empty query. So `http` equals `https`
/// when the ports are equal: both use their own scheme's default port, or both name the same
/// other port.
fn coverage_key(url: &Url) -> String {
    let host = host_label(url);
    let path = page_path(url);
    let query = url
        .query()
        .filter(|q| !q.is_empty())
        .map(|q| format!("?{}", normalize_escapes(q)))
        .unwrap_or_default();
    format!("{host}{path}{query}")
}

/// `url`'s path as one Page is named: with its percent-escapes normalized, and without any
/// trailing slash, `index` segment or `.md` of a Markdown twin.
fn page_path(url: &Url) -> String {
    let normalized = normalize_escapes(url.path());
    let mut path = normalized.as_str();
    // Until nothing changes, so the endings may come in any order (`a.md/index.html`).
    loop {
        let trimmed = trim_index(path);
        let shorter = trimmed.strip_suffix(".md").unwrap_or(trimmed);
        if shorter == path {
            return path.to_string();
        }
        path = shorter;
    }
}

/// `text` with one spelling for its percent-escapes: the hex digits in upper case, the
/// escapes of unreserved characters (RFC 3986) decoded, and a `%` that starts no escape
/// written as `%25`.
fn normalize_escapes(text: &str) -> String {
    let mut pieces = text.split('%');
    let mut out = pieces.next().unwrap_or_default().to_string();
    for piece in pieces {
        let Some(byte) = escaped_byte(piece) else {
            out.push_str("%25");
            out.push_str(piece);
            continue;
        };
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
        out.push_str(&piece[2..]);
    }
    out
}

/// Why a linked URL has no Page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum GapKind {
    /// The Source's scope would store it. The vault does not say why it is not there.
    Missed,
    /// The Origin's host and port, but outside what the Source stores.
    OutOfScope,
    /// Another host or port.
    External,
}

/// The kind of gap a Sync's scope makes of an uncovered link, and the URL it was judged as.
/// `None` for a static asset, which is never a Page.
fn classify(scope: &WebScope, link: &Url) -> Option<(GapKind, Url)> {
    if scope.is_static_asset(link) {
        return None;
    }
    let mut url = link.clone();
    // `http` and `https` name one Page when the ports are equal: both use their own scheme's
    // default port, or both name the same other port. Such a link is judged under the
    // Origin's scheme.
    if url.port() == scope.origin.port() {
        // Cannot fail: `url` refuses a scheme change only between `http`-like (special)
        // schemes and others, or to `file`, and both of these are `http` or `https`.
        let _ = url.set_scheme(&scope.origin_scheme);
    }
    let kind = if !scope.same_authority(&url) {
        GapKind::External
    } else if scope.should_store(&url) {
        GapKind::Missed
    } else {
        GapKind::OutOfScope
    };
    Some((kind, url))
}

/// A link of one Page that no Page covered at the first read of the keys. These are held
/// until the second read, so a run's memory grows with the uncovered links, not with the
/// text of the vault.
/// Ordered, so the tally does not depend on a hasher.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Uncovered {
    page_id: i64,
    kind: GapKind,
    url: Url,
    /// The keys of the Pages that would cover it.
    keys: BTreeSet<String>,
}

/// Add to `uncovered` the links of one Page that no key in `stored` covers, identical ones
/// once.
fn collect_uncovered(
    scope: &WebScope,
    stored: &HashSet<String>,
    page_id: i64,
    links: Vec<Link>,
    uncovered: &mut BTreeSet<Uncovered>,
) {
    for link in links {
        let keys = covering_keys(&link);
        if keys.iter().any(|key| stored.contains(key)) {
            continue;
        }
        let Some((kind, url)) = classify(scope, &link.url) else {
            continue;
        };
        uncovered.insert(Uncovered {
            page_id,
            kind,
            url,
            keys,
        });
    }
}

/// One uncovered URL of a Source.
struct Gap {
    kind: GapKind,
    url: Url,
    /// Whether an exclude pattern matches every linked spelling.
    excluded: bool,
    linking_pages: HashSet<i64>,
}

/// The gaps of one Source, by coverage key.
#[derive(Default)]
struct Tally(HashMap<String, Gap>);

impl Tally {
    /// Count the links that no key in `stored`, read after the Pages' text, covers either.
    fn of(scope: &WebScope, stored: &HashSet<String>, uncovered: BTreeSet<Uncovered>) -> Self {
        let mut tally = Self::default();
        for link in uncovered {
            if !link.keys.iter().any(|key| stored.contains(key)) {
                tally.add(scope, link);
            }
        }
        tally
    }

    fn add(&mut self, scope: &WebScope, link: Uncovered) {
        let Uncovered {
            page_id, kind, url, ..
        } = link;
        let gap = self.0.entry(coverage_key(&url)).or_insert_with(|| Gap {
            kind,
            url: url.clone(),
            excluded: true,
            linking_pages: HashSet::new(),
        });
        // Assets are never collected, so a URL the scope denies is an excluded one.
        gap.excluded &= scope.deny_set.is_match(url.as_str());
        // Of the spellings of one Page, keep the one a Sync would store, then the shortest,
        // then the first by text.
        if (kind, url.as_str().len(), url.as_str())
            < (gap.kind, gap.url.as_str().len(), gap.url.as_str())
        {
            gap.kind = kind;
            gap.url = url;
        }
        gap.linking_pages.insert(page_id);
    }
}

/// The report of `citadel gaps`.
#[derive(Debug, Serialize)]
pub struct GapReport {
    pub sources: Vec<SourceGaps>,
}

/// The coverage gaps of one web Source.
#[derive(Debug, Serialize)]
pub struct SourceGaps {
    pub name: String,
    /// Stored Pages of every status.
    pub pages: u64,
    /// Active Pages whose links were read. None read means nothing was checked.
    pub active_pages: u64,
    pub max_pages: u32,
    /// Why the Source could not be checked.
    pub error: Option<String>,
    pub missed: Vec<MissedUrl>,
    pub out_of_scope: Vec<PrefixGap>,
    pub external: Vec<HostGap>,
    pub totals: GapTotals,
    pub hint: Option<String>,
    /// Out-of-scope groups before the limit.
    #[serde(skip)]
    pub out_of_scope_groups: usize,
    /// External groups before the limit.
    #[serde(skip)]
    pub external_groups: usize,
}

/// A URL the Source should hold, with the number of Pages that link to it.
#[derive(Debug, Serialize)]
pub struct MissedUrl {
    pub url: String,
    pub linked_from: usize,
}

/// Uncovered URLs under one first path segment of the Origin's host and port.
#[derive(Debug, Serialize)]
pub struct PrefixGap {
    pub prefix: String,
    pub urls: usize,
    pub linked_from: usize,
}

/// Uncovered URLs on another host or port. `host` carries the port when it is not the
/// scheme's default.
#[derive(Debug, Serialize)]
pub struct HostGap {
    pub host: String,
    pub urls: usize,
    pub linked_from: usize,
}

/// Distinct uncovered URLs of each kind, before the limit.
#[derive(Debug, Default, Serialize)]
pub struct GapTotals {
    pub missed: usize,
    pub out_of_scope: usize,
    pub external: usize,
}

/// A group's name with its distinct URLs and distinct linking Pages.
struct Group {
    name: String,
    urls: usize,
    linked_from: usize,
}

/// `gaps` grouped by `name`, most linked from first.
fn group(gaps: &[&Gap], name: impl Fn(&Url) -> String) -> Vec<Group> {
    let mut groups: HashMap<String, (usize, HashSet<i64>)> = HashMap::new();
    for gap in gaps {
        let (urls, pages) = groups.entry(name(&gap.url)).or_default();
        *urls += 1;
        pages.extend(&gap.linking_pages);
    }
    let mut groups: Vec<Group> = groups
        .into_iter()
        .map(|(name, (urls, pages))| Group {
            name,
            urls,
            linked_from: pages.len(),
        })
        .collect();
    groups.sort_by(|a, b| {
        b.linked_from
            .cmp(&a.linked_from)
            .then_with(|| a.name.cmp(&b.name))
    });
    groups
}

/// The first path segment below the host, as `/api/`.
fn first_segment(url: &Url) -> String {
    match page_path(url)
        .split('/')
        .find(|segment| !segment.is_empty())
    {
        Some(segment) => format!("/{segment}/"),
        None => "/".to_string(),
    }
}

/// The host, with the port when it is not the scheme's default.
fn host_label(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    }
}

/// One Source's gaps, each list cut to `limit`.
fn source_gaps(
    source: &SourceRecord,
    pages: u64,
    active_pages: u64,
    tally: Tally,
    limit: usize,
) -> SourceGaps {
    let gaps: Vec<&Gap> = tally.0.values().collect();
    let of_kind = |kind| -> Vec<&Gap> { gaps.iter().copied().filter(|g| g.kind == kind).collect() };
    let missed_gaps = of_kind(GapKind::Missed);
    let outside = of_kind(GapKind::OutOfScope);
    let external = of_kind(GapKind::External);
    let totals = GapTotals {
        missed: missed_gaps.len(),
        out_of_scope: outside.len(),
        external: external.len(),
    };

    let mut missed: Vec<MissedUrl> = missed_gaps
        .iter()
        .map(|gap| MissedUrl {
            url: gap.url.to_string(),
            linked_from: gap.linking_pages.len(),
        })
        .collect();
    missed.sort_by(|a, b| {
        b.linked_from
            .cmp(&a.linked_from)
            .then_with(|| a.url.cmp(&b.url))
    });
    missed.truncate(limit);
    let prefixes = group(&outside, first_segment);
    let hosts = group(&external, host_label);

    let top_is_excluded = prefixes.first().is_some_and(|top| {
        outside
            .iter()
            .filter(|gap| first_segment(&gap.url) == top.name)
            .all(|gap| gap.excluded)
    });

    SourceGaps {
        hint: hint(source, pages, active_pages, &totals, top_is_excluded),
        active_pages,
        out_of_scope_groups: prefixes.len(),
        external_groups: hosts.len(),
        missed,
        out_of_scope: prefixes
            .into_iter()
            .take(limit)
            .map(|g| PrefixGap {
                prefix: g.name,
                urls: g.urls,
                linked_from: g.linked_from,
            })
            .collect(),
        external: hosts
            .into_iter()
            .take(limit)
            .map(|g| HostGap {
                host: g.name,
                urls: g.urls,
                linked_from: g.linked_from,
            })
            .collect(),
        totals,
        ..unchecked(source, pages)
    }
}

/// A Source with nothing to report yet.
fn unchecked(source: &SourceRecord, pages: u64) -> SourceGaps {
    SourceGaps {
        name: source.name.clone(),
        pages,
        active_pages: 0,
        max_pages: source.max_pages,
        error: None,
        missed: Vec::new(),
        out_of_scope: Vec::new(),
        external: Vec::new(),
        totals: GapTotals::default(),
        hint: None,
        out_of_scope_groups: 0,
        external_groups: 0,
    }
}

/// What the person could change. The only vault text in it is the Source's name, a slug.
fn hint(
    source: &SourceRecord,
    pages: u64,
    active_pages: u64,
    totals: &GapTotals,
    top_is_excluded: bool,
) -> Option<String> {
    let mut hints = Vec::new();
    let name = &source.name;
    // A name may start with `-`, which the CLI reads as a name only after `--`.
    let command = |verb: &str, options: &str| {
        if name.starts_with('-') {
            format!("citadel {verb}{options} -- {name}")
        } else {
            format!("citadel {verb} {name}{options}")
        }
    };
    // Nothing was read: only a Sync can give this Source links to check.
    if active_pages == 0 {
        return Some(format!("Run `{}`.", command("sync", "")));
    }
    if totals.missed > 0 {
        // The vault does not record whether a crawl used up its budget, which counts pages
        // received, not Pages stored: neither remark can state it.
        let at_maximum = source.max_pages >= MAX_ALLOWED_PAGES;
        let raise = |from: u64| {
            let budget = (from + totals.missed as u64)
                .next_multiple_of(100)
                .min(u64::from(MAX_ALLOWED_PAGES));
            command("edit", &format!(" --max-pages {budget} --sync"))
        };
        let max_pages = u64::from(source.max_pages);
        hints.push(if pages < max_pages {
            let raise = if at_maximum {
                "it is already at its maximum".to_string()
            } else {
                format!("`{}` raises it", raise(max_pages))
            };
            format!(
                "Run `{}`. If some stay missed, check the page budget (twins, redirects and \
                 duplicates use it too; {raise}), max depth, robots.txt, redirects, duplicates and \
                 relative links.",
                command("sync", "")
            )
        } else {
            let used = format!(
                "The page budget is probably used up ({pages} page{} stored, max_pages \
                 {max_pages})",
                plural(usize::try_from(pages).unwrap_or(usize::MAX))
            );
            if at_maximum {
                format!(
                    "{used} and already at its maximum: narrow this Source or split it into \
                     several."
                )
            } else {
                format!("{used}: `{}`.", raise(pages))
            }
        });
    }
    if totals.out_of_scope > 0 && source.include_patterns.is_empty() {
        if top_is_excluded {
            hints.push("An --exclude pattern keeps the top out-of-scope group out.".to_string());
        } else {
            let excluded = if source.exclude_patterns.is_empty() {
                ""
            } else {
                " (an --exclude pattern still applies)"
            };
            hints.push(format!(
                "A new Source or --include patterns would cover the top out-of-scope \
                 group{excluded}. --include patterns replace the path prefix, so list that too."
            ));
        }
    }
    (!hints.is_empty()).then(|| hints.join(" "))
}

/// Pages whose content one read returns, so the read timeout bounds a batch, not the vault.
const CONTENT_BATCH: u32 = 100;
/// URIs one read returns.
const URI_BATCH: u32 = 5_000;

/// The coverage gaps of one web Source by name, or of every web Source, each list cut to
/// `limit`. Never writes, never fetches, and never creates a missing vault.
pub fn coverage_gaps(config: &VaultConfig, name: Option<&str>, limit: usize) -> Result<GapReport> {
    let sources = web_sources(config, name)?;
    let stored = stored_keys(config, None, URI_BATCH)?;
    let sources = sources
        .iter()
        .map(|source| check_source(config, source, &stored, limit))
        .collect::<Result<_>>()?;
    Ok(GapReport { sources })
}

fn web_sources(config: &VaultConfig, name: Option<&str>) -> Result<Vec<SourceRecord>> {
    let Some(name) = name else {
        let mut sources = all_sources(config)?;
        sources.retain(|source| source.kind == SourceKind::Web);
        return Ok(sources);
    };
    let source = find_source_by_name(config, name)?;
    if source.kind != SourceKind::Web {
        return Err(VaultError::Validation(format!(
            "source '{name}' is a local folder; only web Sources are checked for gaps"
        )));
    }
    Ok(vec![source])
}

/// Hand `visit` every batch `read` returns, each read starting at the cursor of the last
/// row of the one before, until a batch is empty. The first cursor is `K::default()`.
fn for_each_batch<T, K: Default>(
    mut read: impl FnMut(&K) -> Result<Vec<T>>,
    cursor: impl Fn(&T) -> K,
    mut visit: impl FnMut(Vec<T>),
) -> Result<()> {
    let mut after = K::default();
    loop {
        let batch = read(&after)?;
        let Some(last) = batch.last() else {
            return Ok(());
        };
        after = cursor(last);
        visit(batch);
    }
}

#[cfg(test)]
thread_local! {
    /// The most rows one read of this thread returned, of URIs and of Page text.
    static LARGEST_URI_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static LARGEST_TEXT_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// Each query seeks its rows through an index that also gives their order: a read is under
// the timeout, so it must not walk the Pages of other Sources.
const ALL_URIS: &str = "SELECT id, uri FROM pages WHERE id > ?1 ORDER BY id LIMIT ?2";
const SOURCE_URIS: &str = "SELECT id, uri FROM pages
     WHERE source_id = ?1 AND uri > ?2
     ORDER BY uri LIMIT ?3";
const ACTIVE_PAGES: &str = "SELECT id, uri, content_md FROM pages
     WHERE id > ?1 AND source_id = ?2 AND status = 'active'
     ORDER BY id LIMIT ?3";
const PAGE_COUNT: &str = "SELECT COUNT(*) AS pages FROM pages WHERE source_id = ?1";

/// The ids and URIs of the next Pages after `after`, at most `limit` of them: of one Source
/// in URI order, or of all in id order.
fn uris_after(
    conn: &Connection,
    source_id: Option<i64>,
    after: &(i64, String),
    limit: u32,
) -> Result<Vec<(i64, String)>> {
    let row = |row: &rusqlite::Row| Ok((row.get(0)?, row.get(1)?));
    let rows = match source_id {
        Some(source_id) => conn
            .prepare(SOURCE_URIS)?
            .query_map((source_id, &after.1, limit), row)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        None => conn
            .prepare(ALL_URIS)?
            .query_map((after.0, limit), row)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    };
    #[cfg(test)]
    LARGEST_URI_READ.set(LARGEST_URI_READ.get().max(rows.len()));
    Ok(rows)
}

/// Hand `visit` the URI of every Page of one Source or of the whole vault, whatever its
/// status.
fn for_each_uri(
    config: &VaultConfig,
    source_id: Option<i64>,
    batch_size: u32,
    mut visit: impl FnMut(&str),
) -> Result<()> {
    for_each_batch(
        |after| {
            read_vault(
                config,
                || Ok(Vec::new()),
                |conn| uris_after(conn, source_id, after, batch_size),
            )
        },
        |(id, uri)| (*id, uri.clone()),
        |batch| batch.iter().for_each(|(_, uri)| visit(uri)),
    )
}

/// The coverage key of every Page of one Source or of the whole vault, whatever its status.
fn stored_keys(
    config: &VaultConfig,
    source_id: Option<i64>,
    batch_size: u32,
) -> Result<HashSet<String>> {
    let mut keys = HashSet::new();
    for_each_uri(config, source_id, batch_size, |uri| {
        keys.extend(page_keys(uri));
    })?;
    Ok(keys)
}

struct PageText {
    id: i64,
    uri: String,
    markdown: String,
}

/// The next active Pages of a Source after Page id `after`, at most `limit` of them.
fn active_pages_after(
    conn: &Connection,
    source_id: i64,
    after: i64,
    limit: u32,
) -> Result<Vec<PageText>> {
    let mut stmt = conn.prepare(ACTIVE_PAGES)?;
    let rows = stmt
        .query_map((after, source_id, limit), |row| {
            Ok(PageText {
                id: row.get(0)?,
                uri: row.get(1)?,
                markdown: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    #[cfg(test)]
    LARGEST_TEXT_READ.set(LARGEST_TEXT_READ.get().max(rows.len()));
    Ok(rows)
}

fn page_count(config: &VaultConfig, source_id: i64) -> Result<u64> {
    read_vault(
        config,
        || Ok(0),
        |conn| Ok(conn.query_row(PAGE_COUNT, [source_id], |row| stored_count(row, "pages"))?),
    )
}

fn check_source(
    config: &VaultConfig,
    source: &SourceRecord,
    stored: &HashSet<String>,
    limit: usize,
) -> Result<SourceGaps> {
    let scope = match web_origin_and_scope(source) {
        Ok((_, scope)) => scope,
        Err(err) => {
            return Ok(SourceGaps {
                error: Some(err.to_string()),
                ..unchecked(source, page_count(config, source.id)?)
            });
        }
    };
    let mut uncovered = BTreeSet::new();
    let mut active_pages = 0;
    for_each_batch(
        |after| {
            read_vault(
                config,
                || Ok(Vec::new()),
                |conn| active_pages_after(conn, source.id, *after, CONTENT_BATCH),
            )
        },
        |page| page.id,
        // Parsed outside the timed read; the text is dropped with the batch.
        |batch| {
            active_pages += batch.len() as u64;
            for page in &batch {
                let links = page_links(&page.uri, &page.markdown);
                collect_uncovered(&scope, stored, page.id, links, &mut uncovered);
            }
        },
    )?;
    // A Sync of this Source may have committed since `stored` was read: a Page it added
    // is not missing.
    let now = stored_keys(config, Some(source.id), URI_BATCH)?;
    let tally = Tally::of(&scope, &now, uncovered);
    let pages = page_count(config, source.id)?;
    Ok(source_gaps(source, pages, active_pages, tally, limit))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::SafetyLevel;

    fn links(uri: &str, md: &str) -> Vec<String> {
        page_links(uri, md)
            .iter()
            .map(|link| link.url.to_string())
            .collect()
    }

    fn key(url: &str) -> String {
        coverage_key(&Url::parse(url).expect("url"))
    }

    #[test]
    fn inline_reference_and_autolinks_resolve_against_the_page() {
        let md = "[a](a#top) [r][ref] <https://x.io/auto> [root](/root) [h](http://y.io/h)\n\n[ref]: ../ref \"t\"\n";
        assert_eq!(
            links("https://ex.com/docs/page", md),
            [
                "https://ex.com/docs/a",
                "https://ex.com/ref",
                "https://x.io/auto",
                "https://ex.com/root",
                "http://y.io/h",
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
            "https://ex.com/a/b.md/",
            "https://ex.com/a/b#frag",
        ] {
            assert_eq!(key(same), base, "{same}");
        }
        for other in [
            "https://ex.com/a/b?v=1",
            "https://ex.com:8443/a/b",
            // 443 is not `http`'s default port.
            "http://ex.com:443/a/b",
            "https://other.com/a/b",
            "https://ex.com/a/bindex",
        ] {
            assert_ne!(key(other), base, "{other}");
        }
        assert_eq!(key("https://ex.com/"), key("http://ex.com/index.html"));
    }

    fn web_source(max_pages: u32, include: &[&str], exclude: &[&str]) -> SourceRecord {
        SourceRecord {
            id: 1,
            name: "docs".to_string(),
            kind: SourceKind::Web,
            origin: "https://ex.com/docs".to_string(),
            tags: Vec::new(),
            include_patterns: include.iter().map(ToString::to_string).collect(),
            exclude_patterns: exclude.iter().map(ToString::to_string).collect(),
            max_pages,
            max_depth: 5,
            render_js: false,
            refresh_interval_secs: 0,
            status: "ok".to_string(),
            last_synced_at: None,
            last_error: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            safety_level: SafetyLevel::Medium,
        }
    }

    fn scope_of(source: &SourceRecord) -> WebScope {
        web_origin_and_scope(source).expect("scope").1
    }

    fn kind_of(source: &SourceRecord, url: &str) -> Option<GapKind> {
        classify(&scope_of(source), &Url::parse(url).expect("url")).map(|(kind, _)| kind)
    }

    #[test]
    fn links_are_classified_by_the_scope_a_sync_uses() {
        let plain = web_source(500, &[], &[]);
        assert_eq!(
            kind_of(&plain, "https://ex.com/docs/a"),
            Some(GapKind::Missed)
        );
        assert_eq!(
            kind_of(&plain, "http://ex.com/docs/a"),
            Some(GapKind::Missed)
        );
        assert_eq!(
            kind_of(&plain, "https://ex.com/api/a"),
            Some(GapKind::OutOfScope)
        );
        assert_eq!(
            kind_of(&plain, "https://ex.com/docsx"),
            Some(GapKind::OutOfScope)
        );
        assert_eq!(
            kind_of(&plain, "https://other.com/docs/a"),
            Some(GapKind::External)
        );
        assert_eq!(
            kind_of(&plain, "https://ex.com:8443/docs/a"),
            Some(GapKind::External)
        );
        for asset in [
            "https://ex.com/docs/a.png",
            "https://ex.com/a.PDF",
            "https://other.com/a.zip",
        ] {
            assert_eq!(kind_of(&plain, asset), None, "{asset}");
        }

        let excluding = web_source(500, &[], &["private"]);
        assert_eq!(
            kind_of(&excluding, "https://ex.com/docs/private/a"),
            Some(GapKind::OutOfScope)
        );
        let including = web_source(500, &["/api"], &[]);
        // A Sync crawls the Origin page for its links, but includes keep it from being stored.
        assert_eq!(
            kind_of(&including, "https://ex.com/docs"),
            Some(GapKind::OutOfScope)
        );
        assert_eq!(
            kind_of(&including, "https://ex.com/api/a"),
            Some(GapKind::Missed)
        );
        assert_eq!(
            kind_of(&including, "https://ex.com/docs/a"),
            Some(GapKind::OutOfScope)
        );
    }

    /// The report of Pages given as (id, markdown), all at `https://ex.com/docs/p`.
    fn report(
        source: &SourceRecord,
        stored: &[&str],
        stored_pages: u64,
        pages: &[(i64, &str)],
        limit: usize,
    ) -> SourceGaps {
        let scope = scope_of(source);
        let stored = stored.iter().map(|url| key(url)).collect();
        let mut uncovered = BTreeSet::new();
        for (id, md) in pages {
            let links = page_links("https://ex.com/docs/p", md);
            collect_uncovered(&scope, &stored, *id, links, &mut uncovered);
        }
        let tally = Tally::of(&scope, &stored, uncovered);
        source_gaps(source, stored_pages, pages.len() as u64, tally, limit)
    }

    #[test]
    fn a_stored_page_covers_every_spelling_and_query_of_its_url() {
        let gaps = report(
            &web_source(500, &[], &[]),
            &["https://ex.com/docs/a", "https://ex.com/docs/q?v=2"],
            2,
            &[(
                1,
                "[1](http://ex.com/docs/a.md) [2](a/?tab=x) [3](q) [4](q?v=2)",
            )],
            10,
        );
        // A Page with a query does not cover the URL without it.
        assert_eq!(gaps.totals.missed, 1);
        assert_eq!(gaps.missed[0].url, "https://ex.com/docs/q");
    }

    #[test]
    fn missed_urls_count_distinct_pages_and_sort_by_that_count() {
        let gaps = report(
            &web_source(500, &[], &[]),
            &[],
            2,
            &[(1, "[b](b) [b](b/) [c](c) [a](z)"), (2, "[c](c#x) [a](a)")],
            3,
        );
        let missed: Vec<(&str, usize)> = gaps
            .missed
            .iter()
            .map(|m| (m.url.as_str(), m.linked_from))
            .collect();
        assert_eq!(
            missed,
            [
                ("https://ex.com/docs/c", 2),
                ("https://ex.com/docs/a", 1),
                ("https://ex.com/docs/b", 1),
            ]
        );
        assert_eq!(gaps.totals.missed, 4, "totals count before the limit");
    }

    #[test]
    fn other_gaps_group_by_first_segment_and_by_host() {
        let gaps = report(
            &web_source(500, &[], &[]),
            &[],
            2,
            &[
                (
                    1,
                    "[1](/api/a) [2](/api/b) [3](/blog/x) [4](https://b.io/1) [5](https://a.io/1)",
                ),
                (2, "[1](/api) [3](/blog/x) [6](/) [4](https://b.io/2)"),
                (3, "[3](/blog/y)"),
            ],
            2,
        );
        let prefixes: Vec<(&str, usize, usize)> = gaps
            .out_of_scope
            .iter()
            .map(|g| (g.prefix.as_str(), g.urls, g.linked_from))
            .collect();
        assert_eq!(prefixes, [("/blog/", 2, 3), ("/api/", 3, 2)]);
        let hosts: Vec<(&str, usize, usize)> = gaps
            .external
            .iter()
            .map(|g| (g.host.as_str(), g.urls, g.linked_from))
            .collect();
        assert_eq!(hosts, [("b.io", 2, 2), ("a.io", 1, 1)]);
        assert_eq!(gaps.totals.out_of_scope, 6);
        assert_eq!(gaps.totals.external, 3);
        assert_eq!(gaps.out_of_scope_groups, 3);
    }

    #[test]
    fn hints_name_the_setting_to_change() {
        let md: &[(i64, &str)] = &[(1, "[a](a) [b](b) [x](/api/x)")];
        let full = report(&web_source(200, &[], &[]), &[], 200, md, 10);
        let hint = full.hint.expect("hint");
        assert!(
            hint.contains(
                "The page budget is probably used up (200 pages stored, max_pages 200): \
                 `citadel edit docs --max-pages 300 --sync`."
            ),
            "{hint}"
        );
        assert!(hint.contains("--include patterns"), "{hint}");

        // Stored plus missed lands exactly on a hundred.
        let exact = report(&web_source(198, &[], &[]), &[], 198, md, 10);
        assert!(exact.hint.expect("hint").contains("--max-pages 200"));

        let room = report(&web_source(500, &["/docs"], &[]), &[], 3, md, 10);
        let hint = room.hint.expect("hint");
        assert!(hint.contains("`citadel sync docs`"), "{hint}");
        // Two sentences: the command, then what can keep pages out, the budget first.
        assert_eq!(
            hint,
            "Run `citadel sync docs`. If some stay missed, check the page budget (twins, \
             redirects and duplicates use it too; `citadel edit docs --max-pages 600 --sync` \
             raises it), max depth, robots.txt, redirects, duplicates and relative links."
        );
        assert_hint_commands_parse(&hint);
        assert!(!hint.contains("--include"), "{hint}");

        let none = report(&web_source(500, &[], &[]), &[], 3, &[(1, "No links.")], 10);
        assert_eq!(none.hint, None);
    }

    /// A vault with web Sources `docs` and `other`, and the local Source `notes`.
    fn seeded_vault() -> (tempfile::TempDir, VaultConfig, rusqlite::Connection) {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = VaultConfig::new(dir.path());
        let conn = crate::db::open_rw_db(&config.db_path()).expect("db");
        conn.execute_batch(
            "INSERT INTO sources (id, name, kind, origin) VALUES
                 (1, 'docs', 'web', 'https://ex.com/docs'),
                 (2, 'other', 'web', 'https://other.com/'),
                 (3, 'notes', 'local', '/tmp/notes');
             INSERT INTO pages (source_id, uri, title, content_md, content_hash, status) VALUES
                 (1, 'https://ex.com/docs/a', 'A',
                  '[g](gone) [o](https://other.com/held) [s](old) [e](broken)', 'h', 'active'),
                 (1, 'https://ex.com/docs/old', 'S', '[x](from-stale)', 'h', 'stale'),
                 (1, 'https://ex.com/docs/broken', 'E', '[x](from-error)', 'h', 'error'),
                 (2, 'https://other.com/held', 'H', 'No links.', 'h', 'active'),
                 (3, 'n.md', 'N', '[x](https://ex.com/docs/from-notes)', 'h', 'active');",
        )
        .expect("seed");
        (dir, config, conn)
    }

    #[test]
    fn a_page_of_any_source_and_status_covers_and_only_active_pages_link() {
        let (_dir, config, _conn) = seeded_vault();
        let report = coverage_gaps(&config, None, 10).expect("gaps");
        let names: Vec<&str> = report.sources.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["docs", "other"]);
        let docs = &report.sources[0];
        let missed: Vec<&str> = docs.missed.iter().map(|m| m.url.as_str()).collect();
        assert_eq!(missed, ["https://ex.com/docs/gone"]);
        assert_eq!(docs.totals.external, 0);
        assert_eq!(docs.pages, 3);
    }

    #[test]
    fn only_a_known_web_source_can_be_named() {
        let (_dir, config, _conn) = seeded_vault();
        let one = coverage_gaps(&config, Some("other"), 10).expect("gaps");
        assert_eq!(one.sources.len(), 1);
        let local = coverage_gaps(&config, Some("notes"), 10).expect_err("local");
        assert!(local.to_string().contains("only web Sources"), "{local}");
        let unknown = coverage_gaps(&config, Some("nope"), 10).expect_err("unknown");
        assert!(matches!(unknown, VaultError::NotFound(_)), "{unknown}");
    }

    #[test]
    fn a_source_with_broken_patterns_does_not_stop_the_others() {
        let (_dir, config, conn) = seeded_vault();
        conn.execute(
            "UPDATE sources SET include_patterns = '[\"[\"]' WHERE name = 'docs'",
            [],
        )
        .expect("break patterns");
        let report = coverage_gaps(&config, None, 10).expect("gaps");
        let error = report.sources[0].error.as_deref().expect("error");
        assert!(error.contains("pattern"), "{error}");
        assert_eq!(report.sources[0].pages, 3);
        let json = serde_json::to_value(&report).expect("json");
        assert!(json["sources"][0]["error"].is_string(), "{json}");
        let mut unchecked = json["sources"][0].clone();
        unchecked["error"] = serde_json::Value::Null;
        assert_eq!(
            unchecked,
            serde_json::json!({
                "name": "docs", "pages": 3, "active_pages": 0, "max_pages": 500,
                "error": null, "missed": [], "out_of_scope": [], "external": [],
                "totals": {"missed": 0, "out_of_scope": 0, "external": 0}, "hint": null,
            })
        );
        assert_eq!(report.sources[0].out_of_scope_groups, 0);
        assert_eq!(report.sources[0].external_groups, 0);
        assert_eq!(report.sources[1].error, None);
    }

    #[test]
    fn page_text_is_read_at_most_a_content_batch_at_a_time_and_all_of_it() {
        let (_dir, config, conn) = seeded_vault();
        let extra = CONTENT_BATCH * 2 + 1;
        for n in 0..extra {
            conn.execute(
                "INSERT INTO pages (source_id, uri, content_md, content_hash)
                 VALUES (1, ?1, ?2, 'h')",
                [
                    format!("https://ex.com/docs/p{n}"),
                    format!("[l](missing-{n})"),
                ],
            )
            .expect("page");
        }
        let report = coverage_gaps(&config, Some("docs"), 1).expect("gaps");
        // `gone` from the seed and one link per extra Page.
        assert_eq!(report.sources[0].totals.missed, extra as usize + 1);
        assert_eq!(LARGEST_TEXT_READ.get(), CONTENT_BATCH as usize);
    }

    #[test]
    fn a_missing_vault_is_not_created() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = VaultConfig::new(dir.path());
        let report = coverage_gaps(&config, None, 10).expect("gaps");
        assert!(report.sources.is_empty());
        assert!(!config.db_path().exists());
    }

    #[test]
    fn only_frontmatter_at_the_start_hides_links() {
        let md = "Intro\n\n---\nSee [a](a) and [b](b)\n\n---\n\nAfter [z](z)";
        assert_eq!(
            links("https://ex.com/", md),
            ["https://ex.com/a", "https://ex.com/b", "https://ex.com/z"]
        );
        let start = "---\ntitle: T\nsee: <https://x.io/front>\n---\n[a](a)\n";
        assert_eq!(links("https://ex.com/", start), ["https://ex.com/a"]);
    }

    #[test]
    fn userinfo_is_dropped_from_links() {
        assert_eq!(
            links("https://ex.com/", "[a](https://u:pw@ex.com/a)"),
            ["https://ex.com/a"]
        );
    }

    #[test]
    fn percent_escapes_and_an_empty_query_do_not_make_another_page() {
        assert_eq!(key("https://ex.com/caf%c3%a9"), key("https://ex.com/café"));
        assert_eq!(key("https://ex.com/%7Eme/%61"), key("https://ex.com/~me/a"));
        assert_eq!(key("https://ex.com/a?"), key("https://ex.com/a"));
        assert_eq!(
            key("https://ex.com/a?q=%7e%2f"),
            key("https://ex.com/a?q=~%2F")
        );
        // An escaped reserved character is not the character itself.
        assert_ne!(key("https://ex.com/a%2Fb"), key("https://ex.com/a/b"));
        assert_ne!(key("https://ex.com/a%3Fb"), key("https://ex.com/a?b"));
        // A `%` that starts no escape stands for itself, so it cannot join what follows
        // into a new one.
        assert_eq!(key("https://ex.com/100%"), "ex.com/100%25");
        assert_eq!(key("https://ex.com/%zz%4"), "ex.com/%25zz%254");
    }

    #[test]
    fn prefixes_follow_the_same_path_rules_as_the_comparison() {
        let gaps = report(
            &web_source(500, &[], &[]),
            &[],
            1,
            &[(1, "[1](/api.md) [2](/api/x) [3](/index.md)")],
            10,
        );
        let prefixes: Vec<(&str, usize)> = gaps
            .out_of_scope
            .iter()
            .map(|g| (g.prefix.as_str(), g.urls))
            .collect();
        assert_eq!(prefixes, [("/", 1), ("/api/", 2)]);
    }

    /// The commands a hint quotes must parse, with a budget `edit` accepts.
    fn assert_hint_commands_parse(hint: &str) {
        use clap::Parser as _;
        for command in hint.split('`').skip(1).step_by(2) {
            let parsed = crate::cli::Cli::try_parse_from(command.split_whitespace());
            assert!(parsed.is_ok(), "{command}: {parsed:?}");
            if let Some(n) = command
                .split_whitespace()
                .skip_while(|word| *word != "--max-pages")
                .nth(1)
            {
                let n: u32 = n.parse().expect("number");
                assert!(n <= MAX_ALLOWED_PAGES, "{command}");
            }
        }
    }

    #[test]
    fn the_budget_hint_stays_within_what_edit_accepts() {
        let md: &[(i64, &str)] = &[(1, "[a](a) [b](b)")];
        let near = report(&web_source(4999, &[], &[]), &[], 4999, md, 10);
        let hint = near.hint.expect("hint");
        assert!(hint.contains("--max-pages 5000 --sync"), "{hint}");
        assert_hint_commands_parse(&hint);

        let full = report(&web_source(5000, &[], &[]), &[], 5000, md, 10);
        let hint = full.hint.expect("hint");
        assert!(!hint.contains('`'), "no command: {hint}");
        assert_eq!(
            hint,
            "The page budget is probably used up (5000 pages stored, max_pages 5000) and \
             already at its maximum: narrow this Source or split it into several."
        );

        // Below the budget the crawl may still have used it up.
        let room = report(&web_source(5000, &[], &[]), &[], 10, md, 10);
        let hint = room.hint.expect("hint");
        assert!(
            hint.contains("too; it is already at its maximum), max depth"),
            "{hint}"
        );
        assert!(!hint.contains("edit"), "{hint}");

        // The budget to raise to is capped too.
        let below = report(&web_source(4999, &[], &[]), &[], 10, md, 10);
        let hint = below.hint.expect("hint");
        assert!(hint.contains("--max-pages 5000 --sync"), "{hint}");
    }

    #[test]
    fn hint_commands_parse_even_for_a_name_that_starts_with_a_dash() {
        let md: &[(i64, &str)] = &[(1, "[a](a)")];
        for name in ["docs", "-docs"] {
            for max_pages in [1, 500] {
                let mut source = web_source(max_pages, &[], &[]);
                source.name = name.to_string();
                let hint = report(&source, &[], 1, md, 10).hint.expect("hint");
                assert!(hint.contains('`'), "{hint}");
                assert_hint_commands_parse(&hint);
            }
        }
        let mut source = web_source(1, &[], &[]);
        source.name = "-docs".to_string();
        let hint = report(&source, &[], 1, md, 10).hint.expect("hint");
        assert!(
            hint.contains("`citadel edit --max-pages 100 --sync -- -docs`"),
            "{hint}"
        );
    }

    #[test]
    fn the_include_remark_says_when_an_exclude_keeps_the_group_out() {
        let excluding = web_source(500, &[], &["private"]);
        let only = report(&excluding, &[], 1, &[(1, "[a](private/a)")], 10);
        let hint = only.hint.expect("hint");
        assert!(!hint.contains("--include"), "{hint}");
        assert!(hint.contains("--exclude pattern keeps"), "{hint}");

        let partly = report(
            &excluding,
            &[],
            1,
            &[(1, "[a](private/a) [b](/api/b)"), (2, "[b](/api/b)")],
            10,
        );
        let hint = partly.hint.expect("hint");
        assert!(hint.contains("--include patterns would cover"), "{hint}");
        assert!(
            hint.contains("(an --exclude pattern still applies)"),
            "{hint}"
        );
    }

    #[test]
    fn groups_linked_from_equally_often_sort_by_name() {
        let md = "[1](/d/1) [2](/b/1) [3](/c/1) [4](/a/1) [5](https://z.io/) [6](https://m.io/) \
                  [7](https://y.io/) [8](https://n.io/)";
        let gaps = report(&web_source(500, &[], &[]), &[], 1, &[(1, md)], 10);
        let prefixes: Vec<&str> = gaps
            .out_of_scope
            .iter()
            .map(|g| g.prefix.as_str())
            .collect();
        assert_eq!(prefixes, ["/a/", "/b/", "/c/", "/d/"]);
        let hosts: Vec<&str> = gaps.external.iter().map(|g| g.host.as_str()).collect();
        assert_eq!(hosts, ["m.io", "n.io", "y.io", "z.io"]);
        let cut = report(&web_source(500, &[], &[]), &[], 1, &[(1, md)], 1);
        assert_eq!((cut.out_of_scope.len(), cut.external.len()), (1, 1));
        assert_eq!((cut.out_of_scope_groups, cut.external_groups), (4, 4));
    }

    #[test]
    fn one_page_shows_the_spelling_a_sync_would_store_then_the_shortest() {
        let plain = web_source(500, &[], &[]);
        for md in ["[1](b/) [2](b) [3](b.md)", "[1](b.md) [2](b) [3](b/)"] {
            let gaps = report(&plain, &[], 1, &[(1, md)], 10);
            assert_eq!(gaps.missed[0].url, "https://ex.com/docs/b", "{md}");
        }
        // `b.md` sorts before `b/`, which is shorter.
        let gaps = report(&plain, &[], 1, &[(1, "[1](b.md) [2](b/)")], 10);
        assert_eq!(gaps.missed[0].url, "https://ex.com/docs/b/");
        // The shorter spelling is excluded, so the longer one a Sync stores wins.
        let excluding = web_source(500, &[], &["docs/b"]);
        let gaps = report(&excluding, &[], 1, &[(1, "[1](b) [2](b.md)")], 10);
        assert_eq!(gaps.totals.out_of_scope, 0);
        assert_eq!(gaps.missed[0].url, "https://ex.com/docs/b.md");
    }

    #[test]
    fn an_explicit_port_is_the_same_under_http_and_https() {
        let mut source = web_source(500, &[], &[]);
        source.origin = "http://ex.com:8080/docs".to_string();
        assert_eq!(
            kind_of(&source, "https://ex.com:8080/docs/a"),
            Some(GapKind::Missed)
        );
        assert_eq!(
            kind_of(&source, "https://ex.com/docs/a"),
            Some(GapKind::External)
        );
        assert_eq!(
            kind_of(&source, "http://ex.com:443/docs/a"),
            Some(GapKind::External)
        );
    }

    #[test]
    fn every_stored_page_covers_whatever_the_batch_it_is_read_in() {
        let (_dir, config, _conn) = seeded_vault();
        let all = stored_keys(&config, None, URI_BATCH).expect("keys");
        assert_eq!(all.len(), 4, "the local Page has no URL");
        assert_eq!(stored_keys(&config, None, 1).expect("keys"), all);
        let other = stored_keys(&config, Some(2), 1).expect("keys");
        assert_eq!(other, HashSet::from([key("https://other.com/held")]));
    }

    #[test]
    fn a_default_port_of_the_other_scheme_is_not_the_origins() {
        assert_eq!(
            kind_of(&web_source(500, &[], &[]), "http://ex.com:443/docs/a"),
            Some(GapKind::External)
        );
    }

    #[test]
    fn spellings_of_equal_length_show_the_same_one_in_any_order() {
        // Links are tallied by Page id first, so these are the two orders.
        for [first, second] in [["a%2fb", "a%2Fb"], ["a%2Fb", "a%2fb"]] {
            let pages = [
                (1, &*format!("[1]({first})")),
                (2, &*format!("[2]({second})")),
            ];
            let gaps = report(&web_source(500, &[], &[]), &[], 1, &pages, 10);
            assert_eq!(gaps.totals.missed, 1, "{first} first");
            assert_eq!(
                gaps.missed[0].url, "https://ex.com/docs/a%2Fb",
                "{first} first"
            );
        }
    }

    #[test]
    fn alt_text_holds_no_links_but_links_around_and_after_images_count() {
        let md = "![alt [in](/inalt) <https://x.io/auto>](/i.png) [after](/after)\n\n\
                  ![o ![n](/n.png) [deep](/deep)](/o.png)\n\n[![i](/i.png)](/wraps)";
        assert_eq!(
            links("https://ex.com/", md),
            ["https://ex.com/after", "https://ex.com/wraps"]
        );
    }

    #[test]
    fn links_in_footnotes_and_table_cells_are_read() {
        let md = "Text[^1].\n\n[^1]: [f](f)\n\n|a|b|\n|-|-|\n| ` | [t](t) ` |\n";
        assert_eq!(
            links("https://ex.com/", md),
            ["https://ex.com/f", "https://ex.com/t"]
        );
    }

    #[test]
    fn the_exclude_remark_is_about_every_url_of_the_top_group_alone() {
        let mut source = web_source(500, &[], &["private"]);
        source.origin = "https://ex.com/docs/v1".to_string();
        // One URL of the top group `/docs/` is excluded, the other is not.
        let md: &[(i64, &str)] = &[(1, "[a](v1/private/a) [b](v2)")];
        let mixed = report(&source, &[], 1, md, 10).hint.expect("hint");
        assert!(mixed.contains("--include patterns would cover"), "{mixed}");

        // The top group is all excluded; a smaller group is not.
        let top: &[(i64, &str)] = &[
            (1, "[a](v1/private/a) [c](/api/c)"),
            (2, "[a](v1/private/a)"),
        ];
        let hint = report(&source, &[], 1, top, 10).hint.expect("hint");
        assert!(hint.contains("--exclude pattern keeps"), "{hint}");
    }

    #[test]
    fn an_external_group_is_a_host_and_its_port() {
        let md = "[1](https://ex.com:8443/x) [2](https://ex.com:9000/y) [3](https://ex.com:9000/z)";
        let gaps = report(&web_source(500, &[], &[]), &[], 1, &[(1, md)], 10);
        let hosts: Vec<(&str, usize)> = gaps
            .external
            .iter()
            .map(|g| (g.host.as_str(), g.urls))
            .collect();
        assert_eq!(hosts, [("ex.com:8443", 1), ("ex.com:9000", 2)]);
    }

    #[test]
    fn a_batch_is_bounded_and_in_id_order_whatever_order_sqlite_would_pick() {
        let (_dir, _config, conn) = seeded_vault();
        // Makes SQLite return rows in reverse wherever a query asks for no order.
        conn.execute_batch(
            "PRAGMA reverse_unordered_selects = ON;
             INSERT INTO pages (source_id, uri, content_md, content_hash)
             VALUES (1, 'https://ex.com/docs/b', '', 'h');",
        )
        .expect("seed");
        let uris = uris_after(&conn, None, &(1, String::new()), 2).expect("uris");
        let ids: Vec<i64> = uris.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, [2, 3]);
        let uris =
            uris_after(&conn, Some(1), &(0, "https://ex.com/docs/a".to_string()), 2).expect("uris");
        let ids: Vec<i64> = uris.iter().map(|(id, _)| *id).collect();
        // `b` then `broken`, by URI.
        assert_eq!(ids, [6, 3]);
        let pages = active_pages_after(&conn, 1, 0, 2).expect("pages");
        let ids: Vec<i64> = pages.iter().map(|page| page.id).collect();
        assert_eq!(ids, [1, 6]);
        assert_eq!(active_pages_after(&conn, 1, 0, 1).expect("pages").len(), 1);
    }

    #[test]
    fn each_batch_starts_after_the_last_id_of_the_one_before() {
        let (mut cursors, mut seen) = (Vec::new(), Vec::new());
        for_each_batch(
            |after: &i32| {
                cursors.push(*after);
                Ok((1..=5).filter(|id| id > after).take(2).collect())
            },
            |id| *id,
            |batch| seen.extend(batch),
        )
        .expect("batches");
        assert_eq!(cursors, [0, 2, 4, 5]);
        assert_eq!(seen, [1, 2, 3, 4, 5]);
    }

    #[test]
    fn escapes_compare_as_rfc_3986_spells_them() {
        // Unreserved characters are decoded; a reserved one stays escaped, in upper case.
        assert_eq!(key("https://ex.com/a%2Db%2Ec%5Fd"), "ex.com/a-b.c_d");
        assert_eq!(key("https://ex.com/a%2fb"), "ex.com/a%2Fb");
        // `+5` is not two hex digits, though an integer parser reads it.
        assert_eq!(key("https://ex.com/%+5"), "ex.com/%25+5");
        // A twin with no name before its `.md`.
        assert_eq!(key("https://ex.com/a/.md"), key("https://ex.com/a"));
    }

    #[test]
    fn twin_and_index_endings_in_any_order_name_the_same_page() {
        const ENDINGS: [&str; 9] = [
            "",
            "/",
            "/index",
            "/index.html",
            "/index.htm",
            ".md",
            ".md/",
            "/index.md",
            ".md/index.html",
        ];
        for (base, path) in [("ex.com/a", "/a"), ("ex.com", "")] {
            for first in ENDINGS {
                for second in ENDINGS {
                    let url = format!("https://ex.com{path}{first}{second}");
                    // At the root a bare `.md` would be read as part of the host.
                    if path.is_empty() && !url.starts_with("https://ex.com/") {
                        continue;
                    }
                    assert_eq!(key(&url), base, "{url}");
                }
            }
        }
        for root in [
            "https://ex.com/",
            "https://ex.com/.md",
            "https://ex.com/index",
        ] {
            assert_eq!(key(root), "ex.com", "{root}");
        }
        assert_ne!(key("https://ex.com/a.mdx"), key("https://ex.com/a"));
        assert_ne!(key("https://ex.com/a/indexes"), key("https://ex.com/a"));
    }

    #[test]
    fn a_key_is_its_own_key() {
        for url in [
            "https://ex.com/a.md/index.html?q=%7e",
            "https://ex.com:8443/a%2fb/index",
            "https://ex.com/100%",
            "https://ex.com/%%341",
            "https://ex.com/%4%31",
            "https://ex.com/a?%%341",
        ] {
            let once = key(url);
            assert_eq!(key(&format!("https://{once}")), once, "{url}");
        }
    }

    #[test]
    fn one_spelling_no_exclude_matches_keeps_the_include_remark() {
        let source = web_source(500, &[], &["/api/b"]);
        // Links are tallied by Page id first, so these are the two orders.
        for [first, second] in [["/api/b", "/api/b.md"], ["/api/b.md", "/api/b"]] {
            let pages = [
                (1, &*format!("[1]({first})")),
                (2, &*format!("[2]({second})")),
            ];
            let hint = report(&source, &[], 1, &pages, 10).hint.expect("hint");
            assert!(
                hint.contains("(an --exclude pattern still applies)"),
                "{first} first: {hint}"
            );
        }
    }

    #[test]
    fn the_include_remark_warns_that_includes_replace_the_path_prefix() {
        let gaps = report(
            &web_source(500, &[], &[]),
            &[],
            1,
            &[(1, "[a](/api/a)")],
            10,
        );
        let hint = gaps.hint.expect("hint");
        assert!(
            hint.contains("--include patterns replace the path prefix, so list that too"),
            "{hint}"
        );
        // A remark, with no ready command and no text from the Pages.
        assert!(!hint.contains('`') && !hint.contains("/api"), "{hint}");
    }

    #[test]
    fn a_page_a_sync_stores_during_the_run_is_not_missed() {
        let (_dir, config, conn) = seeded_vault();
        let stored_before = stored_keys(&config, None, URI_BATCH).expect("keys");
        // A Sync of `docs` commits after the first read of the keys.
        conn.execute(
            "INSERT INTO pages (source_id, uri, content_md, content_hash)
             VALUES (1, 'https://ex.com/docs/gone', '', 'h')",
            [],
        )
        .expect("insert");
        let source = find_source_by_name(&config, "docs").expect("source");
        let gaps = check_source(&config, &source, &stored_before, 10).expect("gaps");
        assert_eq!(gaps.totals.missed, 0, "{:?}", gaps.missed);
        assert_eq!(gaps.pages, 4);
    }

    #[test]
    fn page_urls_are_read_at_most_a_uri_batch_at_a_time() {
        let (_dir, config, conn) = seeded_vault();
        conn.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i <= ?1)
             INSERT INTO pages (source_id, uri, content_md, content_hash)
             SELECT 1, 'https://ex.com/docs/n' || i, '', 'h' FROM n",
            [URI_BATCH],
        )
        .expect("pages");
        // Reads the keys twice: of the vault, then of `docs` again.
        coverage_gaps(&config, Some("docs"), 1).expect("gaps");
        assert_eq!(LARGEST_URI_READ.get(), URI_BATCH as usize);
    }

    #[test]
    fn an_unreadable_stored_pattern_list_fails_the_run() {
        let (_dir, config, conn) = seeded_vault();
        conn.execute(
            "UPDATE sources SET include_patterns = 'no' WHERE name = 'docs'",
            [],
        )
        .expect("break the list");
        coverage_gaps(&config, None, 10).expect_err("unreadable list");
    }

    #[test]
    fn a_relative_link_is_covered_by_any_base_its_body_can_have_had() {
        // At `/docs/p`: `p.md` reads `x` as `/docs/x`, `p/index.md` as `/docs/p/x`.
        let plain = web_source(500, &[], &[]);
        for stored in ["https://ex.com/docs/x", "https://ex.com/docs/p/x"] {
            let gaps = report(&plain, &[stored], 1, &[(1, "[x](x)")], 10);
            assert_eq!(gaps.totals.missed, 0, "{stored}");
        }
        let gaps = report(&plain, &[], 1, &[(1, "[x](x)")], 10);
        assert_eq!(gaps.totals.missed, 1);
        assert_eq!(gaps.missed[0].url, "https://ex.com/docs/x");
        // The query rule holds for every reading.
        let gaps = report(
            &plain,
            &["https://ex.com/docs/p/x"],
            1,
            &[(1, "[x](x?tab=1)")],
            10,
        );
        assert_eq!(gaps.totals.missed, 0);
        // A rooted link, or one with a host, means one thing.
        for md in [
            "[x](/docs/x)",
            "[x](https://ex.com/docs/x)",
            "[x](//ex.com/docs/x)",
        ] {
            let gaps = report(&plain, &["https://ex.com/docs/p/x"], 1, &[(1, md)], 10);
            assert_eq!(gaps.totals.missed, 1, "{md}");
        }
    }

    #[test]
    fn a_base_element_is_not_recorded_so_its_relative_links_can_read_wrong() {
        // The site's `<base href="/docs/">` made `other` mean `/docs/other`.
        let scope = scope_of(&web_source(500, &[], &[]));
        let stored = HashSet::from([key("https://ex.com/docs/other")]);
        let mut uncovered = BTreeSet::new();
        let links = page_links("https://ex.com/docs/deep/page", "[o](other)");
        collect_uncovered(&scope, &stored, 1, links, &mut uncovered);
        let tally = Tally::of(&scope, &stored, uncovered);
        let gaps = source_gaps(&web_source(500, &[], &[]), 1, 1, tally, 10);
        assert_eq!(gaps.missed[0].url, "https://ex.com/docs/deep/other");
        let hint = gaps.hint.expect("hint");
        assert!(hint.contains("relative links"), "{hint}");
    }

    #[test]
    fn a_new_page_covers_the_links_that_can_mean_it_and_no_others() {
        let (_dir, config, conn) = seeded_vault();
        let stored_before = stored_keys(&config, None, URI_BATCH).expect("keys");
        // Page `a` also links to `deep`, which `a/index.md` would read as `a/deep`.
        conn.execute_batch(
            "UPDATE pages SET content_md = '[g](deep)' WHERE uri = 'https://ex.com/docs/a';
             INSERT INTO pages (source_id, uri, content_md, content_hash)
                 VALUES (1, 'https://ex.com/docs/a/deep', '', 'h');",
        )
        .expect("a Sync commits");
        let source = find_source_by_name(&config, "docs").expect("source");
        let gaps = check_source(&config, &source, &stored_before, 10).expect("gaps");
        assert_eq!(gaps.totals.missed, 0, "{:?}", gaps.missed);
        // An absolute link to the same URL has no other reading.
        conn.execute(
            "UPDATE pages SET content_md = '[g](deep) [h](/docs/deep)'
             WHERE uri = 'https://ex.com/docs/a'",
            [],
        )
        .expect("edit");
        let gaps = check_source(&config, &source, &stored_before, 10).expect("gaps");
        assert_eq!(gaps.totals.missed, 1, "{:?}", gaps.missed);
    }

    #[test]
    fn the_budget_hint_counts_every_stored_page_past_the_budget() {
        let md: &[(i64, &str)] = &[(1, "[a](a) [b](b)")];
        let gaps = report(&web_source(200, &[], &[]), &[], 300, md, 10);
        let hint = gaps.hint.expect("hint");
        assert!(
            hint.contains("`citadel edit docs --max-pages 400 --sync`"),
            "{hint}"
        );
    }

    #[test]
    fn both_schemes_name_one_page_on_the_same_other_port() {
        assert_eq!(key("http://ex.com:8080/a"), key("https://ex.com:8080/a"));
    }

    #[test]
    fn an_http_link_to_an_excluded_page_gets_the_exclude_remark() {
        let excluding = web_source(500, &[], &["private"]);
        let md = "[a](http://ex.com/docs/private/a)";
        let hint = report(&excluding, &[], 1, &[(1, md)], 10)
            .hint
            .expect("hint");
        assert!(hint.contains("--exclude pattern keeps"), "{hint}");
    }

    #[test]
    fn a_source_with_an_unparsable_origin_does_not_stop_the_others() {
        let (_dir, config, conn) = seeded_vault();
        conn.execute("UPDATE sources SET origin = 'nope' WHERE name = 'docs'", [])
            .expect("break the origin");
        let report = coverage_gaps(&config, None, 10).expect("gaps");
        let error = report.sources[0].error.as_deref().expect("error");
        assert!(error.contains("invalid web source URL"), "{error}");
        assert_eq!(report.sources[1].error, None);
    }

    #[test]
    fn telephone_and_data_links_are_not_links() {
        assert!(links("https://ex.com/", "[t](tel:+3212) [d](data:text/plain,x)").is_empty());
    }

    #[test]
    fn a_relative_link_of_a_page_with_a_trailing_slash_is_read_from_x_md_too() {
        // At `/docs/p/` the Page's URI reads `x` as `/docs/p/x`, and `p.md` as `/docs/x`.
        let scope = scope_of(&web_source(500, &[], &[]));
        let stored = HashSet::from([key("https://ex.com/docs/x")]);
        let mut uncovered = BTreeSet::new();
        let links = page_links("https://ex.com/docs/p/", "[x](x)");
        collect_uncovered(&scope, &stored, 1, links, &mut uncovered);
        assert!(uncovered.is_empty());
    }

    /// The `docs` gaps when the Pages `pages` are stored from the start and the Pages at
    /// `later` are stored by a Sync after the first read of the keys.
    fn gaps_after_a_sync(pages: &[(&str, &str)], later: &[&str], exclude: &[&str]) -> SourceGaps {
        let (_dir, config, conn) = seeded_vault();
        conn.execute("UPDATE pages SET content_md = ''", [])
            .expect("no other links");
        let insert = |uri: &str, markdown: &str| {
            conn.execute(
                "INSERT INTO pages (source_id, uri, content_md, content_hash)
                 VALUES (1, ?1, ?2, 'h')",
                [uri, markdown],
            )
            .expect("insert a Page");
        };
        for (uri, markdown) in pages {
            insert(uri, markdown);
        }
        let stored_before = stored_keys(&config, None, URI_BATCH).expect("keys");
        for uri in later {
            insert(uri, "");
        }
        let mut source = find_source_by_name(&config, "docs").expect("source");
        source.exclude_patterns = exclude.iter().map(ToString::to_string).collect();
        check_source(&config, &source, &stored_before, 10).expect("gaps")
    }

    #[test]
    fn links_covered_by_different_new_pages_are_all_forgotten() {
        let pages = [
            ("https://ex.com/docs/p", "[x](x)"),
            ("https://ex.com/docs/q", "[x](x)"),
        ];
        let later = ["https://ex.com/docs/p/x", "https://ex.com/docs/q/x"];
        let gaps = gaps_after_a_sync(&pages, &later, &[]);
        assert_eq!(gaps.totals.missed, 0, "{:?}", gaps.missed);
    }

    #[test]
    fn a_page_whose_link_a_new_page_covers_is_no_longer_counted() {
        let pages = [
            ("https://ex.com/docs/p", "[x](x)"),
            ("https://ex.com/docs/q", "[x](x)"),
        ];
        let gaps = gaps_after_a_sync(&pages, &["https://ex.com/docs/p/x"], &[]);
        assert_eq!(gaps.missed.len(), 1, "{:?}", gaps.missed);
        assert_eq!(gaps.missed[0].url, "https://ex.com/docs/x");
        assert_eq!(gaps.missed[0].linked_from, 1);
    }

    #[test]
    fn a_covered_link_lends_a_gap_neither_its_spelling_nor_its_scope() {
        // `x` of Page `p` is shorter and in scope; `/docs/x.md` of Page `q` is excluded.
        let pages = [
            ("https://ex.com/docs/p", "[x](x)"),
            ("https://ex.com/docs/q", "[x](/docs/x.md)"),
        ];
        let gaps = gaps_after_a_sync(&pages, &["https://ex.com/docs/p/x"], &["x.md"]);
        assert_eq!(gaps.totals.missed, 0, "{:?}", gaps.missed);
        assert_eq!(gaps.out_of_scope.len(), 1, "{:?}", gaps.out_of_scope);
        assert_eq!(gaps.out_of_scope[0].linked_from, 1);
        let hint = gaps.hint.expect("hint");
        assert!(hint.contains("--exclude pattern keeps"), "{hint}");
    }

    #[test]
    fn identical_links_of_one_page_are_held_once() {
        let scope = scope_of(&web_source(500, &[], &[]));
        let mut uncovered = BTreeSet::new();
        let links = page_links("https://ex.com/docs/p", "[a](a) [b](a#part) [c](/docs/a)");
        collect_uncovered(&scope, &HashSet::new(), 1, links, &mut uncovered);
        // The rooted link has one reading, the relative one has more.
        assert_eq!(uncovered.len(), 2);
    }

    #[test]
    fn only_the_sources_own_pages_are_read_again() {
        let (_dir, config, conn) = seeded_vault();
        let stored_before = stored_keys(&config, None, URI_BATCH).expect("keys");
        // A Sync of the `other` Source stores a Page `docs` links to. The docs list this
        // as a limit of a run during a Sync.
        conn.execute(
            "INSERT INTO pages (source_id, uri, content_md, content_hash)
             VALUES (2, 'https://ex.com/docs/gone', '', 'h')",
            [],
        )
        .expect("a Sync commits");
        let source = find_source_by_name(&config, "docs").expect("source");
        let gaps = check_source(&config, &source, &stored_before, 10).expect("gaps");
        assert!(
            gaps.missed
                .iter()
                .any(|gap| gap.url.ends_with("/docs/gone")),
            "{:?}",
            gaps.missed
        );
    }

    /// The links of the Markdown a Sync makes of a web page at `page` with one link to `href`.
    fn converted_links(page: &Url, href: &str) -> (String, Vec<Link>) {
        converted_links_at(page, href, SafetyLevel::Medium)
    }

    fn converted_links_at(page: &Url, href: &str, level: SafetyLevel) -> (String, Vec<Link>) {
        use crate::ingest::safety::{DocInput, DocKind, sanitize_document};
        let body =
            format!(r#"<html><body><main><p><a href="{href}">t</a></p></main></body></html>"#);
        let input = DocInput {
            body: &body,
            kind: DocKind::Html {
                rendered: false,
                base_url: page,
            },
            fallback_title: "t",
        };
        let doc =
            sanitize_document(input, &level.policy(), &mut Default::default()).expect("convert");
        let links = page_links(page.as_str(), &doc.content_md);
        (doc.content_md, links)
    }

    #[test]
    fn what_the_converter_writes_for_a_page_is_covered_by_that_page() {
        let page = Url::parse("https://ex.com/docs/p").expect("url");
        let targets = [
            "a%2Fb",
            "a%252Fb",
            "a%2520b",
            "a%25",
            "100%",
            "a%FF",
            "caf%C3%A9",
            "café",
            "a%20b",
            "a b",
            "a%2Bb",
            "a%23b",
            "a%3Fb",
            "a%28b%29",
            "a(b)",
            "a%5Bk%5D",
            "a%22b",
            "a%3Cb",
            "a%3Eb",
            "a%5Cb",
            "a%60b",
            "a%7Cb",
            "a%7Eb",
            "a?x=a%26b",
            "a?x=%E2%9C%93",
            "a?x=1&amp;y=2",
            "a%2F..%2Fb",
            "%2e%2e/a",
        ];
        let mut lost = Vec::new();
        for target in targets {
            for href in [
                target.to_string(),
                format!("/docs/{target}"),
                format!("https://ex.com/docs/{target}"),
                format!("//ex.com/docs/{target}"),
            ] {
                // The URI a crawl stores the link's target under.
                let decoded = href.replace("&amp;", "&");
                let uri = page.join(&decoded).expect("target").to_string();
                let (md, links) = converted_links(&page, &href);
                let stored: BTreeSet<String> = page_keys(&uri).into_iter().collect();
                if !links
                    .iter()
                    .any(|link| !covering_keys(link).is_disjoint(&stored))
                {
                    lost.push((href, uri, md));
                }
            }
        }
        assert!(lost.is_empty(), "{lost:#?}");
    }

    #[test]
    fn a_decoded_uri_can_hide_a_gap() {
        let plain = web_source(500, &[], &[]);
        // The documented limit: `h%23z` reads as `h` with a fragment.
        let stored = stored_keys_of("https://ex.com/docs/h%23z");
        let mut uncovered = BTreeSet::new();
        let links = page_links("https://ex.com/docs/p", "[h](h) [n](n/o)");
        collect_uncovered(&scope_of(&plain), &stored, 1, links, &mut uncovered);
        let gaps = source_gaps(
            &plain,
            1,
            1,
            Tally::of(&scope_of(&plain), &stored, uncovered),
            10,
        );
        assert_eq!(gaps.totals.missed, 1);
        assert_eq!(gaps.missed[0].url, "https://ex.com/docs/n/o");
    }

    fn stored_keys_of(uri: &str) -> HashSet<String> {
        page_keys(uri).into_iter().collect()
    }

    #[test]
    fn a_link_the_markdown_cuts_short_or_rewrites_is_covered_by_its_page() {
        let page = Url::parse("https://ex.com/docs/p").expect("url");
        for target in [
            "a%29b",
            "a)b",
            "a%29",
            "a(b)c)d",
            "a%29%28",
            "a%5C%29",
            "a%26amp%3Bb",
            "a%28b",
            "a%20%29b",
        ] {
            for href in [target.to_string(), format!("/docs/{target}")] {
                let uri = page.join(&href).expect("target").to_string();
                let (md, links) = converted_links(&page, &href);
                let stored: BTreeSet<String> = page_keys(&uri).into_iter().collect();
                assert!(
                    links
                        .iter()
                        .all(|link| !covering_keys(link).is_disjoint(&stored)),
                    "{href}: {md}"
                );
            }
        }
    }

    #[test]
    fn a_link_of_a_markdown_page_keeps_its_escapes() {
        // No converter decoded it, so it is covered by the Page's URI as stored.
        let stored = stored_keys_of("https://ex.com/docs/a%2Fb");
        assert!(
            stored.contains(&key("https://ex.com/docs/a%2Fb")),
            "{stored:?}"
        );
    }

    #[test]
    fn a_uri_is_decoded_once_as_the_converter_decodes_an_href() {
        assert_eq!(
            decode_once("a%zz%4%%41%C3%A9%FF%2541%"),
            "a%zz%4%Aé\u{FFFD}%41%"
        );
    }

    #[test]
    fn the_budget_hint_counts_one_page_in_the_singular() {
        let hint = report(&web_source(1, &[], &[]), &[], 1, &[(1, "[a](a)")], 10)
            .hint
            .expect("hint");
        assert!(hint.contains("(1 page stored, max_pages 1)"), "{hint}");
    }

    /// A read is under the timeout, so none may walk rows of other Sources or sort.
    #[test]
    fn every_query_seeks_its_rows_through_an_index_without_sorting() {
        let (_dir, _config, conn) = seeded_vault();
        for (query, sought) in [
            (ALL_URIS, "rowid>?"),
            (SOURCE_URIS, "source_id=? AND uri>?"),
            (ACTIVE_PAGES, "source_id=? AND status=? AND rowid>?"),
            (PAGE_COUNT, "source_id=?"),
        ] {
            let mut stmt = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {query}"))
                .expect("plan");
            let nulls = vec![rusqlite::types::Null; stmt.parameter_count()];
            let plan: Vec<String> = stmt
                .query_map(rusqlite::params_from_iter(nulls), |row| row.get("detail"))
                .expect("explain")
                .collect::<rusqlite::Result<_>>()
                .expect("rows");
            let plan = plan.join("; ");
            assert!(
                plan.starts_with("SEARCH pages USING") && plan.contains(sought),
                "{query}: {plan}"
            );
            assert!(!plan.contains("TEMP B-TREE"), "{query}: {plan}");
        }
    }

    #[test]
    fn paging_over_a_sources_uris_reads_every_page_once() {
        let (_dir, config, conn) = seeded_vault();
        // Stored out of URI order, and `other` holds a Page between them.
        for (source, uri) in [
            (1, "https://ex.com/docs/z"),
            (2, "https://ex.com/docs/m"),
            (1, "https://ex.com/docs/0"),
        ] {
            conn.execute(
                "INSERT INTO pages (source_id, uri, content_md, content_hash)
                 VALUES (?1, ?2, '', 'h')",
                rusqlite::params![source, uri],
            )
            .expect("page");
        }
        for batch_size in [1, 2] {
            let mut read = Vec::new();
            for_each_uri(&config, Some(1), batch_size, |uri| {
                read.push(uri.to_string())
            })
            .expect("uris");
            assert_eq!(
                read,
                ["0", "a", "broken", "old", "z"].map(|page| format!("https://ex.com/docs/{page}")),
                "batch size {batch_size}"
            );
        }
    }

    #[test]
    fn a_control_character_kept_at_level_none_does_not_cut_the_link_short() {
        let page = Url::parse("https://ex.com/docs/p").expect("url");
        for href in ["a%01%29b", "/docs/a%7F%29b"] {
            let uri = page.join(href).expect("target").to_string();
            let (md, links) = converted_links_at(&page, href, SafetyLevel::None);
            assert_eq!(links.len(), 1, "{md:?}");
            let stored: BTreeSet<String> = page_keys(&uri).into_iter().collect();
            assert!(!covering_keys(&links[0]).is_disjoint(&stored), "{md:?}");
        }
    }
}
