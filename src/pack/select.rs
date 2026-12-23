//! Which Sections go into a pack: the best-ranked matches that fit the word budget.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, params};

use super::counted;
use super::format::{HEADER_PREFIX, NOTICE, PackSection};
use crate::config::VaultConfig;
use crate::error::{Result, VaultError};
use crate::escape::format_terminal_escaped;
use crate::ingest::{fts_phrases, read_vault, sha256_hex};

/// Most ranked matches looked at for one pack.
const MAX_CANDIDATES: usize = 200;

/// Most words of search terms, as the index's tokenizer splits them. FTS5 works through
/// them inside one step, where the read deadline cannot stop it, and a manifest may hold
/// millions.
const MAX_TERM_WORDS: i64 = 64;

/// Most bytes of search terms. It bounds what the word count does not, the length of one
/// word, and the text that is tokenized to count them.
const MAX_TERM_BYTES: usize = 4096;

/// The tokenizer of `sections_fts` in `schema.sql`.
const TOKENIZER: &str = "porter unicode61";

/// How many words FTS5 reads in `terms`. It is asked itself, since no rule on `char`
/// agrees with its tables.
fn count_tokens(terms: &str) -> Result<i64> {
    let scratch = Connection::open_in_memory()?;
    scratch.execute_batch(&format!(
        "CREATE VIRTUAL TABLE terms USING fts5(text, tokenize='{TOKENIZER}');
         CREATE VIRTUAL TABLE tokens USING fts5vocab(terms, 'instance');"
    ))?;
    scratch.execute("INSERT INTO terms VALUES (?1)", [terms])?;
    Ok(scratch.query_row("SELECT COUNT(*) FROM tokens", [], |row| row.get(0))?)
}

/// Sections with text, of active Pages, matching every term, best first, while they fit
/// `max_words`.
/// `sources` limits the Sources; empty means every Source.
pub fn select_sections(
    config: &VaultConfig,
    terms: &str,
    sources: &[String],
    max_words: u64,
    budget: &str,
) -> Result<Vec<PackSection>> {
    // FTS5 reads a NUL as the end of its query, which would leave a phrase unterminated.
    let terms = terms.replace('\0', " ");
    if terms.trim().is_empty() {
        return Err(VaultError::Validation(
            "the search terms are empty".to_string(),
        ));
    }
    if terms.len() > MAX_TERM_BYTES {
        return Err(VaultError::Validation(format!(
            "the search terms are too long: at most {} KiB",
            MAX_TERM_BYTES / 1024
        )));
    }
    if count_tokens(&terms)? > MAX_TERM_WORDS {
        return Err(VaultError::Validation(format!(
            "the search terms are too long: at most {MAX_TERM_WORDS} words"
        )));
    }
    // FTS5 drops an empty phrase, so a term it reads nothing in would match everything.
    for term in terms.split_whitespace() {
        if count_tokens(term)? == 0 {
            return Err(VaultError::Validation(format!(
                "the search term '{}' holds nothing the index can search for",
                format_terminal_escaped(term)
            )));
        }
    }
    if max_words == 0 {
        return Err(VaultError::Validation(format!(
            "the word budget must be at least 1; raise {budget}"
        )));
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
    fit_to_budget(candidates, max_words, budget)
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
    // MATERIALIZED runs the MATCH once, as in the Page search of `ingest::read`. Of a
    // Page, only columns stored before `content_md` are read here: reaching a later one
    // walks the whole text, once per matching Section.
    let mut ranked = conn.prepare(
        "WITH m AS MATERIALIZED (
             SELECT rowid AS section_id, bm25(sections_fts) AS rank
             FROM sections_fts WHERE sections_fts MATCH ?1
         )
         SELECT sec.id, sec.page_id, s.name, p.uri
         FROM m
         JOIN sections sec ON sec.id = m.section_id
         JOIN pages p ON p.id = sec.page_id
         JOIN sources s ON s.id = p.source_id
         WHERE sec.word_count > 0
           AND (?2 IS NULL OR sec.source_id IN
                (SELECT id FROM sources WHERE name IN (SELECT value FROM json_each(?2))))
         ORDER BY m.rank, s.name, p.uri, sec.ordinal",
    )?;
    // Read once per Page, however many of its Sections match.
    let mut page = conn.prepare(
        "SELECT last_changed_at, substr(content_md, 1, ?2) FROM pages
         WHERE id = ?1 AND status = 'active'",
    )?;
    let mut section = conn.prepare(
        "SELECT heading_path, ordinal, content_md, word_count FROM sections WHERE id = ?1",
    )?;
    let marker_len = HEADER_PREFIX.len().max(NOTICE.len()) as i64;
    // By Page id: its `last_changed_at`, or nothing when no Section of it may be packed.
    let mut pages: HashMap<i64, Option<String>> = HashMap::new();
    let mut candidates = Vec::new();
    let mut rows = ranked.query(params![fts_phrases(terms), filter])?;
    while candidates.len() < MAX_CANDIDATES {
        let Some(row) = rows.next()? else { break };
        #[cfg(test)]
        super::testing::reached("candidate");
        let (section_id, page_id): (i64, i64) = (row.get(0)?, row.get(1)?);
        let changed = match pages.entry(page_id) {
            Entry::Occupied(found) => found.into_mut(),
            Entry::Vacant(slot) => {
                let found = page
                    .query_row(params![page_id, marker_len], |page| {
                        Ok((page.get::<_, String>(0)?, page.get::<_, String>(1)?))
                    })
                    .optional()?;
                // A Page that is itself a pack would feed every refresh its own earlier
                // text. Its manifest is an HTML comment, which most safety levels strip,
                // so the notice under it counts too.
                slot.insert(found.and_then(|(changed, start)| {
                    let is_pack = start.starts_with(HEADER_PREFIX) || start.starts_with(NOTICE);
                    (!is_pack).then_some(changed)
                }))
            }
        };
        let Some(last_changed_at) = changed.clone() else {
            continue;
        };
        let (source, uri): (String, String) = (row.get(2)?, row.get(3)?);
        candidates.push(section.query_row([section_id], |found| {
            Ok(PackSection {
                source,
                uri,
                heading_path: found.get(0)?,
                ordinal: found.get::<_, i64>(1)?.unsigned_abs(),
                last_changed_at,
                content_md: found.get(2)?,
                word_count: found.get::<_, i64>(3)?.unsigned_abs(),
            })
        })?);
    }
    Ok(candidates)
}

/// Take the candidates in rank order: one whose text was already taken, or that does not
/// fit what is left of the budget, is passed over for the next.
fn fit_to_budget(
    candidates: Vec<PackSection>,
    max_words: u64,
    budget: &str,
) -> Result<Vec<PackSection>> {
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
            "no matching Section fits in {}; raise {budget}",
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
        select_sections(&vault.config(), terms, &sources, max_words, "--max-words")
            .map(|s| places(&s))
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
        let found =
            select_sections(&vault.config(), "alpha", &[], 100, "--max-words").expect("select");
        let order: Vec<(&str, u64)> = found.iter().map(|s| (s.uri.as_str(), s.ordinal)).collect();
        assert_eq!(order, [("a.md", 0), ("a.md", 1), ("b.md", 0)]);
    }

    #[test]
    fn terms_are_literal_and_a_trailing_star_is_a_prefix() {
        let vault = Vault::new();
        vault.source("docs", &[("a.md", "# A\n\nincremental \"models\" OR\n")]);
        assert_eq!(pick(&vault, "increm*", &[], 100).expect("prefix").len(), 1);
        // A term is one phrase: its tokens must be neighbours.
        for literal in ["\"models\" OR", "models\0OR", "incremental.models"] {
            assert_eq!(pick(&vault, literal, &[], 100).expect(literal).len(), 1);
        }
        for none in [
            "increm",
            "models NOT",
            "content_md:models",
            "incremental.OR",
        ] {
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
    fn terms_are_at_most_64_words() {
        let vault = Vault::new();
        vault.source("docs", &[("a.md", "# A\n\nword a\n")]);
        let most = "word ".repeat(64);
        assert_eq!(pick(&vault, &most, &[], 100).expect("64").len(), 1);
        // Words are what FTS5 counts, so punctuation joins nothing.
        for long in [format!("{most}word"), "a.".repeat(65), "a-".repeat(65)] {
            let err = pick(&vault, &long, &[], 100).expect_err("65").to_string();
            assert!(err.contains("at most 64 words"), "{err}");
        }
    }

    /// `is_alphanumeric` is true of these; FTS5 splits on them.
    #[test]
    fn words_are_what_the_index_tokenizer_splits_off() {
        let vault = Vault::new();
        vault.source("docs", &[("a.md", "# A\n\nzebra\n")]);
        for long in ["a\u{24b6}".repeat(1000) + "zebra", "a\u{93e}".repeat(65)] {
            let err = pick(&vault, &long, &[], 100).expect_err("long").to_string();
            assert!(err.contains("at most 64 words"), "{err}");
        }
        // Terms of ordinary length in any script are searched for, not refused.
        for terms in [
            "डेटा मॉडल को क्रमिक रूप से अद्यतन करना",
            "การปรับปรุงข้อมูลแบบเพิ่มส่วน",
            "modèle incrémental mis à jour élève naïve",
            "增量模型 数据更新 インクリメンタル 모델",
        ] {
            let err = pick(&vault, terms, &[], 100)
                .expect_err("no match")
                .to_string();
            assert!(err.contains("no Section"), "{terms}: {err}");
        }
    }

    /// Every character once between two letters, against the index the vault searches.
    #[test]
    fn the_word_count_is_the_index_tokenizers_for_every_character() {
        let index = Connection::open_in_memory().expect("db");
        index
            .execute_batch(include_str!("../db/schema.sql"))
            .expect("schema");
        index
            .execute_batch("CREATE VIRTUAL TABLE tokens USING fts5vocab(sections_fts, 'instance')")
            .expect("vocab");
        let all: Vec<char> = ('\u{1}'..=char::MAX).collect();
        for chunk in all.chunks(256) {
            let text: String = chunk.iter().map(|c| format!("a{c}a ")).collect();
            index
                .execute(
                    "INSERT INTO sections_fts(sections_fts) VALUES ('delete-all')",
                    [],
                )
                .expect("clear");
            index
                .execute(
                    "INSERT INTO sections_fts(rowid, heading_path, content_md) VALUES (1, '', ?1)",
                    [&text],
                )
                .expect("index");
            let indexed: i64 = index
                .query_row("SELECT COUNT(*) FROM tokens", [], |row| row.get(0))
                .expect("count");
            assert_eq!(
                count_tokens(&text).expect("tokens"),
                indexed,
                "from U+{:04X}",
                u32::from(chunk[0])
            );
        }
    }

    #[test]
    fn terms_are_at_most_4_kib() {
        let vault = Vault::new();
        vault.source("docs", &[("a.md", "# A\n\nword\n")]);
        let most = "a".repeat(4096);
        let err = pick(&vault, &most, &[], 100)
            .expect_err("no match")
            .to_string();
        assert!(err.contains("no Section"), "{err}");
        let err = pick(&vault, &format!("{most}a"), &[], 100)
            .expect_err("too long")
            .to_string();
        assert!(err.contains("at most 4 KiB"), "{err}");
    }

    /// The read deadline is the bound: work per matching Section that grows with its Page
    /// runs far past it here.
    #[test]
    fn a_large_page_with_thousands_of_matches_is_picked_in_time() {
        let vault = Vault::new();
        let filler = "lorem ipsum dolor sit amet ".repeat(50);
        let body: String = (0..3000)
            .map(|i| format!("## S{i}\n\nthe {i} {filler}\n\n"))
            .collect();
        vault.source("big", &[("big.md", body.as_str())]);
        vault.source("small", &[("a.md", "# A\n\nthe small one\n")]);
        assert!(
            !pick(&vault, "the", &[], 3000)
                .expect("all sources")
                .is_empty()
        );
        assert_eq!(
            pick(&vault, "the", &["small"], 3000).expect("one source"),
            ["small/a.md#A"]
        );
    }

    #[test]
    fn pack_pages_do_not_use_up_the_200_candidates() {
        let vault = Vault::new();
        // Each of these ranks above the long real Section.
        let packed: String = (0..205)
            .map(|i| format!("# H{i}\n\nword n{i}\n\n"))
            .collect();
        let packed = format!("{NOTICE}\n\n{packed}");
        let real = format!("# Real\n\nword {}\n", "other ".repeat(100));
        vault.source("docs", &[("pack.md", &packed), ("real.md", &real)]);
        assert_eq!(
            pick(&vault, "word", &[], 10_000).expect("select"),
            ["docs/real.md#Real"]
        );
    }

    /// FTS5 drops a phrase without a token, so such a term would match everything.
    #[test]
    fn a_term_the_tokenizer_reads_nothing_in_is_refused_by_name() {
        let vault = Vault::new();
        vault.source("docs", &[("a.md", "# A\n\nc x foo merge\n")]);
        for (terms, named) in [
            ("merge -", "'-'"),
            ("merge & x", "'&'"),
            ("***", "'***'"),
            ("*", "'*'"),
            ("\"", "'\"'"),
            ("merge \u{1b}", "'\\x1b'"),
        ] {
            let err = pick(&vault, terms, &[], 100).expect_err(terms).to_string();
            assert!(
                err.contains(&format!(
                    "the search term {named} holds nothing the index can search for"
                )),
                "{terms:?}: {err}"
            );
        }
        for terms in ["c++", "-x", "foo*", "\"merge", "x\0merge"] {
            assert_eq!(pick(&vault, terms, &[], 100).expect(terms).len(), 1);
        }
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
        assert_eq!(
            pick(&vault, "token", &[], 4).expect("four"),
            ["docs/a.md#A"],
            "what is taken uses up the budget"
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
    fn repeats_count_among_the_200_candidates() {
        let vault = Vault::new();
        let same: String = (0..200)
            .map(|i| format!("# H{i}\n\nword same\n\n"))
            .collect();
        let other = format!("# Other\n\nword {}\n", "filler ".repeat(100));
        vault.source("docs", &[("a.md", same.as_str()), ("b.md", &other)]);
        assert_eq!(
            pick(&vault, "word", &[], 10_000).expect("select"),
            ["docs/a.md#H0"]
        );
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
