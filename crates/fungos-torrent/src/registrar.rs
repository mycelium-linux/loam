//! Final step: a fully verified staged file becomes a VFS namespace entry.
//! The trait keeps the engine testable without a VFS; the `vfs` feature wires
//! the real `fungos-vfs` implementation.

use std::path::Path;

use fungos_content::ContentId;

use crate::{Error, types::SourceProvenance};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisterOutcome {
    pub path: String,
    pub content_id: ContentId,
}

pub trait ContentRegistrar: Send + Sync {
    fn register(
        &self,
        path: &str,
        staged_file: &Path,
        content_id: &ContentId,
        media_type: &str,
        provenance: &SourceProvenance,
    ) -> Result<RegisterOutcome, Error>;
}

/// A registrar that refuses to register. Useful when the host has not wired a
/// VFS yet: the download can still be verified, but it is not called complete.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnavailableRegistrar;

impl ContentRegistrar for UnavailableRegistrar {
    fn register(
        &self,
        _path: &str,
        _staged_file: &Path,
        _content_id: &ContentId,
        _media_type: &str,
        _provenance: &SourceProvenance,
    ) -> Result<RegisterOutcome, Error> {
        Err(Error::Registration(
            "no content registrar is configured".into(),
        ))
    }
}

/// Real VFS registration. The VFS owns the final ContentId and namespace entry;
/// the adapter refuses if the VFS-derived id differs from the verified id.
#[cfg(feature = "vfs")]
pub struct VfsRegistrar {
    vfs: std::sync::Mutex<fungos_vfs::Vfs>,
    /// Files above this size are ingested through the VFS staged-publish path
    /// in bounded 64 KiB chunks rather than read into one allocation.
    stream_threshold_bytes: u64,
}

#[cfg(feature = "vfs")]
impl VfsRegistrar {
    /// Register through VFS; files larger than 8 MiB use bounded streaming.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_with_stream_threshold(root, 8 * 1024 * 1024)
    }

    /// Register through VFS with an explicit streaming threshold. A threshold
    /// of 0 streams every file, which lets tests exercise the bounded path on a
    /// small self-created fixture.
    pub fn open_with_stream_threshold(
        root: impl AsRef<Path>,
        stream_threshold_bytes: u64,
    ) -> Result<Self, Error> {
        let vfs = fungos_vfs::Vfs::open(root)
            .map_err(|error| Error::Registration(format!("open VFS: {error}")))?;
        Ok(Self {
            vfs: std::sync::Mutex::new(vfs),
            stream_threshold_bytes,
        })
    }

    fn register_streamed(
        vfs: &mut fungos_vfs::Vfs,
        path: &str,
        staged_file: &Path,
        content_id: &ContentId,
        media_type: &str,
    ) -> Result<RegisterOutcome, Error> {
        let size = std::fs::metadata(staged_file)
            .map_err(|error| {
                Error::Registration(format!(
                    "stat staged file {}: {error}",
                    staged_file.display()
                ))
            })?
            .len();
        let vfs_id = fungos_vfs::ContentId::parse(&content_id.to_string())
            .map_err(|error| Error::Registration(format!("VFS content id: {error}")))?;
        let staging = vfs.staging_path_for(&vfs_id).map_err(|error| {
            Error::Registration(format!("VFS staging path for {path}: {error}"))
        })?;
        if let Some(parent) = staging.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| Error::Registration(format!("create VFS staging dir: {error}")))?;
        }
        let copy_result = (|| -> Result<(), Error> {
            let mut source = std::fs::File::open(staged_file).map_err(|error| {
                Error::Registration(format!(
                    "open staged file {}: {error}",
                    staged_file.display()
                ))
            })?;
            let mut destination = std::fs::File::create(&staging).map_err(|error| {
                Error::Registration(format!("create VFS staging file: {error}"))
            })?;
            let mut buffer = [0u8; 64 * 1024];
            loop {
                use std::io::{Read, Write};
                let read = source
                    .read(&mut buffer)
                    .map_err(|error| Error::Registration(format!("read staged file: {error}")))?;
                if read == 0 {
                    break;
                }
                destination.write_all(&buffer[..read]).map_err(|error| {
                    Error::Registration(format!("write VFS staging file: {error}"))
                })?;
            }
            destination
                .sync_all()
                .map_err(|error| Error::Registration(format!("sync VFS staging file: {error}")))?;
            Ok(())
        })();
        if let Err(error) = copy_result {
            let _ = std::fs::remove_file(&staging);
            return Err(error);
        }
        // Registering a placeholder and publishing the verified staged file
        // keeps the large-file path bounded in memory: put_verified_file hashes
        // in a 64 KiB buffer and renames atomically into the shared CAS.
        let entry = vfs
            .register_placeholder(path, vfs_id.clone(), size, media_type)
            .map_err(|error| Error::Registration(format!("VFS placeholder {path}: {error}")))?;
        if entry.content_id != vfs_id {
            let _ = std::fs::remove_file(&staging);
            return Err(Error::Registration(format!(
                "VFS placeholder registered {}, expected {}",
                entry.content_id, vfs_id
            )));
        }
        let entry = match vfs.hydrate_staged(path, &staging, &vfs_id) {
            Ok(entry) => entry,
            Err(error) => {
                let _ = std::fs::remove_file(&staging);
                return Err(Error::Registration(format!(
                    "VFS streamed put {path}: {error}"
                )));
            }
        };
        let registered = ContentId::parse(&entry.content_id.0)
            .map_err(|error| Error::Registration(format!("VFS content id: {error}")))?;
        if &registered != content_id {
            return Err(Error::Registration(format!(
                "VFS registered {registered}, expected {content_id}"
            )));
        }
        Ok(RegisterOutcome {
            path: entry.path,
            content_id: registered,
        })
    }
}

#[cfg(feature = "vfs")]
impl ContentRegistrar for VfsRegistrar {
    fn register(
        &self,
        path: &str,
        staged_file: &Path,
        content_id: &ContentId,
        media_type: &str,
        _provenance: &SourceProvenance,
    ) -> Result<RegisterOutcome, Error> {
        let mut vfs = self
            .vfs
            .lock()
            .map_err(|_| Error::Registration("VFS registrar lock poisoned".into()))?;
        let size = std::fs::metadata(staged_file)
            .map_err(|error| {
                Error::Registration(format!(
                    "stat staged file {}: {error}",
                    staged_file.display()
                ))
            })?
            .len();
        if size > self.stream_threshold_bytes {
            return Self::register_streamed(&mut vfs, path, staged_file, content_id, media_type);
        }
        let bytes = std::fs::read(staged_file).map_err(|error| {
            Error::Registration(format!(
                "read staged file {}: {error}",
                staged_file.display()
            ))
        })?;
        let actual = ContentId::from_bytes(&bytes);
        if &actual != content_id {
            return Err(Error::Registration(format!(
                "staged bytes changed before registration: {actual} != {content_id}"
            )));
        }
        let entry = vfs
            .put(path, &bytes, media_type, fungos_vfs::Expect::Any)
            .map_err(|error| Error::Registration(format!("VFS put {path}: {error}")))?;
        let registered = ContentId::parse(&entry.content_id.0)
            .map_err(|error| Error::Registration(format!("VFS content id: {error}")))?;
        if registered != actual {
            return Err(Error::Registration(format!(
                "VFS registered {registered}, expected {actual}"
            )));
        }
        Ok(RegisterOutcome {
            path: entry.path,
            content_id: registered,
        })
    }
}
