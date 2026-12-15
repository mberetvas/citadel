//! The Safety stamp: what a stored Page was last sanitized under, and how that compares with
//! what its Source asks for now.
//!
//! Every "is this page behind its policy?" question lives here, so the Sync write path, the
//! offline replay and the `v_sources` view (kept in step by a parity test in `db`) answer it
//! the same way. The sanitizer version only counts for a policy that sanitizes at all: at
//! `none` nothing is rewritten, so a newer rule set changes nothing there.

use rusqlite::Row;

use super::{SafetyLevel, SANITIZER_VERSION};
use crate::ingest::SourceKind;

/// The levels each stage applied to a Page's stored text, and the sanitizer version, as
/// recorded at its last write (`applied_md_level`, `applied_html_level`, `sanitizer_version`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SafetyStamp {
    pub md: SafetyLevel,
    /// `None` when no HTML stage ran (local Pages).
    pub html: Option<SafetyLevel>,
    pub version: u32,
}

impl SafetyStamp {
    /// The stamp a Sync leaves on a page it wrote at `level`: web pages pass Stage A, local
    /// ones have no HTML stage.
    pub fn for_sync(level: SafetyLevel, kind: SourceKind) -> Self {
        Self {
            md: level,
            html: match kind {
                SourceKind::Web => Some(level),
                SourceKind::Local => None,
            },
            version: SANITIZER_VERSION,
        }
    }

    /// The stamp an offline replay toward `level` leaves: Stage B ran at the higher of the old
    /// and new level under the current rules; the HTML level stays, since no HTML was read.
    pub fn after_replay(self, level: SafetyLevel) -> Self {
        Self {
            md: self.md.max(level),
            html: self.html,
            version: SANITIZER_VERSION,
        }
    }

    /// Read the three stamp columns starting at `first`.
    pub fn read(row: &Row<'_>, first: usize) -> rusqlite::Result<Self> {
        Ok(Self {
            md: row.get(first)?,
            html: row.get(first + 1)?,
            version: row.get(first + 2)?,
        })
    }

    /// Whether the page's text differs from what a Source of `kind` at `level` asks for: a
    /// higher or lower level, a web page with no HTML level, or an older sanitizer. A Pending
    /// page; what `v_sources.pending_resync_pages` counts.
    pub fn pending(&self, level: SafetyLevel, kind: SourceKind) -> bool {
        self.md != level
            || self.html.is_some_and(|html| html != level)
            || (kind == SourceKind::Web && self.html.is_none())
            || self.version_behind(level)
    }

    /// Whether the page is exactly what a Source of `kind` at `level` asks for.
    pub fn matches(&self, level: SafetyLevel, kind: SourceKind) -> bool {
        !self.pending(level, kind)
    }

    /// Whether an offline replay (Stage B over the stored Markdown) would sanitize the page
    /// more: its Markdown level is lower, or an older sanitizer wrote it. Replay only tightens.
    pub fn replayable(&self, level: SafetyLevel) -> bool {
        self.md < level || self.version_behind(level)
    }

    /// Whether `level` sanitizes more than this page was, in either stage: stored diffs may
    /// then show what the policy now strips.
    pub fn tightened(&self, level: SafetyLevel) -> bool {
        self.replayable(level) || self.html.is_some_and(|html| html < level)
    }

    fn version_behind(&self, level: SafetyLevel) -> bool {
        level.policy().rewrite_markdown && self.version < SANITIZER_VERSION
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const LEVELS: [SafetyLevel; 4] = [
        SafetyLevel::None,
        SafetyLevel::Low,
        SafetyLevel::Medium,
        SafetyLevel::High,
    ];
    pub(crate) const KINDS: [SourceKind; 2] = [SourceKind::Web, SourceKind::Local];

    /// Every stamp a vault can hold: 4 Markdown levels × 5 HTML levels × old and current
    /// sanitizer versions.
    pub(crate) fn all_stamps() -> Vec<SafetyStamp> {
        let htmls = std::iter::once(None).chain(LEVELS.map(Some));
        let mut versions = vec![0, SANITIZER_VERSION.saturating_sub(1), SANITIZER_VERSION];
        versions.dedup();
        let mut out = Vec::new();
        for md in LEVELS {
            for html in htmls.clone() {
                for &version in &versions {
                    out.push(SafetyStamp { md, html, version });
                }
            }
        }
        out
    }

    fn stamp(md: SafetyLevel, html: Option<SafetyLevel>, version: u32) -> SafetyStamp {
        SafetyStamp { md, html, version }
    }

    use SafetyLevel::{High, Low, Medium, None as Off};

    #[test]
    fn named_cases() {
        let old = SANITIZER_VERSION - 1;
        let now = SANITIZER_VERSION;
        // (stamp, level, kind, pending, replayable, tightened)
        let cases = [
            // In step.
            (
                stamp(Medium, Some(Medium), now),
                Medium,
                SourceKind::Web,
                false,
                false,
                false,
            ),
            (
                stamp(Low, None, now),
                Low,
                SourceKind::Local,
                false,
                false,
                false,
            ),
            // Raised: everything behind.
            (
                stamp(Low, Some(Low), now),
                High,
                SourceKind::Web,
                true,
                true,
                true,
            ),
            // Lowered: pending until a Sync brings text back, never replayed.
            (
                stamp(High, Some(High), now),
                Low,
                SourceKind::Web,
                true,
                false,
                false,
            ),
            // Tightened offline: Markdown caught up, HTML still behind.
            (
                stamp(High, Some(Medium), now),
                High,
                SourceKind::Web,
                true,
                false,
                true,
            ),
            // A migrated web page: no HTML level yet.
            (
                stamp(Medium, None, now),
                Medium,
                SourceKind::Web,
                true,
                false,
                false,
            ),
            // An older sanitizer above `none`.
            (
                stamp(Low, None, old),
                Low,
                SourceKind::Local,
                true,
                true,
                true,
            ),
            // An older sanitizer at `none` changes nothing (`tightened_by` and the
            // `write_failed` check used to say otherwise).
            (
                stamp(Off, Some(Off), old),
                Off,
                SourceKind::Web,
                false,
                false,
                false,
            ),
            (
                stamp(Off, None, old),
                Off,
                SourceKind::Local,
                false,
                false,
                false,
            ),
        ];
        for (s, level, kind, pending, replayable, tightened) in cases {
            assert_eq!(
                s.pending(level, kind),
                pending,
                "pending {s:?} at {level}/{kind:?}"
            );
            assert_eq!(s.matches(level, kind), !pending, "matches {s:?} at {level}");
            assert_eq!(
                s.replayable(level),
                replayable,
                "replayable {s:?} at {level}"
            );
            assert_eq!(s.tightened(level), tightened, "tightened {s:?} at {level}");
        }
    }

    #[test]
    fn every_stamp_and_target_obeys_the_rules() {
        for s in all_stamps() {
            for level in LEVELS {
                for kind in KINDS {
                    let ctx = format!("{s:?} at {level}/{kind:?}");
                    // Anything a replay or a tightened Sync would change is pending.
                    assert!(!s.replayable(level) || s.pending(level, kind), "{ctx}");
                    assert!(!s.tightened(level) || s.pending(level, kind), "{ctx}");
                    assert!(!s.replayable(level) || s.tightened(level), "{ctx}");
                    // Replay resumes: a replayed page is never selected again.
                    assert!(!s.after_replay(level).replayable(level), "{ctx}");
                    // Replay never lowers the Markdown level nor touches the HTML one.
                    let replayed = s.after_replay(level);
                    assert!(replayed.md >= s.md && replayed.html == s.html, "{ctx}");
                    // At `none` the sanitizer version never matters.
                    if level == Off {
                        let current = SafetyStamp {
                            version: SANITIZER_VERSION,
                            ..s
                        };
                        assert_eq!(
                            s.pending(level, kind),
                            current.pending(level, kind),
                            "{ctx}"
                        );
                        assert_eq!(s.tightened(level), current.tightened(level), "{ctx}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_sync_stamp_is_in_step_with_its_target() {
        for level in LEVELS {
            for kind in KINDS {
                let s = SafetyStamp::for_sync(level, kind);
                assert!(s.matches(level, kind), "{level}/{kind:?}");
                assert!(
                    !s.replayable(level) && !s.tightened(level),
                    "{level}/{kind:?}"
                );
                assert_eq!(s.html.is_some(), kind == SourceKind::Web);
            }
        }
    }

    #[test]
    fn a_replayed_web_page_stays_pending_until_recrawled() {
        let s = stamp(Low, Some(Low), SANITIZER_VERSION).after_replay(High);
        assert_eq!(s, stamp(High, Some(Low), SANITIZER_VERSION));
        assert!(s.pending(High, SourceKind::Web));
        assert!(!s.replayable(High));
    }
}
