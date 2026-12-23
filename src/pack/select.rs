//! Which Sections go into a pack: the best-ranked matches that fit the word budget.

use std::collections::HashSet;

use rusqlite::{params, Connection};

use super::counted;
use super::format::{PackSection, HEADER_PREFIX, NOTICE};
use crate::cli::escape::format_terminal_escaped;
use crate::config::VaultConfig;
use crate::error::{Result, VaultError};
use crate::ingest::{fts_phrases, read_vault, sha256_hex};

/// Most ranked matches looked at for one pack.
const MAX_CANDIDATES: u32 = 200;

/// Most words of search terms. FTS5 works through them inside one step, where the read
/// deadline cannot stop it, and a manifest may hold millions.
const MAX_TERM_WORDS: usize = 256;

/// Sections with text, of active Pages, matching every term, best first, while they fit
/// `max_words`.
/// `sources` limits the Sources; empty means every Source.
pub fn select_sections(
    config: &VaultConfig,
    terms: &str,
    sources: &[String],
    max_words: u64,
) -> Result<Vec<PackSection>> {
    // FTS5 reads a NUL as the end of its query, which would leave a phrase unterminated.
    let terms = terms.replace('\0', " ");
    if terms.trim().is_empty() {
        return Err(VaultError::Validation(
            "the search terms are empty".to_string(),
        ));
    }
    if terms.split_whitespace().nth(MAX_TERM_WORDS).is_some() {
        return Err(VaultError::Validation(format!(
            "the search terms are too long: at most {MAX_TERM_WORDS} words"
        )));
    }
    if max_words == 0 {
        return Err(VaultError::Validation(
            "the word budget must be at least 1".to_string(),
        ));
    }
    let candidates = read_vault(
        config,
        || {
            Err(VaultError::NotFound(format!(
                "no vault at {}",
                config.data_dir.display()
            )))
        },
        |conn| ranked_candidates(conn, &terms, sources),
    )?;
    fit_to_budget(candidates, max_words)
}

fn ranked_candidates(
    conn: &Connection,
    terms: &str,
    sources: &[String],
) -> Result<Vec<PackSection>> {
    for name in sources {
        let known = conn
            .prepare("SELECT 1 FROM sources WHERE name = ?1")?
            .exists([name])?;
        if !known {
            return Err(VaultError::NotFound(format!(
                "source '{}' not found",
                format_terminal_escaped(name)
            )));
        }
    }
    let filter = if sources.is_empty() {
        None
    } else {
        Some(serde_json::Value::from(sources.to_vec()).to_string())
    };
    // A Page that is itself a pack would feed every refresh its own earlier text. Its
    // manifest is an HTML comment, which most safety levels strip, so the notice under it
    // counts too.
    // MATERIALIZED runs the MATCH once, as in the Page search of `ingest::read`.
    let mut stmt = conn.prepare(
        "WITH m AS MATERIALIZED (
             SELECT rowid AS section_id, bm25(sections_fts) AS rank
             FROM sections_fts WHERE sections_fts MATCH ?1
         )
         SELECT s.name, p.uri, sec.heading_path, sec.ordinal, p.last_changed_at,
                sec.content_md, sec.word_count
         FROM m
         JOIN sections sec ON sec.id = m.section_id
         JOIN pages p ON p.id = sec.page_id
         JOIN sources s ON s.id = p.source_id
         WHERE p.status = 'active' AND sec.word_count > 0
           AND instr(ltrim(p.content_md, char(9, 10, 13, 32)), ?4) != 1
           AND instr(ltrim(p.content_md, char(9, 10, 13, 32)), ?5) != 1
           AND (?2 IS NULL OR s.name IN (SELECT value FROM json_each(?2)))
         ORDER BY m.rank, s.name, p.uri, sec.ordinal
         LIMIT ?3",
    )?;
    let rows = stmt
        .query_map(
            params![
                fts_phrases(terms),
                filter,
                MAX_CANDIDATES,
                HEADER_PREFIX,
                NOTICE
            ],
            |row| {
                Ok(PackSection {
                    source: row.get(0)?,
                    uri: row.get(1)?,
                    heading_path: row.get(2)?,
                    ordinal: row.get::<_, i64>(3)?.max(0).unsigned_abs(),
                    last_changed_at: row.get(4)?,
                    content_md: row.get(5)?,
                    word_count: row.get::<_, i64>(6)?.max(0).unsigned_abs(),
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Take the candidates in rank order: one whose text was already taken, or that does not
/// fit what is left of the budget, is passed over for the next.
fn fit_to_budget(candidates: Vec<PackSection>, max_words: u64) -> Result<Vec<PackSection>> {
    if candidates.is_empty() {
        return Err(VaultError::NotFound(
            "no Section with text, on an active Page, matches every term".to_string(),
        ));
    }
    let mut left = max_words;
    let mut texts = HashSet::new();
    let mut taken = Vec::new();
    for section in candidates {
        let text = sha256_hex(&section.content_md);
        if section.word_count > left || texts.contains(&text) {
            continue;
        }
        left -= section.word_count;
        texts.insert(text);
        taken.push(section);
    }
    if taken.is_empty() {
        return Err(VaultError::NotFound(format!(
            "no matching Section fits in {}; raise --max-words",
            counted(max_words, "word")
        )));
    }
    Ok(taken)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::testing::Vault;

    fn places(sections: &[PackSection]) -> Vec<String> {
        sections
            .iter()
            .map(|s| format!("{}/{}#{}", s.source, s.uri, s.heading_path))
            .collect()
    }

    fn pick(vault: &Vault, terms: &str, sources: &[&str], max_words: u64) -> Result<Vec<String>> {
        let sources: Vec<String> = sources.iter().map(|s| (*s).to_string()).collect();
        select_sections(&vault.config(), terms, &sources, max_words).map(|s| places(&s))
    }

    #[test]
    fn matches_every_term_ranked_with_ties_by_source_uri_and_ordinal() {
        let vault = Vault::new();
        // Equal length and equal hits, so only the tie order tells them apart.
        vault.source("zeta", &[("a.md", "# A\n\nalpha beta one\n")]);
        vault.source(
            "acme",
            &[
                ("b.md", "# B\n\nalpha beta two\n\n# C\n\nalpha beta six\n"),
                ("a.md", "# A\n\nalpha beta ten\n"),
                ("half.md", "# Half\n\nalpha only here\n"),
                ("best.md", "# Alpha beta\n\nalpha beta alpha beta\n"),
            ],
        );
        assert_eq!(
            pick(&vault, "alpha beta", &[], 100).expect("select"),
            [
                "acme/best.md#Alpha beta",
                "acme/a.md#A",
                "acme/b.md#B",
                "acme/b.md#C",
                "zeta/a.md#A",
            ]
        );
    }

    /// Files are synced one at a time, so the order rows were stored in is not the tie order.
    #[test]
    fn ties_do_not_follow_the_order_of_storage() {
        let vault = Vault::new();
        vault.source("docs", &[("b.md", "# B\n\nalpha one\n")]);
        vault.write("docs", "a.md", "# A\n\nalpha two\n\n# A\n\nalpha six\n");
        vault.run(&["sync", "docs"]).1.expect("sync");
        vault.sql("UPDATE sections SET ordinal = 1 - ordinal WHERE heading = 'A'");
        let found = select_sections(&vault.config(), "alpha", &[], 100).expect("select");
        let order: Vec<(&str, u64)> = found.iter().map(|s| (s.uri.as_str(), s.ordinal)).collect();
        assert_eq!(order, [("a.md", 0), ("a.md", 1), ("b.md", 0)]);
    }

    #[test]
    fn terms_are_literal_and_a_trailing_star_is_a_prefix() {
        let vault = Vault::new();
        vault.source("docs", &[("a.md", "# A\n\nincremental \"models\" OR\n")]);
        assert_eq!(pick(&vault, "increm*", &[], 100).expect("prefix").len(), 1);
        for literal in ["\"models\" OR", "models\0OR"] {
            assert_eq!(pick(&vault, literal, &[], 100).expect(literal).len(), 1);
        }
        for none in ["increm", "models NOT", "content_md:models"] {
            let err = pick(&vault, none, &[], 100).expect_err(none).to_string();
            assert!(err.contains("no Section"), "{none}: {err}");
        }
        for empty in ["", "  \t"] {
            let err = pick(&vault, empty, &[], 100)
                .expect_err("empty")
                .to_string();
            assert!(err.contains("empty"), "{err}");
        }
    }

    #[test]
    fn terms_are_at_most_256_words() {
        let vault = Vault::new();
        vault.source("docs", &[("a.md", "# A\n\nword\n")]);
        let most = "word ".repeat(256);
        assert_eq!(pick(&vault, &most, &[], 100).expect("256").len(), 1);
        let err = pick(&vault, &format!("{most}word"), &[], 100)
            .expect_err("257")
            .to_string();
        assert!(err.contains("at most 256 words"), "{err}");
    }

    #[test]
    fn source_filter_limits_and_refuses_unknown_names() {
        let vault = Vault::new();
        vault.source("one", &[("a.md", "# A\n\nshared first\n")]);
        vault.source("two", &[("a.md", "# A\n\nshared second\n")]);
        assert_eq!(
            pick(&vault, "shared", &["two"], 100).expect("two"),
            ["two/a.md#A"]
        );
        assert_eq!(
            pick(&vault, "shared", &["two", "one"], 100)
                .expect("both")
                .len(),
            2
        );
        let err = pick(&vault, "shared", &["one", "no\u{1b}"], 100)
            .expect_err("unknown")
            .to_string();
        assert!(err.contains("source 'no\\x1b' not found"), "{err}");
    }

    #[test]
    fn skips_inactive_pages_and_repeated_text() {
        let vault = Vault::new();
        vault.source(
            "docs",
            &[
                ("a.md", "# A\n\nshared text\n"),
                ("copy.md", "# Copy\n\nshared text\n"),
                ("gone.md", "# Gone\n\nshared gone\n"),
                ("bad.md", "# Bad\n\nshared bad\n"),
            ],
        );
        vault.sql("UPDATE pages SET status = 'stale' WHERE uri = 'gone.md'");
        vault.sql("UPDATE pages SET status = 'error' WHERE uri = 'bad.md'");
        assert_eq!(
            pick(&vault, "shared", &[], 100).expect("select"),
            ["docs/a.md#A"]
        );
    }

    #[test]
    fn a_section_that_does_not_fit_is_skipped_and_the_next_tried() {
        let vault = Vault::new();
        vault.source(
            "docs",
            &[
                ("a.md", "# A\n\ntoken token token\n"),
                ("b.md", "# B\n\ntoken token b c d e f g h i j k\n"),
                ("c.md", "# C\n\ntoken c\n"),
            ],
        );
        // Ranked a, c, b.
        assert_eq!(
            pick(&vault, "token", &[], 100).expect("all"),
            ["docs/a.md#A", "docs/c.md#C", "docs/b.md#B"]
        );
        assert_eq!(
            pick(&vault, "token", &[], 2).expect("two"),
            ["docs/c.md#C"],
            "the best match does not fit; the next one does"
        );
        let err = pick(&vault, "token", &[], 1).expect_err("one").to_string();
        assert!(err.contains("fits in 1 word;"), "{err}");
        let err = pick(&vault, "token", &[], 0).expect_err("zero").to_string();
        assert!(err.contains("at least 1"), "{err}");
    }

    #[test]
    fn looks_at_no_more_than_200_candidates() {
        let vault = Vault::new();
        let body: String = (0..205)
            .map(|i| format!("# H{i}\n\nword n{i}\n\n"))
            .collect();
        vault.source("docs", &[("a.md", body.as_str())]);
        assert_eq!(pick(&vault, "word", &[], 10_000).expect("all").len(), 200);
    }

    #[test]
    fn sections_without_text_are_never_candidates() {
        let vault = Vault::new();
        vault.source("docs", &[("a.md", "# Snapshots\n\n## One\n\na b c d e\n")]);
        assert_eq!(
            pick(&vault, "snapshots", &[], 100).expect("select"),
            ["docs/a.md#Snapshots > One"]
        );
        let err = pick(&vault, "snapshots", &[], 2)
            .expect_err("nothing fits")
            .to_string();
        assert!(err.contains("fits in 2 words"), "{err}");
        let err = pick(&vault, "snapshots", &[], 1)
            .expect_err("nothing fits")
            .to_string();
        assert!(err.contains("fits in 1 word;"), "{err}");

        vault.source("bare", &[("h.md", "# Heading only\n")]);
        let err = pick(&vault, "heading", &[], 100)
            .expect_err("no text")
            .to_string();
        assert!(err.contains("no Section"), "{err}");
    }

    #[test]
    fn a_missing_vault_is_an_error_and_is_not_created() {
        let vault = Vault::new();
        let err = pick(&vault, "word", &[], 10)
            .expect_err("absent")
            .to_string();
        assert!(err.contains("no vault"), "{err}");
        assert!(!vault.config().db_path().exists());
    }
}
