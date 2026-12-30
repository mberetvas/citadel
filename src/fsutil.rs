//! Filesystem helpers: atomic writes, symlinks and path comparison.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher as _;
use std::path::{Path, PathBuf};

use crate::error::{Result, VaultError};

/// Most symlinks followed when resolving where a write lands (Linux's own ELOOP limit).
const MAX_SYMLINK_HOPS: usize = 40;

/// How many temp file names are tried before a write gives up.
const TEMP_TRIES: usize = 16;

/// Replace `path` with `contents` through a sibling temp file and a rename.
///
/// Agents such as Claude Code rewrite their config files while running, so a reader
/// must never see a half-written file. A symlinked config (dotfiles) is followed so the
/// link survives, even when its target does not exist yet. An existing file keeps its
/// mode (e.g. `0600` on `~/.claude.json`); a new file gets the default mode, as with
/// `std::fs::write`.
pub(crate) fn write_file_atomic(path: &Path, contents: &str) -> Result<()> {
    StagedFile::new(&resolve_write_target(path)?, contents)?.replace()
}

/// A file written in full beside `target` and not yet put there, so that a caller can
/// look at the target once more in between. Dropping it removes it.
pub(crate) struct StagedFile {
    temp: PathBuf,
    target: PathBuf,
    /// Once renamed away, the temp name is free and whatever takes it is not ours.
    renamed: bool,
}

impl StagedFile {
    /// Write `contents` to a temp file with the mode `target` has, if it exists.
    pub(crate) fn new(target: &Path, contents: &str) -> Result<Self> {
        // Random, not the pid: containers sharing a folder can have the same one.
        Self::named_by(target, contents, || {
            format!(".citadel.{:016x}.tmp", RandomState::new().hash_one(()))
        })
    }

    /// [`StagedFile::new`] with temp names taken from `next_name`.
    fn named_by(
        target: &Path,
        contents: &str,
        mut next_name: impl FnMut() -> String,
    ) -> Result<Self> {
        use std::io::Write as _;

        let parent = target.parent().ok_or_else(|| {
            VaultError::Config(format!(
                "cannot determine parent directory of {}",
                target.display()
            ))
        })?;
        let existing_permissions = std::fs::metadata(target)
            .ok()
            .map(|meta| meta.permissions());
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if existing_permissions.is_some() {
            // Owner-only until the original mode is copied, so secrets never leak.
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        for _ in 0..TEMP_TRIES {
            // Not named after the target: its name may already be as long as a name can be.
            let temp = parent.join(next_name());
            let mut file = match options.open(&temp) {
                Ok(file) => file,
                // Another process, or a killed run, left it: not ours.
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            };
            // Only now is the file ours to remove.
            let staged = Self {
                temp,
                target: target.to_path_buf(),
                renamed: false,
            };
            if let Some(permissions) = existing_permissions {
                file.set_permissions(permissions)?;
            }
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
            return Ok(staged);
        }
        Err(VaultError::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "no free temp file name in {}; remove its .citadel.*.tmp files",
                parent.display()
            ),
        )))
    }

    /// Put the file in place of whatever is at the target. A symlink there is replaced,
    /// not followed.
    pub(crate) fn replace(self) -> Result<()> {
        Ok(self.replace_by(rename_over)?)
    }

    fn replace_by(
        mut self,
        rename: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        rename(&self.temp, &self.target)?;
        self.renamed = true;
        Ok(())
    }

    /// Put the file in place only if nothing has the target's name, a symlink included:
    /// `AlreadyExists` otherwise.
    pub(crate) fn create(self) -> std::io::Result<()> {
        self.create_by(
            |from, to| std::fs::hard_link(from, to),
            |from, to| std::fs::rename(from, to),
        )
    }

    fn create_by(
        self,
        link: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
        rename: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        use std::io::ErrorKind;
        match link(&self.temp, &self.target) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Err(e),
            // No hard links on this file system: look directly before the rename.
            Err(_) => match std::fs::symlink_metadata(&self.target) {
                Ok(_) => Err(ErrorKind::AlreadyExists.into()),
                Err(e) if e.kind() == ErrorKind::NotFound => self.replace_by(rename),
                Err(e) => Err(e),
            },
        }
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if !self.renamed {
            let _ = std::fs::remove_file(&self.temp);
        }
    }
}

#[cfg(not(windows))]
fn rename_over(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

/// Windows refuses a rename onto a file that another process has open or is replacing at
/// that moment, so try again for a while.
#[cfg(windows)]
fn rename_over(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::time::{Duration, Instant};

    /// `ERROR_ACCESS_DENIED` and `ERROR_SHARING_VIOLATION`.
    const IN_USE: [i32; 2] = [5, 32];

    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match std::fs::rename(from, to) {
            Err(e)
                if e.raw_os_error().is_some_and(|code| IN_USE.contains(&code))
                    && !to.is_dir()
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

/// Where a write to `path` must land: its canonical path when it exists, otherwise the
/// end of its symlink chain, so a dangling dotfiles link is written through, not replaced.
///
/// Windows never asks for the canonical path: for a file that another process is
/// replacing at that moment it can be that of the deleted one (`\$Extend\$Deleted\...`).
fn resolve_write_target(path: &Path) -> Result<PathBuf> {
    #[cfg(not(windows))]
    match std::fs::canonicalize(path) {
        Ok(resolved) => return Ok(resolved),
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
        Err(_) => {}
    }

    let mut current = path.to_path_buf();
    for _ in 0..MAX_SYMLINK_HOPS {
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link_target = std::fs::read_link(&current)?;
                current = link_destination(&current, link_target)?;
            }
            Ok(_) => return Ok(current),
            // While another process replaces a file, Windows may refuse to describe it:
            // that is not the end of the chain.
            Err(err) if cfg!(windows) && err.kind() != std::io::ErrorKind::NotFound => {
                return Err(err.into());
            }
            Err(_) => return Ok(current),
        }
    }
    Err(VaultError::Config(format!(
        "too many levels of symbolic links at {}",
        path.display()
    )))
}

/// Where the symlink `link` leads: a relative `link_target` is relative to the directory
/// holding the link.
///
/// Windows removes `..` as text before it follows a junction, so there the folder is
/// resolved first.
fn link_destination(link: &Path, link_target: PathBuf) -> std::io::Result<PathBuf> {
    let Some(dir) = link.parent() else {
        return Ok(link_target);
    };
    #[cfg(windows)]
    let dir = {
        // A bare file name has the current folder as its parent, written as "".
        let written = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        std::fs::canonicalize(written)?
    };
    Ok(dir.join(link_target))
}

/// Whether `a` and `b` name the same file once symlinks are resolved; a path that
/// cannot be canonicalized (e.g. it does not exist) is compared as written.
pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    let a = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let b = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    a == b
}

/// Whether `link` already resolves to `target`, e.g. because a parent of
/// `link` is itself a symlink into `target`'s tree. Replacing such a path would delete
/// `target` through the parent link and leave a link pointing at itself.
pub(crate) fn resolves_to_same_path(link: &Path, target: &Path) -> bool {
    match (std::fs::canonicalize(link), std::fs::canonicalize(target)) {
        (Ok(link), Ok(target)) => link == target,
        _ => false,
    }
}

pub(crate) fn remove_existing_path(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            // A link to a folder, junctions included, goes the way an empty folder does.
            #[cfg(windows)]
            if std::os::windows::fs::FileTypeExt::is_symlink_dir(&meta.file_type()) {
                std::fs::remove_dir(path)?;
                return Ok(());
            }
            if meta.file_type().is_dir() {
                std::fs::remove_dir_all(path)?;
            } else {
                std::fs::remove_file(path)?;
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

#[cfg(unix)]
pub(crate) fn create_dir_symlink(target: &Path, link: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, link)?;
    Ok(())
}

#[cfg(windows)]
pub(crate) fn create_dir_symlink(target: &Path, link: &Path) -> Result<()> {
    link_folder_by(
        target,
        link,
        |target, link| std::os::windows::fs::symlink_dir(target, link),
        |target, link| junction::create(target, link),
    )
}

/// Make `link` lead to the folder `target` with `symlink`, or with `junction` where the
/// account may not create symbolic links.
#[cfg(windows)]
fn link_folder_by(
    target: &Path,
    link: &Path,
    symlink: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
    junction: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<()> {
    /// `ERROR_PRIVILEGE_NOT_HELD`.
    const PRIVILEGE_NOT_HELD: i32 = 1314;

    match symlink(target, link) {
        Err(e) if e.raw_os_error() == Some(PRIVILEGE_NOT_HELD) => {}
        result => return Ok(result?),
    }
    junction(target, link).map_err(|err| {
        // A failed junction can leave its empty folder; one already there is not ours.
        if err.kind() != std::io::ErrorKind::AlreadyExists {
            let _ = std::fs::remove_dir(link);
        }
        VaultError::Config(format!(
            "cannot link {} to {}: this account may not create symbolic links, and a junction \
             failed too: {err}. Turn on Developer Mode in Windows Settings and run the command again",
            link.display(),
            target.display()
        ))
    })
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;
    use crate::testing::link_dir;

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777
    }

    /// Whether the file system links or not, a taken name is never replaced.
    #[test]
    fn a_staged_file_is_created_only_where_nothing_is() {
        use std::io::{Error, ErrorKind};

        type Link = fn(&Path, &Path) -> std::io::Result<()>;
        let rename: Link = |from, to| std::fs::rename(from, to);
        let links: Link = |from, to| std::fs::hard_link(from, to);
        let cannot: Link = |_, _| Err(Error::from(ErrorKind::Unsupported));
        for link in [links, cannot] {
            let dir = tempfile::tempdir().expect("tempdir");
            let left = || std::fs::read_dir(dir.path()).expect("dir").count();
            let target = dir.path().join("pack.md");

            let staged = StagedFile::new(&target, "one").expect("stage");
            assert_eq!(left(), 1, "the temp file is beside the target");
            staged.create_by(link, rename).expect("create");
            assert_eq!(std::fs::read_to_string(&target).expect("read"), "one");
            assert_eq!(left(), 1, "no temp file");

            let dangling = dir.path().join("link.md");
            let gone = dir.path().join("gone");
            std::fs::create_dir(&gone).expect("mkdir");
            link_dir(&gone, &dangling);
            std::fs::remove_dir(&gone).expect("rmdir");
            for taken in [&target, &dangling] {
                let staged = StagedFile::new(taken, "two").expect("stage");
                let err = staged.create_by(link, rename).expect_err("taken");
                assert_eq!(err.kind(), ErrorKind::AlreadyExists);
            }
            assert_eq!(std::fs::read_to_string(&target).expect("read"), "one");
            assert!(!dir.path().join("gone").exists());
            assert_eq!(left(), 2, "no temp file");
        }
    }

    /// The temp names do not come from the targets, so they must differ by themselves.
    #[test]
    fn two_files_can_be_staged_in_one_folder_at_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (a, b) = (dir.path().join("a.md"), dir.path().join("b.md"));
        let first = StagedFile::new(&a, "a").expect("stage a");
        let second = StagedFile::new(&b, "b").expect("stage b");
        first.replace().expect("put a");
        second.replace().expect("put b");
        assert_eq!(std::fs::read_to_string(&a).expect("read"), "a");
        assert_eq!(std::fs::read_to_string(&b).expect("read"), "b");
    }

    /// Once renamed away the temp name is free, and another process may take it at once.
    #[test]
    fn a_file_under_the_temp_name_after_the_rename_is_left_alone() {
        use std::io::{Error, ErrorKind};

        let rename_then_taken = |from: &Path, to: &Path| {
            std::fs::rename(from, to)?;
            std::fs::write(from, "theirs")
        };
        let cannot_link = |_: &Path, _: &Path| Err(Error::from(ErrorKind::Unsupported));
        let dir = tempfile::tempdir().expect("tempdir");

        let staged = StagedFile::new(&dir.path().join("a.md"), "a").expect("stage");
        let temp = staged.temp.clone();
        staged.replace_by(rename_then_taken).expect("replace");
        assert_eq!(std::fs::read_to_string(temp).expect("kept"), "theirs");

        let staged = StagedFile::new(&dir.path().join("b.md"), "b").expect("stage");
        let temp = staged.temp.clone();
        staged
            .create_by(cannot_link, rename_then_taken)
            .expect("create");
        assert_eq!(std::fs::read_to_string(temp).expect("kept"), "theirs");
    }

    #[test]
    fn a_failed_rename_removes_the_temp_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder).expect("mkdir");

        // Windows already refuses to give the temp file the attributes of a folder.
        StagedFile::new(&folder, "a")
            .and_then(StagedFile::replace)
            .expect_err("a file cannot replace a folder");
        assert_eq!(std::fs::read_dir(dir.path()).expect("dir").count(), 1);
    }

    /// A pid does not tell apart processes in containers that share a folder.
    #[test]
    fn temp_names_are_random() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("a.md");
        let staged: Vec<_> = (0..2)
            .map(|_| StagedFile::new(&target, "a").expect("stage"))
            .collect();
        let names: Vec<_> = staged
            .iter()
            .map(|s| {
                s.temp
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.strip_prefix(".citadel."))
                    .and_then(|n| n.strip_suffix(".tmp"))
                    .expect("a citadel temp name")
            })
            .collect();
        assert_ne!(names[0], names[1]);
        for name in names {
            assert!(
                name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit()),
                "{name}"
            );
        }
    }

    /// A temp file of another process, or one a killed run left, is not ours to remove.
    #[test]
    fn a_taken_temp_name_is_passed_over_and_left_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("pack.md");
        let theirs = dir.path().join("taken");
        std::fs::write(&theirs, "theirs").expect("seed");

        let mut names = ["taken", "free"].into_iter();
        let staged = StagedFile::named_by(&target, "mine", || {
            names.next().expect("a name").to_string()
        })
        .expect("stage under the next name");
        staged.replace().expect("put");
        assert_eq!(std::fs::read_to_string(&target).expect("read"), "mine");
        assert_eq!(std::fs::read_to_string(&theirs).expect("kept"), "theirs");

        let mut tries = 0;
        let err = StagedFile::named_by(&target, "mine", || {
            tries += 1;
            "taken".to_string()
        })
        .map(|_| ())
        .expect_err("every name is taken");
        assert_eq!(tries, TEMP_TRIES);
        assert!(
            err.to_string().contains("no free temp file name in"),
            "{err}"
        );
        assert_eq!(std::fs::read_to_string(&theirs).expect("kept"), "theirs");
        assert_eq!(std::fs::read_to_string(&target).expect("read"), "mine");
    }

    #[test]
    fn a_255_byte_file_name_can_be_written() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("n".repeat(255));
        write_file_atomic(&target, "new").expect("create");
        write_file_atomic(&target, "newer").expect("replace");
        assert_eq!(std::fs::read_to_string(&target).expect("read"), "newer");
    }

    #[cfg(unix)]
    #[test]
    fn new_file_gets_the_same_mode_as_fs_write() {
        let dir = tempfile::tempdir().expect("tempdir");
        let reference = dir.path().join("SKILL.md");
        std::fs::write(&reference, "skill").expect("write reference");

        let created = dir.path().join(".mcp.json");
        write_file_atomic(&created, "{}\n").expect("atomic write");

        assert_eq!(
            mode(&created),
            mode(&reference),
            "a new config must honour the umask like fs::write, not stay owner-only"
        );
    }

    #[cfg(unix)]
    #[test]
    fn existing_file_keeps_its_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join(".claude.json");
        std::fs::write(&config, "{}").expect("seed");
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o640)).expect("chmod");

        write_file_atomic(&config, "{\"a\": 1}\n").expect("atomic write");

        assert_eq!(mode(&config), 0o640);
        assert_eq!(
            std::fs::read_to_string(&config).expect("read"),
            "{\"a\": 1}\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_is_written_through_and_survives() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dotfiles = dir.path().join("dotfiles");
        std::fs::create_dir_all(&dotfiles).expect("mkdir dotfiles");

        // Absolute link target that does not exist yet.
        let absolute_target = dotfiles.join("config.toml");
        let absolute_link = dir.path().join("config.toml");
        symlink(&absolute_target, &absolute_link).expect("absolute symlink");
        write_file_atomic(&absolute_link, "x = 1\n").expect("write through dangling link");
        assert!(
            std::fs::symlink_metadata(&absolute_link)
                .expect("link meta")
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(&absolute_target).expect("read target"),
            "x = 1\n"
        );

        // Relative link target, resolved against the link's own directory.
        let relative_link = dir.path().join("mcp_config.json");
        symlink("dotfiles/mcp_config.json", &relative_link).expect("relative symlink");
        write_file_atomic(&relative_link, "{}\n").expect("write through relative link");
        assert!(
            std::fs::symlink_metadata(&relative_link)
                .expect("link meta")
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(dotfiles.join("mcp_config.json")).expect("read target"),
            "{}\n"
        );
    }

    #[test]
    fn removing_a_folder_link_keeps_what_it_leads_to() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (folder, link) = (dir.path().join("folder"), dir.path().join("link"));
        std::fs::create_dir(&folder).expect("mkdir");
        std::fs::write(folder.join("keep.md"), "keep").expect("write");

        link_dir(&folder, &link);
        remove_existing_path(&link).expect("remove the link");
        std::fs::symlink_metadata(&link).expect_err("the link is gone");
        assert!(folder.join("keep.md").is_file());

        link_dir(&folder, &link);
        std::fs::remove_dir_all(&folder).expect("remove the folder");
        remove_existing_path(&link).expect("remove the dangling link");
        std::fs::symlink_metadata(&link).expect_err("the dangling link is gone");
    }

    /// An administrator may make symbolic links, so the refusal is forced.
    #[cfg(windows)]
    #[test]
    fn a_refused_symlink_becomes_a_junction() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (target, link) = (dir.path().join("skill"), dir.path().join("link"));
        std::fs::create_dir(&target).expect("mkdir");
        std::fs::write(target.join("SKILL.md"), "x").expect("write");
        let refused = |_: &Path, _: &Path| Err(std::io::Error::from_raw_os_error(1314));

        // On a disk that cannot hold a junction, `junction::create` leaves an empty folder.
        let half_made = |_: &Path, link: &Path| {
            std::fs::create_dir(link)?;
            Err(std::io::Error::other("no junctions here"))
        };
        let err = link_folder_by(&target, &link, refused, half_made).expect_err("both failed");
        assert!(err.to_string().contains("Developer Mode"), "{err}");
        assert!(!link.exists(), "nothing is left in the link's place");

        link_folder_by(&target, &link, refused, |t, l| junction::create(t, l)).expect("junction");
        assert!(junction::exists(&link).expect("junction"));
        assert_eq!(
            std::fs::read_to_string(link.join("SKILL.md")).expect("read"),
            "x"
        );

        let taken = |_: &Path, _: &Path| Err(std::io::ErrorKind::AlreadyExists.into());
        let never = |_: &Path, _: &Path| panic!("only a missing right leads to a junction");
        link_folder_by(&target, &link, taken, never).expect_err("another error is passed on");
    }

    /// `..` in the link's target starts at the real folder, not at the link to it.
    #[test]
    fn a_relative_link_below_a_linked_folder_leads_from_the_real_folder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (dots, home) = (dir.path().join("dots"), dir.path().join("home"));
        for folder in [
            dots.join("claude"),
            dots.join("shared"),
            home.join("shared"),
        ] {
            std::fs::create_dir_all(folder).expect("mkdir");
        }
        std::fs::write(dots.join("shared").join("s.json"), "meant").expect("write");
        std::fs::write(home.join("shared").join("s.json"), "decoy").expect("write");
        link_dir(&dots.join("claude"), &home.join(".claude"));

        let destination = link_destination(
            &home.join(".claude").join("s.json"),
            Path::new("..").join("shared").join("s.json"),
        )
        .expect("destination");
        assert_eq!(std::fs::read_to_string(destination).expect("read"), "meant");
    }

    /// Several Citadels may rewrite one file at the same moment.
    #[test]
    fn concurrent_writes_to_one_file_all_succeed() {
        for _ in 0..100 {
            let dir = tempfile::tempdir().expect("tempdir");
            let target = dir.path().join("cache.json");
            std::thread::scope(|scope| {
                let writers: Vec<_> = (0..16)
                    .map(|_| scope.spawn(|| write_file_atomic(&target, "new")))
                    .collect();
                for writer in writers {
                    writer.join().expect("join").expect("write");
                }
            });
            assert_eq!(std::fs::read_to_string(&target).expect("read"), "new");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_file_somebody_has_open_is_replaced_once_they_close_it() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("cache.json");
        std::fs::write(&target, "old").expect("seed");
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&target)
            .expect("hold");
        let holder = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            drop(held);
        });
        let written = write_file_atomic(&target, "new");
        holder.join().expect("holder");
        written.expect("write once it is closed");
        assert_eq!(std::fs::read_to_string(&target).expect("read"), "new");
    }
}
