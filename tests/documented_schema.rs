//! The vault schema written out for agents and people matches the real one: the MCP `query`
//! description, the router skill and the SQL Explorer's quick reference.

use std::collections::{BTreeMap, BTreeSet};

use citadel::db::{execute_readonly_query, open_rw_db};
use tempfile::tempdir;

/// Table or view -> its columns.
type Schema = BTreeMap<String, Vec<String>>;

/// The tables a text must list, each with the columns that text leaves out on purpose.
type Expected = [(&'static str, &'static [&'static str])];

/// What `v_sources` has besides the inventory and the health counts.
const SOURCE_SETTINGS: &[&str] = &[
    "include_patterns",
    "exclude_patterns",
    "max_pages",
    "max_depth",
    "render_js",
    "refresh_interval_secs",
    "last_error",
    "created_at",
];

/// The MCP description and the skill tell agents the same.
const FOR_AGENTS: &Expected = &[
    ("v_sources", SOURCE_SETTINGS),
    (
        "pages",
        &[
            "etag",
            "last_modified",
            "http_status",
            "first_seen_at",
            "applied_md_level",
            "applied_html_level",
            "sanitizer_version",
            "stripped_count",
            "safety_rule_counts",
        ],
    ),
    ("sections", &[]),
    ("pages_fts", &[]),
    ("sections_fts", &[]),
    ("page_revisions", &[]),
    ("v_recent_changes", &[]),
];

const FOR_THE_SQL_EXPLORER: &Expected = &[
    ("v_sources", SOURCE_SETTINGS),
    (
        "v_recent_changes",
        &["source_id", "previous_hash", "new_hash"],
    ),
    (
        "pages",
        &[
            "content_hash",
            "etag",
            "last_modified",
            "first_seen_at",
            "last_changed_at",
            "applied_md_level",
            "applied_html_level",
            "sanitizer_version",
            "stripped_count",
            "safety_rule_counts",
        ],
    ),
    ("sections", &["source_id", "ordinal"]),
    ("pages_fts", &[]),
    ("sections_fts", &[]),
    ("page_revisions", &[]),
    ("sync_runs", &["finished_at", "error_message"]),
];

fn columns(list: &str) -> Vec<String> {
    list.split(", ").map(str::to_string).collect()
}

/// The part of `text` between `start` and the next `end`.
fn between<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
    text.split_once(start)
        .and_then(|(_, rest)| rest.split_once(end))
        .map(|(part, _)| part)
        .unwrap_or_else(|| panic!("no {start:?} .. {end:?}"))
}

/// The `- table(columns)` items of a Markdown list; nested items explain a column.
fn listed_in_markdown(list: &str) -> Schema {
    list.lines()
        .filter_map(|line| line.strip_prefix("- "))
        .map(|item| {
            let (table, rest) = item.split_once('(').expect("table(columns)");
            let (list, _) = rest.split_once(')').expect("table(columns)");
            (table.trim_start_matches('`').to_string(), columns(list))
        })
        .collect()
}

/// The `<code>table</code><span>columns</span>` rows of the SQL Explorer. A full-text table
/// has its columns in a sentence.
fn listed_in_sql_explorer(html: &str) -> Schema {
    html.lines()
        .filter(|line| line.contains("class=\"schema-item\""))
        .map(|row| {
            let table = between(row, "<code>", "</code>").to_string();
            let text = between(row, "<span>", "</span>")
                .replace("<code>", "")
                .replace("</code>", "");
            let list = text.trim_start_matches("FTS5 virtual table on ");
            let list = list.split_once(" (").map_or(list, |(list, _)| list);
            (table, columns(list))
        })
        .collect()
}

/// Every listed table exists and can be queried, and each of its columns is either listed or
/// left out by name. A column added to the schema fails here until each text says which.
fn assert_lists_the_schema(text: &str, listed: &Schema, expected: &Expected) {
    let vault = tempdir().expect("tempdir");
    let db_path = vault.path().join("vault.db");
    drop(open_rw_db(&db_path).expect("create the vault"));

    let tables: BTreeSet<&str> = listed.keys().map(String::as_str).collect();
    let expected_tables: BTreeSet<&str> = expected.iter().map(|(table, _)| *table).collect();
    assert_eq!(tables, expected_tables, "{text}: tables");

    for (table, left_out) in expected {
        // Through the guarded engine, which refuses a table that queries may not read.
        let mut real = execute_readonly_query(&db_path, &format!("SELECT * FROM {table}"), Some(1))
            .unwrap_or_else(|err| panic!("{text}: {table}: {err}"))
            .columns;
        let mut known = listed[*table].clone();
        known.extend(left_out.iter().map(ToString::to_string));
        real.sort();
        known.sort();
        assert_eq!(known, real, "{text}: {table}: listed and left-out columns");
    }
}

#[test]
fn the_mcp_query_description_lists_the_real_schema() {
    let tools = citadel::mcp::prompt::tools_list_json(true);
    let description = tools["tools"][0]["description"]
        .as_str()
        .expect("query description");
    let listed = listed_in_markdown(between(description, "Schema:\n", "\n\n"));
    assert_lists_the_schema("MCP query", &listed, FOR_AGENTS);
}

#[test]
fn the_router_skill_lists_the_real_schema() {
    let skill = citadel::skill::ROUTER_SKILL_MD;
    let listed = listed_in_markdown(between(skill, "## SQLite Schema Summary", "\n## "));
    assert_lists_the_schema("SKILL.md", &listed, FOR_AGENTS);
}

#[test]
fn the_sql_explorer_lists_the_real_schema() {
    let listed = listed_in_sql_explorer(include_str!("../src/ui/assets/index.html"));
    assert_lists_the_schema("SQL Explorer", &listed, FOR_THE_SQL_EXPLORER);
}
