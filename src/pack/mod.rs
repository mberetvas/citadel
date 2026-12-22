//! Context packs: a documentation excerpt that can be committed, checked against the
//! vault and rebuilt. Everything here only reads the vault.

mod format;
mod select;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;

use crate::cli::escape::format_terminal_escaped;
use crate::config::VaultConfig;
use crate::error::{Result, VaultError};
use crate::fsutil::write_file_atomic;

/// The word budget when `--max-words` is not given.
pub const DEFAULT_MAX_WORDS: u64 = 3000;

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
            "{} Sections, {} words from {}",
            self.sections,
            self.words,
            format_terminal_escaped(&sources.join(", "))
        )
    }
}

fn assemble(
    config: &VaultConfig,
    terms: &str,
    sources: &[String],
    max_words: u64,
) -> Result<Built> {
    let sources: Vec<String> = sources
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let sections = select::select_sections(config, terms, &sources, max_words)?;
    let text = format::render(terms, &sources, max_words, &sections)?;
    if text.len() as u64 > MAX_PACK_BYTES {
        return Err(VaultError::Validation(
            "the pack would exceed 16 MiB; lower --max-words".to_string(),
        ));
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
        let built = assemble(config, terms, sources, max_words)?;
        out.write_all(built.text.as_bytes())?;
        return Ok(());
    };
    refuse_symlink(path)?;
    if !force && path.exists() {
        return Err(VaultError::Validation(format!(
            "{} exists; pass --force to replace it",
            shown(path)
        )));
    }
    let built = assemble(config, terms, sources, max_words)?;
    write_file_atomic(path, &built.text)?;
    writeln!(out, "Wrote {}: {}.", shown(path), built.summary())?;
    Ok(())
}

fn shown(path: &Path) -> String {
    format_terminal_escaped(&path.to_string_lossy())
}

/// A write through a symlink would replace a file the path does not name.
fn refuse_symlink(path: &Path) -> Result<()> {
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(VaultError::Validation(format!(
            "{} is a symlink; name the file itself",
            shown(path)
        )));
    }
    Ok(())
}
