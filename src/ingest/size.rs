//! Storage size per Source: an estimate of what removing the Source would free.
//!
//! The bundled SQLite has no `dbstat`, so a Source's size is the bytes it stores
//! (page text, sections, last changes) plus its share of the two FTS5 search indexes,
//! split by each Source's share of indexed text bytes. Every Page counts, whatever its
//! status. SQLite's own page and B-tree overhead is not assigned to Sources.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::error::Result;

/// The four parts of one Source's size, in bytes. They add up to [`SourceSize::total`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSize {
    /// Markdown body, title and URI of every Page.
    pub page_text: u64,
    /// Markdown body, heading and heading path of every Section.
    pub sections: u64,
    /// Estimated share of the `pages_fts` and `sections_fts` indexes.
    pub search_index: u64,
    /// Stored diffs of the Source's Pages.
    pub last_changes: u64,
}

impl SourceSize {
    pub fn total(&self) -> u64 {
        self.page_text + self.sections + self.search_index + self.last_changes
    }
}

/// Vault storage totals, in bytes: what the Sources explain next to what the file holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultTotals {
    /// Sum of every Source's size ([`SourceSize::total`]).
    pub sources_bytes: u64,
    /// What the vault takes on disk: the size of `vault.db` plus its `-wal` file.
    pub database_file_bytes: u64,
}

/// What the vault takes on disk: the size of the database file at `db_path` plus its
/// `-wal` file. A missing file counts as 0. Pages that live only in the write-ahead log
/// count once, in the log, not again through `PRAGMA page_count`.
pub(crate) fn database_file_bytes(db_path: &Path) -> u64 {
    let mut wal_path = db_path.as_os_str().to_owned();
    wal_path.push("-wal");
    let len = |path: &Path| std::fs::metadata(path).map_or(0, |meta| meta.len());
    len(db_path) + len(Path::new(&wal_path))
}

/// Stored bytes of Pages: `(source_id, stored, indexed)` rows, grouped by Source.
const PAGE_BYTES: &str = "SELECT source_id,
        SUM(octet_length(content_md) + octet_length(title) + octet_length(uri)),
        SUM(octet_length(content_md) + octet_length(title))
     FROM pages";
/// Stored bytes of Sections: `(source_id, stored, indexed)` rows, grouped by Source.
const SECTION_BYTES: &str = "SELECT source_id,
        SUM(octet_length(content_md) + octet_length(heading) + octet_length(heading_path)),
        SUM(octet_length(content_md) + octet_length(heading_path))
     FROM sections";
/// Stored diff bytes: `(source_id, stored, 0)` rows, grouped by Source.
const CHANGE_BYTES: &str = "SELECT p.source_id, SUM(octet_length(r.unified_diff)), 0
     FROM page_revisions r JOIN pages p ON p.id = r.page_id";

/// Size of every Source that stores anything, keyed by Source id. A Source missing
/// from the map stores nothing (size 0). One aggregate query per table, no per-row
/// subqueries; `octet_length` reads lengths without loading the text.
pub(crate) fn source_sizes(conn: &Connection) -> Result<HashMap<i64, SourceSize>> {
    let mut sizes: HashMap<i64, SourceSize> = HashMap::new();
    // Indexed text bytes per Source: the weight of its search index share.
    let mut indexed: HashMap<i64, u64> = HashMap::new();

    for (source_id, stored, weight) in sums(conn, &format!("{PAGE_BYTES} GROUP BY source_id"))? {
        sizes.entry(source_id).or_default().page_text = stored;
        *indexed.entry(source_id).or_default() += weight;
    }
    for (source_id, stored, weight) in sums(conn, &format!("{SECTION_BYTES} GROUP BY source_id"))? {
        sizes.entry(source_id).or_default().sections = stored;
        *indexed.entry(source_id).or_default() += weight;
    }
    for (source_id, stored, _) in sums(conn, &format!("{CHANGE_BYTES} GROUP BY p.source_id"))? {
        sizes.entry(source_id).or_default().last_changes = stored;
    }

    let scale = IndexScale {
        index_bytes: index_bytes(conn)?,
        indexed_bytes: indexed.values().sum(),
    };
    for (source_id, weight) in indexed {
        sizes.entry(source_id).or_default().search_index = scale.share(weight);
    }
    Ok(sizes)
}

/// Size of one Source, equal to its entry in [`source_sizes`]. Its stored parts read
/// only that Source's rows; its index share needs two vault-wide scalar totals.
pub(crate) fn source_size(conn: &Connection, source_id: i64) -> Result<SourceSize> {
    let one = |sql: &str, column: &str| -> Result<(u64, u64)> {
        let sql = format!("{sql} WHERE {column} = ?1");
        let row = conn
            .query_row(&sql, [source_id], |row| {
                Ok((
                    to_u64(row.get::<_, Option<i64>>(1)?.unwrap_or(0)),
                    to_u64(row.get::<_, Option<i64>>(2)?.unwrap_or(0)),
                ))
            })
            .optional()?;
        Ok(row.unwrap_or((0, 0)))
    };
    let (page_text, page_weight) = one(PAGE_BYTES, "source_id")?;
    let (sections, section_weight) = one(SECTION_BYTES, "source_id")?;
    let (last_changes, _) = one(CHANGE_BYTES, "p.source_id")?;

    let indexed_bytes: i64 = conn.query_row(
        "SELECT (SELECT COALESCE(SUM(octet_length(content_md) + octet_length(title)), 0)
                 FROM pages)
              + (SELECT COALESCE(SUM(octet_length(content_md) + octet_length(heading_path)), 0)
                 FROM sections)",
        [],
        |row| row.get(0),
    )?;
    let scale = IndexScale {
        index_bytes: index_bytes(conn)?,
        indexed_bytes: to_u64(indexed_bytes),
    };
    Ok(SourceSize {
        page_text,
        sections,
        search_index: scale.share(page_weight + section_weight),
        last_changes,
    })
}

/// Summed `block` bytes of both FTS5 indexes.
fn index_bytes(conn: &Connection) -> Result<u64> {
    let bytes: i64 = conn.query_row(
        "SELECT (SELECT COALESCE(SUM(length(block)), 0) FROM pages_fts_data)
              + (SELECT COALESCE(SUM(length(block)), 0) FROM sections_fts_data)",
        [],
        |row| row.get(0),
    )?;
    Ok(to_u64(bytes))
}

/// The search index split by indexed text bytes.
struct IndexScale {
    /// Size of both search indexes.
    index_bytes: u64,
    /// Indexed text bytes of every Source together.
    indexed_bytes: u64,
}

impl IndexScale {
    /// The index share of a Source holding `weight` indexed text bytes, rounded down so
    /// each Source's share depends only on its own weight and the two vault totals.
    fn share(&self, weight: u64) -> u64 {
        if self.indexed_bytes == 0 {
            return 0;
        }
        let scaled = u128::from(self.index_bytes) * u128::from(weight);
        u64::try_from(scaled / u128::from(self.indexed_bytes)).unwrap_or(u64::MAX)
    }
}

/// Rows of `(source_id, SUM, SUM)`; NULL sums read as 0.
fn sums(conn: &Connection, sql: &str) -> Result<Vec<(i64, u64, u64)>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                to_u64(row.get::<_, Option<i64>>(1)?.unwrap_or(0)),
                to_u64(row.get::<_, Option<i64>>(2)?.unwrap_or(0)),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn to_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

/// Bytes in a fitting unit: `B`, `KB`, `MB` or `GB`, base 1024, one decimal above bytes.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 3] = ["KB", "MB", "GB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    #[allow(clippy::cast_precision_loss)] // display only; one decimal shown
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    // Step up when the value would round to 1024.0 in this unit.
    while value >= 1023.95 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_zero_and_small_counts_in_bytes() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1), "1 B");
        assert_eq!(format_bytes(1023), "1023 B");
    }

    #[test]
    fn formats_unit_boundaries_in_base_1024() {
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(12 * 1024), "12.0 KB");
        assert_eq!(format_bytes(1024 * 1024 - 1), "1.0 MB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MB");
        assert_eq!(format_bytes(412 * 1024 * 1024), "412.0 MB");
        assert_eq!(format_bytes(1024 * 1024 * 1024), "1.0 GB");
        assert_eq!(format_bytes(5 * 1024 * 1024 * 1024 * 1024), "5120.0 GB");
    }

    #[test]
    fn rounds_to_one_decimal() {
        assert_eq!(format_bytes(1100), "1.1 KB");
        assert_eq!(format_bytes(10_137), "9.9 KB");
    }

    #[test]
    fn index_shares_never_exceed_the_index_size() {
        let scale = IndexScale {
            index_bytes: 100,
            indexed_bytes: 3,
        };
        // Three equal Sources: 33 bytes each, rounded down; 1 byte stays unassigned.
        assert_eq!(scale.share(1), 33);
        assert_eq!(scale.share(3), 100);
        let empty = IndexScale {
            index_bytes: 100,
            indexed_bytes: 0,
        };
        assert_eq!(empty.share(0), 0);
    }
}
