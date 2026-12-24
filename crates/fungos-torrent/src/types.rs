//! Typed acquisition surface. These are the host-side equivalents of the
//! `soil:content` acquisition records: a source, an egress profile, a status,
//! and the provenance/durability facts that must survive a partial download.

use std::{net::SocketAddr, path::PathBuf};

use fungos_content::ContentId;
use serde::{Deserialize, Serialize};

use crate::transport::TransportProfile;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DurabilityClass {
    /// Regenerable; no durable copy is promised.
    D0,
    /// Readily recoverable from the source.
    #[default]
    D1,
    /// Two or more independent failure domains.
    D2,
    /// Scarce or expensive to reacquire.
    D3,
    /// Irreplaceable or preservation-pinned.
    D4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceKind {
    TorrentFile,
    Magnet,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceProvenance {
    pub source_kind: SourceKind,
    pub info_hash: String,
    pub display_name: Option<String>,
    pub trackers: Vec<String>,
    /// Peer addresses used or supplied for this acquisition. Never credentials.
    pub peers: Vec<String>,
    pub license: Option<String>,
    pub durability: DurabilityClass,
    /// Count of independent sources the host believes exist, when known.
    pub independent_sources: u32,
    pub seeders: Option<u32>,
    /// Host sentence such as `source_available` or `source_unverified`.
    pub source_health: String,
    pub content_id: Option<ContentId>,
    pub vfs_path: Option<String>,
    pub partial_state: Option<PathBuf>,
    /// Effective egress profile (`direct` or protected label) at enqueue time.
    #[serde(default)]
    pub transport_profile: String,
    pub observed_at_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AcquisitionPhase {
    Queued,
    FetchingMetadata,
    Downloading,
    Verifying,
    Complete,
    Paused,
    Cancelled,
    Failed,
}

impl AcquisitionPhase {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Complete | Self::Cancelled | Self::Failed)
    }
}

/// One file materialized from a verified torrent stream and registered in VFS.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcquiredFile {
    /// VFS namespace path where this file was registered.
    pub path: String,
    pub length: u64,
    pub content_id: ContentId,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcquisitionStatus {
    pub id: String,
    pub phase: AcquisitionPhase,
    pub info_hash: String,
    pub name: String,
    pub content_id: Option<ContentId>,
    pub vfs_path: Option<String>,
    pub total_bytes: u64,
    pub downloaded_bytes: u64,
    pub verified_pieces: usize,
    pub piece_count: usize,
    pub peers_connected: usize,
    pub detail: Option<String>,
    pub updated_at_ms: u64,
    pub provenance: SourceProvenance,
    /// Registered files. Single-file torrents have one entry; multi-file
    /// torrents have one entry per validated relative path.
    pub files: Vec<AcquiredFile>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcquisitionOptions {
    /// Explicit peers. A magnet may also carry `x.pe`; these are added to it.
    pub peers: Vec<SocketAddr>,
    /// Additional tracker URLs. HTTP (BEP 3/7/23) and UDP (BEP 15) trackers
    /// are announced through the configured egress profile.
    pub trackers: Vec<String>,
    /// VFS namespace path to register after whole-file verification.
    pub output_path: String,
    pub media_type: String,
    pub expected_content_id: Option<ContentId>,
    pub license: Option<String>,
    pub durability: DurabilityClass,
    pub independent_sources: u32,
    pub seeders: Option<u32>,
    pub source_health: String,
    pub max_peers: usize,
    /// Explicit per-job egress profile. When absent the manager default is
    /// used; callers that need an auditable profile set it explicitly.
    #[serde(default)]
    pub transport: Option<TransportProfile>,
}

impl AcquisitionOptions {
    pub fn new(output_path: impl Into<String>) -> Self {
        Self {
            peers: Vec::new(),
            trackers: Vec::new(),
            output_path: output_path.into(),
            media_type: "application/octet-stream".into(),
            expected_content_id: None,
            license: None,
            durability: DurabilityClass::default(),
            independent_sources: 1,
            seeders: None,
            source_health: "source_unverified".into(),
            max_peers: 4,
            transport: None,
        }
    }

    pub fn with_peer(mut self, peer: SocketAddr) -> Self {
        self.peers.push(peer);
        self
    }

    pub fn with_license(mut self, license: impl Into<String>) -> Self {
        self.license = Some(license.into());
        self
    }

    pub fn with_durability(mut self, durability: DurabilityClass) -> Self {
        self.durability = durability;
        self
    }

    pub fn with_transport(mut self, transport: TransportProfile) -> Self {
        self.transport = Some(transport);
        self
    }
}

/// A source accepted by `AcquisitionManager`.
#[derive(Clone, Debug)]
pub enum SourceSpec {
    Torrent {
        meta: std::sync::Arc<crate::metainfo::TorrentMeta>,
    },
    Magnet {
        magnet: crate::metainfo::Magnet,
    },
}

impl SourceSpec {
    pub fn info_hash(&self) -> [u8; 20] {
        match self {
            Self::Torrent { meta } => meta.info_hash,
            Self::Magnet { magnet } => magnet.info_hash,
        }
    }

    pub fn name(&self) -> Option<String> {
        match self {
            Self::Torrent { meta } => Some(meta.name.clone()),
            Self::Magnet { magnet } => magnet.display_name.clone(),
        }
    }
}
