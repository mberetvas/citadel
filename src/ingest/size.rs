//! Storage size per Source: an estimate of what removing the Source would free.
//!
//! The bundled SQLite has no `dbstat`, so a Source's size is the bytes it stores
//! (page text, sections, last changes) plus its share of the two FTS5 search indexes,
//! split by each Source's share of indexed text bytes. Every Page counts, whatever its
//! status. SQLite's own page and B-tree overhead is not assigned to Sources.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::Connection;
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

/// Sum of every Source's size.
pub(crate) fn sources_total(conn: &Connection) -> Result<u64> {
    Ok(source_sizes(conn)?.values().map(SourceSize::total).sum())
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

/// Size of every Source that stores anything, keyed by Source id. A Source missing
/// from the map stores nothing (size 0). One aggregate query per table, no per-row
/// subqueries; `octet_length` reads lengths without loading the text.
pub(crate) fn source_sizes(conn: &Connection) -> Result<HashMap<i64, SourceSize>> {
    let mut sizes: HashMap<i64, SourceSize> = HashMap::new();
    // Indexed text bytes per Source: the weight of its search index share.
    let mut indexed: HashMap<i64, u64> = HashMap::new();

    for (source_id, stored, weight) in grouped_sums(
        conn,
        "SELECT source_id,
                SUM(octet_length(content_md) + octet_length(title) + octet_length(uri)),
                SUM(octet_length(content_md) + octet_length(title))
         FROM pages GROUP BY source_id",
    )? {
        sizes.entry(source_id).or_default().page_text = stored;
        *indexed.entry(source_id).or_default() += weight;
    }

    for (source_id, stored, weight) in grouped_sums(
        conn,
        "SELECT source_id,
                SUM(octet_length(content_md) + octet_length(heading) + octet_length(heading_path)),
                SUM(octet_length(content_md) + octet_length(heading_path))
         FROM sections GROUP BY source_id",
    )? {
        sizes.entry(source_id).or_default().sections = stored;
        *indexed.entry(source_id).or_default() += weight;
    }

    for (source_id, stored, _) in grouped_sums(
        conn,
        "SELECT p.source_id, SUM(octet_length(r.unified_diff)), 0
         FROM page_revisions r JOIN pages p ON p.id = r.page_id
         GROUP BY p.source_id",
    )? {
        sizes.entry(source_id).or_default().last_changes = stored;
    }

    let index_bytes: i64 = conn.query_row(
        "SELECT (SELECT COALESCE(SUM(length(block)), 0) FROM pages_fts_data)
              + (SELECT COALESCE(SUM(length(block)), 0) FROM sections_fts_data)",
        [],
        |row| row.get(0),
    )?;
    for (source_id, share) in split_proportionally(to_u64(index_bytes), &indexed) {
        sizes.entry(source_id).or_default().search_index = share;
    }

    Ok(sizes)
}

/// Rows of `(source_id, SUM, SUM)`; NULL sums read as 0.
fn grouped_sums(conn: &Connection, sql: &str) -> Result<Vec<(i64, u64, u64)>> {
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

/// Split `total` across keys by weight with integer math. The shares add up to
/// `total` exactly (largest remainders get the leftover bytes, ties by key).
fn split_proportionally(total: u64, weights: &HashMap<i64, u64>) -> Vec<(i64, u64)> {
    let weight_sum: u128 = weights.values().map(|&w| u128::from(w)).sum();
    if weight_sum == 0 {
        return Vec::new();
    }
    let mut shares: Vec<(i64, u64, u128)> = weights
        .iter()
        .map(|(&key, &weight)| {
            let scaled = u128::from(total) * u128::from(weight);
            let share = u64::try_from(scaled / weight_sum).unwrap_or(u64::MAX);
            (key, share, scaled % weight_sum)
        })
        .collect();
    let assigned: u64 = shares.iter().map(|(_, share, _)| share).sum();
    let leftover = usize::try_from(total.saturating_sub(assigned)).unwrap_or(usize::MAX);
    shares.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
    for entry in shares.iter_mut().take(leftover) {
        entry.1 += 1;
    }
    shares
        .into_iter()
        .map(|(key, share, _)| (key, share))
        .collect()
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
    fn index_shares_add_up_to_the_index_size() {
        let weights = HashMap::from([(1, 1), (2, 1), (3, 1)]);
        let shares = split_proportionally(100, &weights);
        assert_eq!(shares.iter().map(|(_, s)| s).sum::<u64>(), 100);
        assert!(split_proportionally(100, &HashMap::new()).is_empty());
    }
}
