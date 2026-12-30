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
    /// Files and directories that could not be read, and a named file that was skipped.
    pub warnings: Vec<String>,
}

/// Collect the URLs of the file at `root`, or of the files under that directory, in sorted
/// path order.
pub fn scan(root: &Path, excludes: &[String]) -> Result<Scan> {
    let excludes = excludes
        .iter()
        .map(|raw| Exclude::parse(raw))
        .collect::<Result<Vec<_>>>()?;
    // Follows a symlink: the user named this path.
    let metadata = fs::metadata(root).map_err(|err| {
        VaultError::Validation(format!("cannot scan '{}': {err}", root.display()))
    })?;
    let mut scan = Scan::default();
    if metadata.is_dir() {
        walk(root, root, "", &excludes, &mut scan);
    } else if metadata.is_file() {
        let shown = shown_path(root, "");
        // Named by the user, so say why it was not read: silence would pass `--check`.
        if let Some(why) = read_file(root, &shown, &mut scan) {
            scan.warnings.push(format!("skipped {shown}: {why}"));
        }
    } else {
        // A pipe or a device would scan as empty, or block.
        return Err(VaultError::Validation(format!(
            "cannot scan '{}': not a file or directory",
            root.display()
        )));
    }
    Ok(scan)
}

/// One `--exclude` value: a glob over relative paths, which never start with `./` or end
/// with `/`.
struct Exclude {
    pattern: Pattern,
    /// Written with a trailing `/`: as in `.gitignore`, it names directories only.
    directories_only: bool,
}

impl Exclude {
    fn parse(raw: &str) -> Result<Self> {
        let invalid =
            |why: &str| VaultError::Validation(format!("invalid exclude pattern '{raw}': {why}"));
        // On Windows `\` separates folders; elsewhere it can be part of a name.
        let slashed = if cfg!(windows) {
            raw.replace('\\', "/")
        } else {
            raw.to_string()
        };
        let mut relative = slashed.as_str();
        while let Some(rest) = relative.strip_prefix("./") {
            relative = rest;
        }
        let pattern = relative.strip_suffix('/').unwrap_or(relative);
        // No path under PATH has such a segment, so the pattern would exclude nothing.
        if pattern
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
            || (cfg!(windows) && starts_with_drive(pattern))
        {
            let drive = if cfg!(windows) { "a drive, " } else { "" };
            return Err(invalid(&format!(
                "patterns are relative to PATH, without {drive}a leading `/` or an empty, `.` \
                 or `..` segment"
            )));
        }
        Ok(Self {
            pattern: Pattern::new(pattern).map_err(|err| invalid(&err.to_string()))?,
            directories_only: pattern.len() < relative.len(),
        })
    }

    fn matches(&self, relative: &str, is_dir: bool) -> bool {
        (is_dir || !self.directories_only) && self.pattern.matches(relative)
    }
}

/// Whether `pattern` starts like a Windows path with a drive, as in `C:`.
fn starts_with_drive(pattern: &str) -> bool {
    matches!(pattern.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic())
}

/// Scan `dir`, found at `relative` under `root` (`""` for `root` itself).
fn walk(root: &Path, dir: &Path, relative: &str, excludes: &[Exclude], scan: &mut Scan) {
    let listing = fs::read_dir(dir).and_then(|listing| {
        listing
            .map(|entry| {
                // A `DirEntry` keeps its directory open; holding one per level would run a
                // deep tree out of file descriptors.
                let entry = entry?;
                Ok((entry.file_name(), entry.file_type()?))
            })
            .collect::<std::io::Result<Vec<_>>>()
    });
    let mut entries = match listing {
        Ok(entries) => entries,
        Err(err) => {
            let shown = shown_path(root, relative);
            scan.warnings.push(unreadable(&shown, &err));
            return;
        }
    };
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (file_name, kind) in entries {
        let name = file_name.to_string_lossy();
        let child = if relative.is_empty() {
            name.to_string()
        } else {
            format!("{relative}/{name}")
        };
        let is_dir = kind.is_dir();
        if excludes.iter().any(|e| e.matches(&child, is_dir)) {
            continue;
        }
        // The path as the file system spells it; `child` is lossy for a non-UTF-8 name.
        let path = dir.join(&file_name);
        // Does not follow symlinks, so a link is neither a directory nor a file here; nor
        // is a pipe or a socket, which would block a read.
        if is_dir {
            let hidden = name.starts_with('.') && name != ".github";
            if !hidden && !SKIPPED_DIRS.contains(&&*name) {
                walk(root, &path, &child, excludes, scan);
            }
        } else if kind.is_file() {
            read_file(&path, &shown_path(root, &child), scan);
        }
    }
}

/// `relative` under `root` as the user wrote it; a plain `.` prefix is left out. On Windows
/// every separator is shown as `/`.
fn shown_path(root: &Path, relative: &str) -> String {
    let shown = if relative.is_empty() {
        root.to_string_lossy().into_owned()
    } else if root == Path::new(".") {
        relative.to_string()
    } else {
        root.join(relative).to_string_lossy().into_owned()
    };
    if cfg!(windows) {
        shown.replace('\\', "/")
    } else {
        shown
    }
}

fn unreadable(path: &str, err: &std::io::Error) -> String {
    format!("could not read {path}: {err}")
}

/// Add the URLs of one file. Returns why, when the file is skipped as too large or binary.
fn read_file(path: &Path, shown: &str, scan: &mut Scan) -> Option<&'static str> {
    let mut bytes = Vec::new();
    let read =
        fs::File::open(path).and_then(|file| file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes));
    if let Err(err) = read {
        scan.warnings.push(unreadable(shown, &err));
        return None;
    }
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Some("larger than 1 MiB");
    }
    if bytes[..bytes.len().min(BINARY_SNIFF_BYTES)].contains(&0) {
        return Some("binary");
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
    None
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
        // `<…>` delimits a URL exactly (RFC 3986, appendix C): no rule below applies.
        let delimited = line[..start]
            .ends_with('<')
            .then(|| delimited_length(&line[authority..]))
            .flatten();
        let end = authority + delimited.unwrap_or_else(|| url_length(&line[authority..]));
        // The punctuation trimmed here cannot start another URL, so the search goes on
        // after it: each byte of the line is looked at a bounded number of times.
        from = end;
        let url = &line[start..end];
        // With a `{` in it or cut at one, it is a template such as `/{version}/guide`:
        // it cites nothing.
        if url.contains('{') || line[end..].starts_with('{') {
            continue;
        }
        urls.push(match delimited {
            Some(_) => url,
            None => trim_punctuation(url, &line[..start]),
        });
    }
    urls
}

/// The length of the URL in `rest` (what follows `<…://`) up to its closing `>`, if one
/// follows before white space, a control character, a quote or another `<`.
fn delimited_length(rest: &str) -> Option<usize> {
    let end =
        rest.find(|ch: char| ch.is_whitespace() || ch.is_control() || "<>\"'`“”‘’«»".contains(ch))?;
    rest[end..].starts_with('>').then_some(end)
}

/// `url` without the punctuation of the sentence or the emphasis around it. A URL is not
/// expected to end in `*`; a trailing `_` may well be part of one (`__main__`), so it is
/// emphasis only as far as one stands `before` the URL.
fn trim_punctuation<'a>(mut url: &'a str, before: &str) -> &'a str {
    let marks = &before[before.trim_end_matches(['*', '_']).len()..];
    let mut underscores = marks.matches('_').count();
    loop {
        url = url.trim_end_matches(['.', ',', ';', ':', '!', '?', '*']);
        match url.strip_suffix('_') {
            Some(shorter) if underscores > 0 => {
                url = shorter;
                underscores -= 1;
            }
            _ => return url,
        }
    }
}

/// Delimiters, and the typographic marks prose puts around a link: a cited URL ends at
/// one, so one that belongs to the URL has to be percent-encoded.
pub(super) const NOT_IN_URLS: &str = "<>\"'`\\{}|^“”‘’«»…";

/// How much of `rest` (what follows `://`) belongs to the URL: up to whitespace, a control
/// character, one of [`NOT_IN_URLS`], or the first `)` or `]` it did not open. Cutting there,
/// not only at the end, keeps the two URLs of a Markdown link `[url](url)` apart.
fn url_length(rest: &str) -> usize {
    let (mut parens, mut brackets) = (0_usize, 0_usize);
    let end = rest.char_indices().find(|&(_, ch)| {
        let (depth, opens) = match ch {
            '(' | ')' => (&mut parens, ch == '('),
            '[' | ']' => (&mut brackets, ch == '['),
            _ => return ch.is_whitespace() || ch.is_control() || NOT_IN_URLS.contains(ch),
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
    end.map_or(rest.len(), |(at, _)| at)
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
        let prefix = shown_path(root, "") + "/";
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
    fn trailing_punctuation_is_not_part_of_a_url() {
        for tail in [".", ",", ";", ":", "!", "?", "*", "**", "?!.;"] {
            assert_eq!(
                extract_urls(&format!("https://ex.com/a{tail} b")),
                ["https://ex.com/a"],
                "{tail}"
            );
        }
        // Brackets are counted apart from parentheses.
        assert_eq!(extract_urls("https://ex.com/a(]b)"), ["https://ex.com/a("]);
        assert_eq!(extract_urls("https://ex.com/a[)b]"), ["https://ex.com/a["]);
    }

    #[test]
    fn an_underscore_ends_a_url_only_when_it_closes_one_before_it() {
        let main = "https://ex.com/__main__";
        for (line, url) in [
            (main.to_string(), main),
            (format!("see {main}."), main),
            (format!("_{main}_"), main),
            (format!("__{main}__"), main),
            (format!("**{main}**"), main),
            (format!("_**{main}**_."), main),
            (format!("**_{main}_**"), main),
            // No more than stand before it.
            ("_https://ex.com/a__".to_string(), "https://ex.com/a_"),
            ("x_ https://ex.com/a_".to_string(), "https://ex.com/a_"),
            // Emphasis around a longer phrase: `*` still ends the URL, `_` cannot.
            ("**see https://ex.com/a**".to_string(), "https://ex.com/a"),
            ("_see https://ex.com/a_".to_string(), "https://ex.com/a_"),
        ] {
            assert_eq!(extract_urls(&line), [url], "{line}");
        }
    }

    #[test]
    fn angle_brackets_delimit_a_url_exactly() {
        // What is trimmed from a URL, or cuts it, elsewhere is part of one here.
        for tail in [
            ".", ",", ";", ":", "!", "?", "*", "_", ")", "]", ")a", "]a", "\\", "}", "|", "^", "…",
        ] {
            let url = format!("https://ex.com/a{tail}");
            assert_eq!(extract_urls(&format!("<{url}>")), [url.as_str()]);
        }
        assert_eq!(extract_urls("_<https://ex.com/a_>_"), ["https://ex.com/a_"]);
        // With one of these before the `>`, the brackets do not delimit it.
        for end in [
            " ", "\t", "\u{a0}", "\u{1b}", "\"", "'", "`", "“", "”", "‘", "’", "«", "»", "<",
        ] {
            let line = format!("<https://ex.com/a){end}>");
            assert_eq!(extract_urls(&line), ["https://ex.com/a"], "{end:?}");
        }
        // Both brackets have to be there.
        for line in [
            "<p>https://ex.com/a.</p>",
            "https://ex.com/a.>",
            "<https://ex.com/a.",
            "< https://ex.com/a.>",
        ] {
            assert_eq!(extract_urls(line), ["https://ex.com/a"], "{line}");
        }
        // A `{` makes a template here too, and the line goes on after it.
        for template in [
            "<https://ex.com/{v}>",
            "<https://ex.com/a){v}>",
            "<https://ex.com/a}{>",
        ] {
            let line = format!("{template} https://ex.com/b");
            assert_eq!(extract_urls(&line), ["https://ex.com/b"], "{template}");
        }
    }

    #[test]
    fn a_url_cut_at_a_brace_is_a_template_and_no_citation() {
        for template in [
            "https://ex.com/{version}/guide",
            "https://ex.com/docs/${v}/x",
            "https://ex.com/{{ v }}",
            "https://ex.com/#{v}",
            "https://{host}/guide",
            "https://ex.com/a{}",
        ] {
            assert!(extract_urls(template).is_empty(), "{template}");
        }
        // The line goes on after a template.
        assert_eq!(
            extract_urls("https://ex.com/{v} https://ex.com/a"),
            ["https://ex.com/a"]
        );
        for (line, url) in [
            ("\\url{https://ex.com/a}", "https://ex.com/a"),
            ("\\href{https://ex.com/a}{the guide}", "https://ex.com/a"),
            ("[x](https://ex.com/a){.external}", "https://ex.com/a"),
            ("https://ex.com/%s/:id/$v", "https://ex.com/%s/:id/$v"),
            // `<` only ends a URL: a tag cannot be told from a placeholder.
            ("https://ex.com/a</p>", "https://ex.com/a"),
            ("https://ex.com/a<br>", "https://ex.com/a"),
            ("https://ex.com/<version>", "https://ex.com/"),
        ] {
            assert_eq!(extract_urls(line), [url], "{line}");
        }
    }

    #[test]
    fn a_url_inside_a_url_is_part_of_it() {
        let archived = "https://web.archive.org/web/2020/https://ex.com/a";
        assert_eq!(extract_urls(archived), [archived]);
    }

    #[test]
    fn a_url_ends_at_typographic_punctuation() {
        for end in ["\u{201c}", "\u{201d}", "‘", "’", "«", "»", "…", "\u{2009}"] {
            assert_eq!(
                extract_urls(&format!("{end}https://ex.com/a.{end}b")),
                ["https://ex.com/a"],
                "{end:?}"
            );
        }
        // Letters of any script stay part of the path.
        assert_eq!(
            extract_urls("https://ex.com/café/日本"),
            ["https://ex.com/café/日本"]
        );
    }

    #[test]
    fn a_minified_line_full_of_links_is_scanned_once() {
        let line = "](https://a".repeat(20_000);
        let started = std::time::Instant::now();
        assert_eq!(extract_urls(&line).len(), 20_000);
        assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
    }

    #[test]
    fn a_url_ends_at_whitespace_controls_and_delimiters() {
        for end in [
            " ", "\t", "\u{a0}", "\u{3000}", "\u{1b}", "<", ">", "\"", "'", "`", "\\", "}", "|",
            "^",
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
        let mut last = vec![b'a'; 8191];
        last.extend_from_slice(b"\0 https://ex.com/last");
        write(root, "last-nul.txt", &last);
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
        assert_eq!(scan.urls[0].file, shown_path(&file, ""));
    }

    #[test]
    fn a_bad_exclude_names_a_drive_only_on_windows() {
        let drive = if cfg!(windows) { "a drive, " } else { "" };
        let err = Exclude::parse("/docs").err().expect("a leading `/`");
        assert_eq!(
            err.to_string(),
            VaultError::Validation(format!(
                "invalid exclude pattern '/docs': patterns are relative to PATH, without \
                 {drive}a leading `/` or an empty, `.` or `..` segment"
            ))
            .to_string()
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_are_shown_and_excluded_with_either_slash() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "docs/a.md", "https://ex.com/a");
        write(dir.path(), "src/b.md", "https://ex.com/b");
        let found = scan(dir.path(), &[r".\docs\".to_string()]).expect("scan");
        assert_eq!(found.urls.len(), 1);
        let shown = &found.urls[0].file;
        assert!(shown.ends_with("/src/b.md"), "{shown}");
        assert!(!shown.contains('\\'), "{shown}");
        // No path under PATH starts with a drive, so this would exclude nothing.
        assert!(scan(dir.path(), &[r"C:\docs".to_string()]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn backslash_and_drive_are_ordinary_characters_in_an_exclude() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        for rel in [r"d\a.md", "c:b.md", "d/a.md"] {
            write(root, rel, "https://ex.com/a");
        }
        let excluded = [r"d\a.md".to_string(), "c:b.md".to_string()];
        let kept = scan(root, &excluded).expect("scan");
        assert_eq!(files(&kept, root), ["d/a.md"]);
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

    #[cfg(unix)]
    #[test]
    fn a_path_that_is_no_file_or_directory_is_an_error() {
        let err = scan(Path::new("/dev/null"), &[]).expect_err("device");
        assert!(matches!(err, VaultError::Validation(_)), "{err}");
        assert!(err.to_string().contains("/dev/null"), "{err}");
    }

    #[test]
    fn a_skipped_explicit_file_is_a_warning() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "nul.bin", b"https://ex.com/a \0");
        write(dir.path(), "big.txt", vec![b'a'; 1024 * 1024 + 1]);
        for (name, why) in [("nul.bin", "binary"), ("big.txt", "larger than 1 MiB")] {
            let scan = scan(&dir.path().join(name), &[]).expect("scan");
            assert_eq!(scan.files_scanned, 0);
            assert_eq!(scan.warnings.len(), 1, "{:?}", scan.warnings);
            assert!(
                scan.warnings[0].contains(name) && scan.warnings[0].contains(why),
                "{:?}",
                scan.warnings
            );
        }
        // Found by a walk, the same files are passed over without a word.
        assert!(scan(dir.path(), &[]).expect("walk").warnings.is_empty());
    }

    // Only Linux file systems hold names that are not UTF-8.
    #[cfg(target_os = "linux")]
    #[test]
    fn walks_a_directory_whose_name_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let odd = dir.path().join(std::ffi::OsStr::from_bytes(b"d\xff"));
        fs::create_dir(&odd).expect("dir");
        fs::write(odd.join("a.md"), "https://ex.com/a").expect("write");
        let scan = scan(dir.path(), &[]).expect("scan");
        assert_eq!(scan.urls.len(), 1, "{:?}", scan.warnings);
    }

    #[test]
    fn an_exclude_may_be_written_as_a_shell_completes_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        for rel in ["docs/a.md", "sub/docs/b.md", "x/y/gen/c.md", "gen/d.md"] {
            write(root, rel, "https://ex.com/a");
        }
        // Files whose names the directory patterns also spell.
        for rel in ["x/docs", "gen.md", "top.md"] {
            write(root, rel, "https://ex.com/a");
        }
        let all = [
            "docs/a.md",
            "gen/d.md",
            "gen.md",
            "sub/docs/b.md",
            "top.md",
            "x/docs",
            "x/y/gen/c.md",
        ];
        for (pattern, gone) in [
            ("docs/", &["docs/a.md"][..]),
            ("./docs", &["docs/a.md"]),
            ("././docs/", &["docs/a.md"]),
            // A class is not the segment it spells.
            ("docs/a[.]md", &["docs/a.md"]),
            ("sub/**/b.md", &["sub/docs/b.md"]),
            ("sub/docs/", &["sub/docs/b.md"]),
            ("**/gen/", &["gen/d.md", "x/y/gen/c.md"]),
            // A trailing `/` names directories only; without it, files too.
            ("**/docs/", &["docs/a.md", "sub/docs/b.md"]),
            ("**/docs", &["docs/a.md", "sub/docs/b.md", "x/docs"]),
            (
                "*/",
                &[
                    "docs/a.md",
                    "gen/d.md",
                    "sub/docs/b.md",
                    "x/docs",
                    "x/y/gen/c.md",
                ],
            ),
            (
                "**/",
                &[
                    "docs/a.md",
                    "gen/d.md",
                    "sub/docs/b.md",
                    "x/docs",
                    "x/y/gen/c.md",
                ],
            ),
        ] {
            let kept = scan(root, &[pattern.to_string()]).expect(pattern);
            let expected: Vec<_> = all.iter().filter(|f| !gone.contains(f)).copied().collect();
            assert_eq!(files(&kept, root), expected, "{pattern}");
        }
        // None of these can match a path relative to PATH.
        for never in [
            "",
            "/",
            "./",
            "././",
            ".",
            "./.",
            "..",
            "../p",
            "/docs",
            "./docs/..",
            ".//docs",
            "docs/.",
            "docs//",
            "docs//a.md",
        ] {
            let err = scan(root, &[never.to_string()]).expect_err(never);
            assert!(
                err.to_string().contains("relative to PATH"),
                "{never}: {err}"
            );
        }
    }

    #[test]
    fn excludes_do_not_apply_to_a_file_given_as_the_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "a.md", "https://ex.com/a");
        let file = dir.path().join("a.md");
        let excludes = ["*".to_string(), "a.md".to_string(), "**/*.md".to_string()];
        assert_eq!(scan(&file, &excludes).expect("scan").urls.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_in_the_tree_is_passed_over() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _socket = std::os::unix::net::UnixListener::bind(dir.path().join("s")).expect("socket");
        let scan = scan(dir.path(), &[]).expect("scan");
        assert_eq!(scan.files_scanned, 0);
        assert!(scan.warnings.is_empty(), "{:?}", scan.warnings);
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
        // The scanned directory itself is named as the user wrote it.
        let locked = root.join("locked");
        let at_root = scan(&locked, &[]).expect("root").warnings;
        let expected = format!("could not read {}: ", locked.display());
        assert!(at_root[0].starts_with(&expected), "{at_root:?}");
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
