//! Actual SolidCraft runtime adapter receipt.
//!
//! Set `SOLIDCRAFT_CLI` to the updated app's CLI and run:
//! `cargo test -p loam --test solidcraft_adapter -- --ignored`.
//! It starts the real headless MCP session, not a mock.
use std::{path::PathBuf, process::Command};

use fungos_vfs::{Expect, NodeRole, Vfs};

fn cli() -> PathBuf {
    std::env::var_os("SOLIDCRAFT_CLI")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from("/Applications/SolidCraft.app/Contents/MacOS/solidcraft-cli")
        })
}

#[test]
#[ignore = "requires the installed SolidCraft native runtime"]
fn semantic_edit_saves_reopens_and_writes_a_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("vfs");
    let cas = temp.path().join("cas");
    let source_path = temp.path().join("bracket.sc");
    let source = std::process::Command::new(cli())
        .args([
            "run",
            "/Users/ajmwagar/src/fpl/solidcraft/examples/bracket.json",
            "--save",
        ])
        .arg(&source_path)
        .args(["--quiet", "--results"])
        .output()
        .expect("SolidCraft run");
    assert!(
        source.status.success(),
        "{}",
        String::from_utf8_lossy(&source.stderr)
    );
    let source = std::fs::read(&source_path).unwrap();
    let mut vfs = Vfs::open_with(&root, NodeRole::Full, Some(&cas)).unwrap();
    let initial = vfs
        .put(
            "designs/bracket.sc",
            &source,
            "application/x-solidcraft",
            Expect::Version(0),
        )
        .unwrap();
    drop(vfs);

    let binary = env!("CARGO_BIN_EXE_loam-solidcraft");
    let result = Command::new(binary)
        .args(["--vfs-root"])
        .arg(&root)
        .args(["--cas"])
        .arg(&cas)
        .args([
            "--artifact",
            "designs/bracket.sc",
            "--request-id",
            "test-bracket-width",
            "--param",
            "width",
            "--expression",
            "70 mm",
            "--expected-content-id",
        ])
        .arg(initial.content_id.to_string())
        .env("SOLIDCRAFT_CLI", cli())
        .output()
        .expect("loam-solidcraft");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stdout = String::from_utf8(result.stdout).unwrap();
    assert!(stdout.contains("\"status\": \"succeeded\""), "{stdout}");
    assert!(stdout.contains("\"revision\""), "{stdout}");

    let mut vfs = Vfs::open_with(&root, NodeRole::Full, Some(&cas)).unwrap();
    let changed = vfs.file("designs/bracket.sc").unwrap().unwrap();
    assert_ne!(changed.content_id, initial.content_id);
    let receipt = vfs
        .get("solidcraft/receipts/test-bracket-width.json")
        .unwrap();
    let receipt: serde_json::Value = serde_json::from_slice(&receipt).unwrap();
    assert_eq!(receipt["status"], "succeeded");
    assert_eq!(receipt["mcp"]["version"]["mode"], "headless");
    let step = vfs.get("designs/exports/test-bracket-width.step").unwrap();
    assert!(step.starts_with(b"ISO-10303-21"));

    // Idempotent retry returns the existing receipt without a second edit.
    let retry = Command::new(binary)
        .args(["--vfs-root"])
        .arg(&root)
        .args(["--cas"])
        .arg(&cas)
        .args([
            "--artifact",
            "designs/bracket.sc",
            "--request-id",
            "test-bracket-width",
            "--param",
            "width",
            "--expression",
            "99 mm",
            "--expected-content-id",
        ])
        .arg(initial.content_id.to_string())
        .env("SOLIDCRAFT_CLI", cli())
        .output()
        .expect("retry");
    assert!(
        retry.status.success(),
        "{}",
        String::from_utf8_lossy(&retry.stderr)
    );
    let same = vfs.file("designs/bracket.sc").unwrap().unwrap();
    assert_eq!(same.content_id, changed.content_id);

    // A stale VFS precondition fails before the MCP session can edit anything.
    let stale = Command::new(binary)
        .args(["--vfs-root"])
        .arg(&root)
        .args(["--cas"])
        .arg(&cas)
        .args([
            "--artifact",
            "designs/bracket.sc",
            "--request-id",
            "test-bracket-stale",
            "--param",
            "width",
            "--expression",
            "80 mm",
            "--expected-content-id",
        ])
        .arg(initial.content_id.to_string())
        .env("SOLIDCRAFT_CLI", cli())
        .output()
        .expect("stale call");
    assert!(!stale.status.success());
    let unchanged = vfs.file("designs/bracket.sc").unwrap().unwrap();
    assert_eq!(unchanged.content_id, changed.content_id);
    let failed = vfs
        .get("solidcraft/receipts/test-bracket-stale.json")
        .unwrap();
    let failed: serde_json::Value = serde_json::from_slice(&failed).unwrap();
    assert_eq!(failed["status"], "failed");
    assert!(
        failed["error"]
            .as_str()
            .unwrap_or_default()
            .contains("stale VFS content")
    );
}
