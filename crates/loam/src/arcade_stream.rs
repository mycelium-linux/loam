//! Minimal browser streaming edge for the Arcade test-pattern fixture.
//!
//! This reuses Loam's existing host model — one private web route issues a
//! bounded session grant, the host owns process and credential authority, and
//! the browser gets only platform bindings. The edge runs WebTransport over
//! HTTP/3 (QUIC) and carries:
//!
//! * an H.264 NVENC-generated moving test pattern from FFmpeg, framed as AVCC
//!   access units for WebCodecs;
//! * Opus audio from the existing `loam_media::codec::OpusEncoder` over QUIC
//!   datagrams;
//! * client ping/pong and scoped input datagrams. Input is accepted only for
//!   the `test-pattern` scope, is never injected into host input, and is
//!   released when the session closes.
//!
//! There is no second stream registry: session grants and status live in this
//! hub, next to the Loam web surface that issues them.

use std::{
    collections::HashMap,
    fs::File,
    io::Read as _,
    net::SocketAddr,
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use wtransport::endpoint::IncomingSession;
use wtransport::{Connection, Endpoint, Identity, ServerConfig, VarInt};

const DESCRIPTOR_SCHEMA: &str = "fungos.arcade.stream_session.v1";
const STATUS_SCHEMA: &str = "fungos.arcade.stream_status.v1";
const TEST_PATTERN_SCOPE: &str = "test-pattern";
const INPUT_PROFILE: &str = "scoped-gamepad-release";
const SESSION_TTL_MS: u64 = 120_000;
const MAX_SESSION_MS: u64 = 60_000;
const VIDEO_WIDTH: u32 = 640;
const VIDEO_HEIGHT: u32 = 360;
const VIDEO_FPS: u32 = 30;
const VIDEO_BITRATE_KBPS: u32 = 1500;
const AUDIO_SAMPLE_RATE: u32 = 48_000;
const AUDIO_CHANNELS: u16 = 2;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn random_hex(bytes: usize) -> Result<String> {
    let mut buffer = vec![0u8; bytes];
    let mut file = File::open("/dev/urandom").context("open /dev/urandom")?;
    file.read_exact(&mut buffer).context("read /dev/urandom")?;
    Ok(buffer.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn query_token(path: &str) -> Option<String> {
    let (_, query) = path.split_once('?')?;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "session" && !value.is_empty() {
            return Some(value.to_owned());
        }
    }
    None
}

fn query_named<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == name && !value.is_empty() {
            return Some(value);
        }
    }
    None
}

fn parse_authority_host(url: &str) -> String {
    let without_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let authority = without_scheme.split('/').next().unwrap_or(without_scheme);
    if authority.starts_with('[') {
        return authority
            .trim_start_matches('[')
            .split(']')
            .next()
            .unwrap_or("localhost")
            .to_owned();
    }
    authority
        .split(':')
        .next()
        .unwrap_or("localhost")
        .to_owned()
}

#[derive(Debug, Clone)]
struct Grant {
    session_id: String,
    scope: String,
    input_profile: String,
    created_at_ms: u64,
    expires_at_ms: u64,
    max_duration_ms: u64,
    allow_input: bool,
    used: bool,
}

#[derive(Debug)]
struct SessionStats {
    session_id: String,
    scope: String,
    input_profile: String,
    state: String,
    fixture: bool,
    created_at_ms: u64,
    started_at_ms: Option<u64>,
    ended_at_ms: Option<u64>,
    frames_sent: u64,
    keyframes_sent: u64,
    bytes_sent: u64,
    audio_packets_sent: u64,
    input_datagrams: u64,
    input_accepted: u64,
    input_rejected: u64,
    input_released: bool,
    input_release_events: u64,
    input_active: bool,
    last_input_source: Option<String>,
}

impl SessionStats {
    fn new(grant: &Grant) -> Self {
        Self {
            session_id: grant.session_id.clone(),
            scope: grant.scope.clone(),
            input_profile: grant.input_profile.clone(),
            state: "issued".into(),
            fixture: true,
            created_at_ms: grant.created_at_ms,
            started_at_ms: None,
            ended_at_ms: None,
            frames_sent: 0,
            keyframes_sent: 0,
            bytes_sent: 0,
            audio_packets_sent: 0,
            input_datagrams: 0,
            input_accepted: 0,
            input_rejected: 0,
            input_released: false,
            input_release_events: 0,
            input_active: false,
            last_input_source: None,
        }
    }

    fn json(&self, denied_attempts: u64) -> Value {
        json!({
            "schema": STATUS_SCHEMA,
            "session_id": self.session_id,
            "scope": self.scope,
            "fixture": self.fixture,
            "state": self.state,
            "created_at_ms": self.created_at_ms,
            "started_at_ms": self.started_at_ms,
            "ended_at_ms": self.ended_at_ms,
            "transport": "webtransport-h3",
            "video": {
                "codec": "h264",
                "source": "ffmpeg-testsrc2-nvenc",
                "width": VIDEO_WIDTH,
                "height": VIDEO_HEIGHT,
                "fps": VIDEO_FPS,
                "frames_sent": self.frames_sent,
                "keyframes_sent": self.keyframes_sent,
                "bytes_sent": self.bytes_sent,
            },
            "audio": {
                "codec": "opus",
                "source": "loam-media-opus-test-tone",
                "sample_rate": AUDIO_SAMPLE_RATE,
                "channels": AUDIO_CHANNELS,
                "packets_sent": self.audio_packets_sent,
            },
            "input": {
                "profile": self.input_profile,
                "allow_input": self.scope == TEST_PATTERN_SCOPE,
                "datagrams": self.input_datagrams,
                "accepted": self.input_accepted,
                "rejected": self.input_rejected,
                "active": self.input_active,
                "released": self.input_released,
                "release_events": self.input_release_events,
                "last_source": self.last_input_source,
                "host_input_injected": false,
            },
            "session_acl": {
                "scope": self.scope,
                "allow_launch": false,
                "allow_filesystem": false,
                "allow_credentials": false,
                "input_profile": self.input_profile,
            },
            "denied_attempts": denied_attempts,
            "host_paths_exposed": false,
        })
    }
}

#[derive(Debug)]
pub struct ArcadeStreamHub {
    listen: SocketAddr,
    public_url: String,
    cert_hash: Vec<u8>,
    ffmpeg: PathBuf,
    identity: Mutex<Option<Identity>>,
    grants: Mutex<HashMap<String, Grant>>,
    stats: Mutex<HashMap<String, Arc<Mutex<SessionStats>>>>,
    denied_attempts: AtomicU64,
}

impl ArcadeStreamHub {
    pub fn new(listen: &str, public_url: &str, ffmpeg: PathBuf) -> Result<Arc<Self>> {
        let listen: SocketAddr = listen
            .parse()
            .with_context(|| format!("parse WebTransport listen address {listen:?}"))?;
        if listen.port() == 0 {
            bail!("WebTransport listen address must use a concrete UDP port");
        }
        let host = parse_authority_host(public_url);
        let mut sans = vec![
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
            listen.ip().to_string(),
            host,
        ];
        sans.sort();
        sans.dedup();
        let identity = Identity::self_signed(&sans)
            .map_err(|error| anyhow!("self-signed WebTransport identity: {error:?}"))?;
        let cert_hash = identity.certificate_chain().as_slice()[0]
            .hash()
            .as_ref()
            .to_vec();
        Ok(Arc::new(Self {
            listen,
            public_url: public_url.to_owned(),
            cert_hash,
            ffmpeg,
            identity: Mutex::new(Some(identity)),
            grants: Mutex::new(HashMap::new()),
            stats: Mutex::new(HashMap::new()),
            denied_attempts: AtomicU64::new(0),
        }))
    }

    pub fn start(self: &Arc<Self>) -> Result<()> {
        let identity = self
            .identity
            .lock()
            .map_err(|_| anyhow!("WebTransport identity lock poisoned"))?
            .take()
            .ok_or_else(|| anyhow!("WebTransport edge already started"))?;
        let hub = Arc::clone(self);
        std::thread::Builder::new()
            .name("loamd-arcade-wt".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        eprintln!("loamd: arcade WebTransport runtime: {error}");
                        return;
                    }
                };
                if let Err(error) = runtime.block_on(serve_endpoint(hub, identity)) {
                    eprintln!("loamd: arcade WebTransport edge: {error:#}");
                }
            })
            .context("spawn arcade WebTransport thread")?;
        Ok(())
    }

    pub fn issue_session(&self, scope: &str) -> Result<Value, String> {
        if scope != TEST_PATTERN_SCOPE {
            return Err("unsupported streaming scope".into());
        }
        let now = now_ms();
        let mut grants = self.grants.lock().map_err(|_| "session lock poisoned")?;
        grants.retain(|_, grant| !grant.used && grant.expires_at_ms > now);
        let token = random_hex(32).map_err(|error| error.to_string())?;
        let session_id = random_hex(16).map_err(|error| error.to_string())?;
        let grant = Grant {
            session_id: session_id.clone(),
            scope: scope.to_owned(),
            input_profile: INPUT_PROFILE.into(),
            created_at_ms: now,
            expires_at_ms: now + SESSION_TTL_MS,
            max_duration_ms: MAX_SESSION_MS,
            allow_input: true,
            used: false,
        };
        let stats = Arc::new(Mutex::new(SessionStats::new(&grant)));
        self.stats
            .lock()
            .map_err(|_| "stats lock poisoned")?
            .insert(session_id.clone(), stats);
        grants.insert(token.clone(), grant);
        // Bound stale status records without making history part of a registry.
        let mut stats = self.stats.lock().map_err(|_| "stats lock poisoned")?;
        if stats.len() > 64
            && let Some(oldest) = stats
                .iter()
                .filter(|(id, _)| *id != &session_id)
                .min_by_key(|(_, stats)| {
                    stats
                        .lock()
                        .ok()
                        .map(|stats| stats.created_at_ms)
                        .unwrap_or(0)
                })
                .map(|(id, _)| id.clone())
        {
            stats.remove(&oldest);
        }
        let separator = if self.public_url.contains('?') {
            '&'
        } else {
            '?'
        };
        Ok(json!({
            "schema": DESCRIPTOR_SCHEMA,
            "session_id": session_id,
            "scope": scope,
            "fixture": true,
            "transport": "webtransport-h3",
            "url": format!("{}{}session={}", self.public_url, separator, token),
            "server_certificate_sha256_hex": hex_bytes(&self.cert_hash),
            "expires_at_ms": now + SESSION_TTL_MS,
            "max_duration_ms": MAX_SESSION_MS,
            "video": {
                "codec": "h264",
                "source": "testsrc2-nvenc",
                "width": VIDEO_WIDTH,
                "height": VIDEO_HEIGHT,
                "fps": VIDEO_FPS,
                "bitrate_kbps": VIDEO_BITRATE_KBPS,
            },
            "audio": {
                "codec": "opus",
                "sample_rate": AUDIO_SAMPLE_RATE,
                "channels": AUDIO_CHANNELS,
            },
            "input": {
                "profile": INPUT_PROFILE,
                "datagram": true,
                "host_input_injected": false,
                "release_on_disconnect": true,
            },
            "acl": {
                "scope": scope,
                "allow_input": true,
                "input_profile": INPUT_PROFILE,
                "allow_launch": false,
                "allow_filesystem": false,
                "allow_credentials": false,
            },
        }))
    }

    pub fn status(&self, session_id: &str) -> Option<Value> {
        let stats = self.stats.lock().ok()?.get(session_id).cloned()?;
        let stats = stats.lock().ok()?;
        Some(stats.json(self.denied_attempts.load(Ordering::Relaxed)))
    }

    pub fn denied_attempts(&self) -> u64 {
        self.denied_attempts.load(Ordering::Relaxed)
    }

    fn accept_token(&self, token: &str) -> Result<(Grant, Arc<Mutex<SessionStats>>), String> {
        let now = now_ms();
        let mut grants = self.grants.lock().map_err(|_| "session lock poisoned")?;
        let grant = grants
            .get_mut(token)
            .ok_or_else(|| "unknown-session".to_owned())?;
        if grant.used {
            return Err("session-already-used".into());
        }
        if now >= grant.expires_at_ms {
            return Err("session-expired".into());
        }
        grant.used = true;
        let grant = grant.clone();
        let stats = self
            .stats
            .lock()
            .map_err(|_| "stats lock poisoned")?
            .get(&grant.session_id)
            .cloned()
            .ok_or_else(|| "session-stats-missing".to_owned())?;
        if let Ok(mut stats) = stats.lock() {
            stats.state = "running".into();
            stats.started_at_ms = Some(now);
        }
        Ok((grant, stats))
    }

    fn finish_session(&self, session_id: &str) {
        let stats = self
            .stats
            .lock()
            .ok()
            .and_then(|stats| stats.get(session_id).cloned());
        if let Some(stats) = stats
            && let Ok(mut stats) = stats.lock()
        {
            stats.state = "stopped".into();
            stats.ended_at_ms = Some(now_ms());
            if !stats.input_released {
                stats.input_released = true;
                stats.input_release_events += 1;
                stats.input_active = false;
            }
        }
    }
}

async fn serve_endpoint(hub: Arc<ArcadeStreamHub>, identity: Identity) -> Result<()> {
    let config = ServerConfig::builder()
        .with_bind_address(hub.listen)
        .with_identity(identity)
        .keep_alive_interval(Some(Duration::from_secs(3)))
        .build();
    let endpoint = Endpoint::server(config)?;
    eprintln!(
        "loamd: arcade WebTransport edge listening on UDP {} (url {})",
        hub.listen, hub.public_url
    );
    loop {
        let incoming = endpoint.accept().await;
        let hub = Arc::clone(&hub);
        tokio::spawn(async move {
            if let Err(error) = handle_incoming(hub, incoming).await {
                eprintln!("loamd: arcade stream session ended: {error:#}");
            }
        });
    }
}

async fn handle_incoming(hub: Arc<ArcadeStreamHub>, incoming: IncomingSession) -> Result<()> {
    let request = incoming.await?;
    let path = request.path().to_owned();
    if !path.starts_with("/wt") {
        request.not_found().await;
        return Ok(());
    }
    let token = query_token(&path).unwrap_or_default();
    let (grant, stats) = match hub.accept_token(&token) {
        Ok(accepted) => accepted,
        Err(reason) => {
            hub.denied_attempts.fetch_add(1, Ordering::Relaxed);
            eprintln!("loamd: arcade WebTransport session denied: {reason}");
            request.forbidden().await;
            return Ok(());
        }
    };
    let connection = Arc::new(request.accept().await?);
    let max_ms = grant.max_duration_ms;
    let mut video = tokio::spawn(video_task(
        Arc::clone(&connection),
        Arc::clone(&hub),
        grant.clone(),
        Arc::clone(&stats),
    ));
    let audio = tokio::spawn(audio_task(Arc::clone(&connection), Arc::clone(&stats)));
    let datagrams = tokio::spawn(datagram_task(
        Arc::clone(&connection),
        grant.clone(),
        Arc::clone(&stats),
    ));
    let duration = tokio::time::sleep(Duration::from_millis(max_ms));
    tokio::pin!(duration);
    let closed = connection.closed();
    tokio::pin!(closed);
    tokio::select! {
        _ = &mut duration => {},
        _ = &mut closed => {},
        _ = &mut video => {},
    }
    connection.close(VarInt::from_u32(0), b"session-complete");
    audio.abort();
    datagrams.abort();
    if !video.is_finished() {
        video.abort();
    }
    hub.finish_session(&grant.session_id);
    Ok(())
}

// ---- H.264 framing -------------------------------------------------------

struct AccessUnit {
    seq: u64,
    pts_us: u64,
    key: bool,
    avcc: Vec<u8>,
}

struct H264Framer {
    buffer: Vec<u8>,
    current: Vec<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    next_seq: u64,
    fps: u32,
}

impl H264Framer {
    fn new(fps: u32) -> Self {
        Self {
            buffer: Vec::new(),
            current: Vec::new(),
            sps: None,
            pps: None,
            next_seq: 0,
            fps: fps.max(1),
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) -> Vec<AccessUnit> {
        self.buffer.extend_from_slice(bytes);
        let mut out = Vec::new();
        loop {
            let Some((start, sc_len)) = find_start_code(&self.buffer, 0) else {
                // Keep only a small tail that might contain the start of a code.
                if self.buffer.len() > 4 {
                    let keep = self.buffer.len().saturating_sub(3);
                    self.buffer.drain(..keep);
                }
                break;
            };
            if start > 0 {
                self.buffer.drain(..start);
            }
            let Some((next, _)) = find_start_code(&self.buffer, sc_len) else {
                break;
            };
            let nal = self.buffer[sc_len..next].to_vec();
            self.buffer.drain(..next);
            self.process_nal(nal, &mut out);
        }
        out
    }

    fn finish(&mut self) -> Vec<AccessUnit> {
        let mut out = Vec::new();
        if let Some((start, sc_len)) = find_start_code(&self.buffer, 0) {
            let nal = self.buffer[start + sc_len..].to_vec();
            self.process_nal(nal, &mut out);
        }
        self.buffer.clear();
        if let Some(unit) = self.flush() {
            out.push(unit);
        }
        out
    }

    fn process_nal(&mut self, nal: Vec<u8>, out: &mut Vec<AccessUnit>) {
        let Some(&header) = nal.first() else { return };
        match header & 0x1f {
            7 => self.sps = Some(nal),
            8 => self.pps = Some(nal),
            9 => {
                if !self.current.is_empty()
                    && let Some(unit) = self.flush()
                {
                    out.push(unit);
                }
            }
            1 | 5 | 6 => self.current.push(nal),
            _ => {}
        }
    }

    fn flush(&mut self) -> Option<AccessUnit> {
        let current = std::mem::take(&mut self.current);
        if current.is_empty() {
            return None;
        }
        let mut has_slice = false;
        let mut key = false;
        let mut avcc = Vec::new();
        for nal in current {
            let Some(&header) = nal.first() else { continue };
            let kind = header & 0x1f;
            if kind == 1 || kind == 5 {
                has_slice = true;
                if kind == 5 {
                    key = true;
                }
            }
            if kind == 1 || kind == 5 || kind == 6 {
                let len = u32::try_from(nal.len()).ok()?;
                avcc.extend_from_slice(&len.to_be_bytes());
                avcc.extend_from_slice(&nal);
            }
        }
        if !has_slice {
            return None;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        let pts_us = seq.saturating_mul(1_000_000) / u64::from(self.fps);
        Some(AccessUnit {
            seq,
            pts_us,
            key,
            avcc,
        })
    }

    fn avcc_description(&self) -> Option<Vec<u8>> {
        let sps = self.sps.as_ref()?;
        let pps = self.pps.as_ref()?;
        if sps.len() < 4
            || pps.is_empty()
            || sps.len() > u16::MAX as usize
            || pps.len() > u16::MAX as usize
        {
            return None;
        }
        let mut out = Vec::new();
        out.push(1);
        out.extend_from_slice(&sps[1..4]);
        out.push(0xff); // 4-byte NAL length prefixes
        out.push(0xe1); // one SPS
        out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        out.extend_from_slice(sps);
        out.push(1); // one PPS
        out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        out.extend_from_slice(pps);
        Some(out)
    }

    fn codec_string(&self) -> Option<String> {
        let sps = self.sps.as_ref()?;
        if sps.len() < 4 {
            return None;
        }
        Some(format!("avc1.{:02x}{:02x}{:02x}", sps[1], sps[2], sps[3]))
    }
}

fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                return Some((i, 3));
            }
            if data[i + 2] == 0 && i + 3 < data.len() && data[i + 3] == 1 {
                return Some((i, 4));
            }
        }
        i += 1;
    }
    None
}

fn framed_message(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(kind);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

async fn video_task(
    connection: Arc<Connection>,
    hub: Arc<ArcadeStreamHub>,
    grant: Grant,
    stats: Arc<Mutex<SessionStats>>,
) -> Result<()> {
    let mut child = tokio::process::Command::new(&hub.ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-re",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=size={VIDEO_WIDTH}x{VIDEO_HEIGHT}:rate={VIDEO_FPS}"),
            "-an",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p1",
            "-tune",
            "ll",
            "-zerolatency",
            "1",
            "-rc-lookahead",
            "0",
            "-bf",
            "0",
            "-g",
            "30",
            "-b:v",
            &format!("{VIDEO_BITRATE_KBPS}k"),
            "-profile:v",
            "baseline",
            "-f",
            "h264",
            "-bsf:v",
            "h264_metadata=aud=insert",
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ffmpeg NVENC test pattern")?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("ffmpeg stdout unavailable"))?;
    let mut send = connection.open_uni().await?.await?;
    let mut framer = H264Framer::new(VIDEO_FPS);
    let mut config_sent = false;
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        let read = stdout.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        let units = framer.push_bytes(&chunk[..read]);
        for unit in units {
            if !config_sent {
                let description = framer
                    .avcc_description()
                    .ok_or_else(|| anyhow!("NVENC output has no SPS/PPS"))?;
                let codec = framer
                    .codec_string()
                    .ok_or_else(|| anyhow!("NVENC output has no SPS"))?;
                let config = json!({
                    "type": "config",
                    "session_id": grant.session_id,
                    "scope": grant.scope,
                    "fixture": true,
                    "video": {
                        "codec": codec,
                        "description": base64::engine::general_purpose::STANDARD.encode(description),
                        "width": VIDEO_WIDTH,
                        "height": VIDEO_HEIGHT,
                        "fps": VIDEO_FPS,
                    },
                    "audio": {
                        "codec": "opus",
                        "sample_rate": AUDIO_SAMPLE_RATE,
                        "channels": AUDIO_CHANNELS,
                    },
                });
                let bytes = serde_json::to_vec(&config)?;
                send.write_all(&framed_message(1, &bytes)).await?;
                config_sent = true;
            }
            let mut payload = Vec::with_capacity(32 + unit.avcc.len());
            payload.extend_from_slice(&unit.seq.to_be_bytes());
            payload.extend_from_slice(&unit.pts_us.to_be_bytes());
            payload.extend_from_slice(&now_ms().to_be_bytes());
            payload.extend_from_slice(&(if unit.key { 1u32 } else { 0u32 }).to_be_bytes());
            payload.extend_from_slice(&(unit.avcc.len() as u32).to_be_bytes());
            payload.extend_from_slice(&unit.avcc);
            send.write_all(&framed_message(2, &payload)).await?;
            if let Ok(mut stats) = stats.lock() {
                stats.frames_sent += 1;
                if unit.key {
                    stats.keyframes_sent += 1;
                }
                stats.bytes_sent += payload.len() as u64;
            }
        }
    }
    // Flush any final NAL after EOF.
    for unit in framer.finish() {
        let mut payload = Vec::with_capacity(32 + unit.avcc.len());
        payload.extend_from_slice(&unit.seq.to_be_bytes());
        payload.extend_from_slice(&unit.pts_us.to_be_bytes());
        payload.extend_from_slice(&now_ms().to_be_bytes());
        payload.extend_from_slice(&(if unit.key { 1u32 } else { 0u32 }).to_be_bytes());
        payload.extend_from_slice(&(unit.avcc.len() as u32).to_be_bytes());
        payload.extend_from_slice(&unit.avcc);
        send.write_all(&framed_message(2, &payload)).await?;
        if let Ok(mut stats) = stats.lock() {
            stats.frames_sent += 1;
            if unit.key {
                stats.keyframes_sent += 1;
            }
            stats.bytes_sent += payload.len() as u64;
        }
    }
    let _ = child.wait().await;
    Ok(())
}

async fn audio_task(connection: Arc<Connection>, stats: Arc<Mutex<SessionStats>>) -> Result<()> {
    use loam_media::codec::OpusEncoder;
    let encoder = OpusEncoder::new(AUDIO_SAMPLE_RATE as i32, AUDIO_CHANNELS)
        .map_err(|error| anyhow!("open Opus encoder: {error}"))?;
    let mut interval = tokio::time::interval(Duration::from_millis(20));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut seq: u64 = 0;
    let mut phase: f64 = 0.0;
    loop {
        interval.tick().await;
        if seq >= MAX_SESSION_MS / 20 {
            break;
        }
        let frequency = 440.0 + 55.0 * ((seq / 50) % 4) as f64;
        let step = std::f64::consts::TAU * frequency / AUDIO_SAMPLE_RATE as f64;
        let mut pcm = Vec::with_capacity((AUDIO_SAMPLE_RATE as usize / 50) * 2);
        for _ in 0..(AUDIO_SAMPLE_RATE / 50) {
            phase += step;
            if phase >= std::f64::consts::TAU {
                phase -= std::f64::consts::TAU;
            }
            let sample = (phase.sin() * 3000.0) as i16;
            pcm.push(sample);
            pcm.push(sample);
        }
        let packet = encoder
            .encode(&pcm)
            .map_err(|error| anyhow!("encode Opus tone: {error}"))?;
        let pts_us = seq.saturating_mul(20_000);
        let mut datagram = Vec::with_capacity(17 + packet.len());
        datagram.push(2); // audio Opus packet
        datagram.extend_from_slice(&seq.to_be_bytes());
        datagram.extend_from_slice(&pts_us.to_be_bytes());
        datagram.extend_from_slice(&packet);
        if connection.send_datagram(datagram).is_err() {
            break;
        }
        if let Ok(mut stats) = stats.lock() {
            stats.audio_packets_sent += 1;
        }
        seq += 1;
    }
    Ok(())
}

async fn datagram_task(connection: Arc<Connection>, grant: Grant, stats: Arc<Mutex<SessionStats>>) {
    loop {
        let datagram = match connection.receive_datagram().await {
            Ok(datagram) => datagram,
            Err(_) => break,
        };
        let payload = datagram.payload();
        let bytes = &payload[..];
        if bytes.starts_with(b"ping ") {
            let _ = connection.send_datagram(payload);
            continue;
        }
        if !bytes.starts_with(b"{") {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
            continue;
        };
        let request_type = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if request_type != "input" && request_type != "input_release" {
            continue;
        }
        let Ok(mut stats) = stats.lock() else {
            continue;
        };
        stats.input_datagrams += 1;
        if grant.allow_input && grant.scope == TEST_PATTERN_SCOPE {
            stats.input_accepted += 1;
            if request_type == "input_release" {
                stats.input_active = false;
                stats.input_released = true;
                stats.input_release_events += 1;
            } else {
                stats.input_active = true;
                stats.input_released = false;
                stats.last_input_source = value
                    .get("source")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
            }
        } else {
            stats.input_rejected += 1;
        }
    }
}

/// Read only safe stream status from the host web surface.
pub fn status_query_value(query: &str) -> Option<String> {
    query_named(query, "session").map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nal(payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0, 0, 0, 1];
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn framer_emits_avcc_access_units_and_avcc_description() {
        let sps = [0x67, 0x42, 0xc0, 0x1e, 0xaa];
        let pps = [0x68, 0xce, 0x3c, 0x80];
        let idr = [0x65, 0x88, 0x84, 0x00, 0x01];
        let pframe = [0x41, 0x9a, 0x22, 0x33];
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&nal(&sps));
        bytes.extend_from_slice(&nal(&pps));
        bytes.extend_from_slice(&nal(&idr));
        bytes.extend_from_slice(&nal(&[0x09, 0xf0])); // AUD ends the first access unit
        bytes.extend_from_slice(&nal(&pframe));
        bytes.extend_from_slice(&nal(&[0x09, 0xf0]));
        let mut framer = H264Framer::new(30);
        let mut units = framer.push_bytes(&bytes);
        units.extend(framer.finish());
        assert_eq!(units.len(), 2);
        assert!(units[0].key);
        assert!(!units[1].key);
        assert_eq!(units[0].seq, 0);
        assert_eq!(units[1].seq, 1);
        assert_eq!(units[0].pts_us, 0);
        assert_eq!(units[1].pts_us, 33_333);
        assert_eq!(&units[0].avcc[..4], &(idr.len() as u32).to_be_bytes());
        assert_eq!(framer.codec_string().as_deref(), Some("avc1.42c01e"));
        let description = framer.avcc_description().expect("avcc");
        assert_eq!(description[0], 1);
        assert_eq!(&description[1..4], &sps[1..4]);
        assert_eq!(&description[6..8], &(sps.len() as u16).to_be_bytes());
        assert!(description.len() > 10);
    }

    #[test]
    fn start_code_finder_handles_three_and_four_byte_codes() {
        let data = [0, 0, 1, 0x67, 0, 0, 0, 0, 0, 1, 0x68];
        assert_eq!(find_start_code(&data, 0), Some((0, 3)));
        assert_eq!(find_start_code(&data, 3), Some((6, 4)));
        assert_eq!(
            find_start_code(&data, 3).map(|(start, _)| data[start + 4]),
            Some(0x68)
        );
    }

    #[test]
    fn status_query_only_extracts_session_id() {
        assert_eq!(
            status_query_value("session=abc123&other=1").as_deref(),
            Some("abc123")
        );
        assert_eq!(status_query_value("other=1"), None);
        assert_eq!(
            parse_authority_host("https://arcade.myc/wt").as_str(),
            "arcade.myc"
        );
        assert_eq!(parse_authority_host("https://[::1]:443/wt").as_str(), "::1");
    }
}
