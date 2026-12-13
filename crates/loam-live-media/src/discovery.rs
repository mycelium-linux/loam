//! Mycelium application-service leases for live-media anycast discovery.
//!
//! This writes the existing Mycelium lease catalog, not a second registry.
//! A lease carries discovery and health. It does not carry media packets:
//! clients select one replica and then use the direct media endpoint with a
//! session id and epoch, so session affinity is explicit and not packet-level
//! anycast.

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::protocol::{ErrorCode, LiveMediaError, SessionView, text};

pub const LEASE_SCHEMA_VERSION: u64 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lease {
    pub service_id: String,
    pub node_id: String,
    pub session_id: String,
    pub epoch: u64,
    pub name: String,
    pub kind: String,
    pub stream_id: String,
    pub source_id: String,
    pub control_endpoint: String,
    pub media_endpoint: String,
    pub health: String,
    pub descriptor_json: String,
    pub observed_at_unix_ms: u64,
    pub expires_at_unix_ms: u64,
}

impl Lease {
    pub fn validate(&self) -> Result<(), LiveMediaError> {
        text("service_id", &self.service_id)?;
        text("node_id", &self.node_id)?;
        text("session_id", &self.session_id)?;
        text("name", &self.name)?;
        text("kind", &self.kind)?;
        text("stream_id", &self.stream_id)?;
        text("source_id", &self.source_id)?;
        text("control_endpoint", &self.control_endpoint)?;
        text("media_endpoint", &self.media_endpoint)?;
        text("health", &self.health)?;
        if self.descriptor_json.is_empty()
            || self.descriptor_json.len() > 8 * 1024
            || self.descriptor_json.chars().any(char::is_control)
        {
            return Err(LiveMediaError::invalid("lease descriptor is invalid"));
        }
        if self.epoch == 0
            || self.expires_at_unix_ms <= self.observed_at_unix_ms
            || self.expires_at_unix_ms - self.observed_at_unix_ms > 300_000
        {
            return Err(LiveMediaError::invalid("lease freshness window is invalid"));
        }
        if !self.control_endpoint.starts_with("tcp://")
            || !self.media_endpoint.starts_with("udp://")
        {
            return Err(LiveMediaError::invalid(
                "lease endpoints have wrong schemes",
            ));
        }
        Ok(())
    }

    pub fn to_view(&self) -> SessionView {
        SessionView {
            session_id: self.session_id.clone(),
            epoch: self.epoch,
            state: self.health.clone(),
            node_id: self.node_id.clone(),
            stream_id: self.stream_id.clone(),
            source_id: self.source_id.clone(),
            media_endpoint: self.media_endpoint.clone(),
            control_endpoint: self.control_endpoint.clone(),
            descriptor_json: self.descriptor_json.clone(),
            lease_expires_at_unix_ms: self.expires_at_unix_ms,
            error: None,
        }
    }

    fn observation(&self) -> Value {
        json!({
            "schema_version": LEASE_SCHEMA_VERSION,
            "service_id": self.service_id,
            "observed_at": self.observed_at_unix_ms / 1000,
            "expires_at": self.expires_at_unix_ms / 1000,
            "provenance": {
                "provider": "loam-live-media",
                "observer": self.node_id,
                "source_id": format!("{}/{}@{}", self.name, self.session_id, self.epoch),
            },
            "confidence": "strong",
            "value": {
                "kind": self.kind,
                "names": [self.name],
                "endpoints": [self.control_endpoint, self.media_endpoint],
                "protocols": ["tcp", "udp"],
                "formats": ["mpegts"],
                "attributes": {
                    "session_id": self.session_id,
                    "epoch": self.epoch.to_string(),
                    "stream_id": self.stream_id,
                    "source_id": self.source_id,
                    "health": self.health,
                    "control_endpoint": self.control_endpoint,
                    "media_endpoint": self.media_endpoint,
                    "descriptor_json": self.descriptor_json,
                },
            },
        })
    }

    fn from_observation(value: &Value) -> Option<Self> {
        let attributes = &value["value"]["attributes"];
        let session_id = attributes["session_id"].as_str()?.to_owned();
        let epoch = attributes["epoch"].as_str()?.parse().ok()?;
        let stream_id = attributes["stream_id"].as_str()?.to_owned();
        let source_id = attributes["source_id"].as_str()?.to_owned();
        let health = attributes["health"].as_str()?.to_owned();
        let descriptor_json = attributes["descriptor_json"].as_str()?.to_owned();
        let control_endpoint = attributes["control_endpoint"].as_str()?.to_owned();
        let media_endpoint = attributes["media_endpoint"].as_str()?.to_owned();
        let name = value["value"]["names"]
            .as_array()?
            .first()?
            .as_str()?
            .to_owned();
        let kind = value["value"]["kind"].as_str()?.to_owned();
        let node_id = value["provenance"]["observer"].as_str()?.to_owned();
        let service_id = value["service_id"].as_str()?.to_owned();
        let observed_at_unix_ms = value["observed_at"].as_u64()?.saturating_mul(1000);
        let expires_at_unix_ms = value["expires_at"].as_u64()?.saturating_mul(1000);
        Some(Self {
            service_id,
            node_id,
            session_id,
            epoch,
            name,
            kind,
            stream_id,
            source_id,
            control_endpoint,
            media_endpoint,
            health,
            descriptor_json,
            observed_at_unix_ms,
            expires_at_unix_ms,
        })
    }
}

pub trait LeaseStore: Send + Sync {
    fn publish(&self, lease: &Lease) -> Result<(), LiveMediaError>;
    fn withdraw(&self, service_id: &str) -> Result<(), LiveMediaError>;
    fn lookup(&self, name: &str, kind: &str, now_ms: u64) -> Result<Vec<Lease>, LiveMediaError>;
}

#[derive(Debug, Clone)]
pub struct FileLeaseStore {
    pub path: PathBuf,
}

impl FileLeaseStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn read(&self) -> Result<Value, LiveMediaError> {
        match fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                LiveMediaError::new(
                    ErrorCode::Invalid,
                    format!("parse {}: {error}", self.path.display()),
                )
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(json!({"schema_version": LEASE_SCHEMA_VERSION, "observations": []}))
            }
            Err(error) => Err(error.into()),
        }
    }

    fn write(&self, value: &Value) -> Result<(), LiveMediaError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_vec_pretty(value).map_err(|error| {
            LiveMediaError::new(ErrorCode::Io, format!("encode lease catalog: {error}"))
        })?;
        let temporary = self
            .path
            .with_extension(format!("tmp-{}", std::process::id()));
        fs::write(&temporary, text)?;
        fs::rename(&temporary, &self.path)?;
        Ok(())
    }
}

impl LeaseStore for FileLeaseStore {
    fn publish(&self, lease: &Lease) -> Result<(), LiveMediaError> {
        lease.validate()?;
        let mut document = self.read()?;
        let observations = document["observations"]
            .as_array_mut()
            .ok_or_else(|| LiveMediaError::invalid("lease catalog has no observations array"))?;
        observations.retain(|entry| entry["service_id"] != lease.service_id);
        observations.push(lease.observation());
        self.write(&document)
    }

    fn withdraw(&self, service_id: &str) -> Result<(), LiveMediaError> {
        let mut document = self.read()?;
        let Some(observations) = document["observations"].as_array_mut() else {
            return Err(LiveMediaError::invalid(
                "lease catalog has no observations array",
            ));
        };
        observations.retain(|entry| entry["service_id"] != service_id);
        self.write(&document)
    }

    fn lookup(&self, name: &str, kind: &str, now_ms: u64) -> Result<Vec<Lease>, LiveMediaError> {
        let document = self.read()?;
        let mut leases = document["observations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Lease::from_observation)
            .filter(|lease| {
                lease.name == name
                    && lease.kind == kind
                    && lease.expires_at_unix_ms > now_ms
                    && matches!(lease.health.as_str(), "running" | "degraded")
            })
            .collect::<Vec<_>>();
        leases.sort_by(|left, right| {
            left.session_id
                .cmp(&right.session_id)
                .then_with(|| right.epoch.cmp(&left.epoch))
                .then_with(|| left.node_id.cmp(&right.node_id))
        });
        Ok(leases)
    }
}

pub fn service_id(node_id: &str, name: &str, session_id: &str) -> String {
    format!("service/{node_id}/application/{name}/{session_id}")
}

pub fn lease_exists(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    fn lease(session_id: &str, epoch: u64, node_id: &str) -> Lease {
        Lease {
            service_id: service_id(node_id, "live", session_id),
            node_id: node_id.into(),
            session_id: session_id.into(),
            epoch,
            name: "live".into(),
            kind: "live-media".into(),
            stream_id: session_id.into(),
            source_id: "synthetic".into(),
            control_endpoint: format!("tcp://{node_id}:18795"),
            media_endpoint: "udp://127.0.0.1:5603".into(),
            health: "running".into(),
            descriptor_json: "{\"schema_version\":1}".into(),
            observed_at_unix_ms: 1_000,
            expires_at_unix_ms: 61_000,
        }
    }

    #[test]
    fn publish_has_session_identity_and_withdraw_is_exact() {
        let dir = tempdir().unwrap();
        let store = FileLeaseStore::new(dir.path().join("application-services.json"));
        store.publish(&lease("one", 1, "node-a")).unwrap();
        store.publish(&lease("two", 2, "node-b")).unwrap();
        let found = store.lookup("live", "live-media", 2_000).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].session_id, "one");
        store
            .withdraw(&service_id("node-a", "live", "one"))
            .unwrap();
        let found = store.lookup("live", "live-media", 2_000).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].session_id, "two");
    }

    #[test]
    fn expired_and_withdrawn_health_are_not_candidates() {
        let dir = tempdir().unwrap();
        let store = FileLeaseStore::new(dir.path().join("application-services.json"));
        let mut degraded = lease("one", 1, "node-a");
        degraded.health = "degraded".into();
        store.publish(&degraded).unwrap();
        assert_eq!(store.lookup("live", "live-media", 2_000).unwrap().len(), 1);
        assert!(
            store
                .lookup("live", "live-media", 99_000)
                .unwrap()
                .is_empty()
        );
        degraded.health = "withdrawn".into();
        store.publish(&degraded).unwrap();
        assert!(
            store
                .lookup("live", "live-media", 2_000)
                .unwrap()
                .is_empty()
        );
    }
}
