//! Inputs used by both Go probes. The file list comes from the pinned Go
//! dependency graph, including go.mod and go.sum. No local embed directives
//! or platform-specific source files appear in these packages at 91184ab.
//! Never compile from the caller's directory, which may contain extra sources.

use std::{
    env,
    fmt::Write,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const INPUTS: &str = include_str!("../fixtures/go-91184ab/build-inputs.sha256");

fn plain(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(!metadata.is_symlink(), "symlink in Go archive");
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        ensure!(
            metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "reparse point in Go archive"
        );
    }
    Ok(())
}

pub fn verified_copy(archive: &Path) -> Result<TempDir> {
    plain(archive)?;
    let archive = archive.canonicalize()?;
    let temp = env::temp_dir().canonicalize()?;
    ensure!(
        archive.parent() == Some(temp.as_path())
            && archive
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|name| name.starts_with("ib-port-")),
        "expected a disposable Go archive immediately under the temporary directory"
    );
    let dir = tempfile::Builder::new()
        .prefix("ib-port-verified-")
        .tempdir()?;
    for line in INPUTS.lines() {
        let (digest, relative) = line.split_once("  ").expect("pinned input");
        // Only repository-controlled paths are opened. Additional files
        // in the export cannot introduce build tags, overlays or init code.
        let mut input = archive.clone();
        for part in relative.split('/') {
            ensure!(
                !matches!(part, "" | "." | "..") && !part.contains(['\\', ':']),
                "invalid manifest entry"
            );
            input.push(part);
            plain(&input)?;
        }
        let bytes = fs::read(input)?;
        let mut actual = String::with_capacity(64);
        for byte in Sha256::digest(&bytes) {
            write!(actual, "{byte:02x}").unwrap();
        }
        ensure!(actual == digest, "different Go source at {relative}");
        let out = dir.path().join(relative);
        fs::create_dir_all(out.parent().unwrap())?;
        fs::write(out, bytes)?;
    }
    Ok(dir)
}

pub fn build(archive: &Path, source: &[u8]) -> (TempDir, PathBuf) {
    let dir = verified_copy(archive).expect("verified Go 91184ab build inputs");
    fs::write(dir.path().join("peer.go"), source).unwrap();
    let exe = dir.path().join(format!("peer{}", env::consts::EXE_SUFFIX));
    let status = Command::new("go")
        .current_dir(dir.path())
        .args(["build", "-mod=readonly", "-o"])
        .arg(&exe)
        .arg("peer.go")
        .env("GOENV", "off")
        .env_remove("GOFLAGS")
        .env("GOWORK", "off")
        .env("GOMAXPROCS", "2")
        .stdin(Stdio::null())
        .status()
        .expect("build the isolated Go peer");
    assert!(status.success(), "Go test peer build failed");
    (dir, exe)
}
