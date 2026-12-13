use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::Deserialize;
use unibus_media::{MEDIA_SCHEMA_VERSION, TransportRole, VideoCodec, VideoStream, VideoTransport};

use crate::{
    discovery::{FileLeaseStore, Lease, LeaseStore, service_id},
    media::{GstBackend, MediaBackend, MediaSource, MediaSpec, MediaTarget},
    protocol::{
        Attachment, DiscoverRequest, Discovery, EpochRequest, ErrorCode, HealthRequest,
        LiveMediaError, MAX_STREAMS, SessionView, StartRequest, StatusRequest, slug, text,
    },
};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagerConfig {
    pub node_id: String,
    pub name: String,
    pub kind: String,
    pub media_target: String,
    #[serde(default)]
    pub advertised_media_endpoint: Option<String>,
    #[serde(default)]
    pub control_endpoint: Option<String>,
    #[serde(default)]
    pub control_listen: Option<String>,
    #[serde(default)]
    pub discovery_file: Option<PathBuf>,
    pub gst_launch: PathBuf,
    #[serde(default)]
    pub sources: BTreeMap<String, String>,
}

impl ManagerConfig {
    pub fn validate(&self) -> Result<(), LiveMediaError> {
        text("node_id", &self.node_id)?;
        slug("name", &self.name)?;
        slug("kind", &self.kind)?;
        MediaTarget::parse(&self.media_target)?;
        if let Some(endpoint) = &self.advertised_media_endpoint
            && (!endpoint.starts_with("udp://")
                || MediaTarget::parse(endpoint.trim_start_matches("udp://")).is_err())
        {
            return Err(LiveMediaError::invalid(
                "advertised_media_endpoint must be udp://host:port",
            ));
        }
        if let Some(endpoint) = &self.control_endpoint
            && (!endpoint.starts_with("tcp://")
                || MediaTarget::parse(endpoint.trim_start_matches("tcp://")).is_err())
        {
            return Err(LiveMediaError::invalid(
                "control_endpoint must be tcp://host:port",
            ));
        }
        if let Some(listen) = &self.control_listen
            && MediaTarget::parse(listen).is_err()
        {
            return Err(LiveMediaError::invalid("control_listen must be host:port"));
        }
        if self.discovery_file.is_some() && self.control_endpoint.is_none() {
            return Err(LiveMediaError::invalid(
                "discovery_file requires a control_endpoint",
            ));
        }
        for (source_id, source) in &self.sources {
            slug("source_id", source_id)?;
            MediaSource::from_config(source)?;
        }
        Ok(())
    }
}

struct Session {
    view: SessionView,
    source: MediaSource,
    spec: MediaSpec,
    process: Option<Box<dyn crate::media::MediaProcess>>,
    lease: Option<Lease>,
}

pub struct LiveMedia {
    config: ManagerConfig,
    target: MediaTarget,
    backend: Arc<dyn MediaBackend>,
    leases: Option<Arc<dyn LeaseStore>>,
    sessions: BTreeMap<String, Session>,
    next_epoch: u64,
}

impl LiveMedia {
    pub fn new(config: ManagerConfig) -> Result<Self, LiveMediaError> {
        config.validate()?;
        let backend = Arc::new(GstBackend {
            gst_launch: config.gst_launch.clone(),
        });
        let leases = config
            .discovery_file
            .as_ref()
            .map(|path| Arc::new(FileLeaseStore::new(path.clone())) as Arc<dyn LeaseStore>);
        Self::with_backend(config, backend, leases)
    }

    pub fn with_backend(
        config: ManagerConfig,
        backend: Arc<dyn MediaBackend>,
        leases: Option<Arc<dyn LeaseStore>>,
    ) -> Result<Self, LiveMediaError> {
        config.validate()?;
        let target = MediaTarget::parse(&config.media_target)?;
        Ok(Self {
            config,
            target,
            backend,
            leases,
            sessions: BTreeMap::new(),
            next_epoch: 1,
        })
    }

    pub fn config(&self) -> &ManagerConfig {
        &self.config
    }

    pub fn start(&mut self, request: StartRequest) -> Result<SessionView, LiveMediaError> {
        request.validate()?;
        if self.sessions.len() >= MAX_STREAMS {
            return Err(LiveMediaError::new(
                ErrorCode::Conflict,
                "live-media session limit reached",
            ));
        }
        if let Some(existing) = self.sessions.get(&request.stream_id)
            && matches!(existing.view.state.as_str(), "running" | "degraded")
        {
            return Err(LiveMediaError::new(
                ErrorCode::Conflict,
                format!("session {} is already running", request.stream_id),
            ));
        }
        let source_config = self.config.sources.get(&request.source_id).ok_or_else(|| {
            LiveMediaError::new(
                ErrorCode::Denied,
                format!("source {} is not authorized by the host", request.source_id),
            )
        })?;
        let source = MediaSource::from_config(source_config)?;
        let spec = MediaSpec::from_start(&request)?;
        let mut process = self.backend.spawn(&source, &spec, &self.target)?;
        let epoch = self.next_epoch;
        self.next_epoch = self.next_epoch.saturating_add(1);
        let now = now_ms();
        let expires = now + request.ttl_secs.saturating_mul(1000);
        let media_endpoint = self
            .config
            .advertised_media_endpoint
            .clone()
            .unwrap_or_else(|| self.target.endpoint());
        let descriptor = VideoStream {
            schema_version: MEDIA_SCHEMA_VERSION,
            stream_id: request.stream_id.clone(),
            display_name: request.display_name.clone(),
            zone: request.zone.clone(),
            transport: VideoTransport::UdpMpegTs,
            transport_role: TransportRole::Listen,
            endpoint: media_endpoint.clone(),
            codec: VideoCodec::H264,
            width: request.width,
            height: request.height,
            frame_rate_millihz: request.fps.saturating_mul(1000),
            announced_at_unix_ms: now,
            valid_until_unix_ms: expires,
        };
        descriptor.validate().map_err(|error| {
            let _ = process.stop();
            LiveMediaError::invalid(error.0)
        })?;
        let descriptor_json = serde_json::to_string(&descriptor).map_err(|error| {
            let _ = process.stop();
            LiveMediaError::new(ErrorCode::Io, format!("encode media descriptor: {error}"))
        })?;
        let control_endpoint = self.config.control_endpoint.clone().unwrap_or_default();
        let lease = if control_endpoint.is_empty() {
            None
        } else {
            Some(Lease {
                service_id: service_id(&self.config.node_id, &self.config.name, &request.stream_id),
                node_id: self.config.node_id.clone(),
                session_id: request.stream_id.clone(),
                epoch,
                name: self.config.name.clone(),
                kind: self.config.kind.clone(),
                stream_id: request.stream_id.clone(),
                source_id: request.source_id.clone(),
                control_endpoint: control_endpoint.clone(),
                media_endpoint: media_endpoint.clone(),
                health: "running".into(),
                descriptor_json: descriptor_json.clone(),
                observed_at_unix_ms: now,
                expires_at_unix_ms: expires,
            })
        };
        if let (Some(store), Some(lease)) = (&self.leases, &lease)
            && let Err(error) = store.publish(lease)
        {
            let _ = process.stop();
            return Err(error);
        }
        let view = SessionView {
            session_id: request.stream_id.clone(),
            epoch,
            state: "running".into(),
            node_id: self.config.node_id.clone(),
            stream_id: request.stream_id.clone(),
            source_id: request.source_id,
            media_endpoint,
            control_endpoint,
            descriptor_json,
            lease_expires_at_unix_ms: expires,
            error: None,
        };
        self.sessions.insert(
            request.stream_id,
            Session {
                view: view.clone(),
                source,
                spec,
                process: Some(process),
                lease,
            },
        );
        Ok(view)
    }

    pub fn status(&mut self, request: StatusRequest) -> Result<SessionView, LiveMediaError> {
        slug("session_id", &request.session_id)?;
        self.refresh_one(&request.session_id)?;
        self.sessions
            .get(&request.session_id)
            .map(|session| session.view.clone())
            .ok_or_else(|| LiveMediaError::new(ErrorCode::NotFound, "session not found"))
    }

    pub fn attach(&mut self, request: EpochRequest) -> Result<Attachment, LiveMediaError> {
        slug("session_id", &request.session_id)?;
        self.refresh_one(&request.session_id)?;
        let session = self
            .sessions
            .get(&request.session_id)
            .ok_or_else(|| LiveMediaError::new(ErrorCode::NotFound, "session not found"))?;
        if request.epoch != session.view.epoch {
            return Err(LiveMediaError::stale_epoch(
                request.epoch,
                session.view.epoch,
            ));
        }
        if session.view.state != "running" {
            return Err(LiveMediaError::unavailable(format!(
                "session {} is {}",
                request.session_id, session.view.state
            )));
        }
        Ok(Attachment {
            session_id: session.view.session_id.clone(),
            epoch: session.view.epoch,
            media_endpoint: session.view.media_endpoint.clone(),
            descriptor_json: session.view.descriptor_json.clone(),
            affinity: format!("{}:{}", session.view.session_id, session.view.epoch),
        })
    }

    pub fn stop(&mut self, request: EpochRequest) -> Result<SessionView, LiveMediaError> {
        slug("session_id", &request.session_id)?;
        self.refresh_one(&request.session_id)?;
        let lease_store = self.leases.clone();
        let session = self
            .sessions
            .get_mut(&request.session_id)
            .ok_or_else(|| LiveMediaError::new(ErrorCode::NotFound, "session not found"))?;
        if request.epoch != session.view.epoch {
            return Err(LiveMediaError::stale_epoch(
                request.epoch,
                session.view.epoch,
            ));
        }
        if let Some(mut process) = session.process.take() {
            let _ = process.stop();
        }
        if let (Some(store), Some(lease)) = (lease_store, session.lease.take()) {
            store.withdraw(&lease.service_id)?;
        }
        session.view.epoch = self.next_epoch;
        self.next_epoch = self.next_epoch.saturating_add(1);
        session.view.state = "stopped".into();
        session.view.lease_expires_at_unix_ms = 0;
        session.view.error = None;
        Ok(session.view.clone())
    }

    pub fn reconnect(&mut self, request: EpochRequest) -> Result<SessionView, LiveMediaError> {
        slug("session_id", &request.session_id)?;
        self.refresh_one(&request.session_id)?;
        let lease_store = self.leases.clone();
        let target = self.target.clone();
        let control_endpoint = self.config.control_endpoint.clone().unwrap_or_default();
        let node_id = self.config.node_id.clone();
        let name = self.config.name.clone();
        let kind = self.config.kind.clone();
        let session = self
            .sessions
            .get_mut(&request.session_id)
            .ok_or_else(|| LiveMediaError::new(ErrorCode::NotFound, "session not found"))?;
        if request.epoch != session.view.epoch {
            return Err(LiveMediaError::stale_epoch(
                request.epoch,
                session.view.epoch,
            ));
        }
        if let Some(mut process) = session.process.take() {
            let _ = process.stop();
        }
        if let (Some(store), Some(lease)) = (lease_store.clone(), session.lease.take()) {
            store.withdraw(&lease.service_id)?;
        }
        let mut process = self
            .backend
            .spawn(&session.source, &session.spec, &target)?;
        let epoch = self.next_epoch;
        self.next_epoch = self.next_epoch.saturating_add(1);
        let now = now_ms();
        let expires = now + 240_000;
        let mut descriptor: VideoStream = serde_json::from_str(&session.view.descriptor_json)
            .map_err(|error| {
                let _ = process.stop();
                LiveMediaError::new(ErrorCode::Invalid, format!("stored descriptor: {error}"))
            })?;
        descriptor.announced_at_unix_ms = now;
        descriptor.valid_until_unix_ms = expires;
        let descriptor_json = serde_json::to_string(&descriptor).map_err(|error| {
            let _ = process.stop();
            LiveMediaError::new(ErrorCode::Io, format!("encode media descriptor: {error}"))
        })?;
        session.view.epoch = epoch;
        session.view.descriptor_json = descriptor_json.clone();
        session.view.lease_expires_at_unix_ms = expires;
        session.view.state = "running".into();
        session.view.error = None;
        let lease = if control_endpoint.is_empty() {
            None
        } else {
            Some(Lease {
                service_id: service_id(&node_id, &name, &request.session_id),
                node_id,
                session_id: request.session_id.clone(),
                epoch,
                name,
                kind,
                stream_id: session.view.stream_id.clone(),
                source_id: session.view.source_id.clone(),
                control_endpoint,
                media_endpoint: session.view.media_endpoint.clone(),
                health: "running".into(),
                descriptor_json,
                observed_at_unix_ms: now,
                expires_at_unix_ms: expires,
            })
        };
        if let (Some(store), Some(lease)) = (lease_store, &lease)
            && let Err(error) = store.publish(lease)
        {
            let _ = process.stop();
            session.view.state = "failed".into();
            session.view.error = Some(error.message.clone());
            return Err(error);
        }
        session.process = Some(process);
        session.lease = lease;
        Ok(session.view.clone())
    }

    pub fn discover(&mut self, request: DiscoverRequest) -> Result<Discovery, LiveMediaError> {
        slug("name", &request.name)?;
        if let Some(session_id) = &request.session_id {
            slug("session_id", session_id)?;
        }
        self.refresh_all()?;
        let now = now_ms();
        let mut candidates = self
            .leases
            .as_ref()
            .map(|store| store.lookup(&request.name, &self.config.kind, now))
            .transpose()?
            .unwrap_or_default()
            .into_iter()
            .map(|lease| lease.to_view())
            .collect::<Vec<_>>();
        for session in self.sessions.values() {
            if session.view.state == "running"
                && request.name == self.config.name
                && !candidates
                    .iter()
                    .any(|candidate| candidate.session_id == session.view.session_id)
            {
                candidates.push(session.view.clone());
            }
        }
        if let Some(session_id) = &request.session_id {
            candidates.retain(|candidate| &candidate.session_id == session_id);
        }
        candidates.sort_by(|left, right| {
            left.session_id
                .cmp(&right.session_id)
                .then_with(|| right.epoch.cmp(&left.epoch))
                .then_with(|| left.node_id.cmp(&right.node_id))
        });
        let selected = candidates.first().cloned();
        Ok(Discovery {
            selected,
            candidates,
        })
    }

    pub fn health(&mut self, request: HealthRequest) -> Result<Vec<SessionView>, LiveMediaError> {
        self.refresh_all()?;
        match request.session_id {
            Some(session_id) => {
                slug("session_id", &session_id)?;
                self.sessions
                    .get(&session_id)
                    .map(|session| vec![session.view.clone()])
                    .ok_or_else(|| LiveMediaError::new(ErrorCode::NotFound, "session not found"))
            }
            None => Ok(self
                .sessions
                .values()
                .map(|session| session.view.clone())
                .collect()),
        }
    }

    pub fn poll_health(&mut self) -> Result<(), LiveMediaError> {
        self.refresh_all()
    }

    pub fn shutdown(&mut self) -> Result<(), LiveMediaError> {
        let ids = self.sessions.keys().cloned().collect::<Vec<_>>();
        for id in ids {
            let Some(epoch) = self.sessions.get(&id).map(|session| session.view.epoch) else {
                continue;
            };
            let _ = self.stop(EpochRequest {
                session_id: id,
                epoch,
            });
        }
        Ok(())
    }

    fn refresh_all(&mut self) -> Result<(), LiveMediaError> {
        let ids = self.sessions.keys().cloned().collect::<Vec<_>>();
        for id in ids {
            self.refresh_one(&id)?;
        }
        Ok(())
    }

    fn refresh_one(&mut self, id: &str) -> Result<(), LiveMediaError> {
        let lease_store = self.leases.clone();
        let Some(session) = self.sessions.get_mut(id) else {
            return Ok(());
        };
        if !matches!(session.view.state.as_str(), "running" | "degraded") {
            return Ok(());
        }
        let exited = match session.process.as_mut() {
            Some(process) => process.exited()?,
            None => Some(-1),
        };
        if let Some(code) = exited {
            if let Some(mut process) = session.process.take() {
                let _ = process.stop();
            }
            if let (Some(store), Some(lease)) = (lease_store, session.lease.take()) {
                store.withdraw(&lease.service_id)?;
            }
            session.view.state = "failed".into();
            session.view.error = Some(format!("media pipeline exited with status {code}"));
            session.view.lease_expires_at_unix_ms = 0;
        }
        Ok(())
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tempfile::tempdir;

    use super::*;
    use crate::discovery::FileLeaseStore;
    use crate::media::{MediaBackend, MediaProcess};

    #[derive(Default)]
    struct FakeState {
        alive: bool,
        exit_code: Option<i32>,
        spawns: u32,
    }

    struct FakeProcess(Arc<Mutex<FakeState>>);

    impl MediaProcess for FakeProcess {
        fn exited(&mut self) -> Result<Option<i32>, LiveMediaError> {
            let state = self.0.lock().unwrap();
            Ok((!state.alive).then_some(state.exit_code.unwrap_or(0)))
        }

        fn stop(&mut self) -> Result<(), LiveMediaError> {
            self.0.lock().unwrap().alive = false;
            Ok(())
        }
    }

    struct FakeBackend(Arc<Mutex<FakeState>>);

    impl MediaBackend for FakeBackend {
        fn spawn(
            &self,
            _source: &MediaSource,
            _spec: &MediaSpec,
            _target: &MediaTarget,
        ) -> Result<Box<dyn MediaProcess>, LiveMediaError> {
            let mut state = self.0.lock().unwrap();
            state.alive = true;
            state.exit_code = None;
            state.spawns += 1;
            Ok(Box::new(FakeProcess(self.0.clone())))
        }
    }

    fn config(dir: &std::path::Path) -> ManagerConfig {
        ManagerConfig {
            node_id: "node-a".into(),
            name: "live".into(),
            kind: "live-media".into(),
            media_target: "127.0.0.1:5603".into(),
            advertised_media_endpoint: None,
            control_endpoint: Some("tcp://127.0.0.1:18795".into()),
            control_listen: None,
            discovery_file: Some(dir.join("application-services.json")),
            gst_launch: "/bin/true".into(),
            sources: BTreeMap::from([("synthetic".into(), "synthetic".into())]),
        }
    }

    fn request() -> StartRequest {
        StartRequest {
            stream_id: "game".into(),
            source_id: "synthetic".into(),
            display_name: "Capture".into(),
            zone: "arcade".into(),
            width: 1280,
            height: 720,
            fps: 30,
            bitrate_kbps: 6000,
            ttl_secs: 60,
        }
    }

    fn manager(dir: &std::path::Path) -> (LiveMedia, Arc<Mutex<FakeState>>) {
        let state = Arc::new(Mutex::new(FakeState::default()));
        let leases = Arc::new(FileLeaseStore::new(dir.join("application-services.json")));
        let manager = LiveMedia::with_backend(
            config(dir),
            Arc::new(FakeBackend(state.clone())),
            Some(leases),
        )
        .unwrap();
        (manager, state)
    }

    #[test]
    fn start_publishes_lease_and_attach_is_epoch_fenced() {
        let dir = tempdir().unwrap();
        let (mut manager, _) = manager(dir.path());
        let view = manager.start(request()).unwrap();
        assert_eq!(view.epoch, 1);
        assert_eq!(view.state, "running");
        assert!(!view.descriptor_json.contains("media.video_stream.v1"));
        assert!(view.descriptor_json.contains("udp://127.0.0.1:5603"));
        let attachment = manager
            .attach(EpochRequest {
                session_id: "game".into(),
                epoch: 1,
            })
            .unwrap();
        assert_eq!(attachment.affinity, "game:1");
        let stale = manager.attach(EpochRequest {
            session_id: "game".into(),
            epoch: 0,
        });
        assert_eq!(stale.unwrap_err().code, ErrorCode::StaleEpoch);
        manager
            .stop(EpochRequest {
                session_id: "game".into(),
                epoch: 1,
            })
            .unwrap();
        assert_eq!(
            manager.health(HealthRequest { session_id: None }).unwrap()[0].state,
            "stopped"
        );
    }

    #[test]
    fn pipeline_exit_withdraws_health_and_reconnect_bumps_epoch() {
        let dir = tempdir().unwrap();
        let (mut manager, state) = manager(dir.path());
        let view = manager.start(request()).unwrap();
        assert_eq!(view.epoch, 1);
        {
            let mut state = state.lock().unwrap();
            state.alive = false;
            state.exit_code = Some(3);
        }
        manager.poll_health().unwrap();
        let failed = manager
            .status(StatusRequest {
                session_id: "game".into(),
            })
            .unwrap();
        assert_eq!(failed.state, "failed");
        assert_eq!(failed.epoch, 1);
        let store = FileLeaseStore::new(dir.path().join("application-services.json"));
        assert!(
            store
                .lookup("live", "live-media", now_ms())
                .unwrap()
                .is_empty()
        );
        let reconnected = manager
            .reconnect(EpochRequest {
                session_id: "game".into(),
                epoch: 1,
            })
            .unwrap();
        assert_eq!(reconnected.epoch, 2);
        assert_eq!(reconnected.state, "running");
        assert_eq!(state.lock().unwrap().spawns, 2);
        assert_eq!(
            store.lookup("live", "live-media", now_ms()).unwrap().len(),
            1
        );
    }

    #[test]
    fn discovery_selects_a_session_not_a_packet_path() {
        let dir = tempdir().unwrap();
        let (mut manager, _) = manager(dir.path());
        manager.start(request()).unwrap();
        let discovery = manager
            .discover(DiscoverRequest {
                name: "live".into(),
                session_id: Some("game".into()),
            })
            .unwrap();
        let selected = discovery.selected.unwrap();
        assert_eq!(selected.session_id, "game");
        assert_eq!(selected.epoch, 1);
        assert_eq!(discovery.candidates.len(), 1);
    }

    #[test]
    fn source_and_duplicate_requests_fail_typed() {
        let dir = tempdir().unwrap();
        let (mut manager, _) = manager(dir.path());
        manager.start(request()).unwrap();
        assert_eq!(
            manager.start(request()).unwrap_err().code,
            ErrorCode::Conflict
        );
        let mut denied = request();
        denied.stream_id = "other".into();
        denied.source_id = "camera".into();
        assert_eq!(manager.start(denied).unwrap_err().code, ErrorCode::Denied);
    }
}
