//! Context packs: a documentation excerpt that can be committed, checked against the
//! vault and rebuilt. Everything here only reads the vault.

mod check;
mod format;
mod select;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::io::{Read as _, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::config::VaultConfig;
use crate::error::{Result, VaultError};
use crate::escape::{escape_json, format_terminal_escaped};
use crate::fsutil::StagedFile;
#[cfg(not(any(unix, windows)))]
use crate::fsutil::resolves_to_same_path as same_file;
use check::Verdict;
use format::ParsedPack;

/// The word budget when `--max-words` is not given.
pub const DEFAULT_MAX_WORDS: u64 = 3000;

/// What `build` tells its user to change when the word budget is the problem.
const BUILD_BUDGET: &str = "--max-words";

/// The same for `refresh`, which takes the budget from the manifest and has no option.
const REFRESH_BUDGET: &str =
    "the budget with `citadel pack build ... --max-words N --output <file> --force`";

/// Largest pack file read or written.
const MAX_PACK_BYTES: u64 = 16 * 1024 * 1024;

/// A pack just rendered, with what its summary line says.
struct Built {
    text: String,
    sections: usize,
    words: u64,
    sources: BTreeSet<String>,
}

impl Built {
    fn summary(&self) -> String {
        let sources: Vec<&str> = self.sources.iter().map(String::as_str).collect();
        format!(
            "{}, {} from {}",
            counted(self.sections as u64, "Section"),
            counted(self.words, "word"),
            format_terminal_escaped(&sources.join(", "))
        )
    }
}

/// `n` of `noun`, in the singular for one.
fn counted(n: u64, noun: &str) -> String {
    let plural = if n == 1 { "" } else { "s" };
    format!("{n} {noun}{plural}")
}

fn assemble(
    config: &VaultConfig,
    terms: &str,
    sources: &[String],
    max_words: u64,
    budget: &str,
) -> Result<Built> {
    let sources: Vec<String> = sources
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let sections = select::select_sections(config, terms, &sources, max_words, budget)?;
    let text = format::render(terms, &sources, max_words, &sections)?;
    if text.len() as u64 > MAX_PACK_BYTES {
        return Err(VaultError::Validation(format!(
            "the pack would exceed 16 MiB; lower {budget}"
        )));
    }
    Ok(Built {
        sections: sections.len(),
        words: sections.iter().map(|s| s.word_count).sum(),
        sources: sections.into_iter().map(|s| s.source).collect(),
        text,
    })
}

/// `citadel pack build`: write the pack to `output`, or its exact bytes to `out`.
pub fn build<W: Write>(
    config: &VaultConfig,
    terms: &str,
    sources: &[String],
    max_words: u64,
    output: Option<&Path>,
    force: bool,
    out: &mut W,
) -> Result<()> {
    let Some(path) = output else {
        let built = assemble(config, terms, sources, max_words, BUILD_BUDGET)?;
        out.write_all(built.text.as_bytes())?;
        return Ok(());
    };
    let target = writable_target(config, path)?;
    if !force && target.symlink_metadata().is_ok() {
        return Err(VaultError::Validation(format!(
            "{} exists; pass --force to replace it",
            shown(path)
        )));
    }
    let built = assemble(config, terms, sources, max_words, BUILD_BUDGET)?;
    let expected = if force {
        Expected::Anything
    } else {
        Expected::Nothing
    };
    write_pack(config, path, &target, expected, &built.text)?;
    writeln!(out, "Wrote {}: {}.", shown(path), built.summary())?;
    Ok(())
}

#[derive(Serialize)]
struct Report {
    file: String,
    edited: bool,
    sections: Vec<SectionReport>,
    summary: Summary,
}

#[derive(Serialize)]
struct SectionReport {
    source: String,
    uri: String,
    heading_path: String,
    verdict: Verdict,
}

#[derive(Default, Serialize)]
struct Summary {
    current: usize,
    changed: usize,
    stale: usize,
    missing: usize,
}

/// `citadel pack check`: report how `file` compares with the vault. Returns whether the
/// pack is unedited and every Section is current.
pub fn check<W: Write>(config: &VaultConfig, file: &Path, json: bool, out: &mut W) -> Result<bool> {
    let (_, pack) = read_pack(file, file)?;
    let verdicts =
        check::verdicts(config, &pack.manifest.sections).map_err(|e| cannot("check", file, &e))?;
    let mut summary = Summary::default();
    let sections: Vec<SectionReport> = pack
        .manifest
        .sections
        .into_iter()
        .zip(verdicts)
        .map(|(entry, verdict)| {
            *match verdict {
                Verdict::Current => &mut summary.current,
                Verdict::Changed => &mut summary.changed,
                Verdict::Stale => &mut summary.stale,
                Verdict::Missing => &mut summary.missing,
            } += 1;
            SectionReport {
                source: entry.source,
                uri: entry.uri,
                heading_path: entry.heading_path,
                verdict,
            }
        })
        .collect();
    let clean = !pack.edited && summary.current == sections.len();
    let report = Report {
        file: file.to_string_lossy().into_owned(),
        edited: pack.edited,
        sections,
        summary,
    };
    if json {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|e| VaultError::Other(format!("cannot write the report: {e}")))?;
        writeln!(out, "{}", escape_json(&json))?;
    } else {
        write_report(out, file, &report)?;
    }
    Ok(clean)
}

fn write_report<W: Write>(out: &mut W, file: &Path, report: &Report) -> Result<()> {
    for section in report
        .sections
        .iter()
        .filter(|s| s.verdict != Verdict::Current)
    {
        writeln!(
            out,
            "{:<8} {} | {} | {}",
            section.verdict.as_str(),
            format_terminal_escaped(&section.source),
            format_terminal_escaped(&section.heading_path),
            format_terminal_escaped(&section.uri),
        )?;
    }
    if report.edited {
        writeln!(out, "edited   the file was changed after it was built")?;
    }
    let s = &report.summary;
    writeln!(
        out,
        "{}: {} current, {} changed, {} stale, {} missing.",
        shown(file),
        s.current,
        s.changed,
        s.stale,
        s.missing
    )?;
    Ok(())
}

/// `citadel pack refresh`: rebuild `file` from its own manifest. A failed rebuild leaves
/// the file as it was.
pub fn refresh<W: Write>(
    config: &VaultConfig,
    file: &Path,
    force: bool,
    out: &mut W,
) -> Result<()> {
    let target = writable_target(config, file)?;
    let (old, pack) = read_pack(&target, file)?;
    if pack.edited && !force {
        return Err(VaultError::Validation(format!(
            "{} was edited by hand; pass --force to discard the edits",
            shown(file)
        )));
    }
    let manifest = pack.manifest;
    let built = assemble(
        config,
        &manifest.terms,
        &manifest.sources,
        manifest.max_words,
        REFRESH_BUDGET,
    )
    .map_err(|e| cannot("refresh", file, &e))?;
    if built.text == old {
        writeln!(out, "{} is already up to date.", shown(file))?;
        return Ok(());
    }
    write_pack(config, file, &target, Expected::Text(old), &built.text)?;
    writeln!(out, "Refreshed {}: {}.", shown(file), built.summary())?;
    Ok(())
}

fn shown(path: &Path) -> String {
    format_terminal_escaped(&path.to_string_lossy())
}

/// The file a pack at `path` is written to, refused when it may not be. `path` is resolved
/// once, so every check and the write name the same file.
fn writable_target(config: &VaultConfig, path: &Path) -> Result<PathBuf> {
    let refuse = |why: &str| VaultError::Validation(format!("{} {why}", shown(path)));
    // `file_name` overlooks a trailing `/` or `/.`, which the system reads as a folder.
    let name = path
        .file_name()
        .filter(|name| {
            let typed = path.as_os_str().as_encoded_bytes();
            typed.ends_with(name.as_encoded_bytes())
        })
        .ok_or_else(|| refuse("does not name a file"))?;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let parent = std::fs::canonicalize(parent).map_err(|e| cannot("write", path, &e.into()))?;
    let target = parent.join(name);
    match std::fs::symlink_metadata(&target) {
        // A write through a symlink would replace a file the path does not name.
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(refuse("is a symlink; name the file itself"));
        }
        Ok(meta) if !meta.is_file() => return Err(refuse("is not a regular file")),
        Ok(_) => {}
        // Only this means nothing is there; any other error leaves that unknown.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(cannot("write", path, &e.into())),
    }
    if lies_inside(&parent, &config.data_dir) {
        return Err(refuse(
            "is inside the Citadel data directory; write the pack elsewhere",
        ));
    }
    if is_database_file(&parent, &target, &config.db_path()) {
        return Err(refuse("is the vault database; write the pack elsewhere"));
    }
    Ok(target)
}

/// An error that names the file it is about. `Other` adds no label of its own, so the
/// only one left is that of `error`.
fn cannot(verb: &str, path: &Path, error: &VaultError) -> VaultError {
    VaultError::Other(format!(
        "cannot {verb} {}: {}",
        shown(path),
        format_terminal_escaped(&error.to_string())
    ))
}

/// Whether the resolved folder `parent` is `dir` or lies under it. Folders are compared
/// as files on disk, so another letter case is seen too. A `dir` that does not resolve
/// holds nothing.
fn lies_inside(parent: &Path, dir: &Path) -> bool {
    std::fs::canonicalize(dir)
        .is_ok_and(|dir| parent.ancestors().any(|ancestor| same_file(ancestor, &dir)))
}

/// Whether `target`, in the resolved folder `parent`, is the database or a file SQLite
/// keeps for it (`-wal`, `-shm`, `-journal`, ...). Those lie beside the file the database
/// path leads to and start with its name, in any letter case. Hard links elsewhere are
/// recognised by identity.
fn is_database_file(parent: &Path, target: &Path, db: &Path) -> bool {
    let db = std::fs::canonicalize(db).unwrap_or_else(|_| db.to_path_buf());
    let lower = |path: &Path| {
        path.file_name()
            .map(|name| name.to_string_lossy().to_lowercase())
    };
    let beside = db.parent().is_some_and(|dir| same_file(parent, dir))
        && matches!(
            (lower(target), lower(&db)),
            (Some(target), Some(db)) if target.starts_with(&db)
        );
    beside
        || ["", "-wal", "-shm"].iter().any(|suffix| {
            let mut file = db.clone().into_os_string();
            file.push(suffix);
            same_file(target, Path::new(&file))
        })
}

#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(windows)]
fn same_file(a: &Path, b: &Path) -> bool {
    same_file::is_same_file(a, b).unwrap_or_else(|_| crate::fsutil::resolves_to_same_path(a, b))
}

/// What the target must still hold when the pack is put there.
enum Expected {
    /// Nothing: a build without `--force`.
    Nothing,
    /// The text the refresh started from.
    Text(String),
    /// Whatever a build with `--force` finds.
    Anything,
}

/// The one place a pack is written. The pack is staged first; then every check of
/// `writable_target` is made again, `target` being what they gave before the search.
fn write_pack(
    config: &VaultConfig,
    path: &Path,
    target: &Path,
    expected: Expected,
    text: &str,
) -> Result<()> {
    let changed = || {
        VaultError::Validation(format!(
            "{} changed while the pack was being built; run it again",
            shown(path)
        ))
    };
    let staged = StagedFile::new(target, text).map_err(|e| cannot("write", path, &e))?;
    #[cfg(test)]
    testing::reached("write");
    if writable_target(config, path)? != target {
        return Err(changed());
    }
    match expected {
        Expected::Nothing => staged.create().map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => changed(),
            _ => cannot("write", path, &e.into()),
        }),
        Expected::Text(old) => {
            if std::fs::read(target).map_or(true, |now| now != old.as_bytes()) {
                return Err(changed());
            }
            staged.replace().map_err(|e| cannot("write", path, &e))
        }
        Expected::Anything => staged.replace().map_err(|e| cannot("write", path, &e)),
    }
}

/// The text of a pack file and what it parses to.
/// Errors name it `named`, as the caller typed it.
fn read_pack(path: &Path, named: &Path) -> Result<(String, ParsedPack)> {
    let fail = |why: &str| cannot("read", named, &VaultError::Validation(why.to_string()));
    let failed = |e: std::io::Error| cannot("read", named, &e.into());
    // Checked before opening: opening a FIFO would block.
    let meta = std::fs::metadata(path).map_err(failed)?;
    if !meta.is_file() {
        return Err(fail("not a regular file"));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_PACK_BYTES + 1).read_to_end(&mut bytes))
        .map_err(failed)?;
    if bytes.len() as u64 > MAX_PACK_BYTES {
        return Err(fail("larger than 16 MiB"));
    }
    let text = String::from_utf8(bytes).map_err(|_| fail("not a citadel pack (not UTF-8)"))?;
    let pack = format::parse(&text).map_err(|why| fail(&why))?;
    Ok((text, pack))
}
