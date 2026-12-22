//! A temp vault with local Sources, for the tests of this module.

use std::path::PathBuf;

use clap::Parser;
use tempfile::TempDir;

use crate::cli::{run_cli_with_writer, Cli};
use crate::config::VaultConfig;

pub(super) struct Vault {
    pub dir: TempDir,
}

impl Vault {
    pub fn new() -> Self {
        Self {
            dir: tempfile::tempdir().expect("tempdir"),
        }
    }

    pub fn config(&self) -> VaultConfig {
        VaultConfig::new(self.dir.path().join("vault"))
    }

    /// The folder holding a Source's Markdown files.
    pub fn folder(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn write(&self, name: &str, file: &str, content: &str) {
        std::fs::create_dir_all(self.folder(name)).expect("mkdir");
        std::fs::write(self.folder(name).join(file), content).expect("write");
    }

    /// Write `files` and register and sync them as the Source `name`.
    pub fn source(&self, name: &str, files: &[(&str, &str)]) {
        for (file, content) in files {
            self.write(name, file, content);
        }
        let folder = self.folder(name).to_string_lossy().into_owned();
        self.run(&["add", &folder, "--name", name])
            .1
            .expect("add source");
    }

    /// Run a CLI command on this vault; returns its standard output and result.
    pub fn run(&self, args: &[&str]) -> (String, anyhow::Result<()>) {
        let data_dir = self.config().data_dir.to_string_lossy().into_owned();
        let mut argv = vec!["citadel", "--data-dir", data_dir.as_str()];
        argv.extend_from_slice(args);
        let mut out = Vec::new();
        let result = Cli::try_parse_from(argv)
            .map_err(anyhow::Error::from)
            .and_then(|cli| run_cli_with_writer(cli, &mut out));
        (String::from_utf8(out).expect("utf8"), result)
    }

    pub fn sql(&self, sql: &str) {
        let conn = crate::db::open_rw_db(&self.config().db_path()).expect("db");
        conn.execute_batch(sql).expect("sql");
    }
}
