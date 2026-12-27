//! Build the fixture inside the exported module to use Go's internal packages.

use std::{
    env,
    path::PathBuf,
    process::{Command, Stdio},
};
use tempfile::TempDir;

pub struct Peer {
    dir: TempDir,
    exe: PathBuf,
}

impl Peer {
    pub fn build() -> Self {
        let archive = PathBuf::from(env::var_os("IB_TEST_MTP_ARCHIVE").expect("pinned Go archive"));
        let (dir, exe) = crate::go_archive::build(&archive, include_bytes!("peer.go"));
        Self { dir, exe }
    }

    pub fn run(&self, url: &str, stage: &str) {
        let url = url::Url::parse(url).unwrap();
        let db_name = url.path().trim_start_matches('/');
        assert!(db_name.starts_with("ib_test_"));
        let mut cmd = Command::new(&self.exe);
        cmd.current_dir(self.dir.path())
            .env_clear()
            .arg(stage)
            .stdin(Stdio::null());
        for key in [
            "IB_TEST_PG_PORT",
            "IB_TEST_PG_PASSWORD",
            "IB_TEST_REDIS_PORT",
        ] {
            cmd.env(key, env::var_os(key).expect("required fixture setting"));
        }
        #[cfg(windows)]
        cmd.env("SystemRoot", env::var_os("SystemRoot").unwrap());
        let result = cmd
            .env("IB_HANDOFF_DB", db_name)
            .output()
            .expect("launch Go handoff peer");
        let error = String::from_utf8_lossy(&result.stderr);
        let reason = error
            .lines()
            .find(|s| s.starts_with("HANDOFF failed "))
            .unwrap_or("no diagnostic");
        assert!(result.status.success(), "Go {stage}: {reason}");
        assert_eq!(
            String::from_utf8_lossy(&result.stdout).trim(),
            format!("HANDOFF ok {stage}")
        );
    }
}
