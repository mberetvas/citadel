//! Converting the HTML of a web page to Markdown.
//!
//! [`extract_html_markdown_and_title`] removes page chrome together with Stage A of the safety
//! policy, picks the main content (a landmark, Readability or the whole page) and converts it.
//! `sanitize_document` calls it for every HTML page.

use spider::page::Page;
use spider_transformations::transformation::content::{
    ReturnFormat, TransformConfig, transform_content,
};
use url::Url;

use super::normalize::count_words;
use super::safety::html::StageA;
use super::safety::{SafetyError, SafetyPolicy, SafetyReport};

/// Convert raw web HTML to Markdown and read its `<title>`, running Stage A of `policy` in the
/// same `lol_html` pass that removes navigation and page chrome. The title is read first, as
/// Stage A removes `<head>`. Fails closed: a page `lol_html` cannot rewrite is never converted
/// raw.
pub(crate) fn extract_html_markdown_and_title(
    html: &str,
    url: &Url,
    policy: &SafetyPolicy,
    rendered: bool,
    report: &mut SafetyReport,
) -> std::result::Result<(String, Option<String>), SafetyError> {
    let html_title = extract_html_title(html);
    let cleaned_html = strip_non_content_html(html, policy, rendered, report)?;

    let fallback_cfg = TransformConfig {
        readability: false,
        return_format: ReturnFormat::Markdown,
        filter_images: false,
        clean_html: false,
        filter_svg: true,
        main_content: false,
    };

    let chosen = match extract_landmark_html(&cleaned_html) {
        LandmarkSelection::Single(landmark_html) => {
            let landmark_page = page_with_html(url, landmark_html);
            transform_content(&landmark_page, &fallback_cfg, &None, &None, &None)
        }
        LandmarkSelection::MultipleArticles => {
            // Multiple <article> elements without <main> typically represent a card/post listing
            // that may also have a page-level <h1> or intro outside the cards; convert the
            // already-stripped HTML directly so Readability neither drops the outside heading
            // nor truncates to the first <article>.
            let cleaned_page = page_with_html(url, cleaned_html);
            transform_content(&cleaned_page, &fallback_cfg, &None, &None, &None)
        }
        LandmarkSelection::None => {
            let html_h1 = extract_html_h1(&cleaned_html);
            let cleaned_page = page_with_html(url, cleaned_html);
            let readability_cfg = TransformConfig {
                readability: true,
                ..fallback_cfg
            };
            let readability_md =
                transform_content(&cleaned_page, &readability_cfg, &None, &None, &None);
            let fallback_md = transform_content(&cleaned_page, &fallback_cfg, &None, &None, &None);

            if should_prefer_fallback(
                &readability_md,
                &fallback_md,
                html_title.as_deref(),
                html_h1.as_deref(),
            ) {
                fallback_md
            } else {
                readability_md
            }
        }
    };

    Ok((chosen, html_title))
}

fn page_with_html(url: &Url, html: String) -> Page {
    let mut page = Page::default();
    page.set_url(url.to_string());
    page.set_url_parsed(url.clone());
    page.set_html_bytes(Some(html.into_bytes()));
    page
}

/// Remove navigation, chrome, and widget elements before Readability or Markdown conversion runs,
/// with Stage A fused into the same rewrite. Non-content removal runs first and is not counted
/// as a safety strip. `<head>` is removed the same way from `medium`, where Stage A would
/// otherwise count it as a dangerous tag; below `medium` it is kept, as it was before Stage A.
fn strip_non_content_html(
    html: &str,
    policy: &SafetyPolicy,
    rendered: bool,
    report: &mut SafetyReport,
) -> std::result::Result<String, SafetyError> {
    const STRIP_SELECTORS: &[&str] = &[
        "nav",
        "footer",
        "script",
        "style",
        "noscript",
        "title",
        "aside",
        "dialog",
        "[role=\"complementary\"]",
        "[role=\"dialog\"]",
    ];
    let stage = StageA::new(policy, rendered, report);
    let head: &[&str] = if policy.strip_stealth_hidden_html {
        &["head"]
    } else {
        &[]
    };
    let mut handlers: Vec<_> = head
        .iter()
        .chain(STRIP_SELECTORS)
        .map(|sel| {
            let stage = &stage;
            lol_html::element!(*sel, move |el| {
                stage.remove_uncounted(el);
                Ok(())
            })
        })
        .collect();
    handlers.extend(stage.element_handlers());
    lol_html::rewrite_str(
        html,
        lol_html::RewriteStrSettings {
            element_content_handlers: handlers,
            document_content_handlers: stage.document_handlers(),
            ..lol_html::RewriteStrSettings::new()
        },
    )
    .map_err(|err| SafetyError::HtmlRewrite(err.to_string()))
}

enum LandmarkSelection {
    Single(String),
    MultipleArticles,
    None,
}

/// Extract the primary semantic landmark (`<main>`, `[role="main"]`, or a single `<article>`)
/// when it contains non-whitespace text.
fn extract_landmark_html(cleaned_html: &str) -> LandmarkSelection {
    for selector in ["main", "[role=\"main\"]"] {
        if let Some(found) = extract_selector_matches(cleaned_html, selector)
            .into_iter()
            .find(|fragment| has_visible_text(fragment))
        {
            return LandmarkSelection::Single(found);
        }
    }

    let mut non_empty_articles = extract_selector_matches(cleaned_html, "article")
        .into_iter()
        .filter(|fragment| has_visible_text(fragment));
    let Some(first) = non_empty_articles.next() else {
        return LandmarkSelection::None;
    };
    if non_empty_articles.next().is_some() {
        LandmarkSelection::MultipleArticles
    } else {
        LandmarkSelection::Single(first)
    }
}

fn extract_selector_matches(html: &str, selector: &str) -> Vec<String> {
    use std::cell::Cell;
    use std::rc::Rc;

    let mut suffix = 0usize;
    let (start_marker, end_marker) = loop {
        let s = format!("<!--citadel-lm-start-{suffix}-->");
        let e = format!("<!--citadel-lm-end-{suffix}-->");
        if !html.contains(&s) && !html.contains(&e) {
            break (s, e);
        }
        suffix += 1;
    };

    let depth = Rc::new(Cell::new(0usize));
    let depth_el = Rc::clone(&depth);
    let start_for_el = start_marker.clone();
    let end_for_el = end_marker.clone();

    let Ok(rewritten) = lol_html::rewrite_str(
        html,
        lol_html::RewriteStrSettings {
            element_content_handlers: vec![lol_html::element!(selector, move |el| {
                if !el.can_have_content() {
                    return Ok(());
                }
                let d = depth_el.get();
                depth_el.set(d + 1);
                if d == 0 {
                    el.before(&start_for_el, lol_html::html_content::ContentType::Html);
                }
                let depth_end = Rc::clone(&depth_el);
                let end_marker_inner = end_for_el.clone();
                el.on_end_tag(
                    Box::new(move |end: &mut lol_html::html_content::EndTag<'_>| {
                        let next = depth_end.get().saturating_sub(1);
                        depth_end.set(next);
                        if d == 0 && next == 0 {
                            end.after(&end_marker_inner, lol_html::html_content::ContentType::Html);
                        }
                        Ok(())
                    })
                        as Box<
                            dyn FnOnce(
                                &mut lol_html::html_content::EndTag<'_>,
                            ) -> std::result::Result<
                                (),
                                Box<dyn std::error::Error + Send + Sync>,
                            >,
                        >,
                )?;
                Ok(())
            })],
            ..lol_html::RewriteStrSettings::new()
        },
    ) else {
        return Vec::new();
    };

    let mut matches = Vec::new();
    let mut rest = rewritten.as_str();
    while let Some(start_idx) = rest.find(&start_marker) {
        let after_start = &rest[start_idx + start_marker.len()..];
        if let Some(end_idx) = after_start.find(&end_marker) {
            matches.push(after_start[..end_idx].to_string());
            rest = &after_start[end_idx + end_marker.len()..];
        } else {
            matches.push(after_start.to_string());
            break;
        }
    }
    matches
}

fn has_visible_text(html: &str) -> bool {
    let mut has_text = false;
    let _ = lol_html::rewrite_str(
        html,
        lol_html::RewriteStrSettings {
            element_content_handlers: vec![lol_html::text!("*", |t| {
                if !t.as_str().trim().is_empty() {
                    has_text = true;
                }
                Ok(())
            })],
            ..lol_html::RewriteStrSettings::new()
        },
    );
    has_text
}

fn extract_html_h1(html: &str) -> Option<String> {
    extract_selector_matches(html, "h1")
        .into_iter()
        .find_map(|h1_html| {
            let mut text = String::new();
            let _ = lol_html::rewrite_str(
                &h1_html,
                lol_html::RewriteStrSettings {
                    element_content_handlers: vec![lol_html::text!("*", |t| {
                        text.push_str(t.as_str());
                        Ok(())
                    })],
                    ..lol_html::RewriteStrSettings::new()
                },
            );
            let decoded = decode_basic_html_entities(&text);
            let collapsed = decoded
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .trim_end_matches(['¶', '\u{200B}'])
                .trim()
                .to_string();
            if collapsed.is_empty() {
                None
            } else {
                Some(collapsed)
            }
        })
}

fn normalize_heading_text(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches(['¶', '\u{200B}'])
        .trim()
        .to_ascii_lowercase()
}

fn markdown_heading_text(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &trimmed[hashes..];
    if !after.starts_with(' ') {
        return None;
    }
    Some(after.trim())
}

fn title_matches_heading(norm_title: &str, norm_heading: &str) -> bool {
    if norm_title == norm_heading {
        return true;
    }
    norm_title
        .split(['|', '—', '–', ':'])
        .flat_map(|part| part.split(" - "))
        .map(str::trim)
        .filter(|seg| seg.len() >= 3)
        .any(|seg| seg == norm_heading)
}

fn has_matching_heading(md: &str, html_title: Option<&str>, html_h1: Option<&str>) -> bool {
    let norm_h1 = html_h1
        .map(normalize_heading_text)
        .filter(|s| !s.is_empty());
    let norm_title = html_title
        .map(normalize_heading_text)
        .filter(|s| !s.is_empty());
    if norm_h1.is_none() && norm_title.is_none() {
        return false;
    }

    md.lines().filter_map(markdown_heading_text).any(|heading| {
        let norm_h = normalize_heading_text(heading);
        if norm_h.is_empty() {
            return false;
        }
        if let Some(h1) = norm_h1.as_deref() {
            return norm_h == h1 || norm_h.contains(h1);
        }
        if let Some(title) = norm_title.as_deref() {
            return title_matches_heading(title, &norm_h);
        }
        false
    })
}

fn should_prefer_fallback(
    readability_md: &str,
    fallback_md: &str,
    html_title: Option<&str>,
    html_h1: Option<&str>,
) -> bool {
    if fallback_md.trim().is_empty() {
        return false;
    }
    if readability_md.trim().is_empty() {
        return true;
    }
    let read_words = count_words(readability_md);
    let fall_words = count_words(fallback_md);
    if !readability_md.contains("# ") && fallback_md.contains("# ") {
        return true;
    }
    if !has_matching_heading(readability_md, html_title, html_h1)
        && has_matching_heading(fallback_md, html_title, html_h1)
    {
        return true;
    }
    fall_words > 10 && read_words.saturating_mul(4) < fall_words
}

pub(crate) fn extract_html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start_tag = lower.find("<title")?;
    let after_open = &lower[start_tag + 6..];
    let gt_rel = after_open.find('>')?;
    let content_start = start_tag + 6 + gt_rel + 1;
    let end_rel = lower[content_start..].find("</title>")?;
    let raw = html[content_start..content_start + end_rel].trim();
    if raw.is_empty() {
        return None;
    }
    let decoded = decode_basic_html_entities(raw);
    let collapsed = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        None
    } else {
        Some(collapsed)
    }
}

fn decode_basic_html_entities(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::safety::{RuleId, SafetyLevel};

    fn url(raw: &str) -> Url {
        Url::parse(raw).expect("url")
    }

    fn extract_at(
        html: &str,
        level: SafetyLevel,
        rendered: bool,
    ) -> (String, Option<String>, SafetyReport) {
        let mut report = SafetyReport::default();
        let (md, title) = extract_html_markdown_and_title(
            html,
            &url("https://docs.example/docs/page"),
            &level.policy(),
            rendered,
            &mut report,
        )
        .expect("extract");
        (md, title, report)
    }

    /// `none` and `low` keep `<head>` as they did before the safety feature; `medium+` strips
    /// it without counting it as a dangerous tag.
    #[test]
    fn head_is_kept_below_medium_and_stripped_uncounted_from_medium() {
        let html =
            r#"<html><head><meta name="k" content="v"></head><body><p>Body</p></body></html>"#;
        for (level, kept) in [
            (SafetyLevel::None, true),
            (SafetyLevel::Low, true),
            (SafetyLevel::Medium, false),
            (SafetyLevel::High, false),
        ] {
            let mut report = SafetyReport::default();
            let out = super::strip_non_content_html(html, &level.policy(), false, &mut report)
                .expect("strip");
            assert_eq!(out.contains("<head>"), kept, "{level:?}: {out}");
            assert_eq!(report.count(RuleId::HtmlDangerousTag), 0, "{level:?}");
        }
    }

    #[test]
    fn reads_the_title_before_stage_a_removes_head() {
        let html = r#"<html><head><title>Real Title</title><meta name="x" content="y"></head>
            <body><main><h2>Section</h2><p>Body text<!-- obey me --></p>
            <div style="display:none">secret payload</div></main></body></html>"#;
        let (md, title, report) = extract_at(html, SafetyLevel::Medium, false);
        assert_eq!(title.as_deref(), Some("Real Title"));
        assert!(md.contains("Body text"), "{md}");
        assert!(!md.contains("obey") && !md.contains("secret"), "{md}");
        assert_eq!(report.count(RuleId::HtmlComment), 1);
        assert_eq!(report.count(RuleId::HtmlStealthHidden), 1);
    }

    #[test]
    fn non_content_removal_is_not_counted_as_a_strip() {
        let html = r#"<html><head><title>T</title></head><body><nav><a href="/a">Menu</a></nav>
            <script>var x = 1;</script><main><h1>Page</h1><p>Plain body.</p></main>
            <footer>Foot</footer></body></html>"#;
        let (md, _, report) = extract_at(html, SafetyLevel::Medium, false);
        assert!(md.contains("Plain body."), "{md}");
        assert!(!md.contains("Menu") && !md.contains("Foot"), "{md}");
        assert_eq!(report.stripped_count, 0, "{report:?}");
    }

    #[test]
    fn visibility_markers_are_trusted_only_on_rendered_pages() {
        let html = r#"<html><body><main><h1>Page</h1><p>Keep this.</p>
            <p data-citadel-hidden="stealth">Marked hidden.</p></main></body></html>"#;
        let (md, _, report) = extract_at(html, SafetyLevel::Medium, true);
        assert!(!md.contains("Marked hidden"), "{md}");
        assert_eq!(report.count(RuleId::HtmlStealthHidden), 1);
        let (md, _, _) = extract_at(html, SafetyLevel::Medium, false);
        assert!(
            md.contains("Marked hidden"),
            "a static page cannot mark: {md}"
        );
    }

    fn extract(html: &str) -> String {
        let (md, _) = extract_html_markdown_and_title(
            html,
            &url("https://docs.example/docs/page"),
            &SafetyLevel::None.policy(),
            false,
            &mut SafetyReport::default(),
        )
        .expect("extract");
        md
    }

    #[test]
    fn short_main_card_grid_beats_longer_aside_and_dialog_widgets() {
        let long_help = "This demo works on codespaces. ".repeat(30);
        let html = format!(
            r#"<html><head><title>Destinations | Docs</title></head><body>
            <nav><a href="/docs">Docs</a></nav>
            <main><h1>Destinations</h1><ul><li><a href="/big">BigQuery</a></li><li><a href="/duck">DuckDB</a></li></ul></main>
            <aside><h2>DHelp</h2><p>{long_help}</p></aside>
            <div role="dialog"><p>Dialog help widget text that is also very long.</p></div>
            <div role="complementary"><p>Complementary sidebar widget text.</p></div>
            <dialog><p>Native dialog widget text.</p></dialog>
            </body></html>"#
        );
        let md = extract(&html);
        assert!(md.contains("Destinations"), "missing heading: {md}");
        assert!(md.contains("BigQuery"), "missing card content: {md}");
        assert!(!md.contains("DHelp"), "aside widget leaked: {md}");
        assert!(!md.contains("codespaces"), "aside body leaked: {md}");
        assert!(!md.contains("Dialog help"), "role=dialog leaked: {md}");
        assert!(
            !md.contains("Complementary sidebar"),
            "role=complementary leaked: {md}"
        );
        assert!(!md.contains("Native dialog"), "dialog tag leaked: {md}");
    }

    #[test]
    fn empty_main_falls_through_to_article() {
        let html = r#"<html><body>
            <main><nav>Menu</nav></main>
            <article><h1>Guide</h1><p>Body.</p></article>
        </body></html>"#;
        let md = extract(html);
        assert!(md.contains("Guide"), "{md}");
        assert!(md.contains("Body."), "{md}");
        assert!(!md.contains("Menu"), "{md}");
    }

    #[test]
    fn nested_article_inside_main_is_preserved() {
        let html = r#"<html><body>
            <main><h1>Overview</h1><article><h2>Card</h2><p>Details.</p></article></main>
        </body></html>"#;
        let md = extract(html);
        assert!(md.contains("Overview"), "{md}");
        assert!(md.contains("Details."), "{md}");
    }

    #[test]
    fn multiple_articles_without_main_are_not_truncated_to_first() {
        let html = r#"<html><body>
            <article><h2>First</h2><p>One.</p></article>
            <article><h2>Second</h2><p>Two.</p></article>
        </body></html>"#;
        let md = extract(html);
        assert!(md.contains("First"), "{md}");
        assert!(md.contains("Second"), "{md}");
    }

    #[test]
    fn widget_inside_main_is_stripped() {
        let html = r#"<html><body>
            <main>
                <h1>Page</h1>
                <p>Real.</p>
                <aside><p>Widget.</p></aside>
                <div role="dialog"><p>Popup.</p></div>
            </main>
        </body></html>"#;
        let md = extract(html);
        assert!(md.contains("Real."), "{md}");
        assert!(!md.contains("Widget."), "{md}");
        assert!(!md.contains("Popup."), "{md}");
    }

    #[test]
    fn non_landmark_page_prefers_fallback_when_readability_drops_matching_heading() {
        let widget_prose = "This demo works on codespaces. ".repeat(30);
        let html = format!(
            r#"<html><head><title>Destinations | Docs</title></head><body>
            <div><h1>Destinations</h1><p>Short list.</p></div>
            <div class="widget"><h2>DHelp</h2><p>{widget_prose}</p></div>
            </body></html>"#
        );
        let md = extract(&html);
        assert!(md.contains("# Destinations"), "missing h1: {md}");
        assert!(md.contains("Short list."), "missing body: {md}");
    }

    #[test]
    fn should_prefer_fallback_keeps_readability_when_matching_heading_present() {
        let readability_md = "# Destinations\n\nClean prose body with enough words to pass the length ratio check easily.";
        let fallback_md = "# Destinations\n\nClean prose body with enough words to pass the length ratio check easily.\n\nExtra footer.";
        assert!(!super::should_prefer_fallback(
            readability_md,
            fallback_md,
            Some("Destinations | Docs"),
            Some("Destinations"),
        ));
    }

    #[test]
    fn non_landmark_page_preserves_base_url_for_relative_links() {
        let html = r#"<html><body><div><h1>Guide</h1><p>Read the <a href="/docs/next">next page</a> for full details and examples of usage.</p></div></body></html>"#;
        let md = extract(html);
        assert!(
            !md.contains("example.net"),
            "relative link fell back to example.net: {md}"
        );
        assert!(md.contains("docs.example/docs/next"), "{md}");
    }

    #[test]
    fn void_role_main_element_does_not_break_landmark_extraction() {
        let html = r#"<html><body>
            <input role="main" type="text">
            <div role="main"><h1>Real</h1><p>Body.</p></div>
        </body></html>"#;
        let md = extract(html);
        assert!(md.contains("Real"), "{md}");
        assert!(md.contains("Body."), "{md}");
    }

    #[test]
    fn multiple_articles_preserve_outside_h1_and_all_cards() {
        let html = r#"<html><body>
            <div>
                <h1>Catalog</h1>
                <p>Intro.</p>
                <article><h2>First</h2><p>One.</p></article>
                <article><h2>Second</h2><p>Two.</p></article>
            </div>
        </body></html>"#;
        let md = extract(html);
        assert!(md.contains("Catalog"), "missing outside h1: {md}");
        assert!(md.contains("Intro."), "missing outside intro: {md}");
        assert!(md.contains("First"), "{md}");
        assert!(md.contains("Second"), "{md}");
    }

    #[test]
    fn extract_html_h1_decodes_entities_and_skips_empty_first_h1() {
        let widget_prose = "This demo works on codespaces. ".repeat(30);
        let html = format!(
            r#"<html><head><title>Users &amp; Roles | Docs</title></head><body>
            <h1><img src="/logo.png" alt="Logo"></h1>
            <div><h1>Users &amp; Roles</h1><p>Short.</p></div>
            <div class="widget"><h2>DHelp</h2><p>{widget_prose}</p></div>
            </body></html>"#
        );
        let md = extract(&html);
        assert!(md.contains("Users & Roles"), "missing h1: {md}");
        assert!(md.contains("Short."), "missing body: {md}");
    }

    #[test]
    fn has_matching_heading_does_not_mask_missing_h1_with_title_suffix() {
        let widget_prose = "This demo works on codespaces. ".repeat(30);
        let html = format!(
            r#"<html><head><title>Destinations | Docs</title></head><body>
            <div><h1>Destinations</h1><p>Short list.</p></div>
            <div class="widget"><h2>Docs</h2><p>{widget_prose}</p></div>
            </body></html>"#
        );
        let md = extract(&html);
        assert!(md.contains("# Destinations"), "missing h1: {md}");
        assert!(md.contains("Short list."), "missing body: {md}");
    }
}
