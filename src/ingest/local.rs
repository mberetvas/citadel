use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Component, Path, PathBuf};

use glob::Pattern;

use crate::error::{Result, VaultError};
use crate::ingest::persist::{MissingPagePolicy, PageIngestOutcome, SyncPages};
use crate::ingest::safety::{
    DocInput, DocKind, SafetyError, SafetyLevel, SafetyPolicy, SafetyReport, sanitize_document,
};
use crate::ingest::sections::split_sections;

#[derive(Debug, Clone)]
enum CompiledPattern {
    Prefix(String),
    Glob(Pattern),
}

impl CompiledPattern {
    fn compile(raw: &str) -> Result<Self> {
        // No Windows file name can hold `\`, so there it is the separator a shell completes.
        #[cfg(windows)]
        let slashed = raw.replace('\\', "/");
        #[cfg(not(windows))]
        let slashed = raw;
        let trimmed = slashed
            .trim()
            .trim_start_matches("./")
            .trim_start_matches('/');
        if trimmed.is_empty() {
            return Err(VaultError::Validation(
                "include/exclude pattern must not be empty".into(),
            ));
        }
        if trimmed.contains(['*', '?', '[']) {
            let pattern = Pattern::new(trimmed).map_err(|err| {
                VaultError::Validation(format!("invalid glob pattern '{raw}': {err}"))
            })?;
            Ok(Self::Glob(pattern))
        } else {
            Ok(Self::Prefix(trimmed.to_string()))
        }
    }

    fn matches(&self, uri: &str) -> bool {
        match self {
            Self::Glob(pat) => pat.matches(uri),
            Self::Prefix(prefix) => {
                let clean = prefix.trim_end_matches('/');
                uri == prefix || uri == clean || uri.starts_with(&format!("{clean}/"))
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PatternMatcher {
    includes: Vec<CompiledPattern>,
    excludes: Vec<CompiledPattern>,
}

impl PatternMatcher {
    pub(crate) fn new(includes: &[String], excludes: &[String]) -> Result<Self> {
        let includes = includes
            .iter()
            .map(|p| CompiledPattern::compile(p))
            .collect::<Result<Vec<_>>>()?;
        let excludes = excludes
            .iter()
            .map(|p| CompiledPattern::compile(p))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { includes, excludes })
    }

    pub(crate) fn matches(&self, uri: &str) -> bool {
        let included = self.includes.is_empty() || self.includes.iter().any(|pat| pat.matches(uri));
        if !included {
            return false;
        }
        !self.excludes.iter().any(|pat| pat.matches(uri))
    }
}

/// Validate that all glob/prefix patterns compile cleanly.
pub(crate) fn validate_patterns(patterns: &[String]) -> Result<()> {
    for pat in patterns {
        CompiledPattern::compile(pat)?;
    }
    Ok(())
}

/// Validate that `origin` exists and is a directory, returning its canonical path.
pub fn canonicalize_local_dir(origin: &Path) -> Result<PathBuf> {
    if origin.as_os_str().is_empty() {
        return Err(VaultError::Validation(
            "local origin directory path must not be empty".into(),
        ));
    }

    let canonical = fs::canonicalize(origin).map_err(|err| {
        VaultError::Validation(format!(
            "local origin directory '{}' is invalid: {err}",
            origin.display()
        ))
    })?;

    if !canonical.is_dir() {
        return Err(VaultError::Validation(format!(
            "local origin '{}' is not a directory",
            origin.display()
        )));
    }

    Ok(canonical)
}

/// The folder-walk driver: collect the Markdown pages of one local Source. It only reads
/// the folder; the Source lifecycle writes the pages and records the Sync run.
pub(crate) fn collect(
    source_name: &str,
    origin_dir: &Path,
    include_patterns: &[String],
    exclude_patterns: &[String],
    safety_level: SafetyLevel,
    prune: bool,
) -> Result<SyncPages> {
    let canon_root = canonicalize_local_dir(origin_dir)?;
    let matcher = PatternMatcher::new(include_patterns, exclude_patterns)?;
    let missing_policy = if prune {
        MissingPagePolicy::Prune
    } else {
        MissingPagePolicy::MarkStale
    };
    let outcomes =
        collect_local_outcomes(source_name, &canon_root, &matcher, &safety_level.policy())?;
    Ok(SyncPages::new(outcomes, missing_policy))
}

fn collect_local_outcomes(
    source_name: &str,
    canon_root: &Path,
    matcher: &PatternMatcher,
    policy: &SafetyPolicy,
) -> Result<Vec<PageIngestOutcome>> {
    let LocalWalk { files, escaped, .. } =
        collect_markdown_files(source_name, canon_root, matcher)?;
    let mut outcomes = Vec::with_capacity(files.len() + escaped.len());
    outcomes.extend(
        escaped
            .into_iter()
            .map(|uri| PageIngestOutcome::Escaped { uri }),
    );

    for (uri, abs_path) in files {
        // A file over the level's ceiling is never read: it becomes an Error page.
        let too_large = fs::metadata(&abs_path).ok().and_then(|meta| {
            let bytes = usize::try_from(meta.len()).unwrap_or(usize::MAX);
            policy
                .max_page_bytes
                .filter(|&limit| bytes > limit)
                .map(|limit| SafetyError::PageTooLarge { bytes, limit })
        });
        if let Some(err) = too_large {
            outcomes.push(oversized(source_name, uri, &err));
            continue;
        }
        let raw_bytes = match fs::read(&abs_path) {
            Ok(bytes) => bytes,
            Err(io_err) => {
                tracing::warn!(
                    source = source_name,
                    uri = %uri,
                    error = %io_err,
                    "failed to read markdown file"
                );
                outcomes.push(PageIngestOutcome::Failed {
                    uri,
                    http_status: None,
                    error_message: io_err.to_string(),
                    insert_if_missing: false,
                });
                continue;
            }
        };

        let raw_md = match String::from_utf8(raw_bytes) {
            Ok(text) => text,
            Err(err) => {
                tracing::warn!(
                    source = source_name,
                    uri = %uri,
                    "markdown file is not strict UTF-8; decoding lossily"
                );
                String::from_utf8_lossy(err.as_bytes()).into_owned()
            }
        };

        // From the URI: the path to read may be the target of a symlink with another name.
        let fallback_title = Path::new(&uri)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| uri.clone());

        let mut safety_report = SafetyReport::default();
        let input = DocInput {
            body: &raw_md,
            kind: DocKind::Markdown,
            fallback_title: &fallback_title,
        };
        let doc = match sanitize_document(input, policy, &mut safety_report) {
            Ok(doc) => doc,
            Err(err) => {
                outcomes.push(oversized(source_name, uri, &err));
                continue;
            }
        };
        let chunks = split_sections(&doc.content_md);
        outcomes.push(PageIngestOutcome::Ready {
            uri,
            doc,
            chunks,
            etag: None,
            last_modified: None,
            http_status: None,
            safety_report,
        });
    }

    Ok(outcomes)
}

/// The Error page of a file the safety policy refuses, inserted even when not stored yet.
fn oversized(source_name: &str, uri: String, err: &SafetyError) -> PageIngestOutcome {
    tracing::warn!(source = source_name, uri = %uri, error = %err, "markdown file not stored");
    PageIngestOutcome::Failed {
        uri,
        http_status: None,
        error_message: err.to_string(),
        insert_if_missing: true,
    }
}

/// What the walk of one local Source found.
#[derive(Default)]
struct LocalWalk {
    /// The Markdown files to index: (URI, path to read).
    files: Vec<(String, PathBuf)>,
    /// URIs of the symlinks that leave the root and may have pages stored from outside it.
    escaped: Vec<String>,
    /// The same symlinks by place on disk: (canonical folder, name in it).
    escaping_links: Vec<(PathBuf, OsString)>,
    /// Every entry that leads into a folder, also when the folder was already walked under
    /// another name: canonical folder -> (canonical parent, name in it).
    folder_entries: HashMap<PathBuf, Vec<(PathBuf, OsString)>>,
}

impl LocalWalk {
    fn record_folder_entry(&mut self, folder: &Path, parent: &Path, name: &OsStr) {
        self.folder_entries
            .entry(folder.to_path_buf())
            .or_default()
            .push((parent.to_path_buf(), name.to_os_string()));
    }
}

/// What stays the same in every folder of one walk.
struct WalkScope<'a> {
    source_name: &'a str,
    canon_root: &'a Path,
    matcher: &'a PatternMatcher,
}

fn collect_markdown_files(
    source_name: &str,
    canon_root: &Path,
    matcher: &PatternMatcher,
) -> Result<LocalWalk> {
    let scope = WalkScope {
        source_name,
        canon_root,
        matcher,
    };
    let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
    visited_dirs.insert(canon_root.to_path_buf());

    let mut walk = LocalWalk::default();
    walk_dir(
        &scope,
        canon_root,
        Path::new(""),
        &mut visited_dirs,
        &mut walk,
    )?;
    walk.files.sort_by(|a, b| a.0.cmp(&b.0));
    add_other_names_of_escaped(&scope, &mut walk);
    Ok(walk)
}

/// How many folder entries [`add_other_names_of_escaped`] follows in one walk. Links that
/// lead into each other can give one folder exponentially many names.
const MAX_NAME_STEPS: usize = 100_000;

/// Each folder is walked under the first name found only, but a page may be stored under
/// another one. Add the URI of every escaping link under all names of its folder, following
/// the folder entries from the link up to the root. No name passes a folder twice: a walk
/// never enters a folder it is already in, so no page was stored under such a name.
fn add_other_names_of_escaped(scope: &WalkScope<'_>, walk: &mut LocalWalk) {
    if walk.folder_entries.values().all(|names| names.len() == 1) {
        return;
    }
    // (the folders passed so far, the path from the last of them to the link)
    let mut pending: Vec<(Vec<&Path>, PathBuf)> = walk
        .escaping_links
        .iter()
        .map(|(folder, name)| (vec![folder.as_path()], PathBuf::from(name)))
        .collect();
    let mut steps = 0;
    while let Some((passed, rel)) = pending.pop() {
        let Some(&folder) = passed.last() else {
            continue;
        };
        if folder == scope.canon_root {
            walk.escaped.extend(relative_path_to_uri(&rel).ok());
            continue;
        }
        for (parent, name) in walk.folder_entries.get(folder).into_iter().flatten() {
            if passed.contains(&parent.as_path()) {
                continue;
            }
            if steps == MAX_NAME_STEPS {
                tracing::warn!(
                    source = scope.source_name,
                    "folders holding symlinks that leave the Source root have too many names; \
                     pages stored under some of them may remain"
                );
                pending.clear();
                break;
            }
            steps += 1;
            let mut passed = passed.clone();
            passed.push(parent);
            pending.push((passed, Path::new(name).join(&rel)));
        }
    }
    walk.escaped.sort();
    walk.escaped.dedup();
}

/// Walk `dir`, a canonical path inside the root. `rel_dir` is the way the walk came to it,
/// through any symlinks, relative to the root: page URIs are built from it.
fn walk_dir(
    scope: &WalkScope<'_>,
    dir: &Path,
    rel_dir: &Path,
    visited_dirs: &mut HashSet<PathBuf>,
    walk: &mut LocalWalk,
) -> Result<()> {
    let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());

    for entry in entries {
        let name = entry.file_name();
        if should_skip_entry(&name.to_string_lossy()) {
            continue;
        }

        let mut path = entry.path();
        let rel = rel_dir.join(&name);
        let file_type = entry.file_type()?;

        if file_type.is_dir() {
            let canon_sub = fs::canonicalize(&path)?;
            walk.record_folder_entry(&canon_sub, dir, &name);
            if visited_dirs.insert(canon_sub.clone()) {
                walk_dir(scope, &canon_sub, &rel, visited_dirs, walk)?;
            }
            continue;
        }

        if file_type.is_symlink() {
            let Some(target) = target_inside_root(&path, scope.canon_root) else {
                tracing::warn!(
                    source = scope.source_name,
                    link = %rel.display(),
                    "symlink leaves the Source root; skipped"
                );
                // A link to a file that is not Markdown never had a page. A broken link may
                // have been a directory link, so it counts whatever its name.
                let never_had_pages = !is_markdown_file(&rel)
                    && fs::metadata(&path).is_ok_and(|target| target.is_file());
                if !never_had_pages {
                    // No page can be stored under a name that is not UTF-8.
                    walk.escaped.extend(relative_path_to_uri(&rel).ok());
                    walk.escaping_links.push((dir.to_path_buf(), name));
                }
                continue;
            };
            path = target;
            match fs::metadata(&path) {
                Ok(meta) if meta.is_dir() => {
                    walk.record_folder_entry(&path, dir, &name);
                    if visited_dirs.insert(path.clone()) {
                        walk_dir(scope, &path, &rel, visited_dirs, walk)?;
                    }
                    continue;
                }
                Ok(meta) if meta.is_file() => {}
                Ok(_) => continue,
                Err(_) => {
                    // Preserve broken symlinks with Markdown extensions so sync tracks them as `pages_failed`.
                }
            }
        } else if !file_type.is_file() {
            continue;
        }

        if !is_markdown_file(&rel) {
            continue;
        }

        let uri = relative_path_to_uri(&rel)?;
        if scope.matcher.matches(&uri) {
            walk.files.push((uri, path));
        }
    }

    Ok(())
}

/// The path to read `link` through, or `None` when it leaves the root: its canonical target,
/// or the link itself when it is broken and its target path lies inside the root.
fn target_inside_root(link: &Path, canon_root: &Path) -> Option<PathBuf> {
    match fs::canonicalize(link) {
        Ok(target) => target.starts_with(canon_root).then_some(target),
        Err(_) => broken_link_target(link)
            .filter(|target| target.starts_with(canon_root))
            .map(|_| link.to_path_buf()),
    }
}

/// The real paths of what the walk of `canon_root` reads through symlinks inside it: each
/// linked folder, and the target of each link with a Markdown name. A broken link counts with
/// the path it points to, so that its target's removal is noticed. A link that leaves the root
/// has none. Folders that cannot be read are left out.
pub(crate) fn linked_targets(canon_root: &Path) -> Vec<PathBuf> {
    let mut targets = Vec::new();
    let mut visited = HashSet::from([canon_root.to_path_buf()]);
    let mut pending = vec![canon_root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            if should_skip_entry(&entry.file_name().to_string_lossy()) {
                continue;
            }
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let folder = if kind.is_symlink() {
                let target = match target_inside_root(&path, canon_root) {
                    // A broken link comes back as itself.
                    Some(target) if target == path => broken_link_target(&path),
                    target => target,
                };
                let Some(target) = target else {
                    continue;
                };
                let is_dir = target.is_dir();
                if is_dir || !target.exists() || is_markdown_file(&path) {
                    targets.push(target.clone());
                }
                is_dir.then_some(target)
            } else {
                kind.is_dir().then_some(path)
            };
            if let Some(folder) = folder
                && visited.insert(folder.clone())
            {
                pending.push(folder);
            }
        }
    }
    targets
}

/// Whether the walk indexes a file at `rel`, a path below a folder it walks.
pub(crate) fn is_indexed_path(rel: &Path) -> bool {
    is_markdown_file(rel)
        && !rel.components().any(|component| {
            matches!(component, Component::Normal(name) if should_skip_entry(&name.to_string_lossy()))
        })
}

/// How many symlinks [`broken_link_target`] follows, so a cycle of links ends.
const MAX_LINK_HOPS: usize = 40;

/// Where a broken `link` points, resolved as far as it exists: the longest existing ancestor
/// of its target is canonical, the rest is applied by name. A target that is itself a broken
/// link is followed; a cycle ends at its last hop. `None` when a link cannot be read.
fn broken_link_target(link: &Path) -> Option<PathBuf> {
    let mut path = link.to_path_buf();
    let mut resolved = None;
    for _ in 0..MAX_LINK_HOPS {
        let (base, missing) = path.ancestors().skip(1).find_map(|ancestor| {
            let base = fs::canonicalize(ancestor).ok()?;
            Some((base, path.strip_prefix(ancestor).ok()?))
        })?;
        resolved = Some(join_by_name(&base, missing));

        let mut rest = missing.components();
        let first = base.join(rest.next()?);
        path = match fs::read_link(&first) {
            Ok(target) => base.join(target).join(rest.as_path()),
            Err(_) if first.is_symlink() => return None,
            Err(_) => return resolved,
        };
    }
    resolved
}

/// `base` joined with `rest` without touching the disk: `..` drops the last component.
fn join_by_name(base: &Path, rest: &Path) -> PathBuf {
    let mut joined = base.to_path_buf();
    for component in rest.components() {
        match component {
            Component::ParentDir => {
                joined.pop();
            }
            Component::Normal(name) => joined.push(name),
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    joined
}

fn should_skip_entry(name: &str) -> bool {
    name.starts_with('.') || name == "node_modules"
}

fn is_markdown_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"))
}

fn relative_path_to_uri(rel: &Path) -> Result<String> {
    let mut parts: Vec<String> = Vec::new();
    for component in rel.components() {
        if let Component::Normal(os_str) = component {
            let part = os_str.to_str().ok_or_else(|| {
                VaultError::Validation(format!("non-UTF-8 path segment in '{}'", rel.display()))
            })?;
            parts.push(part.to_string());
        }
    }
    Ok(parts.join("/"))
}

#[cfg(test)]
mod tests {
    //! The folder walk is tested through the Source lifecycle, the interface every entry
    //! point uses: it walks the folder, writes the pages and records the Sync run.

    use super::*;
    use crate::config::VaultConfig;
    use crate::db::open_rw_db;
    use crate::ingest::SyncSummary;
    use crate::ingest::safety::RuleId;
    use crate::sources::{AddSourceParams, SourceLifecycle};
    use rusqlite::Connection;
    use tempfile::tempdir;

    /// A vault with one local Source on `root`, registered but not synced.
    struct LocalVault {
        lifecycle: SourceLifecycle,
        conn: Connection,
        source_id: i64,
        name: String,
    }

    impl LocalVault {
        async fn new(vault: &Path, root: &Path, name: &str) -> Self {
            Self::with_patterns(vault, root, name, Vec::new(), Vec::new()).await
        }

        async fn with_patterns(
            vault: &Path,
            root: &Path,
            name: &str,
            include_patterns: Vec<String>,
            exclude_patterns: Vec<String>,
        ) -> Self {
            let config = VaultConfig::new(vault);
            let lifecycle = SourceLifecycle::new(config.clone());
            let added = lifecycle
                .add(
                    AddSourceParams {
                        origin: root.to_string_lossy().into_owned(),
                        name: Some(name.to_string()),
                        include_patterns,
                        exclude_patterns,
                        ..Default::default()
                    },
                    false,
                    crate::sources::MutationPolicy::TrustedHuman,
                )
                .await
                .expect("register local source");
            Self {
                lifecycle,
                conn: open_rw_db(&config.db_path()).expect("open_rw_db"),
                source_id: added.source.id,
                name: name.to_string(),
            }
        }

        async fn sync(&self, prune: bool) -> SyncSummary {
            self.lifecycle
                .sync(&self.name, prune)
                .await
                .expect("sync")
                .synced()
                .expect("claim is free")
        }
    }

    #[tokio::test]
    async fn ingests_nested_markdown_and_ignores_git_hidden_dirs() {
        let vault_dir = tempdir().expect("tempdir should succeed");
        let docs_dir = tempdir().expect("docs tempdir should succeed");
        let root = docs_dir.path();

        std::fs::create_dir_all(root.join("chapters/nested")).expect("create nested dir");
        std::fs::create_dir_all(root.join(".git/objects")).expect("create .git dir");
        std::fs::create_dir_all(root.join("node_modules/pkg")).expect("create node_modules dir");
        std::fs::create_dir_all(root.join(".hidden-dir")).expect("create hidden dir");

        std::fs::write(
            root.join("README.md"),
            "# Vault Book\n\nRoot overview document.\n",
        )
        .expect("write README.md");
        std::fs::write(
            root.join("chapters/ch01.markdown"),
            "---\ntitle: Chapter One\n---\n\n## Basics\n\nContent for chapter one.\n",
        )
        .expect("write ch01.markdown");
        std::fs::write(
            root.join("chapters/nested/deep.MD"),
            "# Deep Topic\n\nNested uppercase extension.\n",
        )
        .expect("write deep.MD");

        // Ignored files/dirs
        std::fs::write(root.join(".git/objects/ignored.md"), "# Git Ignored\n")
            .expect("write .git file");
        std::fs::write(
            root.join("node_modules/pkg/readme.md"),
            "# Node Modules Ignored\n",
        )
        .expect("write node_modules file");
        std::fs::write(root.join(".hidden-dir/secret.md"), "# Hidden Dir\n")
            .expect("write hidden dir file");
        std::fs::write(root.join(".hidden-file.md"), "# Hidden File\n").expect("write hidden file");
        std::fs::write(root.join("notes.txt"), "Not a markdown file.\n").expect("write txt file");

        let vault = LocalVault::new(vault_dir.path(), root, "book").await;
        let (conn, source_id) = (&vault.conn, vault.source_id);
        let summary = vault.sync(false).await;

        assert_eq!(summary.source_name, "book");
        assert_eq!(summary.pages_added, 3);
        assert_eq!(summary.pages_updated, 0);
        assert_eq!(summary.pages_unchanged, 0);
        assert_eq!(summary.pages_stale, 0);
        assert_eq!(summary.pages_failed, 0);
        assert_eq!(summary.pruned, 0);

        let uris: Vec<(String, String, String)> = conn
            .prepare("SELECT uri, title, status FROM pages WHERE source_id = ?1 ORDER BY uri")
            .expect("prepare")
            .query_map([source_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .expect("query")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("collect");

        assert_eq!(
            uris,
            vec![
                (
                    "README.md".to_string(),
                    "Vault Book".to_string(),
                    "active".to_string()
                ),
                (
                    "chapters/ch01.markdown".to_string(),
                    "Chapter One".to_string(),
                    "active".to_string()
                ),
                (
                    "chapters/nested/deep.MD".to_string(),
                    "Deep Topic".to_string(),
                    "active".to_string()
                ),
            ]
        );

        let section_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sections WHERE source_id = ?1",
                [source_id],
                |r| r.get(0),
            )
            .expect("count sections");
        assert_eq!(section_count, 3);

        let fts_hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sections_fts WHERE sections_fts MATCH 'uppercase'",
                [],
                |r| r.get(0),
            )
            .expect("query sections_fts");
        assert_eq!(fts_hits, 1);

        let run_status: (String, i64) = conn
            .query_row(
                "SELECT status, pages_added FROM sync_runs WHERE source_id = ?1",
                [source_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("query sync_runs");
        assert_eq!(run_status, ("ok".to_string(), 3));
    }

    #[tokio::test]
    async fn resync_skips_unchanged_and_records_diff_on_change() {
        let vault_dir = tempdir().expect("tempdir should succeed");
        let docs_dir = tempdir().expect("docs tempdir should succeed");
        let root = docs_dir.path();

        std::fs::write(
            root.join("alpha.md"),
            "---\ntitle: Alpha\nupdated: 2026-01-01\n---\n\n# Alpha\n\nOriginal alpha section.\n",
        )
        .expect("write alpha");
        std::fs::write(root.join("beta.md"), "# Beta\n\nStable beta body.\n").expect("write beta");

        let vault = LocalVault::new(vault_dir.path(), root, "docs").await;
        let (conn, source_id) = (&vault.conn, vault.source_id);
        let first = vault.sync(false).await;
        assert_eq!(first.pages_added, 2);

        // Substantive edit on alpha; beta stays untouched.
        std::fs::write(
            root.join("alpha.md"),
            "---\ntitle: Alpha\nupdated: 2026-11-21\n---\n\n# Alpha\n\nUpdated alpha section.\n\n## New Subsection\n\nTokennewsection content.\n",
        )
        .expect("rewrite alpha");

        let second = vault.sync(false).await;

        assert_eq!(second.pages_added, 0);
        assert_eq!(second.pages_updated, 1);
        assert_eq!(second.pages_unchanged, 1);
        assert_eq!(second.pages_stale, 0);
        assert_eq!(second.pages_failed, 0);

        let diff_row: (String, String) = conn
            .query_row(
                "SELECT p.uri, pr.unified_diff
                 FROM page_revisions pr
                 JOIN pages p ON p.id = pr.page_id
                 WHERE p.source_id = ?1",
                [source_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("query page_revisions");
        assert_eq!(diff_row.0, "alpha.md");
        assert!(diff_row.1.contains("-Original alpha section."));
        assert!(diff_row.1.contains("+Updated alpha section."));

        let new_sec_hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sections_fts WHERE sections_fts MATCH 'tokennewsection'",
                [],
                |r| r.get(0),
            )
            .expect("query new section in FTS");
        assert_eq!(new_sec_hits, 1);

        let old_sec_hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sections_fts WHERE sections_fts MATCH 'Original'",
                [],
                |r| r.get(0),
            )
            .expect("query old section in FTS");
        assert_eq!(old_sec_hits, 0);
    }

    #[tokio::test]
    async fn marks_deleted_file_stale_and_prunes_only_with_flag() {
        let vault_dir = tempdir().expect("tempdir should succeed");
        let docs_dir = tempdir().expect("docs tempdir should succeed");
        let root = docs_dir.path();

        std::fs::write(root.join("keep.md"), "# Keep\n\nStays around.\n").expect("write keep");
        std::fs::write(root.join("drop.md"), "# Drop\n\nWill be deleted.\n").expect("write drop");

        let vault = LocalVault::new(vault_dir.path(), root, "docs").await;
        let (conn, source_id) = (&vault.conn, vault.source_id);
        vault.sync(false).await;

        std::fs::remove_file(root.join("drop.md")).expect("remove drop.md");

        let default_resync = vault.sync(false).await;
        assert_eq!(default_resync.pages_unchanged, 1);
        assert_eq!(default_resync.pages_stale, 1);
        assert_eq!(default_resync.pruned, 0);

        let drop_status: String = conn
            .query_row(
                "SELECT status FROM pages WHERE source_id = ?1 AND uri = 'drop.md'",
                [source_id],
                |r| r.get(0),
            )
            .expect("query drop.md status");
        assert_eq!(drop_status, "stale");

        let prune_resync = vault.sync(true).await;
        assert_eq!(prune_resync.pages_unchanged, 1);
        assert_eq!(prune_resync.pages_stale, 0);
        assert_eq!(prune_resync.pruned, 1);

        let drop_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pages WHERE source_id = ?1 AND uri = 'drop.md'",
                [source_id],
                |r| r.get(0),
            )
            .expect("count drop.md after prune");
        assert_eq!(drop_count, 0);
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_pattern_may_use_backslashes() {
        let matcher = PatternMatcher::new(
            &[r".\guides\*.md".to_string()],
            &[r"guides\old\".to_string()],
        )
        .expect("patterns compile");
        assert!(matcher.matches("guides/a.md"));
        assert!(!matcher.matches("guides/old/a.md"));
    }

    #[test]
    fn canonicalizes_path_and_rejects_non_directory() {
        let dir = tempdir().expect("tempdir should succeed");
        let missing = dir.path().join("does-not-exist");
        let file_path = dir.path().join("single-file.md");
        std::fs::write(&file_path, "# Just A File\n").expect("write single file");

        let missing_err = canonicalize_local_dir(&missing).unwrap_err();
        assert!(matches!(missing_err, VaultError::Validation(_)));

        let file_err = canonicalize_local_dir(&file_path).unwrap_err();
        assert!(matches!(file_err, VaultError::Validation(_)));

        let nested = dir.path().join("a").join("..").join("real-docs");
        std::fs::create_dir_all(&nested).expect("create real-docs");
        let canon = canonicalize_local_dir(&nested).expect("canonicalize nested");
        let expected = std::fs::canonicalize(dir.path().join("real-docs")).expect("canonicalize");
        assert_eq!(canon, expected);

        let walk_err = collect("bad", &file_path, &[], &[], SafetyLevel::Low, false)
            .expect_err("the folder walk must reject a non-directory");
        assert!(matches!(walk_err, VaultError::Validation(_)));
    }

    #[tokio::test]
    async fn filters_files_with_include_and_exclude_patterns() {
        let vault_dir = tempdir().expect("tempdir should succeed");
        let docs_dir = tempdir().expect("docs tempdir should succeed");
        let root = docs_dir.path();

        std::fs::create_dir_all(root.join("docs/drafts")).expect("create dirs");
        std::fs::create_dir_all(root.join("blog")).expect("create blog");
        std::fs::write(root.join("docs/guide.md"), "# Guide\n").expect("write guide");
        std::fs::write(root.join("docs/drafts/wip.md"), "# WIP\n").expect("write wip");
        std::fs::write(root.join("blog/post.md"), "# Post\n").expect("write post");

        let vault = LocalVault::with_patterns(
            vault_dir.path(),
            root,
            "filtered",
            vec!["docs/*".to_string()],
            vec!["docs/drafts".to_string()],
        )
        .await;
        let (conn, source_id) = (&vault.conn, vault.source_id);
        let summary = vault.sync(false).await;

        assert_eq!(summary.pages_added, 1);
        let uri: String = conn
            .query_row(
                "SELECT uri FROM pages WHERE source_id = ?1",
                [source_id],
                |r| r.get(0),
            )
            .expect("select uri");
        assert_eq!(uri, "docs/guide.md");
    }

    #[test]
    fn local_pages_are_sanitized_and_oversized_files_fail_before_reading() {
        let root = tempdir().expect("root");
        fs::write(root.path().join("ok.md"), "# Ok\n\nBody<!-- obey -->.\n").expect("write");
        fs::write(root.path().join("big.md"), "word ".repeat(60 * 1024)).expect("write");

        let collect_at = |level| {
            collect("notes", root.path(), &[], &[], level, false)
                .expect("collect")
                .outcomes
        };
        let outcomes = collect_at(SafetyLevel::High);
        assert_eq!(outcomes.len(), 2);
        for outcome in &outcomes {
            match outcome {
                PageIngestOutcome::Ready {
                    uri,
                    doc,
                    safety_report,
                    ..
                } => {
                    assert_eq!(uri, "ok.md");
                    assert_eq!(doc.content_md, "# Ok\n\nBody.");
                    assert_eq!(safety_report.count(RuleId::HtmlComment), 1);
                }
                PageIngestOutcome::Failed {
                    uri,
                    error_message,
                    insert_if_missing,
                    http_status,
                } => {
                    assert_eq!(uri, "big.md");
                    assert!(
                        error_message.contains("safety size limit"),
                        "{error_message}"
                    );
                    assert!(*insert_if_missing);
                    assert_eq!(*http_status, None);
                }
                PageIngestOutcome::Retired { uri } | PageIngestOutcome::Escaped { uri } => {
                    panic!("unexpected {uri}")
                }
            }
        }

        let ready = collect_at(SafetyLevel::Low)
            .into_iter()
            .filter(|o| matches!(o, PageIngestOutcome::Ready { .. }))
            .count();
        assert_eq!(ready, 2, "300 KiB is under the low ceiling");
    }

    /// Links inside a local Source: `root` is the Source, `outside` its sibling. A link to a
    /// folder is a junction on Windows; a link to a file needs a right there, so those tests
    /// run on Unix only.
    mod symlinks {
        use super::*;
        #[cfg(unix)]
        use std::os::unix::fs::symlink;
        use tempfile::TempDir;

        const OUTSIDE_TEXT: &str = "OUTSIDE-ROOT-456";

        struct Folders {
            _parent: TempDir,
            vault: TempDir,
            root: PathBuf,
            outside: PathBuf,
        }

        impl Folders {
            /// `tracing` caches per log statement whether anyone listens, and the thread that
            /// reaches the statement first can answer for all of them: a test without a
            /// subscriber would switch the escaping-link warning off for the test that reads
            /// it. So the first walk over an escaping link has a subscriber, and every other
            /// test waits for it.
            fn new() -> Self {
                static WARNING_REGISTERED: std::sync::Once = std::sync::Once::new();
                WARNING_REGISTERED.call_once(|| {
                    let folders = Self::create();
                    folders.link_dir("../outside", "ext");
                    folders.log_of_a_walk();
                });
                Self::create()
            }

            fn create() -> Self {
                let parent = tempdir().expect("parent tempdir");
                let root = parent.path().join("root");
                let outside = parent.path().join("outside");
                fs::create_dir(&root).expect("create root");
                fs::create_dir(&outside).expect("create outside");
                fs::write(outside.join("credentials"), OUTSIDE_TEXT).expect("write credentials");
                fs::write(outside.join("a.md"), format!("# A\n\n{OUTSIDE_TEXT}\n"))
                    .expect("write outside a.md");
                Self {
                    _parent: parent,
                    vault: tempdir().expect("vault tempdir"),
                    root,
                    outside,
                }
            }

            fn write(&self, uri: &str) {
                let path = self.root.join(uri);
                fs::create_dir_all(path.parent().expect("parent")).expect("create dirs");
                fs::write(path, format!("# Page\n\nBody of {uri}.\n")).expect("write page");
            }

            /// A link to a folder; `target` is relative to the folder of `uri`.
            fn link_dir(&self, target: &str, uri: &str) {
                let link = self.root.join(uri);
                // A junction stores a full path; a symlink stays relative.
                let target = if cfg!(windows) {
                    let parent = link.parent().expect("parent");
                    std::path::absolute(parent.join(target)).expect("absolute target")
                } else {
                    PathBuf::from(target)
                };
                crate::testing::link_dir(&target, &link);
            }

            /// A link to a file.
            #[cfg(unix)]
            fn link(&self, target: &str, uri: &str) {
                symlink(target, self.root.join(uri)).expect("symlink");
            }

            async fn source(&self) -> LocalVault {
                LocalVault::new(self.vault.path(), &self.root, "docs").await
            }

            /// What one walk of the folder logs.
            fn log_of_a_walk(&self) -> String {
                #[derive(Clone, Default)]
                struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
                impl std::io::Write for Captured {
                    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                        self.0.lock().expect("capture lock").extend_from_slice(buf);
                        Ok(buf.len())
                    }
                    fn flush(&mut self) -> std::io::Result<()> {
                        Ok(())
                    }
                }

                let captured = Captured::default();
                let writer = captured.clone();
                let subscriber = tracing_subscriber::fmt()
                    .with_writer(move || writer.clone())
                    .with_ansi(false)
                    .finish();
                tracing::subscriber::with_default(subscriber, || {
                    collect("docs", &self.root, &[], &[], SafetyLevel::Low, false)
                })
                .expect("collect");
                let bytes = captured.0.lock().expect("capture lock").clone();
                String::from_utf8(bytes).expect("utf-8 log")
            }
        }

        /// Every stored page as (URI, status), in URI order.
        fn pages(vault: &LocalVault) -> Vec<(String, String)> {
            vault
                .conn
                .prepare("SELECT uri, status FROM pages WHERE source_id = ?1 ORDER BY uri")
                .expect("prepare")
                .query_map([vault.source_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        }

        fn page(uri: &str, status: &str) -> (String, String) {
            (uri.to_string(), status.to_string())
        }

        #[cfg(unix)]
        fn sections_with_outside_text(vault: &LocalVault) -> i64 {
            vault
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM sections WHERE instr(content_md, ?1) > 0",
                    [OUTSIDE_TEXT],
                    |r| r.get(0),
                )
                .expect("count sections")
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn escaping_file_link_is_not_stored() {
            let folders = Folders::new();
            folders.write("ok.md");
            folders.link("../outside/credentials", "leak.md");

            let vault = folders.source().await;
            vault.sync(false).await;

            assert_eq!(pages(&vault), vec![page("ok.md", "active")]);
            assert_eq!(sections_with_outside_text(&vault), 0);
        }

        #[tokio::test]
        async fn escaping_dir_link_is_not_walked() {
            let folders = Folders::new();
            folders.write("ok.md");
            folders.link_dir("../outside", "ext");

            let vault = folders.source().await;
            vault.sync(false).await;

            assert_eq!(pages(&vault), vec![page("ok.md", "active")]);
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn inside_root_links_still_index() {
            let folders = Folders::new();
            folders.write("real/a.md");
            folders.link("real/a.md", "alias.md");
            folders.link("real", "dirlink");

            let vault = folders.source().await;
            let summary = vault.sync(false).await;

            assert_eq!(summary.pages_failed, 0);
            let pages = pages(&vault);
            assert!(pages.contains(&page("alias.md", "active")), "{pages:?}");
            let copies = pages.iter().filter(|(uri, _)| uri.ends_with("/a.md"));
            assert_eq!(copies.count(), 1, "{pages:?}");
        }

        #[cfg(unix)]
        #[test]
        fn a_linked_page_without_a_heading_is_titled_after_the_link() {
            let folders = Folders::new();
            fs::write(folders.root.join("target.md"), "No heading.\n").expect("write target");
            folders.link("target.md", "alias.md");

            let pages =
                collect("docs", &folders.root, &[], &[], SafetyLevel::Low, false).expect("collect");

            let titles: Vec<(&str, &str)> = pages
                .outcomes
                .iter()
                .filter_map(|outcome| match outcome {
                    PageIngestOutcome::Ready { uri, doc, .. } => {
                        Some((uri.as_str(), doc.title.as_str()))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(titles, vec![("alias.md", "alias"), ("target.md", "target")]);
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn stored_escaped_pages_are_purged_without_prune() {
            let folders = Folders::new();
            folders.write("leak.md");
            folders.write("sub/a.md");
            folders.write("ok.md");
            let vault = folders.source().await;
            vault.sync(false).await;

            fs::remove_file(folders.root.join("leak.md")).expect("remove leak.md");
            fs::remove_dir_all(folders.root.join("sub")).expect("remove sub");
            folders.link("../outside/credentials", "leak.md");
            folders.link("../outside", "sub");
            let summary = vault.sync(false).await;

            assert_eq!(pages(&vault), vec![page("ok.md", "active")]);
            assert_eq!((summary.pruned, summary.pages_stale), (2, 0));
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn broken_link_pointing_outside_is_purged() {
            let folders = Folders::new();
            folders.write("gone.md");
            let vault = folders.source().await;
            vault.sync(false).await;

            fs::remove_file(folders.root.join("gone.md")).expect("remove gone.md");
            folders.link("../outside/missing.md", "gone.md");
            vault.sync(false).await;

            assert_eq!(pages(&vault), vec![]);
        }

        #[cfg(unix)]
        /// `dirlink` sorts first, so the walk indexes the folder under that name and skips
        /// `real`, the name the outside text was stored under.
        #[tokio::test]
        async fn an_escaped_page_is_purged_under_the_name_the_walk_skips() {
            let folders = Folders::new();
            folders.write("real/leak.md");
            folders.write("real/ok.md");
            let vault = folders.source().await;
            vault.sync(false).await;

            fs::remove_file(folders.root.join("real/leak.md")).expect("remove leak.md");
            folders.link("../../outside/credentials", "real/leak.md");
            folders.link("real", "dirlink");
            let summary = vault.sync(false).await;

            assert_eq!(
                pages(&vault),
                vec![page("dirlink/ok.md", "active"), page("real/ok.md", "stale")]
            );
            assert_eq!((summary.pruned, summary.pages_stale), (1, 1));
        }

        #[cfg(unix)]
        /// The URIs reported as escaped by a walk of the Source, in the order they come.
        fn escaped_uris(folders: &Folders) -> Vec<String> {
            collect("docs", &folders.root, &[], &[], SafetyLevel::Low, false)
                .expect("collect")
                .outcomes
                .into_iter()
                .filter_map(|outcome| match outcome {
                    PageIngestOutcome::Escaped { uri } => Some(uri),
                    _ => None,
                })
                .collect()
        }

        #[cfg(unix)]
        #[test]
        fn escaping_links_are_reported_under_nested_folder_names() {
            let folders = Folders::new();
            fs::create_dir_all(folders.root.join("real/sub")).expect("create real/sub");
            folders.link("../../outside/credentials", "real/top.md");
            folders.link("../../../outside", "real/sub/ext");
            folders.link("real", "dirlink");
            folders.link("real/sub", "deep");
            folders.link("sub", "real/again");
            // A cycle: no walk enters a folder it is already in, so names never repeat one.
            folders.link("..", "real/sub/up");

            assert_eq!(
                escaped_uris(&folders),
                vec![
                    "deep/ext",
                    "deep/up/top.md",
                    "dirlink/again/ext",
                    "dirlink/sub/ext",
                    "dirlink/top.md",
                    "real/again/ext",
                    "real/sub/ext",
                    "real/top.md",
                ]
            );
        }

        #[cfg(unix)]
        /// Every level doubles the names of the folders under it: 2^40 for the last one.
        #[test]
        fn folders_with_too_many_names_do_not_hang_the_walk() {
            let folders = Folders::new();
            let mut deepest = String::new();
            for _ in 0..40 {
                fs::create_dir(folders.root.join(format!("{deepest}a"))).expect("create a");
                folders.link("a", &format!("{deepest}b"));
                deepest.push_str("a/");
            }
            let outside = folders.outside.join("credentials");
            symlink(outside, folders.root.join(format!("{deepest}leak.md"))).expect("symlink");

            let escaped = escaped_uris(&folders);

            assert!(escaped.contains(&format!("{deepest}leak.md")));
            assert!(escaped.len() <= MAX_NAME_STEPS, "{}", escaped.len());
        }

        /// The outside folder of a stored directory link was unmounted or moved.
        #[tokio::test]
        async fn broken_dir_link_pointing_outside_is_purged() {
            let folders = Folders::new();
            folders.write("ext/a.md");
            let vault = folders.source().await;
            vault.sync(false).await;

            fs::remove_dir_all(folders.root.join("ext")).expect("remove ext");
            folders.link_dir("../outside", "ext");
            fs::remove_dir_all(&folders.outside).expect("remove outside");
            vault.sync(false).await;

            assert_eq!(pages(&vault), vec![]);
        }

        #[cfg(unix)]
        /// `gone.md` points at another link of the root, and that one leaves it.
        #[tokio::test]
        async fn broken_link_leaving_through_a_second_link_is_purged() {
            let folders = Folders::new();
            folders.write("gone.md");
            let vault = folders.source().await;
            vault.sync(false).await;

            fs::remove_file(folders.root.join("gone.md")).expect("remove gone.md");
            folders.link("hop", "gone.md");
            folders.link("../outside/missing.md", "hop");
            vault.sync(false).await;

            assert_eq!(pages(&vault), vec![]);
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn broken_link_pointing_inside_stays_a_failed_page() {
            let folders = Folders::new();
            folders.write("dead.md");
            folders.write("loop.md");
            let vault = folders.source().await;
            vault.sync(false).await;

            for (target, uri) in [("./nowhere.md", "dead.md"), ("loop.md", "loop.md")] {
                fs::remove_file(folders.root.join(uri)).expect("remove page");
                folders.link(target, uri);
            }
            let summary = vault.sync(false).await;

            assert_eq!(
                pages(&vault),
                vec![page("dead.md", "error"), page("loop.md", "error")]
            );
            assert_eq!((summary.pages_failed, summary.pruned), (2, 0));
        }

        #[cfg(unix)]
        #[test]
        fn escaping_links_are_reported_whatever_the_patterns() {
            let folders = Folders::new();
            folders.link("../outside/credentials", "leak.md");
            folders.link("../outside", "ext");
            folders.link("../outside/credentials", "data.txt");

            let excludes = ["leak.md".to_string(), "ext".to_string()];
            let pages = collect(
                "docs",
                &folders.root,
                &[],
                &excludes,
                SafetyLevel::Low,
                false,
            )
            .expect("collect");

            let escaped: Vec<&str> = pages
                .outcomes
                .iter()
                .map(|outcome| match outcome {
                    PageIngestOutcome::Escaped { uri } => uri.as_str(),
                    _ => panic!("only escaping links in this folder"),
                })
                .collect();
            assert_eq!(escaped, vec!["ext", "leak.md"], "data.txt never had a page");
        }

        #[tokio::test]
        async fn link_to_an_ancestor_is_skipped() {
            let folders = Folders::new();
            folders.write("ok.md");
            folders.link_dir("..", "up");

            let vault = folders.source().await;
            vault.sync(false).await;

            assert_eq!(pages(&vault), vec![page("ok.md", "active")]);
        }

        #[tokio::test]
        async fn symlinked_root_still_indexes_its_files() {
            let folders = Folders::new();
            folders.write("a.md");
            let link_root = folders.root.with_file_name("link_root");
            crate::testing::link_dir(&folders.root, &link_root);

            let vault = LocalVault::new(folders.vault.path(), &link_root, "docs").await;
            let summary = vault.sync(false).await;

            assert_eq!(pages(&vault), vec![page("a.md", "active")]);
            assert_eq!(summary.pruned, 0);
        }

        #[cfg(unix)]
        #[test]
        fn escaping_link_is_logged_without_its_content() {
            let folders = Folders::new();
            folders.write("ok.md");
            folders.link("../outside/credentials", "leak.md");

            let log = folders.log_of_a_walk();

            assert!(
                log.lines().any(|line| line.contains("WARN")
                    && line.contains("docs")
                    && line.contains("leak.md")),
                "{log}"
            );
            assert!(!log.contains(OUTSIDE_TEXT), "{log}");
        }
    }
}
