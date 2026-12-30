//! Finding a program the way the system would start it.

#[cfg(any(windows, test))]
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// The files this system tries to start for `path`, in order. On Windows a name that ends in none of
/// `PATHEXT`'s extensions gets each of them and is no program without one; elsewhere it is `path` itself.
pub(crate) fn candidates(path: &Path) -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        with_extensions(path, std::env::var_os("PATHEXT").as_deref())
    }
    #[cfg(not(windows))]
    {
        vec![path.to_path_buf()]
    }
}

#[cfg(any(windows, test))]
fn with_extensions(path: &Path, pathext: Option<&OsStr>) -> Vec<PathBuf> {
    let pathext = pathext
        .map(OsStr::to_string_lossy)
        .filter(|list| list.split(';').any(|extension| !extension.is_empty()))
        .unwrap_or(".COM;.EXE;.BAT;.CMD".into());
    let extensions: Vec<String> = pathext
        .split(';')
        .filter(|extension| !extension.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let has_one = path.extension().is_some_and(|own| {
        let own = format!(".{}", own.to_string_lossy().to_ascii_lowercase());
        extensions.contains(&own)
    });
    if has_one {
        return vec![path.to_path_buf()];
    }
    extensions
        .iter()
        .map(|extension| {
            let mut name = path.as_os_str().to_os_string();
            name.push(extension);
            PathBuf::from(name)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_without_an_extension_gets_each_of_pathext() {
        let tried = |name: &str, pathext: Option<&str>| -> Vec<String> {
            with_extensions(Path::new(name), pathext.map(OsStr::new))
                .iter()
                .map(|path| path.display().to_string())
                .collect()
        };
        assert_eq!(
            tried("citadel", None),
            ["citadel.com", "citadel.exe", "citadel.bat", "citadel.cmd"]
        );
        assert_eq!(tried("citadel", Some("")), tried("citadel", None));
        assert_eq!(tried("citadel", Some(";")), tried("citadel", None));
        assert_eq!(
            tried("citadel", Some(".EXE;;.PS1")),
            ["citadel.exe", "citadel.ps1"]
        );
        assert_eq!(tried("Citadel.EXE", None), ["Citadel.EXE"]);
        // What follows the last dot is an extension only when PATHEXT has it.
        assert_eq!(tried("chrome-120.0", Some(".EXE")), ["chrome-120.0.exe"]);
    }
}
