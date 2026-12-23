//! How each Section of a pack compares with the vault now.

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use super::format::ManifestSection;
use crate::config::VaultConfig;
use crate::error::Result;
use crate::ingest::{read_vault, sha256_hex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    /// The Page still holds this text.
    Current,
    /// The Page is there, the text is not.
    Changed,
    /// The Page is a Stale or an Error page, whatever its text.
    Stale,
    /// No such Source or Page.
    Missing,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Changed => "changed",
            Self::Stale => "stale",
            Self::Missing => "missing",
        }
    }
}

/// What the vault holds where a pack took a Section from.
enum PageState {
    Absent,
    Inactive,
    /// The hashes of the active Page's Sections.
    Active(HashSet<String>),
}

/// One verdict per entry, in order. A missing vault holds nothing.
pub fn verdicts(config: &VaultConfig, entries: &[ManifestSection]) -> Result<Vec<Verdict>> {
    read_vault(
        config,
        || Ok(vec![Verdict::Missing; entries.len()]),
        |conn| {
            // One snapshot for the whole run, whatever a Sync commits meanwhile.
            let _snapshot = conn.unchecked_transaction()?;
            let mut pages: HashMap<(&str, &str), PageState> = HashMap::new();
            let mut verdicts = Vec::with_capacity(entries.len());
            for entry in entries {
                let key = (entry.source.as_str(), entry.uri.as_str());
                let state = match pages.entry(key) {
                    std::collections::hash_map::Entry::Occupied(found) => found.into_mut(),
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(page_state(conn, key)?)
                    }
                };
                verdicts.push(match state {
                    PageState::Absent => Verdict::Missing,
                    PageState::Inactive => Verdict::Stale,
                    // The same text anywhere on the Page counts: a Section may have moved.
                    PageState::Active(hashes) if hashes.contains(&entry.sha256) => Verdict::Current,
                    PageState::Active(_) => Verdict::Changed,
                });
            }
            Ok(verdicts)
        },
    )
}

fn page_state(conn: &Connection, (source, uri): (&str, &str)) -> Result<PageState> {
    let page: Option<(i64, String)> = conn
        .query_row(
            "SELECT p.id, p.status FROM pages p
             JOIN sources s ON s.id = p.source_id
             WHERE s.name = ?1 AND p.uri = ?2",
            params![source, uri],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((id, status)) = page else {
        return Ok(PageState::Absent);
    };
    if status != "active" {
        return Ok(PageState::Inactive);
    }
    #[cfg(test)]
    super::testing::reached("sections");
    let mut stmt = conn.prepare_cached("SELECT content_md FROM sections WHERE page_id = ?1")?;
    let hashes = stmt
        .query_map([id], |row| row.get::<_, String>(0))?
        .map(|content| content.map(sha256_hex))
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(PageState::Active(hashes))
}
