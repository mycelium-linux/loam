//! Small native helper for atomic, reflink-only Steam content hydration.
//!
//! The Python lifecycle owns planning, manifests, leases and Steam quiescence.
//! This helper owns the one operation that must be filesystem-correct: writing a
//! writable target from an immutable CAS object without ever hardlinking the CAS
//! inode. It prefers Linux FICLONE, falls back to an ordinary copy only when the
//! caller allows it, and only exposes the final path after fsync + rename.
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const FICLONE: libc::c_ulong = 0x4004_9409;

#[derive(Debug, Clone)]
struct Hydrate {
    source: PathBuf,
    target: PathBuf,
    mode: Option<u32>,
    allow_copy: bool,
}

fn main() -> ExitCode {
    match real_main() {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, message)) => {
            eprintln!("steam-vfs-host: {message}");
            ExitCode::from(code)
        }
    }
}

fn real_main() -> Result<(), (u8, String)> {
    let mut args = env::args().skip(1);
    let Some(command) = args.next() else {
        return Err((2, usage().to_string()));
    };
    match command.as_str() {
        "check-reflink" => {
            let mut source = None;
            let mut target_dir = None;
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--source" => source = args.next().map(PathBuf::from),
                    "--target-dir" => target_dir = args.next().map(PathBuf::from),
                    "--help" | "-h" => {
                        println!("{}", usage());
                        return Ok(());
                    }
                    other => return Err((2, format!("unknown option {other}"))),
                }
            }
            let source = source.ok_or((2, "--source is required".into()))?;
            let target_dir = target_dir.ok_or((2, "--target-dir is required".into()))?;
            fs::create_dir_all(&target_dir).map_err(|e| (1, e.to_string()))?;
            let probe = target_dir.join(format!(".steam-vfs-reflink-probe-{}", std::process::id()));
            match reflink(&source, &probe) {
                Ok(()) => {
                    let _ = fs::remove_file(&probe);
                    Ok(())
                }
                Err(error) if error.raw_os_error() == Some(libc::EOPNOTSUPP)
                    || error.raw_os_error() == Some(libc::EXDEV)
                    || error.raw_os_error() == Some(libc::ENOTTY) => {
                    let _ = fs::remove_file(&probe);
                    Err((2, "reflink unsupported".into()))
                }
                Err(error) => {
                    let _ = fs::remove_file(&probe);
                    Err((1, error.to_string()))
                }
            }
        }
        "hydrate" => {
            let mut hydrate = Hydrate {
                source: PathBuf::new(),
                target: PathBuf::new(),
                mode: None,
                allow_copy: false,
            };
            let mut source = None;
            let mut target = None;
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--source" => source = args.next().map(PathBuf::from),
                    "--target" => target = args.next().map(PathBuf::from),
                    "--mode" => {
                        let raw = args.next().ok_or((2, "--mode needs a value".into()))?;
                        let raw = raw.trim_start_matches("0o");
                        hydrate.mode = Some(u32::from_str_radix(raw, 8).map_err(|_| {
                            (2, format!("invalid octal mode {raw:?}"))
                        })?);
                    }
                    "--copy" => hydrate.allow_copy = true,
                    "--reflink-only" => hydrate.allow_copy = false,
                    "--help" | "-h" => {
                        println!("{}", usage());
                        return Ok(());
                    }
                    other => return Err((2, format!("unknown option {other}"))),
                }
            }
            hydrate.source = source.ok_or((2, "--source is required".into()))?;
            hydrate.target = target.ok_or((2, "--target is required".into()))?;
            let info = hydrate_file(&hydrate).map_err(|e| (1, e.to_string()))?;
            println!("{info}");
            Ok(())
        }
        "--help" | "-h" | "help" => {
            println!("{}", usage());
            Ok(())
        }
        other => Err((2, format!("unknown command {other}\n{}", usage()))),
    }
}

fn usage() -> &'static str {
    "steam-vfs-host — atomic copy/reflink hydration for Steam/VFS\n\
     \n\
     check-reflink --source PATH --target-dir DIR\n\
       exit 0 when FICLONE works, 2 when unsupported, 1 on error\n\
     hydrate --source PATH --target PATH [--mode OCTAL] [--copy|--reflink-only]\n\
       write target via a temp file, fsync and rename; never hardlink\n"
}

fn reflink(source: &Path, target: &Path) -> io::Result<()> {
    let input = File::open(source)?;
    let output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(target)?;
    let rc = unsafe { libc::ioctl(output.as_raw_fd(), FICLONE, input.as_raw_fd()) };
    if rc == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    drop(output);
    let _ = fs::remove_file(target);
    Err(error)
}

fn copy_bytes(source: &Path, target: &Path) -> io::Result<()> {
    let mut input = File::open(source)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(target)?;
    let mut buffer = [0u8; 1024 * 1024];
    loop {
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        output.write_all(&buffer[..read])?;
    }
    output.flush()?;
    output.sync_all()?;
    Ok(())
}

fn hydrate_file(hydrate: &Hydrate) -> io::Result<String> {
    if !hydrate.source.is_file() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "source is not a file"));
    }
    let parent = hydrate
        .target
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "target has no parent"))?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".steam-vfs-tmp-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    let source_meta = fs::metadata(&hydrate.source)?;
    let mut method = "reflink";
    let result = (|| {
        if let Err(error) = reflink(&hydrate.source, &tmp) {
            if !hydrate.allow_copy {
                return Err(error);
            }
            method = "copy";
            copy_bytes(&hydrate.source, &tmp)?;
        }
        if let Some(mode) = hydrate.mode {
            fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        }
        // fsync the temp inode before the atomic rename.
        File::open(&tmp)?.sync_all()?;
        let temp_meta = fs::metadata(&tmp)?;
        if temp_meta.dev() == source_meta.dev() && temp_meta.ino() == source_meta.ino() {
            return Err(io::Error::other(
                "refusing hardlinked immutable CAS object; target shares source inode",
            ));
        }
        fs::rename(&tmp, &hydrate.target)?;
        let parent_file = File::open(parent)?;
        parent_file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    let target_meta = fs::metadata(&hydrate.target)?;
    if target_meta.dev() == source_meta.dev() && target_meta.ino() == source_meta.ino() {
        let _ = fs::remove_file(&hydrate.target);
        return Err(io::Error::other("hydration produced a hardlink"));
    }
    Ok(format!(
        "{{\"method\":\"{method}\",\"bytes\":{},\"source_inode\":{},\"target_inode\":{},\"hardlinked\":false}}",
        target_meta.len(),
        source_meta.ino(),
        target_meta.ino()
    ))
}

fn unique_suffix() -> u128 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let path = env::temp_dir().join(format!(
            "steam-vfs-host-{tag}-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn hydrate_is_atomic_and_never_shares_the_cas_inode() {
        let dir = temp_dir("hydrate");
        let source = dir.join("cas-object");
        let target = dir.join("library/game/file.bin");
        fs::write(&source, b"immutable cas bytes").unwrap();
        let source_mode = fs::metadata(&source).unwrap().permissions().mode();
        let info = hydrate_file(&Hydrate {
            source: source.clone(),
            target: target.clone(),
            mode: Some(0o640),
            allow_copy: true,
        })
        .unwrap();
        assert!(info.contains("\"hardlinked\":false"), "{info}");
        assert_eq!(fs::read(&target).unwrap(), b"immutable cas bytes");
        assert_eq!(fs::metadata(&source).unwrap().permissions().mode(), source_mode);
        assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o640);
        let s = fs::metadata(&source).unwrap();
        let t = fs::metadata(&target).unwrap();
        assert!(!(s.dev() == t.dev() && s.ino() == t.ino()));
        assert!(!dir.join("library/game").read_dir().unwrap().any(|e| {
            e.unwrap().file_name().to_string_lossy().starts_with(".steam-vfs-tmp-")
        }));
    }

    #[test]
    fn reflink_only_refuses_when_the_filesystem_cannot_clone() {
        let dir = temp_dir("noreflink");
        let source = dir.join("source");
        let target = dir.join("target");
        fs::write(&source, b"bytes").unwrap();
        let result = hydrate_file(&Hydrate {
            source,
            target: target.clone(),
            mode: None,
            allow_copy: false,
        });
        if let Ok(info) = result {
            assert!(info.contains("reflink"));
            assert!(target.is_file());
        } else {
            // Filesystems without FICLONE must leave no target behind.
            assert!(!target.exists());
        }
    }
}
