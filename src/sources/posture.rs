//! The safety posture floor: what an untrusted agent may not do to a Source.
//!
//! Under [`MutationPolicy::UntrustedAgent`](super::MutationPolicy) an agent can never lower a
//! Source's safety posture (its level, plus `render_js` at `medium`/`high`), directly or by
//! adding, widening or removing a Source next to a stronger one:
//!
//! - **add:** never at `none` or below the kind's default level; a web Source must be at least
//!   as strong as every web Source covering the same host, non-default port and path prefix
//!   (or the whole host when either Source has include patterns or a path escape that cannot
//!   be compared, and every location when a stored web Origin does not parse); a local Source
//!   must be as strong as every local Source whose folder is its parent or child.
//! - **update:** never a lower level, never `render_js` off at `medium+`, and an include-pattern
//!   edit on a web Source must keep the floor above.
//! - **remove:** only a Source at (or below) its kind's default posture, which the agent could
//!   re-add identically.
//!
//! Coverage keys come from [`origin_coverage_key`], the one place Origins are normalized.
//! Every check runs inside the caller's `BEGIN IMMEDIATE` transaction, so the Sources it reads
//! cannot change before the write commits.

use std::path::Path;

use rusqlite::Connection;
use url::Url;

use super::origin::origin_coverage_key;
use crate::error::{policy_reason, Result, VaultError};
use crate::ingest::{load_all_sources, SafetyLevel, SafetyPosture, SourceKind, SourceRecord};

/// A Source's current posture.
pub(super) fn posture_of(source: &SourceRecord) -> SafetyPosture {
    SafetyPosture {
        level: source.safety_level,
        render_js: source.render_js,
    }
}

fn describe(posture: SafetyPosture) -> String {
    format!(
        "safety level {}, render_js {}",
        posture.level,
        if posture.render_js { "on" } else { "off" }
    )
}

/// The flags a human would pass to `citadel add` to reach `posture`.
fn add_flags(posture: SafetyPosture) -> String {
    let mut flags = format!("--safety-level {}", posture.level);
    if posture.render_js {
        flags.push_str(" --render-js");
    }
    flags
}

/// Whether an agent may register a `kind` Source at `origin` with `posture`.
pub(super) fn check_add(
    conn: &Connection,
    kind: SourceKind,
    origin: &str,
    posture: SafetyPosture,
    has_include_patterns: bool,
) -> Result<()> {
    let default = SafetyLevel::default_for(kind);
    if posture.level == SafetyLevel::None {
        return Err(VaultError::policy_rejected(
            policy_reason::SAFETY_LEVEL_NONE_FORBIDDEN,
            format!(
                "an agent may not add a Source at safety level none; a human can run \
                 `citadel add {origin} --safety-level none`"
            ),
        ));
    }
    if posture.level < default {
        return Err(VaultError::policy_rejected(
            policy_reason::SAFETY_LEVEL_BELOW_DEFAULT,
            format!(
                "an agent may not add a {} Source below its default safety level {default} \
                 (asked {}); a human can run `citadel add {origin} --safety-level {}`",
                kind.as_str(),
                posture.level,
                posture.level
            ),
        ));
    }
    match kind {
        SourceKind::Web => check_web_floor(conn, origin, posture, has_include_patterns, None),
        SourceKind::Local => check_local_floor(conn, origin, posture),
    }
}

/// Whether an agent may change `existing` to `new` (and, when `includes_changed`, to the
/// include patterns `new_includes`).
pub(super) fn check_update(
    conn: &Connection,
    existing: &SourceRecord,
    new: SafetyPosture,
    new_includes: &[String],
    includes_changed: bool,
) -> Result<()> {
    let old = posture_of(existing);
    let name = &existing.name;
    if new.level < old.level {
        return Err(VaultError::policy_rejected(
            policy_reason::LEVEL_DOWNGRADE_FORBIDDEN,
            format!(
                "source '{name}' is at {}; an agent may not lower its safety level to {}; \
                 a human can run `citadel edit {name} --safety-level {}`",
                describe(old),
                new.level,
                new.level
            ),
        ));
    }
    if new.weaker_than(&old) {
        return Err(VaultError::policy_rejected(
            policy_reason::RENDER_JS_DOWNGRADE_FORBIDDEN,
            format!(
                "source '{name}' is at {}; at medium or high render_js is part of its defense \
                 and an agent may not turn it off; a human can run \
                 `citadel edit {name} --render-js false`",
                describe(old)
            ),
        ));
    }
    if includes_changed && existing.kind == SourceKind::Web {
        check_web_floor(
            conn,
            &existing.origin,
            new,
            !new_includes.is_empty(),
            Some(existing.id),
        )?;
    }
    Ok(())
}

/// Whether an agent may remove `source`: only when its posture does not exceed its kind's
/// default, so removing and re-adding it can never weaken anything.
pub(super) fn check_remove(source: &SourceRecord) -> Result<()> {
    let posture = posture_of(source);
    let default = SafetyPosture::default_for(source.kind);
    if default.weaker_than(&posture) {
        let name = &source.name;
        return Err(VaultError::policy_rejected(
            policy_reason::REMOVE_ABOVE_DEFAULT_POSTURE,
            format!(
                "source '{name}' is at {}, above the {} default ({}); an agent may not remove \
                 it; a human can run `citadel rm {name}`",
                describe(posture),
                source.kind.as_str(),
                describe(default)
            ),
        ));
    }
    Ok(())
}

/// A web Source at `origin` with `candidate` must not be weaker than any other web Source
/// covering the same location. Two Sources on one host and non-default port cover the same
/// location when either path prefix contains the other, or (host-wide) whenever either has
/// include patterns or a residual `%` escape in its path.
fn check_web_floor(
    conn: &Connection,
    origin: &str,
    candidate: SafetyPosture,
    candidate_has_includes: bool,
    skip_id: Option<i64>,
) -> Result<()> {
    let url = Url::parse(origin)
        .map_err(|err| VaultError::Validation(format!("invalid origin URL '{origin}': {err}")))?;
    let (host, port, path, escaped) = origin_coverage_key(&url);
    let candidate_host_wide = candidate_has_includes || escaped;

    for other in load_all_sources(conn)? {
        if other.kind != SourceKind::Web || Some(other.id) == skip_id {
            continue;
        }
        // Stored Origins are normalized through the same key, legacy spellings included. A
        // stored Origin that does not parse fails closed: its coverage cannot be compared, so
        // it is taken to cover every location and its posture joins the floor.
        let covers = match Url::parse(&other.origin) {
            Err(_) => {
                tracing::warn!(
                    source = %other.name,
                    "stored web origin does not parse; the posture floor treats it as covering everything"
                );
                true
            }
            Ok(other_url) => {
                let (other_host, other_port, other_path, other_escaped) =
                    origin_coverage_key(&other_url);
                other_host == host
                    && other_port == port
                    && (candidate_host_wide
                        || other_escaped
                        || !other.include_patterns.is_empty()
                        || path.starts_with(&other_path)
                        || other_path.starts_with(&path))
            }
        };
        let floor = posture_of(&other);
        if covers && candidate.weaker_than(&floor) {
            return Err(floor_violation(&other, origin, candidate, floor));
        }
    }
    Ok(())
}

/// A local Source at `origin` must not be weaker than any local Source whose canonical folder
/// is its parent or child.
fn check_local_floor(conn: &Connection, origin: &str, candidate: SafetyPosture) -> Result<()> {
    let dir = Path::new(origin);
    for other in load_all_sources(conn)? {
        if other.kind != SourceKind::Local {
            continue;
        }
        let other_dir = Path::new(&other.origin);
        let floor = posture_of(&other);
        if (dir.starts_with(other_dir) || other_dir.starts_with(dir))
            && candidate.weaker_than(&floor)
        {
            return Err(floor_violation(&other, origin, candidate, floor));
        }
    }
    Ok(())
}

fn floor_violation(
    covering: &SourceRecord,
    origin: &str,
    candidate: SafetyPosture,
    floor: SafetyPosture,
) -> VaultError {
    let required = SafetyPosture {
        level: candidate.level.max(floor.level),
        render_js: candidate.render_js || (floor.render_js && floor.level >= SafetyLevel::Medium),
    };
    VaultError::policy_rejected(
        policy_reason::POSTURE_FLOOR_VIOLATION,
        format!(
            "'{origin}' overlaps source '{}' ({}), which is at {}; an agent's Source there must \
             be at least as strong: pass {}, or a human can run `citadel add {origin}` with \
             their own settings",
            covering.name,
            covering.origin,
            describe(floor),
            add_flags(required)
        ),
    )
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;
    use crate::db::open_rw_db;

    fn code(err: VaultError) -> &'static str {
        match err {
            VaultError::PolicyRejected { reason_code, .. } => reason_code,
            other => panic!("expected PolicyRejected, got {other:?}"),
        }
    }

    #[test]
    fn an_unparseable_stored_web_origin_cannot_weaken_the_floor() {
        let dir = tempdir().expect("tempdir");
        let conn = open_rw_db(&dir.path().join("vault.db")).expect("open_rw_db");
        conn.execute(
            "INSERT INTO sources (name, kind, origin, safety_level, render_js)
             VALUES ('legacy', 'web', 'not a url', 'high', 1)",
            [],
        )
        .expect("insert legacy source");

        let medium = SafetyPosture {
            level: SafetyLevel::Medium,
            render_js: false,
        };
        let err = check_add(&conn, SourceKind::Web, "https://d.example/", medium, false)
            .expect_err("a garbled stronger row still holds the floor");
        assert_eq!(code(err), policy_reason::POSTURE_FLOOR_VIOLATION);

        let as_strong = SafetyPosture {
            level: SafetyLevel::High,
            render_js: true,
        };
        check_add(
            &conn,
            SourceKind::Web,
            "https://d.example/",
            as_strong,
            false,
        )
        .expect("as strong as the garbled row");
    }
}
