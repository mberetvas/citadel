//! The file walk and URL extraction of `citadel impact`. Symlinks are never followed below
//! the path the user named, so a scan cannot leave it or loop.

use std::fs;
use std::io::Read as _;
use std::path::Path;

use glob::Pattern;

use crate::error::{Result, VaultError};

/// Files larger than this are data or generated output, not code or prose.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// A NUL byte this early marks a binary file.
const BINARY_SNIFF_BYTES: usize = 8 * 1024;

/// Directories holding dependencies or build output (hidden ones are skipped too).
const SKIPPED_DIRS: [&str; 6] = [
    "target",
    "node_modules",
    "vendor",
    "dist",
    "build",
    "__pycache__",
];

/// One URL cited at one line of one file.
#[derive(Debug)]
pub struct FoundUrl {
    pub url: String,
    /// The path as a terminal can open it: under the scanned path as the user wrote it.
    pub file: String,
    pub line: u32,
}

/// What a walk found.
#[derive(Debug, Default)]
pub struct Scan {
    pub files_scanned: usize,
    pub urls: Vec<FoundUrl>,
    /// Files and directories that could not be read.
    pub warnings: Vec<String>,
}

/// Collect every URL in the file or directory at `root`, in sorted path order.
pub fn scan(root: &Path, excludes: &[String]) -> Result<Scan> {
    let excludes = excludes
        .iter()
        .map(|raw| {
            Pattern::new(raw).map_err(|err| {
                VaultError::Validation(format!("invalid exclude pattern '{raw}': {err}"))
            })
        })
        .collect::<Result<Vec<_>>>()?;
    // Follows a symlink: the user named this path.
    let metadata = fs::metadata(root).map_err(|err| {
        VaultError::Validation(format!("cannot scan '{}': {err}", root.display()))
    })?;
    let mut scan = Scan::default();
    if metadata.is_dir() {
        walk(root, "", &excludes, &mut scan);
    } else if metadata.is_file() {
        read_file(root, &root.to_string_lossy(), &mut scan);
    }
    Ok(scan)
}

/// Scan the directory at `relative` under `root` (`""` for `root` itself).
fn walk(root: &Path, relative: &str, excludes: &[Pattern], scan: &mut Scan) {
    let shown = shown_path(root, relative);
    let mut entries = Vec::new();
    match fs::read_dir(root.join(relative)) {
        Ok(listing) => {
            for entry in listing {
                match entry {
                    Ok(entry) => entries.push(entry),
                    Err(err) => scan.warnings.push(unreadable(&shown, &err)),
                }
            }
        }
        Err(err) => scan.warnings.push(unreadable(&shown, &err)),
    }
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let child = if relative.is_empty() {
            name.clone()
        } else {
            format!("{relative}/{name}")
        };
        if excludes.iter().any(|p| p.matches(&child)) {
            continue;
        }
        // Does not follow symlinks, so a link is neither a directory nor a file here; nor
        // is a pipe or a socket, which would block a read.
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => {
                let hidden = name.starts_with('.') && name != ".github";
                if !hidden && !SKIPPED_DIRS.contains(&name.as_str()) {
                    walk(root, &child, excludes, scan);
                }
            }
            Ok(kind) if kind.is_file() => {
                read_file(&entry.path(), &shown_path(root, &child), scan);
            }
            Ok(_) => {}
            Err(err) => scan
                .warnings
                .push(unreadable(&shown_path(root, &child), &err)),
        }
    }
}

/// `relative` under `root` as the user wrote it; a plain `.` prefix is left out.
fn shown_path(root: &Path, relative: &str) -> String {
    if relative.is_empty() {
        root.to_string_lossy().into_owned()
    } else if root == Path::new(".") {
        relative.to_string()
    } else {
        root.join(relative).to_string_lossy().into_owned()
    }
}

fn unreadable(path: &str, err: &std::io::Error) -> String {
    format!("could not read {path}: {err}")
}

/// Add the URLs of one file, unless it is too large or binary.
fn read_file(path: &Path, shown: &str, scan: &mut Scan) {
    let mut bytes = Vec::new();
    let read =
        fs::File::open(path).and_then(|file| file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes));
    if let Err(err) = read {
        scan.warnings.push(unreadable(shown, &err));
        return;
    }
    let sniffed = &bytes[..bytes.len().min(BINARY_SNIFF_BYTES)];
    if bytes.len() as u64 > MAX_FILE_BYTES || sniffed.contains(&0) {
        return;
    }
    scan.files_scanned += 1;
    for (line, number) in String::from_utf8_lossy(&bytes).split('\n').zip(1..) {
        for url in extract_urls(line) {
            scan.urls.push(FoundUrl {
                url: url.to_string(),
                file: shown.to_string(),
                line: number,
            });
        }
    }
}

/// The `http(s)://` URLs in one line of text.
fn extract_urls(line: &str) -> Vec<&str> {
    let mut urls = Vec::new();
    let mut from = 0;
    while let Some(found) = line[from..].find("://") {
        let separator = from + found;
        let authority = separator + "://".len();
        from = authority;
        let head = &line.as_bytes()[..separator];
        let Some(start) = ["https", "http"].iter().find_map(|scheme| {
            let start = separator.checked_sub(scheme.len())?;
            head[start..]
                .eq_ignore_ascii_case(scheme.as_bytes())
                .then_some(start)
        }) else {
            continue;
        };
        let end = line[authority..]
            .find(ends_url)
            .map_or(line.len(), |length| authority + length);
        let url = trim_url(&line[start..end]);
        from = authority.max(start + url.len());
        urls.push(url);
    }
    urls
}

fn ends_url(ch: char) -> bool {
    ch.is_whitespace() || ch.is_control() || "<>\"'`\\{}|^".contains(ch)
}

/// Cut `url` at the first `)` or `]` it did not open, then drop trailing punctuation. Cutting
/// there, not only at the end, keeps the two URLs of a Markdown link `[url](url)` apart.
fn trim_url(url: &str) -> &str {
    let (mut parens, mut brackets) = (0_usize, 0_usize);
    let unmatched = url.char_indices().find(|&(_, ch)| {
        let (depth, opens) = match ch {
            '(' | ')' => (&mut parens, ch == '('),
            '[' | ']' => (&mut brackets, ch == '['),
            _ => return false,
        };
        if opens {
            *depth += 1;
        } else if *depth == 0 {
            return true;
        } else {
            *depth -= 1;
        }
        false
    });
    let url = unmatched.map_or(url, |(at, _)| &url[..at]);
    url.trim_end_matches(['.', ',', ';', ':', '!', '?', '*', '_'])
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn write(root: &Path, rel: &str, content: impl AsRef<[u8]>) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        fs::write(path, content).expect("write");
    }

    fn files(scan: &Scan, root: &Path) -> Vec<String> {
        let prefix = format!("{}/", root.display());
        scan.urls
            .iter()
            .map(|u| u.file.trim_start_matches(&prefix).to_string())
            .collect()
    }

    #[test]
    fn extracts_urls_from_markdown_and_comments() {
        assert_eq!(
            extract_urls("[x](https://ex.com/a_(b))"),
            ["https://ex.com/a_(b)"]
        );
        assert_eq!(extract_urls("see https://ex.com/a."), ["https://ex.com/a"]);
        assert_eq!(
            extract_urls("**HTTP://Ex.com/b**, (https://ex.com/c?q[]=1); [https://ex.com/d]!"),
            [
                "HTTP://Ex.com/b",
                "https://ex.com/c?q[]=1",
                "https://ex.com/d"
            ]
        );
        assert_eq!(
            extract_urls("[https://ex.com/e](https://ex.com/f#g)"),
            ["https://ex.com/e", "https://ex.com/f#g"]
        );
        assert_eq!(extract_urls("http://[::1]:80/x:"), ["http://[::1]:80/x"]);
    }

    #[test]
    fn a_url_ends_at_whitespace_controls_and_delimiters() {
        for end in [
            " ", "\t", "\u{1b}", "<", ">", "\"", "'", "`", "\\", "{", "}", "|", "^",
        ] {
            assert_eq!(
                extract_urls(&format!("https://ex.com/a{end}b")),
                ["https://ex.com/a"],
                "{end:?}"
            );
        }
        assert!(extract_urls("ftp://ex.com and ://nothing and https:/x").is_empty());
    }

    #[test]
    fn walks_in_sorted_order_with_line_numbers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        write(root, "b.rs", "\n\n// https://ex.com/b\n");
        write(root, "a/z.md", "https://ex.com/z https://ex.com/y");
        write(root, ".github/ci.yml", "# https://ex.com/ci");
        write(root, ".env.example", "https://ex.com/env");
        write(root, "bad.txt", b"\xff\xfe https://ex.com/lossy");
        let scan = scan(root, &[]).expect("scan");
        assert_eq!(
            files(&scan, root),
            [
                ".env.example",
                ".github/ci.yml",
                "a/z.md",
                "a/z.md",
                "b.rs",
                "bad.txt"
            ]
        );
        assert_eq!(scan.urls[4].line, 3);
        assert_eq!(scan.files_scanned, 5);
        assert!(scan.warnings.is_empty(), "{:?}", scan.warnings);
    }

    #[test]
    fn skips_hidden_and_build_directories_large_and_binary_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        for name in [
            ".git",
            ".cache",
            "target",
            "node_modules",
            "vendor",
            "dist",
            "build",
            "__pycache__",
        ] {
            write(root, &format!("{name}/x.md"), "https://ex.com/skipped");
        }
        let mut big = b"https://ex.com/big ".to_vec();
        big.resize(1024 * 1024 + 1, b'a');
        write(root, "big.txt", &big);
        big.truncate(1024 * 1024);
        write(root, "limit.txt", &big);
        write(root, "nul.bin", b"https://ex.com/nul \0");
        let mut late = vec![b'a'; 8192];
        late.extend_from_slice(b"\0 https://ex.com/late");
        write(root, "late-nul.txt", &late);
        // A file whose name is on the directory skip list is still a file.
        write(root, "build.rs", "https://ex.com/buildrs");
        write(root, "sub/dist", "https://ex.com/distfile");
        let scan = scan(root, &[]).expect("scan");
        assert_eq!(
            files(&scan, root),
            ["build.rs", "late-nul.txt", "limit.txt", "sub/dist"]
        );
        assert_eq!(scan.files_scanned, 4);
    }

    #[test]
    fn scans_an_explicit_path_even_when_its_name_is_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "target/x.md", "https://ex.com/a");
        let root = dir.path().join("target");
        assert_eq!(scan(&root, &[]).expect("dir").urls.len(), 1);
        let file = root.join("x.md");
        let scan = scan(&file, &[]).expect("file");
        assert_eq!(scan.urls[0].file, file.to_string_lossy());
    }

    #[cfg(unix)]
    #[test]
    fn skips_symlinks_but_follows_an_explicit_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("tempdir");
        write(outside.path(), "o.md", "https://ex.com/outside");
        std::os::unix::fs::symlink(outside.path(), dir.path().join("linked")).expect("dir link");
        std::os::unix::fs::symlink(outside.path().join("o.md"), dir.path().join("f.md"))
            .expect("file link");
        assert_eq!(scan(dir.path(), &[]).expect("scan").files_scanned, 0);
        let linked = dir.path().join("linked");
        assert_eq!(scan(&linked, &[]).expect("scan").urls.len(), 1);
    }

    #[test]
    fn excludes_match_the_relative_path_and_prune_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        for rel in ["docs/adr/a.md", "docs/b.md", "src/c.lock", "src/d.rs"] {
            write(root, rel, "https://ex.com/a");
        }
        let excluded = ["docs/adr".to_string(), "*.lock".to_string()];
        let kept = scan(root, &excluded).expect("scan");
        assert_eq!(files(&kept, root), ["docs/b.md", "src/d.rs"]);
        assert!(matches!(
            scan(root, &["[".to_string()]),
            Err(VaultError::Validation(_))
        ));
    }

    #[test]
    fn a_missing_path_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = scan(&dir.path().join("nope"), &[]).expect_err("missing");
        assert!(err.to_string().contains("nope"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_file_or_directory_is_a_warning() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        write(root, "a.md", "https://ex.com/a");
        write(root, "locked/b.md", "https://ex.com/b");
        write(root, "secret.md", "https://ex.com/c");
        let mode = |rel: &str, mode| {
            fs::set_permissions(root.join(rel), fs::Permissions::from_mode(mode)).expect("chmod");
        };
        mode("locked", 0o000);
        mode("secret.md", 0o000);
        let result = scan(root, &[]);
        mode("locked", 0o755);
        let scan = result.expect("scan");
        assert_eq!(scan.files_scanned, 1);
        assert_eq!(scan.warnings.len(), 2, "{:?}", scan.warnings);
        assert!(scan.warnings[0].contains("locked"), "{:?}", scan.warnings);
        assert!(
            scan.warnings[1].contains("secret.md"),
            "{:?}",
            scan.warnings
        );
    }
}
