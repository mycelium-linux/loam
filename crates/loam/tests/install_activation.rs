//! Regression coverage for install's daemon-reload activation boundary.
//!
//! `loam install` writes the package before asking a running daemon to reload.
//! A refused/failed reload is an activation failure and must not exit zero.
//! A daemon that is not running, or an explicit custom root the daemon does not
//! manage, is not an activation failure.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

fn package(root: &Path) -> PathBuf {
    let pkg = root.join("live-probe");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(
        pkg.join("spore.toml"),
        r#"schema = 1
[spore]
id = "test.mcp99508.activation"
name = "activation-check"
version = "0.1.0"
license = "MIT"
summary = "install activation reload fixture"
[engine]
soil = ">=0.1"
target = "wasm32-wasip2"
[module]
path = "module.wasm"
[launch]
default = "native"
surfaces = ["native"]
"#,
    )
    .unwrap();
    fs::write(pkg.join("module.wasm"), b"\0asm\x0d\x00\x01\x00").unwrap();
    let manifest = soil::spore::Manifest::load(&pkg).unwrap();
    let lock = soil::spore::compute_lock(&pkg, &manifest).unwrap();
    fs::write(pkg.join("spore.lock"), lock.render()).unwrap();
    pkg
}

struct Fixture {
    base: tempfile::TempDir,
    commands: PathBuf,
    spores: PathBuf,
    runtime: PathBuf,
    config: PathBuf,
    socket: PathBuf,
    pkg: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let base = tempfile::tempdir().unwrap();
        let commands = base.path().join("commands");
        let spores = base.path().join("spores");
        let runtime = base.path().join("runtime");
        let config = base.path().join("config");
        for dir in [&commands, &spores, &runtime, &config] {
            fs::create_dir_all(dir).unwrap();
        }
        let socket_dir = runtime.join("loam");
        fs::create_dir_all(&socket_dir).unwrap();
        let socket = socket_dir.join("loamd.sock");
        let pkg = package(base.path());
        Self {
            base,
            commands,
            spores,
            runtime,
            config,
            socket,
            pkg,
        }
    }

    fn command(&self, root: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_loam"));
        command
            .args([
                "install",
                self.pkg.to_str().unwrap(),
                "--root",
                root.to_str().unwrap(),
                "--allow-unsigned-dev",
            ])
            .env("HOME", self.base.path())
            .env("FUNGOS_COMMAND_ROOT", &self.commands)
            .env("MUSH_SPORE_ROOT", &self.spores)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env_remove("FUNGOS_RECORDS_BOOK");
        command
    }
}

fn status(fixture: &Fixture, root: &Path) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_loam"))
        .args(["status", "--root", root.to_str().unwrap(), "--json"])
        .env("HOME", fixture.base.path())
        .env("FUNGOS_COMMAND_ROOT", &fixture.commands)
        .env("MUSH_SPORE_ROOT", &fixture.spores)
        .env("XDG_CONFIG_HOME", &fixture.config)
        .env("XDG_RUNTIME_DIR", &fixture.runtime)
        .output()
        .unwrap();
    assert!(output.status.success(), "status failed: {:?}", output);
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn a_refused_daemon_reload_is_a_nonzero_activation_failure() {
    let fixture = Fixture::new();
    let listener = UnixListener::bind(&fixture.socket).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert!(line.contains("Reload"), "unexpected request: {line}");
        stream
            .write_all(b"{\"ok\":false,\"error\":\"reload refused: fixture\"}\n")
            .unwrap();
    });

    let output = fixture.command(&fixture.spores).output().unwrap();
    server.join().unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "install must exit nonzero when daemon reload is refused; stderr={stderr}"
    );
    assert!(
        stderr.contains("reload refused: fixture"),
        "stderr must name the reload failure: {stderr}"
    );
    let installed = status(&fixture, &fixture.spores);
    assert!(
        installed.contains("test.mcp99508.activation"),
        "the installed bytes still need a readable status after activation failed: {installed}"
    );
}

#[test]
fn a_custom_root_not_managed_by_the_daemon_does_not_fail_install() {
    let fixture = Fixture::new();
    let custom = fixture.base.path().join("custom-root");
    fs::create_dir_all(&custom).unwrap();
    let listener = UnixListener::bind(&fixture.socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let contacted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let contacted_by_server = std::sync::Arc::clone(&contacted);
    let server = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if let Ok((mut stream, _)) = listener.accept() {
                contacted_by_server.store(true, std::sync::atomic::Ordering::SeqCst);
                let mut line = String::new();
                let _ = BufReader::new(stream.try_clone().unwrap()).read_line(&mut line);
                let _ = stream.write_all(
                    b"{\"ok\":false,\"error\":\"reload refused: fixture\"}\n",
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });

    let output = fixture.command(&custom).output().unwrap();
    server.join().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "custom-root install must not be coupled to the daemon: {stderr}"
    );
    assert!(
        !stderr.contains("reload"),
        "custom-root install should not report daemon reload: {stderr}"
    );
    assert!(
        !contacted.load(std::sync::atomic::Ordering::SeqCst),
        "the daemon must not be contacted for a root it does not manage"
    );
    assert!(status(&fixture, &custom).contains("test.mcp99508.activation"));
}

#[test]
fn a_stale_daemon_socket_is_not_a_failed_activation() {
    let fixture = Fixture::new();
    {
        let listener = UnixListener::bind(&fixture.socket).unwrap();
        drop(listener);
    }
    assert!(fixture.socket.exists(), "stale socket file should remain");

    let output = fixture.command(&fixture.spores).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "a non-listening stale socket is not a running daemon: {stderr}"
    );
    assert!(
        !stderr.contains("reload failed"),
        "no running daemon means no reload failure warning: {stderr}"
    );
    assert!(status(&fixture, &fixture.spores).contains("test.mcp99508.activation"));
}
