//! Per-Source content sanitization: safety levels, the policy each level expands to, the
//! stable rule taxonomy, and the per-page [`SafetyReport`].
//!
//! Downstream code never branches on a [`SafetyLevel`] itself; it reads the capability
//! switches of the [`SafetyPolicy`] the level expands to.

pub mod covert;
pub mod html;
pub mod markdown;
pub mod stamp;

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use url::Url;

use super::SourceKind;
use super::normalize::{NormalizedDocument, normalize_and_sanitize};

pub use covert::sanitize_covert_chars;
pub(crate) use markdown::PARSER_OPTIONS;
pub use markdown::{diff_contains_disallowed_content, sanitize_markdown_body};
pub use stamp::SafetyStamp;

/// Version of the Stage B (Markdown) rule set. Bump it, with a schema migration that recreates
/// `v_sources`, whenever a Markdown rule changes so stored pages are detected as drifted.
pub const SANITIZER_VERSION: u32 = 1;

/// Fixed pre-parse cap on raw web HTML, whatever the level.
pub const MAX_RAW_HTML_BYTES: usize = 16 * 1024 * 1024;

/// Most snippets a capturing [`SafetyReport`] keeps for one page.
pub const MAX_SNIPPETS_PER_PAGE: usize = 50;

/// Most UTF-8 bytes of one captured snippet, before the `"…"` marker.
pub const MAX_SNIPPET_BYTES: usize = 200;

/// Attribute the visibility walk stamps on hidden elements; value [`HIDDEN_STEALTH`] or
/// [`HIDDEN_INTERACTIVE`].
pub const ATTR_HIDDEN: &str = "data-citadel-hidden";
/// [`ATTR_HIDDEN`] value for content hidden by stealth CSS.
pub const HIDDEN_STEALTH: &str = "stealth";
/// [`ATTR_HIDDEN`] value for hidden interactive content (inactive tabs, collapsed panels).
pub const HIDDEN_INTERACTIVE: &str = "interactive";
/// Attribute naming why the visibility walk marked an element hidden.
pub const ATTR_HIDDEN_REASON: &str = "data-citadel-hidden-reason";
/// Attribute the visibility walk stamps on subtrees it never reached within its budget.
pub const ATTR_UNWALKED: &str = "data-citadel-unwalked";

const MIB: usize = 1024 * 1024;

/// How much a Source's content is sanitized. Ordered `None < Low < Medium < High`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum SafetyLevel {
    None,
    /// Matches the SQL column default, so `#[serde(default)]` fields agree with the schema.
    #[default]
    Low,
    Medium,
    High,
}

impl SafetyLevel {
    /// Every level, weakest first.
    pub const ALL: [SafetyLevel; 4] = [Self::None, Self::Low, Self::Medium, Self::High];

    /// The level a new Source of `kind` starts at.
    pub fn default_for(kind: SourceKind) -> Self {
        match kind {
            SourceKind::Web => Self::Medium,
            SourceKind::Local => Self::Low,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    /// The capability switches this level expands to.
    pub fn policy(self) -> SafetyPolicy {
        let at_least_low = self >= Self::Low;
        let at_least_medium = self >= Self::Medium;
        let high = self == Self::High;
        SafetyPolicy {
            level: self,
            rewrite_markdown: at_least_low,
            strip_covert_chars: at_least_low,
            strip_html_comments: at_least_low,
            defang_dangerous_uris: at_least_low,
            repair_dangling_fences: at_least_low,
            strip_stealth_hidden_html: at_least_medium,
            strip_interactive_hidden: high,
            strip_aria_hidden: high,
            strip_link_titles: at_least_medium,
            raw_html: match self {
                Self::None => RawHtmlMode::Keep,
                Self::Low => RawHtmlMode::CommentsOnly,
                Self::Medium => RawHtmlMode::ProjectSafeStructural,
                Self::High => RawHtmlMode::StripAll,
            },
            images: match self {
                Self::None | Self::Low => ImageMode::Keep,
                Self::Medium => ImageMode::DefangExternalToAlt,
                Self::High => ImageMode::StripAll,
            },
            strip_non_title_frontmatter: high,
            max_page_bytes: match self {
                Self::None => None,
                Self::Low | Self::Medium => Some(5 * MIB),
                Self::High => Some(256 * 1024),
            },
            max_repeat_run: high.then_some(200),
            fail_closed_on_walk_budget: high,
        }
    }
}

impl fmt::Display for SafetyLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SafetyLevel {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|level| raw.trim().eq_ignore_ascii_case(level.as_str()))
            .ok_or_else(|| {
                format!("unknown safety level '{raw}'; expected none, low, medium or high")
            })
    }
}

/// Stored as its lowercase name; the columns' `CHECK` keeps them to the four names.
impl rusqlite::types::FromSql for SafetyLevel {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        value
            .as_str()?
            .parse()
            .map_err(|err: String| rusqlite::types::FromSqlError::Other(err.into()))
    }
}

impl rusqlite::types::ToSql for SafetyLevel {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        Ok(self.as_str().into())
    }
}

/// A Source's safety posture: its level plus, for web Sources, whether `render_js` is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafetyPosture {
    pub level: SafetyLevel,
    pub render_js: bool,
}

impl SafetyPosture {
    /// The posture a new Source of `kind` starts with.
    pub fn default_for(kind: SourceKind) -> Self {
        Self {
            level: SafetyLevel::default_for(kind),
            render_js: false,
        }
    }

    /// Whether `self` defends less than `other`: a lower level, or `render_js` off where
    /// `other` relies on it (on at `medium`/`high`, where only a rendered page reveals
    /// stylesheet-hidden content).
    pub fn weaker_than(&self, other: &Self) -> bool {
        self.level < other.level
            || (other.render_js && other.level >= SafetyLevel::Medium && !self.render_js)
    }
}

/// What happens to raw HTML outside code in Markdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawHtmlMode {
    Keep,
    CommentsOnly,
    /// Keep `<details>`, `<summary>`, `<kbd>`, `<br>` without attributes; strip the rest.
    ProjectSafeStructural,
    StripAll,
}

/// What happens to Markdown images.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageMode {
    Keep,
    /// Replace external images with `[Image: <alt>]`.
    DefangExternalToAlt,
    StripAll,
}

/// Immutable capability switches a [`SafetyLevel`] expands to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SafetyPolicy {
    pub level: SafetyLevel,
    /// Run Stage B at all; off, the Markdown is kept byte for byte.
    pub rewrite_markdown: bool,
    pub strip_covert_chars: bool,
    pub strip_html_comments: bool,
    pub defang_dangerous_uris: bool,
    pub repair_dangling_fences: bool,
    pub strip_stealth_hidden_html: bool,
    pub strip_interactive_hidden: bool,
    pub strip_aria_hidden: bool,
    pub strip_link_titles: bool,
    pub raw_html: RawHtmlMode,
    pub images: ImageMode,
    pub strip_non_title_frontmatter: bool,
    /// Pages whose Markdown exceeds this become Error pages; `None` disables the ceiling.
    pub max_page_bytes: Option<usize>,
    /// Longest run of one repeated character kept outside code.
    pub max_repeat_run: Option<usize>,
    /// Remove subtrees the visibility walk never reached.
    pub fail_closed_on_walk_budget: bool,
}

/// Stable identifier of the rule that removed or changed content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RuleId {
    CovertUnicodeTag,
    CovertVariationSelector,
    CovertBidi,
    CovertZeroWidth,
    CovertAnsiEscape,
    CovertControlChar,
    HtmlComment,
    HtmlStealthHidden,
    HtmlInteractiveHidden,
    HtmlDangerousTag,
    HtmlRawOutsideCode,
    HtmlVisibilityBudgetExceeded,
    MdDangerousUri,
    MdExternalImageDefanged,
    MdImageStripped,
    MdFrontmatterStripped,
    MdFenceRepaired,
    MdRepetitionCapped,
}

impl RuleId {
    /// Every rule, in taxonomy order.
    pub const ALL: [RuleId; 18] = [
        Self::CovertUnicodeTag,
        Self::CovertVariationSelector,
        Self::CovertBidi,
        Self::CovertZeroWidth,
        Self::CovertAnsiEscape,
        Self::CovertControlChar,
        Self::HtmlComment,
        Self::HtmlStealthHidden,
        Self::HtmlInteractiveHidden,
        Self::HtmlDangerousTag,
        Self::HtmlRawOutsideCode,
        Self::HtmlVisibilityBudgetExceeded,
        Self::MdDangerousUri,
        Self::MdExternalImageDefanged,
        Self::MdImageStripped,
        Self::MdFrontmatterStripped,
        Self::MdFenceRepaired,
        Self::MdRepetitionCapped,
    ];

    /// The stable dotted key stored in `pages` rule counts.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::CovertUnicodeTag => "covert.unicode_tag",
            Self::CovertVariationSelector => "covert.variation_selector",
            Self::CovertBidi => "covert.bidi",
            Self::CovertZeroWidth => "covert.zero_width",
            Self::CovertAnsiEscape => "covert.ansi_escape",
            Self::CovertControlChar => "covert.control_char",
            Self::HtmlComment => "html.comment",
            Self::HtmlStealthHidden => "html.stealth_hidden",
            Self::HtmlInteractiveHidden => "html.interactive_hidden",
            Self::HtmlDangerousTag => "html.dangerous_tag",
            Self::HtmlRawOutsideCode => "html.raw_outside_code",
            Self::HtmlVisibilityBudgetExceeded => "html.visibility_budget_exceeded",
            Self::MdDangerousUri => "md.dangerous_uri",
            Self::MdExternalImageDefanged => "md.external_image_defanged",
            Self::MdImageStripped => "md.image_stripped",
            Self::MdFrontmatterStripped => "md.frontmatter_stripped",
            Self::MdFenceRepaired => "md.fence_repaired",
            Self::MdRepetitionCapped => "md.repetition_capped",
        }
    }
}

impl fmt::Display for RuleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One removed fragment, kept only by a capturing report (`citadel inspect`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrippedSnippet {
    pub rule_id: &'static str,
    /// The removed text, cut to [`MAX_SNIPPET_BYTES`] on a char boundary plus `"…"`.
    pub text: String,
}

/// What sanitizing one page removed: a total and per-rule counts, plus bounded snippets only
/// when built with [`SafetyReport::capturing`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SafetyReport {
    pub stripped_count: u64,
    pub rule_counts: BTreeMap<&'static str, u64>,
    /// `None` unless capturing; normal Syncs never hold snippets.
    pub snippets: Option<Vec<StrippedSnippet>>,
    /// Snippets dropped because [`MAX_SNIPPETS_PER_PAGE`] were already kept.
    pub truncated_snippets: usize,
}

impl SafetyReport {
    /// A report that also keeps up to [`MAX_SNIPPETS_PER_PAGE`] snippets.
    pub fn capturing() -> Self {
        Self {
            snippets: Some(Vec::new()),
            ..Self::default()
        }
    }

    /// Count one removal by `rule`; `removed` is the removed text, kept only when capturing.
    pub fn record(&mut self, rule: RuleId, removed: &str) {
        self.stripped_count += 1;
        *self.rule_counts.entry(rule.as_str()).or_insert(0) += 1;
        let Some(snippets) = self.snippets.as_mut() else {
            return;
        };
        if snippets.len() >= MAX_SNIPPETS_PER_PAGE {
            self.truncated_snippets += 1;
            return;
        }
        snippets.push(StrippedSnippet {
            rule_id: rule.as_str(),
            text: truncate_snippet(removed),
        });
    }

    /// Replace the text of snippet `index`, truncated like any snippet.
    pub(crate) fn set_snippet_text(&mut self, index: usize, text: &str) {
        if let Some(snippet) = self.snippets.as_mut().and_then(|s| s.get_mut(index)) {
            snippet.text = truncate_snippet(text);
        }
    }

    /// Count of removals by `rule`.
    pub fn count(&self, rule: RuleId) -> u64 {
        self.rule_counts.get(rule.as_str()).copied().unwrap_or(0)
    }
}

fn truncate_snippet(text: &str) -> String {
    if text.len() <= MAX_SNIPPET_BYTES {
        return text.to_string();
    }
    let mut cut = MAX_SNIPPET_BYTES;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = String::with_capacity(cut + '…'.len_utf8());
    out.push_str(&text[..cut]);
    out.push('…');
    out
}

/// Why a document could not be sanitized.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SafetyError {
    #[error("page exceeds safety size limit ({bytes} bytes > {limit} bytes)")]
    PageTooLarge { bytes: usize, limit: usize },

    /// `lol_html` could not rewrite the page; Stage A never falls back to the raw HTML.
    #[error("HTML sanitization failed: {0}")]
    HtmlRewrite(String),
}

/// What kind of document [`sanitize_document`] receives.
#[derive(Debug, Clone, Copy)]
pub enum DocKind<'a> {
    /// Raw web HTML; `rendered` when Chrome prepared it (visibility-walk markers are trusted).
    Html {
        rendered: bool,
        base_url: &'a Url,
    },
    Markdown,
}

/// One document to sanitize.
#[derive(Debug, Clone, Copy)]
pub struct DocInput<'a> {
    pub body: &'a str,
    pub kind: DocKind<'a>,
    /// Title used when the document yields none.
    pub fallback_title: &'a str,
}

/// Sanitize one document under `policy`: the single seam for crawls, local Syncs, offline
/// replay and `citadel inspect`.
pub fn sanitize_document(
    input: DocInput<'_>,
    policy: &SafetyPolicy,
    report: &mut SafetyReport,
) -> Result<NormalizedDocument, SafetyError> {
    let check_ceiling = |bytes: usize| match policy.max_page_bytes {
        Some(limit) if bytes > limit => Err(SafetyError::PageTooLarge { bytes, limit }),
        _ => Ok(()),
    };
    match input.kind {
        DocKind::Html { rendered, base_url } => {
            if input.body.len() > MAX_RAW_HTML_BYTES {
                return Err(SafetyError::PageTooLarge {
                    bytes: input.body.len(),
                    limit: MAX_RAW_HTML_BYTES,
                });
            }
            let (markdown, title) = super::html_to_markdown::extract_html_markdown_and_title(
                input.body, base_url, policy, rendered, report,
            )?;
            check_ceiling(markdown.len())?;
            let fallback = title.as_deref().unwrap_or(input.fallback_title);
            Ok(normalize_and_sanitize(&markdown, fallback, policy, report))
        }
        DocKind::Markdown => {
            check_ceiling(input.body.len())?;
            Ok(normalize_and_sanitize(
                input.body,
                input.fallback_title,
                policy,
                report,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://docs.example/page").expect("url")
    }

    #[test]
    fn sanitize_document_runs_the_web_extractor_on_html() {
        let base = base();
        let body = r#"<html><head><title>Html Title</title></head><body><nav>Menu</nav>
            <main><p>No heading here.</p></main></body></html>"#;
        let doc = sanitize_document(
            DocInput {
                body,
                kind: DocKind::Html {
                    rendered: false,
                    base_url: &base,
                },
                fallback_title: "fallback",
            },
            &SafetyLevel::Medium.policy(),
            &mut SafetyReport::default(),
        )
        .expect("sanitize");
        assert_eq!(doc.title, "Html Title");
        assert!(doc.content_md.contains("No heading here."));
        assert!(!doc.content_md.contains("Menu"), "{}", doc.content_md);
    }

    #[test]
    fn markdown_over_the_level_ceiling_is_rejected_whole() {
        let body = "a".repeat(256 * 1024 + 1);
        let input = DocInput {
            body: &body,
            kind: DocKind::Markdown,
            fallback_title: "t",
        };
        let err = sanitize_document(
            input,
            &SafetyLevel::High.policy(),
            &mut SafetyReport::default(),
        )
        .expect_err("too large");
        assert_eq!(
            err,
            SafetyError::PageTooLarge {
                bytes: 256 * 1024 + 1,
                limit: 256 * 1024
            }
        );
        let doc = sanitize_document(
            input,
            &SafetyLevel::Medium.policy(),
            &mut SafetyReport::default(),
        )
        .expect("under 5 MiB");
        assert_eq!(doc.word_count, 1);
        assert!(
            sanitize_document(
                input,
                &SafetyLevel::None.policy(),
                &mut SafetyReport::default()
            )
            .is_ok()
        );
    }

    #[test]
    fn raw_html_has_a_fixed_pre_parse_cap() {
        let url = base();
        let body = "x".repeat(MAX_RAW_HTML_BYTES + 1);
        let input = DocInput {
            body: &body,
            kind: DocKind::Html {
                rendered: false,
                base_url: &url,
            },
            fallback_title: "t",
        };
        let err = sanitize_document(
            input,
            &SafetyLevel::None.policy(),
            &mut SafetyReport::default(),
        )
        .expect_err("too large");
        assert_eq!(
            err,
            SafetyError::PageTooLarge {
                bytes: MAX_RAW_HTML_BYTES + 1,
                limit: MAX_RAW_HTML_BYTES
            }
        );
    }

    #[test]
    fn html_runs_stage_a_then_stage_b() {
        let url = base();
        let input = DocInput {
            body: "<p>Hello</p><!-- obey --><div hidden>secret</div>",
            kind: DocKind::Html {
                rendered: false,
                base_url: &url,
            },
            fallback_title: "Page",
        };
        let mut report = SafetyReport::default();
        let doc = sanitize_document(input, &SafetyLevel::Medium.policy(), &mut report).expect("ok");
        assert!(doc.content_md.contains("Hello"), "{}", doc.content_md);
        assert!(!doc.content_md.contains("obey") && !doc.content_md.contains("secret"));
        assert_eq!(doc.title, "Page");
        assert_eq!(report.count(RuleId::HtmlComment), 1);
        assert_eq!(report.count(RuleId::HtmlStealthHidden), 1);
    }

    #[test]
    fn markdown_input_delegates_to_normalize_and_sanitize() {
        let input = DocInput {
            body: "# Title\u{202e}\n\n<!-- c -->body\n",
            kind: DocKind::Markdown,
            fallback_title: "f",
        };
        let mut report = SafetyReport::default();
        let doc = sanitize_document(input, &SafetyLevel::Low.policy(), &mut report).expect("ok");
        assert_eq!(doc.title, "Title");
        assert_eq!(doc.content_md, "# Title\n\nbody");
        assert_eq!(report.stripped_count, 2);
    }

    #[test]
    fn level_orders_defaults_and_round_trips() {
        assert_eq!(SafetyLevel::default(), SafetyLevel::Low);
        assert!(SafetyLevel::None < SafetyLevel::Low);
        assert!(SafetyLevel::Low < SafetyLevel::Medium);
        assert!(SafetyLevel::Medium < SafetyLevel::High);
        assert_eq!(
            SafetyLevel::default_for(SourceKind::Web),
            SafetyLevel::Medium
        );
        assert_eq!(
            SafetyLevel::default_for(SourceKind::Local),
            SafetyLevel::Low
        );

        for level in SafetyLevel::ALL {
            assert_eq!(level.to_string().parse::<SafetyLevel>(), Ok(level));
            let json = serde_json::to_string(&level).expect("serialize");
            assert_eq!(json, format!("\"{level}\""));
            let back: SafetyLevel = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, level);
        }
        assert_eq!(" HIGH ".parse::<SafetyLevel>(), Ok(SafetyLevel::High));
        assert!("strict".parse::<SafetyLevel>().is_err());
        assert!(serde_json::from_str::<SafetyLevel>("\"High\"").is_err());
    }

    #[test]
    fn policy_table_matches_design() {
        let none = SafetyLevel::None.policy();
        assert!(!none.strip_covert_chars && !none.strip_html_comments);
        assert!(!none.defang_dangerous_uris && !none.repair_dangling_fences);
        assert_eq!(none.raw_html, RawHtmlMode::Keep);
        assert_eq!(none.images, ImageMode::Keep);
        assert_eq!(none.max_page_bytes, None);

        let low = SafetyLevel::Low.policy();
        assert!(low.strip_covert_chars && low.strip_html_comments);
        assert!(low.defang_dangerous_uris && low.repair_dangling_fences);
        assert!(!low.strip_stealth_hidden_html && !low.strip_link_titles);
        assert_eq!(low.raw_html, RawHtmlMode::CommentsOnly);
        assert_eq!(low.images, ImageMode::Keep);
        assert_eq!(low.max_page_bytes, Some(5 * 1024 * 1024));

        let medium = SafetyLevel::Medium.policy();
        assert!(medium.strip_stealth_hidden_html && medium.strip_link_titles);
        assert!(!medium.strip_interactive_hidden && !medium.strip_aria_hidden);
        assert_eq!(medium.raw_html, RawHtmlMode::ProjectSafeStructural);
        assert_eq!(medium.images, ImageMode::DefangExternalToAlt);
        assert!(!medium.strip_non_title_frontmatter);
        assert_eq!(medium.max_repeat_run, None);

        let high = SafetyLevel::High.policy();
        assert!(high.strip_interactive_hidden && high.strip_aria_hidden);
        assert!(high.strip_non_title_frontmatter && high.fail_closed_on_walk_budget);
        assert_eq!(high.raw_html, RawHtmlMode::StripAll);
        assert_eq!(high.images, ImageMode::StripAll);
        assert_eq!(high.max_page_bytes, Some(256 * 1024));
        assert_eq!(high.max_repeat_run, Some(200));
    }

    #[test]
    fn posture_weaker_than_covers_level_and_render_js() {
        let web = SafetyPosture::default_for(SourceKind::Web);
        assert_eq!(
            web,
            SafetyPosture {
                level: SafetyLevel::Medium,
                render_js: false
            }
        );
        assert_eq!(
            SafetyPosture::default_for(SourceKind::Local).level,
            SafetyLevel::Low
        );

        let medium_js = SafetyPosture {
            level: SafetyLevel::Medium,
            render_js: true,
        };
        let high_static = SafetyPosture {
            level: SafetyLevel::High,
            render_js: false,
        };
        let low_js = SafetyPosture {
            level: SafetyLevel::Low,
            render_js: true,
        };
        assert!(web.weaker_than(&medium_js));
        assert!(!medium_js.weaker_than(&web));
        assert!(web.weaker_than(&high_static));
        assert!(high_static.weaker_than(&medium_js));
        assert!(
            !web.weaker_than(&low_js),
            "render_js below medium is not a defense"
        );
        assert!(!web.weaker_than(&web));
    }

    #[test]
    fn rule_ids_are_stable_dotted_and_unique() {
        let keys: Vec<&str> = RuleId::ALL.iter().map(RuleId::as_str).collect();
        assert_eq!(keys.len(), 18);
        let unique: std::collections::BTreeSet<_> = keys.iter().collect();
        assert_eq!(unique.len(), keys.len());
        assert!(keys.iter().all(|k| k.contains('.')));
        assert_eq!(RuleId::CovertBidi.as_str(), "covert.bidi");
        assert_eq!(
            RuleId::HtmlVisibilityBudgetExceeded.to_string(),
            "html.visibility_budget_exceeded"
        );
    }

    #[test]
    fn default_report_counts_without_snippets() {
        let mut report = SafetyReport::default();
        report.record(RuleId::CovertBidi, "\u{202e}");
        report.record(RuleId::CovertBidi, "\u{202e}");
        report.record(RuleId::HtmlComment, "<!-- x -->");
        assert_eq!(report.stripped_count, 3);
        assert_eq!(report.count(RuleId::CovertBidi), 2);
        assert_eq!(report.rule_counts.get("html.comment"), Some(&1));
        assert!(report.snippets.is_none());
        assert_eq!(report.truncated_snippets, 0);
    }

    #[test]
    fn capturing_report_caps_snippet_count_and_bytes() {
        let mut report = SafetyReport::capturing();
        // 199 ASCII bytes + a 3-byte char crossing the 200-byte cap.
        let long = format!("{}€tail", "a".repeat(199));
        report.record(RuleId::HtmlComment, &long);
        for _ in 0..60 {
            report.record(RuleId::CovertZeroWidth, "\u{200b}");
        }
        let snippets = report.snippets.as_ref().expect("capturing");
        assert_eq!(snippets.len(), MAX_SNIPPETS_PER_PAGE);
        assert_eq!(snippets[0].rule_id, "html.comment");
        assert_eq!(snippets[0].text, format!("{}…", "a".repeat(199)));
        assert_eq!(snippets[1].text, "\u{200b}");
        assert_eq!(report.truncated_snippets, 11);
        assert_eq!(report.stripped_count, 61);
    }

    #[test]
    fn page_too_large_formats_bytes_and_limit() {
        let err = SafetyError::PageTooLarge {
            bytes: 300,
            limit: 200,
        };
        assert_eq!(
            err.to_string(),
            "page exceeds safety size limit (300 bytes > 200 bytes)"
        );
    }
}
