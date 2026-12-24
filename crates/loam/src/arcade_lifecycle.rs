//! Canonical Soil/Loam managed Arcade session lifecycle.
//!
//! The host owns one bounded session per title: idempotent Play, a verified
//! process/prefix ownership token, readiness/first-frame timeout, explicit
//! detach/reconnect vs quit semantics, graceful scoped cleanup with verified
//! exit, live Sunshine catalog reconciliation, and a reservation held until
//! exit is actually verified. Runtime plans and process identifiers stay on
//! the host; web projections expose only safe state and actionable failures.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::Read as _,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const SCHEMA: &str = "fungos.arcade.lifecycle.v1";
const SESSION_SCHEMA: &str = "fungos.arcade.managed_session.v1";
const STATE_SCHEMA: &str = "fungos.arcade.lifecycle.state.v2";
const LEGACY_STATE_SCHEMA: &str = "fungos.arcade.lifecycle.state.v1";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn random_hex(bytes: usize) -> Result<String> {
    let mut buffer = vec![0u8; bytes];
    let mut file = fs::File::open("/dev/urandom").context("open /dev/urandom")?;
    file.read_exact(&mut buffer).context("read /dev/urandom")?;
    Ok(buffer.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn safe_text(value: &str, limit: usize) -> String {
    value
        .chars()
        .filter(|ch| *ch >= ' ' && *ch != '\x7f')
        .take(limit)
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChildExit {
    Code(i32),
    Signal(i32),
    Unknown,
}

fn child_exit_from_status(status: std::process::ExitStatus) -> ChildExit {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(code) = status.code() {
            return ChildExit::Code(code);
        }
        if let Some(signal) = status.signal() {
            return ChildExit::Signal(signal);
        }
        ChildExit::Unknown
    }
    #[cfg(not(unix))]
    {
        status
            .code()
            .map(ChildExit::Code)
            .unwrap_or(ChildExit::Unknown)
    }
}

#[cfg(target_os = "linux")]
fn process_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let Ok(text) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    // Zombie processes have not exited from the kernel's perspective yet, but
    // they own no runtime/prefix resources and must not hold a reservation.
    !text
        .rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .is_some_and(|state| state == "Z")
}

#[cfg(not(target_os = "linux"))]
fn process_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let result = unsafe { libc::kill(pid, 0) };
    if result != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
        return false;
    }
    let output = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output();
    match output {
        Ok(output) if output.status.success() => {
            let state = String::from_utf8_lossy(&output.stdout);
            !state.trim().starts_with('Z')
        }
        _ => false,
    }
}

#[cfg(target_os = "linux")]
fn process_start_ticks(pid: i32) -> Option<String> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = text.rfind(')')?;
    let rest = text.get(close + 1..)?.trim_start();
    rest.split_whitespace().nth(19).map(ToOwned::to_owned)
}

#[cfg(not(target_os = "linux"))]
fn process_start_ticks(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let output = Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

#[cfg(target_os = "linux")]
fn group_alive(pgid: i32) -> bool {
    if pgid <= 0 {
        return false;
    }
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(text) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some((_, rest)) = text.rsplit_once(')') else {
            continue;
        };
        let fields: Vec<&str> = rest.split_whitespace().collect();
        let Some(state) = fields.first() else {
            continue;
        };
        let Some(pgrp) = fields.get(2).and_then(|value| value.parse::<i32>().ok()) else {
            continue;
        };
        if pgrp == pgid && *state != "Z" {
            return true;
        }
    }
    false
}

#[cfg(not(target_os = "linux"))]
fn group_alive(pgid: i32) -> bool {
    if pgid <= 0 {
        return false;
    }
    let result = unsafe { libc::kill(-pgid, 0) };
    if result != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
        return false;
    }
    let output = Command::new("ps").args(["-eo", "pgid=,stat="]).output();
    match output {
        Ok(output) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout);
            text.lines().any(|line| {
                let mut parts = line.split_whitespace();
                let Some(group) = parts.next() else {
                    return false;
                };
                let Some(state) = parts.next() else {
                    return false;
                };
                group.parse::<i32>().ok() == Some(pgid) && !state.starts_with('Z')
            })
        }
        _ => false,
    }
}

fn signal_group(pgid: i32, signal: i32) -> bool {
    if pgid <= 0 {
        return false;
    }
    unsafe { libc::kill(-pgid, signal) == 0 }
}

/// Configuration for the host-managed lifecycle. Runtime/state/plan paths are
/// host-private and never enter public projections.
#[derive(Debug, Clone)]
pub struct LifecycleConfig {
    pub runtime: Option<PathBuf>,
    pub state_file: PathBuf,
    pub session_root: Option<PathBuf>,
    pub reservations_hook: Option<PathBuf>,
    pub first_frame_timeout_ms: u64,
    pub reconnect_grace_ms: u64,
    pub quit_grace_ms: u64,
    pub kill_grace_ms: u64,
    pub monitor_interval_ms: u64,
    pub render_watchdog_interval_ms: u64,
    pub render_watchdog_misses: u32,
    pub display: Option<String>,
}

impl Default for LifecycleConfig {
    fn default() -> Self {
        let state_home = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_default()
                    .join(".local/state")
            });
        Self {
            runtime: std::env::var_os("LOAM_ARCADE_LIFECYCLE_RUNTIME")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            state_file: std::env::var_os("LOAM_ARCADE_LIFECYCLE_STATE")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| state_home.join("loam/arcade-lifecycle/sessions.json")),
            session_root: std::env::var_os("LOAM_ARCADE_LIFECYCLE_SESSION_ROOT")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            reservations_hook: std::env::var_os("LOAM_ARCADE_LIFECYCLE_RESERVATION_HOOK")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            first_frame_timeout_ms: 30_000,
            reconnect_grace_ms: 15_000,
            quit_grace_ms: 8_000,
            kill_grace_ms: 1_500,
            monitor_interval_ms: 80,
            render_watchdog_interval_ms: std::env::var("LOAM_ARCADE_RENDER_WATCHDOG_MS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(2_000),
            render_watchdog_misses: std::env::var("LOAM_ARCADE_RENDER_WATCHDOG_MISSES")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(3),
            display: std::env::var("DISPLAY")
                .ok()
                .filter(|value| !value.is_empty()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct FailureInfo {
    code: String,
    message: String,
    action: String,
    retryable: bool,
    cleanup_required: bool,
}

impl FailureInfo {
    fn new(code: &str, message: &str, action: &str) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            action: action.into(),
            retryable: true,
            cleanup_required: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct ReservationInfo {
    held: bool,
    kind: String,
    token: String,
    acquired_at_ms: u64,
    released_at_ms: Option<u64>,
    release_reason: Option<String>,
    release_hook_ok: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CatalogState {
    catalog_digest: Option<String>,
    title_present: bool,
    sunshine_app_name: Option<String>,
    sunshine_app_present: bool,
    reconciled_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LifecycleEvent {
    seq: u64,
    at_ms: u64,
    kind: String,
    detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ManagedSession {
    schema: String,
    session_id: String,
    title_id: String,
    title: String,
    provider: String,
    store: String,
    adapter: String,
    status: String,
    client_attached: bool,
    first_frame_seen: bool,
    ready_at_ms: Option<u64>,
    created_at_ms: u64,
    started_at_ms: Option<u64>,
    detached_at_ms: Option<u64>,
    reconnect_deadline_ms: Option<u64>,
    ended_at_ms: Option<u64>,
    last_heartbeat_ms: Option<u64>,
    first_frame_timeout_ms: u64,
    reconnect_grace_ms: u64,
    quit_grace_ms: u64,
    kill_grace_ms: u64,
    #[serde(default)]
    render_watchdog_interval_ms: u64,
    #[serde(default)]
    render_watchdog_misses: u32,
    #[serde(default)]
    render_watchdog_miss_count: u32,
    #[serde(default)]
    last_render_probe_ms: Option<u64>,
    #[serde(default)]
    last_frame_ok_ms: Option<u64>,
    launch_count: u32,
    reconnect_count: u32,
    cleanup_attempts: u32,
    cleanup_verified: bool,
    process_exit_code: Option<i32>,
    #[serde(default)]
    process_exit_signal: Option<i32>,
    #[serde(default)]
    process_exit_observed: bool,
    /// True while this process owns an unreaped direct Child handle. The
    /// handle is authoritative even if the platform start-ticks probe raced
    /// with a fast child exit (for example an exec-failed runtime returning
    /// 127 before the platform probe can observe it). Never persisted: a
    /// recovered hub has no direct Child handle and must use pid/start-ticks.
    #[serde(skip)]
    child_live: bool,
    #[serde(default)]
    launch_receipt: Option<Value>,
    failure: Option<FailureInfo>,
    reservation: ReservationInfo,
    catalog: CatalogState,
    events: Vec<LifecycleEvent>,
    // Host-private ownership and cleanup fields. Never projected to the web.
    pid: Option<i32>,
    pgid: Option<i32>,
    start_ticks: Option<String>,
    plan_path: Option<String>,
    session_dir: Option<String>,
    cleanup_prefix: Option<String>,
    cleanup_reason: Option<String>,
    cleanup_started_at_ms: Option<u64>,
    cleanup_term_sent: bool,
    cleanup_kill_sent_at_ms: Option<u64>,
    cleanup_runtime_stop_called: bool,
    #[serde(default)]
    cleanup_last_stop_ms: Option<u64>,
    #[serde(default)]
    launch_receipt_path: Option<String>,
    next_event_seq: u64,
}

impl ManagedSession {
    fn event(&mut self, kind: &str, detail: &str) {
        let seq = self.next_event_seq;
        self.next_event_seq += 1;
        self.events.push(LifecycleEvent {
            seq,
            at_ms: now_ms(),
            kind: kind.to_owned(),
            detail: safe_text(detail, 500),
        });
        if self.events.len() > 40 {
            let drop = self.events.len() - 40;
            self.events.drain(..drop);
        }
    }

    fn owns_process(&self) -> bool {
        self.pid.is_some() && self.start_ticks.is_some()
    }

    fn process_identity_matches(&self) -> bool {
        let Some(pid) = self.pid else { return false };
        if !process_alive(pid) {
            return false;
        }
        match (&self.start_ticks, process_start_ticks(pid)) {
            (Some(expected), Some(actual)) => *expected == actual,
            _ => false,
        }
    }

    fn process_running(&self) -> bool {
        if self.child_live {
            return true;
        }
        self.owns_process()
            && (self.process_identity_matches() || self.pgid.is_some_and(group_alive))
    }

    fn active(&self) -> bool {
        matches!(
            self.status.as_str(),
            "starting"
                | "waiting-for-frame"
                | "ready"
                | "detached"
                | "stopping"
                | "cleanup-pending"
        ) || (self.status == "failed" && !self.cleanup_verified && self.reservation.held)
    }

    fn public_json(&self) -> Value {
        let failure = self.failure.as_ref().map(|failure| {
            json!({
                "code": failure.code,
                "message": failure.message,
                "action": failure.action,
                "retryable": failure.retryable,
                "cleanup_required": failure.cleanup_required,
                "reservation_held": self.reservation.held,
            })
        });
        let mut projected = json!({
            "schema": SESSION_SCHEMA,
            "session_id": self.session_id,
            "title_id": self.title_id,
            "title": self.title,
            "provider": self.provider,
            "store": self.store,
            "adapter": self.adapter,
            "status": self.status,
            "phase": self.status,
            "client_attached": self.client_attached,
            "first_frame_seen": self.first_frame_seen,
            "ready_at_ms": self.ready_at_ms,
            "created_at_ms": self.created_at_ms,
            "started_at_ms": self.started_at_ms,
            "detached_at_ms": self.detached_at_ms,
            "reconnect_deadline_ms": self.reconnect_deadline_ms,
            "ended_at_ms": self.ended_at_ms,
            "last_heartbeat_ms": self.last_heartbeat_ms,
            "first_frame_timeout_ms": self.first_frame_timeout_ms,
            "reconnect_grace_ms": self.reconnect_grace_ms,
            "render_watchdog_interval_ms": self.render_watchdog_interval_ms,
            "render_watchdog_misses": self.render_watchdog_misses,
            "render_watchdog_miss_count": self.render_watchdog_miss_count,
            "last_frame_ok_ms": self.last_frame_ok_ms,
            "launch_count": self.launch_count,
            "reconnect_count": self.reconnect_count,
            "cleanup_attempts": self.cleanup_attempts,
            "cleanup_verified": self.cleanup_verified,
            "process_owned": self.owns_process(),
            "process_exit_code": self.process_exit_code,
            "game_ready": self.first_frame_seen && matches!(self.status.as_str(), "ready" | "detached"),
            "launch_receipt": self.launch_receipt,
            "failure": failure,
            "reservation": {
                "held": self.reservation.held,
                "kind": self.reservation.kind,
                "token": self.reservation.token,
                "acquired_at_ms": self.reservation.acquired_at_ms,
                "released_at_ms": self.reservation.released_at_ms,
                "release_reason": self.reservation.release_reason,
                "release_hook_ok": self.reservation.release_hook_ok,
            },
            "catalog": {
                "catalog_digest": self.catalog.catalog_digest,
                "title_present": self.catalog.title_present,
                "sunshine_app_name": self.catalog.sunshine_app_name,
                "sunshine_app_present": self.catalog.sunshine_app_present,
                "reconciled_at_ms": self.catalog.reconciled_at_ms,
            },
            "events": self.events,
            "actions": {
                "play": format!("/title/{}/play", self.title_id),
                "detach": format!("/title/{}/detach", self.title_id),
                "quit": format!("/title/{}/quit", self.title_id),
                "return_to_library": "/",
            },
        });
        projected["process_exit_signal"] = json!(self.process_exit_signal);
        projected
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedState {
    #[serde(default)]
    schema: String,
    #[serde(default)]
    revision: u64,
    #[serde(default)]
    updated_at_ms: u64,
    #[serde(default)]
    sessions: Vec<ManagedSession>,
}

struct Inner {
    sessions: Vec<ManagedSession>,
    children: HashMap<String, Child>,
}

pub struct ArcadeLifecycleHub {
    config: LifecycleConfig,
    inner: Mutex<Inner>,
    revision: AtomicU64,
}

#[cfg(unix)]
struct TitleFlightGuard {
    file: fs::File,
}

#[cfg(unix)]
impl Drop for TitleFlightGuard {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(not(unix))]
struct TitleFlightGuard;

#[derive(Debug, Clone)]
struct PlannedCommand {
    app_name: String,
    argv: Vec<String>,
    prefix: Option<String>,
    markers: Vec<String>,
    env: BTreeMap<String, String>,
    requires_owned_window: bool,
}

impl std::fmt::Debug for ArcadeLifecycleHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArcadeLifecycleHub")
            .field("configured", &self.config.runtime.is_some())
            .field(
                "first_frame_timeout_ms",
                &self.config.first_frame_timeout_ms,
            )
            .field("reconnect_grace_ms", &self.config.reconnect_grace_ms)
            .finish()
    }
}

fn redact_host_paths(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        let boundary = index == 0
            || chars[index - 1].is_whitespace()
            || matches!(
                chars[index - 1],
                '\'' | '"' | '(' | '[' | '{' | ':' | '=' | ','
            );
        if ch == '/' && boundary {
            let mut end = index;
            while end < chars.len()
                && !chars[end].is_whitespace()
                && !matches!(chars[end], '\'' | '"' | ')' | ']' | '}' | ',' | ';')
            {
                end += 1;
            }
            if end > index + 1 {
                out.push_str("<host-path>");
                index = end;
                continue;
            }
        }
        out.push(ch);
        index += 1;
    }
    out
}

fn read_tail_chars(path: &Path, limit: usize) -> String {
    let Ok(bytes) = fs::read(path) else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let chars: Vec<char> = text.chars().collect();
    let start = chars.len().saturating_sub(limit);
    chars[start..].iter().collect()
}

fn parse_persisted_state(bytes: &[u8]) -> std::result::Result<PersistedState, String> {
    let state: PersistedState = serde_json::from_slice(bytes)
        .map_err(|error| format!("invalid lifecycle state: {error}"))?;
    if !state.schema.is_empty()
        && state.schema != STATE_SCHEMA
        && state.schema != LEGACY_STATE_SCHEMA
    {
        return Err(format!(
            "unsupported lifecycle state schema {:?}",
            state.schema
        ));
    }
    Ok(state)
}

fn load_persisted_state(path: &Path) -> Result<(Vec<ManagedSession>, u64)> {
    if !path.exists() {
        return Ok((Vec::new(), 0));
    }
    let backup = path.with_extension("json.bak");
    let primary = fs::read(path)
        .map_err(|error| anyhow::anyhow!("read lifecycle state {}: {error}", path.display()))
        .and_then(|bytes| parse_persisted_state(&bytes).map_err(anyhow::Error::msg));
    match primary {
        Ok(state) => Ok((state.sessions, state.revision)),
        Err(primary_error) => {
            if let Ok(bytes) = fs::read(&backup)
                && let Ok(state) = parse_persisted_state(&bytes)
            {
                let corrupt = path.with_extension(format!("json.corrupt.{}", now_ms()));
                let _ = fs::copy(path, &corrupt);
                return Ok((state.sessions, state.revision));
            }
            Err(anyhow::anyhow!(
                "arcade lifecycle state {} is unreadable ({primary_error}) and no valid backup exists; refusing to start with lost ownership state to avoid duplicate launches",
                path.display()
            ))
        }
    }
}

fn sync_directory(path: &Path) {
    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(path) {
        let _ = dir.sync_all();
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn shell_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if let Some(active) = quote {
            if ch == active {
                quote = None;
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            value if value.is_whitespace() => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            value => current.push(value),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn script_words(script: &str) -> Vec<String> {
    // Best-effort token extraction for host-private wrapper configuration
    // inference only; never used to execute the wrapper text.
    script
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .flat_map(shell_words)
        .collect()
}

fn extract_assignment_path(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim_start();
        let marker = format!("{key}=");
        if !trimmed.starts_with(&marker) && !trimmed.starts_with(&format!("export {marker}")) {
            continue;
        }
        let value = trimmed
            .split_once(&marker)
            .map(|(_, rest)| rest)
            .unwrap_or_default()
            .trim();
        let candidate = if let Some((_, rest)) = value.split_once(":-") {
            rest
        } else {
            value
        };
        let candidate = candidate.trim_start_matches(['"', '\'']);
        let end = candidate
            .find(['"', '\'', '}', ')', ';', ' ', '\t'])
            .unwrap_or(candidate.len());
        let path = candidate[..end].trim();
        if path.starts_with('/') {
            return Some(path.to_owned());
        }
    }
    None
}

fn infer_prefix_from_tokens(tokens: &[String]) -> Option<String> {
    for (index, token) in tokens.iter().enumerate() {
        if token == "--prefix"
            && let Some(value) = tokens.get(index + 1).filter(|value| value.starts_with('/'))
        {
            return Some(value.clone());
        }
        if let Some(value) = token
            .strip_prefix("WINEPREFIX=")
            .or_else(|| token.strip_prefix("WINE_PREFIX="))
            && value.starts_with('/')
        {
            return Some(value.to_owned());
        }
        if token.starts_with('/')
            && (token.contains("/prefixes/") || token.contains("/wine-prefix"))
        {
            return Some(token.clone());
        }
    }
    None
}

impl ArcadeLifecycleHub {
    pub fn new(config: LifecycleConfig) -> Result<Arc<Self>> {
        let (sessions, revision) = load_persisted_state(&config.state_file)?;
        let hub = Arc::new(Self {
            config,
            inner: Mutex::new(Inner {
                sessions,
                children: HashMap::new(),
            }),
            revision: AtomicU64::new(revision),
        });
        hub.recover_persisted_state()?;
        Ok(hub)
    }

    fn recover_persisted_state(&self) -> Result<()> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.sessions.is_empty() {
            return Ok(());
        }
        for session in &mut inner.sessions {
            if session.render_watchdog_interval_ms == 0 {
                session.render_watchdog_interval_ms = self.config.render_watchdog_interval_ms;
            }
            if session.render_watchdog_misses == 0 {
                session.render_watchdog_misses = self.config.render_watchdog_misses;
            }
            session.event(
                "state-recovered",
                "durable lifecycle state loaded; reconciling owned process/prefix state",
            );
        }
        // Reconcile immediately so a daemon restart never leaves a dead session
        // blocking Play as already-running or silently drops a held reservation.
        self.tick(&mut inner);
        self.persist(&inner);
        Ok(())
    }

    /// Start the background readiness/timeout/cleanup monitor.
    pub fn start(self: &Arc<Self>) -> Result<()> {
        let hub = Arc::clone(self);
        std::thread::Builder::new()
            .name("loamd-arcade-lifecycle".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_millis(
                        hub.config.monitor_interval_ms.max(20),
                    ));
                    if let Ok(mut inner) = hub.inner.lock() {
                        hub.tick(&mut inner);
                    }
                }
            })
            .context("spawn arcade lifecycle monitor")?;
        Ok(())
    }

    fn persist(&self, inner: &Inner) {
        let Some(parent) = self.config.state_file.parent() else {
            return;
        };
        if fs::create_dir_all(parent).is_err() {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        let revision = self.revision.fetch_add(1, Ordering::Relaxed) + 1;
        let state = PersistedState {
            schema: STATE_SCHEMA.into(),
            revision,
            updated_at_ms: now_ms(),
            sessions: inner.sessions.clone(),
        };
        let Ok(bytes) = serde_json::to_vec_pretty(&state) else {
            return;
        };
        let tmp = parent.join(format!(".sessions.{}.tmp", std::process::id()));
        let backup = self.config.state_file.with_extension("json.bak");
        if self.config.state_file.is_file() {
            let _ = fs::copy(&self.config.state_file, &backup);
        }
        let write_ok = (|| -> std::io::Result<()> {
            use std::io::Write as _;
            let mut file = fs::File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
            }
            fs::rename(&tmp, &self.config.state_file)?;
            sync_directory(parent);
            Ok(())
        })();
        if write_ok.is_err() {
            let _ = fs::remove_file(&tmp);
        }
    }

    fn acquire_title_flight(&self, title_id: &str) -> Result<TitleFlightGuard> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            use std::os::unix::io::AsRawFd;
            let parent = self
                .config
                .state_file
                .parent()
                .ok_or_else(|| anyhow::anyhow!("lifecycle state path has no parent"))?;
            let lock_dir = parent.join("title-locks");
            fs::create_dir_all(&lock_dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&lock_dir, fs::Permissions::from_mode(0o700));
            }
            let digest = Sha256::digest(title_id.as_bytes());
            let name: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
            let path = lock_dir.join(format!("{name}.lock"));
            let file = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .mode(0o600)
                .open(&path)?;
            loop {
                let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
                if result == 0 {
                    break;
                }
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(anyhow::anyhow!("acquire title launch lock: {error}"));
            }
            Ok(TitleFlightGuard { file })
        }
        #[cfg(not(unix))]
        {
            let _ = title_id;
            Ok(TitleFlightGuard)
        }
    }

    fn session_index(inner: &Inner, session_id: &str) -> Option<usize> {
        inner
            .sessions
            .iter()
            .position(|session| session.session_id == session_id)
    }

    fn active_index_for_title(inner: &Inner, title_id: &str) -> Option<usize> {
        inner
            .sessions
            .iter()
            .rposition(|session| session.title_id == title_id && session.active())
    }

    fn runtime_configured(&self) -> bool {
        self.config
            .runtime
            .as_ref()
            .is_some_and(|path| path.is_file())
    }

    fn runtime_command(&self, subcommand: &str, plan_path: &Path) -> Option<Command> {
        let runtime = self.config.runtime.as_ref()?;
        let mut command = Command::new(runtime);
        command
            .arg(subcommand)
            .arg(plan_path)
            .env("LOAM_LIFECYCLE_PLAN", plan_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Some(command)
    }

    fn run_runtime_status(&self, subcommand: &str, plan_path: &Path) -> Option<i32> {
        self.runtime_command(subcommand, plan_path)?
            .status()
            .ok()
            .map(|status| status.code().unwrap_or(1))
    }

    fn reservation_hook(
        &self,
        action: &str,
        session_id: &str,
        title_id: &str,
        kind: &str,
    ) -> Option<bool> {
        let hook = self.config.reservations_hook.as_ref()?;
        let status = Command::new(hook)
            .arg(action)
            .arg(title_id)
            .arg(session_id)
            .arg(kind)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?;
        Some(status.success())
    }

    fn acquire_reservation(&self, session: &mut ManagedSession) {
        session.reservation = ReservationInfo {
            held: true,
            kind: "gpu.lease".into(),
            token: format!(
                "res-{}",
                random_hex(8).unwrap_or_else(|_| format!("{}", now_ms()))
            ),
            acquired_at_ms: now_ms(),
            released_at_ms: None,
            release_reason: None,
            release_hook_ok: None,
        };
        let hook_ok = self.reservation_hook(
            "acquire",
            &session.session_id,
            &session.title_id,
            "gpu.lease",
        );
        session.reservation.release_hook_ok = None;
        let detail = if hook_ok == Some(false) {
            "reservation hook acquire reported failure; host lease held"
        } else {
            "GPU reservation acquired for managed session"
        };
        session.event("reservation-acquired", detail);
    }

    fn release_reservation(&self, session: &mut ManagedSession, reason: &str) {
        if !session.reservation.held {
            return;
        }
        let hook_ok = self.reservation_hook(
            "release",
            &session.session_id,
            &session.title_id,
            &session.reservation.kind,
        );
        session.reservation.held = false;
        session.reservation.released_at_ms = Some(now_ms());
        session.reservation.release_reason = Some(reason.to_owned());
        session.reservation.release_hook_ok = hook_ok;
        session.event(
            "reservation-released",
            &format!("reservation released only after verified session end ({reason})"),
        );
    }

    fn normalize_detached_command(argv: Vec<String>) -> Vec<String> {
        if argv.len() != 1 {
            return argv;
        }
        let raw = argv[0].trim().to_owned();
        if raw.is_empty() {
            return argv;
        }
        if raw
            .chars()
            .any(|ch| matches!(ch, ';' | '|' | '&' | '>' | '<' | '`'))
        {
            return vec!["/bin/sh".to_owned(), "-c".to_owned(), raw];
        }
        let words = shell_words(&raw);
        if words.is_empty() { argv } else { words }
    }

    fn plan_app_command(&self, title: &Value) -> Option<PlannedCommand> {
        let root = self.config.session_root.as_ref()?;
        let entries = fs::read_dir(root).ok()?;
        let wanted_apps: Vec<String> = title
            .get("managed_apps")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(ToOwned::to_owned)
            .collect();
        let fallback_app = title
            .get("app")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        dirs.sort();
        for dir in dirs {
            let Ok(bytes) = fs::read(dir.join("apps.json")) else {
                continue;
            };
            let Ok(document) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            for app in document
                .get("apps")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(name) = app.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let matched = wanted_apps.iter().any(|wanted| wanted == name)
                    || fallback_app.as_deref() == Some(name);
                if !matched {
                    continue;
                }
                let detached = app
                    .get("detached")
                    .and_then(Value::as_array)
                    .and_then(|items| {
                        let parts: Vec<String> = items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect();
                        (!parts.is_empty()).then_some(parts)
                    });
                let cmd = app
                    .get("cmd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                if detached.is_none() && cmd.is_none() {
                    continue;
                }
                let mut prefix = None;
                let mut markers: Vec<String> = Vec::new();
                let mut env: BTreeMap<String, String> = BTreeMap::new();
                env.insert("LOAM_LIFECYCLE_MANAGED".into(), "1".into());
                env.insert("CANVAS_SESSION_MANAGED".into(), "1".into());
                let argv = if let Some(argv) = detached {
                    let argv = Self::normalize_detached_command(argv);
                    if argv.len() >= 3 && argv.get(1).map(String::as_str) == Some("wine") {
                        prefix = Some(argv[2].clone());
                    }
                    if prefix.is_none() {
                        prefix = infer_prefix_from_tokens(&argv);
                    }
                    for part in argv.iter().skip(1) {
                        if part.starts_with('/') {
                            markers.push(part.clone());
                        }
                    }
                    argv
                } else {
                    let cmd = cmd.unwrap().to_owned();
                    let tokens = shell_words(&cmd);
                    if let Some(first) = tokens.first() {
                        if first.starts_with('/') {
                            markers.push(first.clone());
                        }
                        for token in tokens.iter().skip(1) {
                            if token.starts_with('/') {
                                markers.push(token.clone());
                            }
                        }
                        let path = Path::new(first);
                        if path.is_file()
                            && path
                                .metadata()
                                .map(|meta| meta.len() <= 512 * 1024)
                                .unwrap_or(false)
                            && let Ok(script) = fs::read_to_string(path)
                        {
                            if let Some(value) = extract_assignment_path(&script, "WINE_PREFIX")
                                .or_else(|| extract_assignment_path(&script, "WINEPREFIX"))
                            {
                                prefix = Some(value);
                            }
                            if prefix.is_none() {
                                prefix = infer_prefix_from_tokens(&script_words(&script));
                            }
                            if let Some(game) = extract_assignment_path(&script, "GAME") {
                                markers.push(game);
                            }
                            if script.contains("SUNSHINE_LOG")
                                || script.contains("CLIENT DISCONNECTED")
                            {
                                // Loam owns reconnect grace and scoped cleanup. A
                                // legacy wrapper watchdog must not tear the game down
                                // before the managed reconnect window expires.
                                env.insert("SUNSHINE_LOG".into(), "/dev/null".into());
                            }
                        }
                    }
                    vec!["/bin/sh".to_owned(), "-c".to_owned(), cmd]
                };
                // Stable de-duplication keeps busy matching deterministic.
                let mut seen = HashSet::new();
                markers.retain(|marker| !marker.is_empty() && seen.insert(marker.clone()));
                let requires_owned_window = argv
                    .first()
                    .and_then(|value| Path::new(value).file_name())
                    .and_then(|value| value.to_str())
                    .is_some_and(|name| name == "retroarch");
                return Some(PlannedCommand {
                    app_name: name.to_owned(),
                    argv,
                    prefix,
                    markers,
                    env,
                    requires_owned_window,
                });
            }
        }
        None
    }

    fn write_plan(
        &self,
        session_id: &str,
        title: &Value,
        planned: &PlannedCommand,
    ) -> Result<(PathBuf, PathBuf)> {
        let base = self
            .config
            .state_file
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let session_dir = base.join("sessions").join(session_id);
        fs::create_dir_all(&session_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&session_dir, fs::Permissions::from_mode(0o700));
        }
        let plan_path = session_dir.join("plan.json");
        let plan = json!({
            "schema": "fungos.arcade.lifecycle_plan.v1",
            "title_id": session_id_title(title),
            "title": title.get("title").cloned().unwrap_or(Value::Null),
            "provider": title.get("provider").cloned().unwrap_or(Value::Null),
            "store": title.get("store").cloned().unwrap_or(Value::Null),
            "adapter": title.get("launch_adapter").cloned().unwrap_or(Value::Null),
            "app": planned.app_name,
            "command": planned.argv,
            "markers": planned.markers,
            "env": planned.env,
            "require_owned_window": planned.requires_owned_window,
            "display": self.config.display,
            "session_dir": session_dir,
            "cleanup_prefix": planned.prefix,
            "session_id": session_id,
        });
        fs::write(&plan_path, serde_json::to_vec_pretty(&plan)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&plan_path, fs::Permissions::from_mode(0o600));
        }
        Ok((session_dir, plan_path))
    }

    fn failure_result(
        session: Option<&ManagedSession>,
        failure: FailureInfo,
        action: &str,
    ) -> Value {
        let mut failure = failure;
        failure.retryable = true;
        failure.cleanup_required =
            session.is_some() && !session.is_some_and(|s| s.cleanup_verified);
        json!({
            "schema": SCHEMA,
            "ok": false,
            "action": action,
            "failure": {
                "code": failure.code,
                "message": failure.message,
                "action": failure.action,
                "retryable": failure.retryable,
                "cleanup_required": failure.cleanup_required,
                "reservation_held": session.is_some_and(|s| s.reservation.held),
            },
            "session": session.map(ManagedSession::public_json),
        })
    }

    fn probe_ready(&self, session: &ManagedSession) -> bool {
        let Some(plan) = session.plan_path.as_ref() else {
            return false;
        };
        self.runtime_command("probe", Path::new(plan))
            .and_then(|mut command| {
                if let Some(pid) = session.pid {
                    command.env("LOAM_LIFECYCLE_OWNED_PID", pid.to_string());
                }
                command.status().ok()
            })
            .is_some_and(|status| status.success())
    }

    fn check_render_watchdog(&self, session: &mut ManagedSession, now: u64) -> bool {
        if !session.process_running() {
            return false;
        }
        let interval = session.render_watchdog_interval_ms.max(20);
        if session
            .last_render_probe_ms
            .is_some_and(|last| now.saturating_sub(last) < interval)
        {
            return false;
        }
        session.last_render_probe_ms = Some(now);
        if self.probe_ready(session) {
            session.render_watchdog_miss_count = 0;
            session.last_frame_ok_ms = Some(now);
            return false;
        }
        session.render_watchdog_miss_count = session.render_watchdog_miss_count.saturating_add(1);
        let threshold = session.render_watchdog_misses.max(1);
        if session.render_watchdog_miss_count < threshold {
            return false;
        }
        let failure = FailureInfo::new(
            "render-lost",
            &format!(
                "{} rendered a first frame but the display is now black/blank or unavailable after {} consecutive probes. Audio may still be playing; the owned process and scoped prefix will be cleaned up while the reservation stays held until exit is verified.",
                session.title, threshold
            ),
            "Quit or Retry Play after checking the runtime/display; Return to Library keeps the session cleanup explicit.",
        );
        session.failure = Some(failure);
        session.event(
            "render-lost",
            "post-ready render watchdog observed consecutive black/blank/missing frames",
        );
        self.begin_cleanup(session, "render-lost");
        true
    }

    fn capture_launch_receipt(&self, session: &mut ManagedSession) {
        let Some(session_dir) = session.session_dir.as_ref() else {
            return;
        };
        let dir = Path::new(session_dir);
        let raw_receipt = fs::read(dir.join("launch-receipt.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        let stderr_raw = read_tail_chars(&dir.join("runtime.stderr.log"), 8192);
        let stdout_raw = read_tail_chars(&dir.join("runtime.stdout.log"), 4096);
        let status = raw_receipt
            .as_ref()
            .and_then(|value| value.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let error_code = raw_receipt
            .as_ref()
            .and_then(|value| value.get("error_code"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let error_detail = raw_receipt
            .as_ref()
            .and_then(|value| value.get("error"))
            .and_then(Value::as_str)
            .map(redact_host_paths);
        let display = raw_receipt
            .as_ref()
            .and_then(|value| value.get("display"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| self.config.display.clone());
        let stderr_excerpt: String = redact_host_paths(&stderr_raw)
            .chars()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .take(1200)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let safe = json!({
            "schema": "fungos.arcade.launch_receipt.v1",
            "status": status,
            "error_code": error_code,
            "error_detail": error_detail,
            "exit_code": session.process_exit_code,
            "exit_signal": session.process_exit_signal,
            "display": display,
            "stderr_present": !stderr_raw.is_empty(),
            "stderr_excerpt": stderr_excerpt,
        });
        session.launch_receipt = Some(safe);
        if let Some(parent) = self.config.state_file.parent() {
            let receipts = parent.join("receipts");
            if fs::create_dir_all(&receipts).is_ok() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&receipts, fs::Permissions::from_mode(0o700));
                }
                let path = receipts.join(format!("{}.json", session.session_id));
                let full = json!({
                    "schema": "fungos.arcade.launch_receipt_file.v1",
                    "session_id": session.session_id,
                    "title_id": session.title_id,
                    "captured_at_ms": now_ms(),
                    "process_exit_code": session.process_exit_code,
                    "process_exit_signal": session.process_exit_signal,
                    "launch_receipt": raw_receipt,
                    "stderr_excerpt": stderr_raw,
                    "stdout_excerpt": stdout_raw,
                });
                if let Ok(bytes) = serde_json::to_vec_pretty(&full)
                    && fs::write(&path, bytes).is_ok()
                {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
                    }
                    session.launch_receipt_path = Some(path.to_string_lossy().into_owned());
                }
            }
        }
    }

    fn tick(&self, inner: &mut Inner) {
        let now = now_ms();
        let ids: Vec<String> = inner
            .sessions
            .iter()
            .map(|session| session.session_id.clone())
            .collect();
        for session_id in ids {
            let Some(index) = Self::session_index(inner, &session_id) else {
                continue;
            };
            let mut changed = false;
            // Reap child state if this daemon spawned it. The direct Child
            // handle is authoritative: a fast exec-failed runtime may exit
            // before the platform start-ticks probe can read it, so the
            // session remains live while the unreaped handle exists.
            let mut child_exit: Option<ChildExit> = None;
            if let Some(child) = inner.children.get_mut(&session_id) {
                match child.try_wait() {
                    Ok(Some(status)) => child_exit = Some(child_exit_from_status(status)),
                    Ok(None) => {}
                    Err(_) => child_exit = Some(ChildExit::Unknown),
                }
            }
            if child_exit.is_some() {
                inner.children.remove(&session_id);
            }
            let session = &mut inner.sessions[index];
            if let Some(exit) = child_exit {
                session.child_live = false;
                match exit {
                    ChildExit::Code(code) => {
                        session.process_exit_code = Some(code);
                        session.process_exit_signal = None;
                        session.process_exit_observed = true;
                    }
                    ChildExit::Signal(signal) => {
                        session.process_exit_code = None;
                        session.process_exit_signal = Some(signal);
                        session.process_exit_observed = true;
                    }
                    ChildExit::Unknown => {}
                }
                changed = true;
            } else if !session.child_live
                && session.owns_process()
                && !session.process_running()
                && !session.process_exit_observed
            {
                session.process_exit_code = Some(-1);
                session.process_exit_observed = true;
                changed = true;
            }
            match session.status.as_str() {
                "starting" | "waiting-for-frame" => {
                    if !session.process_running() {
                        self.capture_launch_receipt(session);
                        let receipt_status = session
                            .launch_receipt
                            .as_ref()
                            .and_then(|value| value.get("status"))
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                            .to_owned();
                        let error_code = session
                            .launch_receipt
                            .as_ref()
                            .and_then(|value| value.get("error_code"))
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                            .to_owned();
                        let exec_failed = receipt_status == "exec-failed";
                        let (code, message, action, event_kind, event_detail, cleanup_reason) =
                            if exec_failed {
                                (
                                    "launch-exec-failed",
                                    format!(
                                        "{} did not start because the host launch adapter could not execute the configured command ({}).",
                                        session.title, error_code
                                    ),
                                    "Inspect the host launch receipt and stderr, fix the canonical Sunshine app command or launch adapter, then Retry Play or Return to Library.".to_owned(),
                                    "launch-exec-failed",
                                    format!("launch adapter exec failed ({error_code}); see host launch receipt"),
                                    "launch-exec-failed",
                                )
                            } else {
                                let exit = match (
                                    session.process_exit_code,
                                    session.process_exit_signal,
                                ) {
                                    (Some(code), _) => format!("exit code {code}"),
                                    (None, Some(signal)) => format!("signal {signal}"),
                                    (None, None) => "unknown exit status".to_owned(),
                                };
                                (
                                    "process-exited",
                                    format!(
                                        "{} exited before producing a first frame ({exit}).",
                                        session.title
                                    ),
                                    "Inspect the host launch receipt/stderr and title runtime or display, then Retry Play or Return to Library.".to_owned(),
                                    "process-exited-before-frame",
                                    "owned process exited before first frame; see host launch receipt".to_owned(),
                                    "process-exited",
                                )
                            };
                        let failure = FailureInfo::new(code, &message, &action);
                        if session.failure.is_none() {
                            session.failure = Some(failure);
                            session.event(event_kind, &event_detail);
                        }
                        self.begin_cleanup(session, cleanup_reason);
                        changed = true;
                    } else if let Some(plan) = session.plan_path.as_ref() {
                        let ready = self
                            .runtime_command("probe", Path::new(plan))
                            .and_then(|mut command| {
                                if let Some(pid) = session.pid {
                                    command.env("LOAM_LIFECYCLE_OWNED_PID", pid.to_string());
                                }
                                command.status().ok()
                            })
                            .is_some_and(|status| status.success());
                        if ready {
                            session.first_frame_seen = true;
                            session.ready_at_ms = Some(now);
                            session.last_frame_ok_ms = Some(now);
                            session.last_render_probe_ms = Some(now);
                            session.render_watchdog_miss_count = 0;
                            session.status = if session.client_attached {
                                "ready"
                            } else {
                                "detached"
                            }
                            .into();
                            session.failure = None;
                            session
                                .event("first-frame-ready", "probe observed first non-black frame");
                            changed = true;
                        } else if let Some(started) = session.started_at_ms
                            && now.saturating_sub(started) >= session.first_frame_timeout_ms
                        {
                            let failure = FailureInfo::new(
                                "first-frame-timeout",
                                &format!(
                                    "{} produced no first frame within {} ms (black screen or startup failure). The owned process will be cleaned up; the GPU reservation stays held until exit is verified.",
                                    session.title, session.first_frame_timeout_ms
                                ),
                                "Retry Play after checking the title runtime/prefix, or Return to Library. Moonlight disconnect is kept separate from Quit.",
                            );
                            session.failure = Some(failure);
                            session.event(
                                "first-frame-timeout",
                                "readiness timeout reached before any frame",
                            );
                            self.begin_cleanup(session, "first-frame-timeout");
                            changed = true;
                        }
                    }
                }
                "ready" => {
                    if !session.process_running() {
                        session.failure = None;
                        session.event(
                            "game-exited",
                            "owned title process ended normally or externally",
                        );
                        self.begin_cleanup(session, "game-exited");
                        changed = true;
                    } else {
                        changed |= self.check_render_watchdog(session, now);
                    }
                }
                "detached" => {
                    if !session.process_running() {
                        session.event("game-exited", "owned title process ended while detached");
                        self.begin_cleanup(session, "game-exited");
                        changed = true;
                    } else if let Some(deadline) = session.reconnect_deadline_ms
                        && now >= deadline
                    {
                        session.failure = Some(FailureInfo::new(
                            "reconnect-grace-expired",
                            &format!(
                                "{} had no reconnect within {} ms after disconnect; the host is cleaning up the scoped session.",
                                session.title, session.reconnect_grace_ms
                            ),
                            "Retry Play from the title page or Return to Library.",
                        ));
                        session.event(
                            "reconnect-grace-expired",
                            "client did not reconnect before grace deadline",
                        );
                        self.begin_cleanup(session, "reconnect-grace-expired");
                        changed = true;
                    } else {
                        changed |= self.check_render_watchdog(session, now);
                    }
                }
                "stopping" | "cleanup-pending" => {
                    changed |= self.advance_cleanup(session, now);
                }
                "failed" if !session.cleanup_verified => {
                    changed |= self.advance_cleanup(session, now);
                }
                _ => {}
            }
            if changed {
                self.persist(inner);
            }
        }
    }

    fn runtime_verify_clean(&self, session: &ManagedSession) -> bool {
        if !self.runtime_configured() {
            return true;
        }
        let Some(plan) = session.plan_path.as_ref() else {
            return true;
        };
        self.run_runtime_status("verify-clean", Path::new(plan)) == Some(0)
    }

    fn begin_cleanup(&self, session: &mut ManagedSession, reason: &str) {
        if session.status == "stopped" || session.cleanup_verified {
            return;
        }
        if session.cleanup_started_at_ms.is_none() {
            session.cleanup_started_at_ms = Some(now_ms());
            session.cleanup_reason = Some(reason.to_owned());
            session.cleanup_attempts += 1;
            session.cleanup_term_sent = false;
            session.cleanup_kill_sent_at_ms = None;
            session.cleanup_runtime_stop_called = false;
            session.client_attached = false;
            session.reconnect_deadline_ms = None;
            session.status = "stopping".into();
            if reason == "game-exited" && session.failure.is_none() {
                // Actual process end still requires verified exit before release.
                session.event(
                    "cleanup-started",
                    "process already ended; verifying exit before release",
                );
            } else {
                session.event(
                    "cleanup-started",
                    &format!("scoped cleanup requested ({reason})"),
                );
            }
        } else if session.status != "stopping" {
            session.status = "stopping".into();
            session.event(
                "cleanup-retry",
                "cleanup attempt restarted for the owned session",
            );
        }
        if session.process_running()
            && !session.cleanup_term_sent
            && let Some(pgid) = session.pgid
        {
            session.cleanup_term_sent = true;
            if signal_group(pgid, libc::SIGTERM) {
                session.event(
                    "scoped-sigterm",
                    "SIGTERM sent only to the owned title process group",
                );
            }
        }
        if !session.cleanup_runtime_stop_called
            && let Some(plan) = session.plan_path.as_ref()
        {
            session.cleanup_runtime_stop_called = true;
            session.cleanup_last_stop_ms = Some(now_ms());
            let _ = self.run_runtime_status("stop", Path::new(plan));
            session.event(
                "scoped-runtime-stop",
                "runtime stop hook called only for this owned title/prefix",
            );
        }
    }

    fn advance_cleanup(&self, session: &mut ManagedSession, now: u64) -> bool {
        let mut changed = false;
        if session.process_running() {
            let started = session.cleanup_started_at_ms.unwrap_or(now);
            let grace = session.quit_grace_ms;
            if !session.cleanup_term_sent
                && let Some(pgid) = session.pgid
            {
                session.cleanup_term_sent = true;
                let _ = signal_group(pgid, libc::SIGTERM);
                changed = true;
            }
            if session.cleanup_kill_sent_at_ms.is_none() && now.saturating_sub(started) >= grace {
                if let Some(pgid) = session.pgid {
                    let _ = signal_group(pgid, libc::SIGKILL);
                }
                session.cleanup_kill_sent_at_ms = Some(now);
                session.event(
                    "scoped-sigkill",
                    "owned process group did not exit within grace; SIGKILL scoped to owned group",
                );
                changed = true;
            }
            if let Some(killed_at) = session.cleanup_kill_sent_at_ms
                && now.saturating_sub(killed_at) >= session.kill_grace_ms
            {
                session.status = "cleanup-pending".into();
                let failure = FailureInfo {
                    code: "cleanup-incomplete".into(),
                    message: format!(
                        "{} cleanup could not verify process exit; the GPU reservation remains held.",
                        session.title
                    ),
                    action: "Retry cleanup or Quit again after checking the host process table."
                        .into(),
                    retryable: true,
                    cleanup_required: true,
                };
                session.failure = Some(failure);
                session.event(
                    "cleanup-unverified",
                    "verified exit failed; reservation remains held",
                );
                changed = true;
            }
            return changed;
        }
        // Process/group is gone (or start identity no longer matches); verify.
        if session.process_running() {
            return changed;
        }
        let verified = session.pid.is_none_or(|pid| {
            let still_same = process_alive(pid)
                && match (&session.start_ticks, process_start_ticks(pid)) {
                    (Some(expected), Some(actual)) => *expected == actual,
                    _ => false,
                };
            let group = session.pgid.is_some_and(group_alive);
            !still_same && !group
        });
        if verified {
            if !self.runtime_verify_clean(session) {
                // The owned process group is gone, but the runtime still sees a
                // scoped marker/prefix process (e.g. escaped Wine helper). Retry
                // the scoped stop hook while holding the reservation; never
                // release on an unverified cleanup.
                let now = now_ms();
                if session
                    .cleanup_last_stop_ms
                    .is_none_or(|last| now.saturating_sub(last) >= 500)
                    && let Some(plan) = session.plan_path.as_ref()
                {
                    session.cleanup_last_stop_ms = Some(now);
                    let _ = self.run_runtime_status("stop", Path::new(plan));
                    session.event(
                        "scoped-stop-retry",
                        "scoped runtime stop retried while verifying prefix cleanup",
                    );
                    changed = true;
                }
                let elapsed = now.saturating_sub(session.cleanup_started_at_ms.unwrap_or(now));
                let limit = session
                    .quit_grace_ms
                    .saturating_add(session.kill_grace_ms)
                    .saturating_add(2_000);
                if elapsed >= limit {
                    session.status = "cleanup-pending".into();
                    session.failure = Some(FailureInfo {
                        code: "cleanup-incomplete".into(),
                        message: format!(
                            "{} process group exited but scoped prefix/marker cleanup could not be verified; the GPU reservation remains held.",
                            session.title
                        ),
                        action: "Retry cleanup with Quit or inspect the owned prefix process table; Return to Library is safe.".into(),
                        retryable: true,
                        cleanup_required: true,
                    });
                    session.event(
                        "cleanup-unverified",
                        "runtime verify-clean still detected scoped prefix/marker processes",
                    );
                    changed = true;
                }
                return changed;
            }
            session.cleanup_verified = true;
            session.ended_at_ms = Some(now);
            session.client_attached = false;
            session.reconnect_deadline_ms = None;
            session.event(
                "cleanup-verified",
                "owned process, process group and scoped prefix cleanup verified exited",
            );
            let reason = session
                .cleanup_reason
                .clone()
                .unwrap_or_else(|| "session-ended".into());
            if session.failure.is_none() {
                session.status = "stopped".into();
            } else {
                session.status = "failed".into();
            }
            if session.launch_receipt.is_none() {
                self.capture_launch_receipt(session);
            }
            self.release_reservation(session, &reason);
            if let Some(plan) = session.plan_path.clone() {
                let _ = fs::remove_file(plan);
            }
            if let Some(dir) = session.session_dir.clone() {
                let _ = fs::remove_dir_all(dir);
            }
            changed = true;
        }
        changed
    }

    /// Reconcile the live library projection and Sunshine managed app list with
    /// every active session. Missing titles/apps fail with actionable messages
    /// and scoped cleanup; no catalog snapshot is cached as a second registry.
    fn reconcile_library(&self, library: &Value, inner: &mut Inner) -> Value {
        let titles: Vec<Value> = library
            .get("titles")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut by_id: BTreeMap<String, Value> = BTreeMap::new();
        for title in &titles {
            if let Some(id) = title.get("id").and_then(Value::as_str) {
                by_id.insert(id.to_owned(), title.clone());
            }
        }
        let apps_list = crate::arcade_library::read_managed_apps_for_lifecycle(
            self.config.session_root.as_deref(),
        );
        let live_apps: HashSet<String> = apps_list
            .iter()
            .filter_map(|app| {
                app.get("name")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .collect();
        let digest_input = format!(
            "{}|{}|{}",
            library
                .pointer("/catalog/digest")
                .and_then(Value::as_str)
                .unwrap_or("unknown"),
            by_id.keys().cloned().collect::<Vec<_>>().join(","),
            apps_list
                .iter()
                .filter_map(|app| app.get("name").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(",")
        );
        let digest = format!("sha256:{:x}", Sha256::digest(digest_input.as_bytes()));
        let now = now_ms();
        for session in &mut inner.sessions {
            session.catalog.catalog_digest = Some(digest.clone());
            session.catalog.reconciled_at_ms = now;
            if session.status == "stopped"
                || (session.status == "failed" && session.cleanup_verified)
            {
                continue;
            }
            let title = by_id.get(&session.title_id);
            session.catalog.title_present = title.is_some();
            let app_name = session.catalog.sunshine_app_name.clone().or_else(|| {
                title
                    .and_then(|title| title.get("managed_apps"))
                    .and_then(Value::as_array)
                    .and_then(|apps| apps.first())
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            });
            session.catalog.sunshine_app_name = app_name.clone();
            session.catalog.sunshine_app_present = app_name
                .as_ref()
                .is_some_and(|name| live_apps.contains(name))
                || app_name.is_none();
            if !session.active() && !(session.status == "failed" && !session.cleanup_verified) {
                continue;
            }
            if title.is_none() {
                if session.failure.as_ref().map(|f| f.code.as_str())
                    != Some("catalog-title-missing")
                {
                    session.failure = Some(FailureInfo::new(
                        "catalog-title-missing",
                        &format!(
                            "{} is no longer present in the live Arcade catalog.",
                            session.title
                        ),
                        "Return to Library and refresh; the owned session will clean up and hold the reservation until exit is verified.",
                    ));
                    session.event(
                        "catalog-title-missing",
                        "live Arcade catalog reconciliation removed title",
                    );
                }
                if session.status != "stopping" && session.status != "failed" {
                    self.begin_cleanup(session, "catalog-title-missing");
                }
            } else if app_name.is_some() && !session.catalog.sunshine_app_present {
                if session.failure.as_ref().map(|f| f.code.as_str()) != Some("sunshine-app-missing")
                {
                    session.failure = Some(FailureInfo::new(
                        "sunshine-app-missing",
                        &format!(
                            "The live Sunshine app entry for {} disappeared from apps.json.",
                            session.title
                        ),
                        "Return to Library and refresh the host app catalog; owned cleanup keeps the reservation until exit is verified.",
                    ));
                    session.event(
                        "sunshine-app-missing",
                        "live Sunshine apps.json reconciliation lost title app",
                    );
                }
                if session.status != "stopping" && session.status != "failed" {
                    self.begin_cleanup(session, "sunshine-app-missing");
                }
            }
        }
        json!({
            "schema": "fungos.arcade.lifecycle_catalog.v1",
            "catalog_digest": digest,
            "titles": by_id.len(),
            "managed_apps": apps_list.len(),
            "live_sunshine_reconciled": true,
            "reconciled_at_ms": now,
        })
    }

    pub fn projection(&self, library: &Value) -> Value {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.tick(&mut inner);
        let catalog = self.reconcile_library(library, &mut inner);
        let sessions: Vec<Value> = inner
            .sessions
            .iter()
            .map(ManagedSession::public_json)
            .collect();
        let mut by_title = serde_json::Map::new();
        let mut latest: HashMap<String, &ManagedSession> = HashMap::new();
        for session in &inner.sessions {
            latest.insert(session.title_id.clone(), session);
        }
        for (title_id, session) in latest {
            by_title.insert(title_id, session.public_json());
        }
        self.persist(&inner);
        json!({
            "schema": SCHEMA,
            "generated_at_ms": now_ms(),
            "runtime": {
                "configured": self.runtime_configured(),
                "host_lifecycle_configured": self.runtime_configured(),
                "game_ready_means": "verified first non-black frame from an owned managed game process; host lifecycle configured is not game readiness",
                "first_frame_timeout_ms": self.config.first_frame_timeout_ms,
                "reconnect_grace_ms": self.config.reconnect_grace_ms,
                "quit_grace_ms": self.config.quit_grace_ms,
                "render_watchdog_interval_ms": self.config.render_watchdog_interval_ms,
                "render_watchdog_misses": self.config.render_watchdog_misses,
                "reservation_kind": "gpu.lease",
            },
            "catalog": catalog,
            "sessions": sessions,
            "by_title": by_title,
            "actions": {
                "play": "/api/arcade/session/play",
                "detach": "/api/arcade/session/detach",
                "quit": "/api/arcade/session/quit",
                "status": "/api/arcade/sessions",
                "reconcile": "/api/arcade/sessions",
            },
            "reservation_policy": "held from Play until scoped process exit is verified; never released on detach or unverified cleanup",
        })
    }

    pub fn play(&self, library: &Value, title_id: &str) -> Value {
        // Durable per-title single-flight lock: concurrent threads serialize on
        // the hub mutex, while a second daemon/process is excluded by this lock
        // before any preflight or spawn can happen.
        let _flight = match self.acquire_title_flight(title_id) {
            Ok(guard) => guard,
            Err(error) => {
                return Self::failure_result(
                    None,
                    FailureInfo {
                        code: "single-flight-lock-unavailable".into(),
                        message: format!("Could not acquire the per-title launch lock: {error}"),
                        action: "Inspect the host lifecycle state directory permissions, then Retry Play.".into(),
                        retryable: true,
                        cleanup_required: false,
                    },
                    "single-flight-lock-unavailable",
                );
            }
        };
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.tick(&mut inner);
        let catalog = self.reconcile_library(library, &mut inner);
        let title_obj = library
            .get("titles")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|title| title.get("id").and_then(Value::as_str) == Some(title_id))
            .cloned();
        let Some(title) = title_obj else {
            self.persist(&inner);
            return Self::failure_result(
                None,
                FailureInfo {
                    code: "catalog-title-missing".into(),
                    message: format!(
                        "Title {title_id:?} is not present in the live Arcade catalog."
                    ),
                    action: "Return to Library and refresh the catalog.".into(),
                    retryable: true,
                    cleanup_required: false,
                },
                "catalog-title-missing",
            );
        };
        if let Some(index) = Self::active_index_for_title(&inner, title_id) {
            let session = &mut inner.sessions[index];
            if session.status == "detached" {
                let now = now_ms();
                let within_grace = session
                    .reconnect_deadline_ms
                    .is_none_or(|deadline| now <= deadline);
                if within_grace {
                    session.client_attached = true;
                    session.detached_at_ms = None;
                    session.reconnect_deadline_ms = None;
                    session.reconnect_count += 1;
                    session.last_heartbeat_ms = Some(now);
                    session.render_watchdog_miss_count = 0;
                    session.last_render_probe_ms = Some(now);
                    session.status = if session.first_frame_seen {
                        "ready".into()
                    } else {
                        "waiting-for-frame".into()
                    };
                    session.event("session-reconnected", "Play reattached the existing owned session without launching a duplicate process");
                    let projected = session.public_json();
                    self.persist(&inner);
                    return json!({
                        "schema": SCHEMA,
                        "ok": true,
                        "action": "reconnected",
                        "catalog": catalog,
                        "session": projected,
                    });
                }
            }
            let projected = session.public_json();
            let action = if session.status == "stopping" || session.status == "cleanup-pending" {
                "cleanup-pending"
            } else {
                "already-running"
            };
            let ok = action == "already-running";
            self.persist(&inner);
            return json!({
                "schema": SCHEMA,
                "ok": ok,
                "action": action,
                "catalog": catalog,
                "session": projected,
                "failure": if ok { Value::Null } else { json!({
                    "code": "cleanup-in-progress",
                    "message": "The existing owned session is still stopping/cleaning up; Play will not launch a duplicate.",
                    "action": "Wait for verified cleanup then Retry Play or Quit again.",
                    "retryable": true,
                    "cleanup_required": true,
                    "reservation_held": true,
                }) },
            });
        }
        // No active session. Build a fresh host-private plan from the live
        // Sunshine catalog app list and preflight the runtime before spawning.
        if !self.runtime_configured() {
            self.persist(&inner);
            return Self::failure_result(
                None,
                FailureInfo {
                    code: "runtime-unconfigured".into(),
                    message: "Managed session runtime is not configured on this Loam host.".into(),
                    action: "Configure the canonical lifecycle runtime and retry; no process was launched.".into(),
                    retryable: false,
                    cleanup_required: false,
                },
                "runtime-unconfigured",
            );
        }
        let Some(planned) = self.plan_app_command(&title) else {
            self.persist(&inner);
            return Self::failure_result(
                None,
                FailureInfo {
                    code: "runtime-plan-unavailable".into(),
                    message: format!("No live Sunshine managed-app command is mapped for {}.", title.get("title").and_then(Value::as_str).unwrap_or(title_id)),
                    action: "Refresh live Sunshine catalog/apps.json, then Retry Play or Return to Library.".into(),
                    retryable: true,
                    cleanup_required: false,
                },
                "runtime-plan-unavailable",
            );
        };
        let session_id = format!(
            "arc-{}",
            random_hex(12).unwrap_or_else(|_| format!("{}", now_ms()))
        );
        let (session_dir, plan_path) = match self.write_plan(&session_id, &title, &planned) {
            Ok(paths) => paths,
            Err(error) => {
                self.persist(&inner);
                return Self::failure_result(
                    None,
                    FailureInfo {
                        code: "runtime-plan-write-failed".into(),
                        message: format!("Could not prepare private lifecycle plan: {error}"),
                        action: "Check host lifecycle state directory permissions, then retry."
                            .into(),
                        retryable: true,
                        cleanup_required: false,
                    },
                    "runtime-plan-write-failed",
                );
            }
        };
        // Preflight check: detects existing unmanaged process/prefix before any
        // duplicate launch. Nonzero exit 3 means busy.
        if let Some(status) = self.run_runtime_status("check", &plan_path)
            && status != 0
        {
            let _ = fs::remove_file(&plan_path);
            let _ = fs::remove_dir(&session_dir);
            let (code, message, action) = if status == 3 {
                (
                    "existing-unmanaged-instance",
                    format!("Another {} process or prefix is already active outside the managed lifecycle; refusing a duplicate launch.", title.get("title").and_then(Value::as_str).unwrap_or(title_id)),
                    "Close the existing title process/prefix (use Quit cleanup if it is managed) and Retry Play. The host will not signal an unowned process.".into(),
                )
            } else if status == 4 {
                (
                    "display-busy",
                    format!("The shared Arcade display is already occupied by another visible title window; refusing to overlap {}.", title.get("title").and_then(Value::as_str).unwrap_or(title_id)),
                    "Quit the active title or wait for its window to close, then Retry Play. No other process was signalled.".into(),
                )
            } else {
                (
                    "runtime-check-failed",
                    "Lifecycle runtime preflight check failed.".into(),
                    "Inspect host lifecycle runtime diagnostics, then Retry Play.".into(),
                )
            };
            self.persist(&inner);
            return Self::failure_result(
                None,
                FailureInfo {
                    code: code.into(),
                    message,
                    action,
                    retryable: true,
                    cleanup_required: false,
                },
                code,
            );
        }
        let now = now_ms();
        let mut session = ManagedSession {
            schema: SESSION_SCHEMA.into(),
            session_id: session_id.clone(),
            title_id: title_id.to_owned(),
            title: title
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(title_id)
                .to_owned(),
            provider: title
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
            store: title
                .get("store")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
            adapter: title
                .get("launch_adapter")
                .and_then(Value::as_str)
                .unwrap_or("managed-app")
                .to_owned(),
            status: "starting".into(),
            client_attached: true,
            first_frame_seen: false,
            ready_at_ms: None,
            created_at_ms: now,
            started_at_ms: None,
            detached_at_ms: None,
            reconnect_deadline_ms: None,
            ended_at_ms: None,
            last_heartbeat_ms: Some(now),
            first_frame_timeout_ms: self.config.first_frame_timeout_ms,
            reconnect_grace_ms: self.config.reconnect_grace_ms,
            quit_grace_ms: self.config.quit_grace_ms,
            kill_grace_ms: self.config.kill_grace_ms,
            render_watchdog_interval_ms: self.config.render_watchdog_interval_ms,
            render_watchdog_misses: self.config.render_watchdog_misses,
            render_watchdog_miss_count: 0,
            last_render_probe_ms: None,
            last_frame_ok_ms: None,
            launch_count: 1,
            reconnect_count: 0,
            cleanup_attempts: 0,
            cleanup_verified: false,
            process_exit_code: None,
            process_exit_signal: None,
            process_exit_observed: false,
            child_live: false,
            launch_receipt: None,
            failure: None,
            reservation: ReservationInfo::default(),
            catalog: CatalogState {
                catalog_digest: catalog
                    .get("catalog_digest")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                title_present: true,
                sunshine_app_name: Some(planned.app_name.clone()),
                sunshine_app_present: true,
                reconciled_at_ms: now,
            },
            events: Vec::new(),
            pid: None,
            pgid: None,
            start_ticks: None,
            plan_path: Some(plan_path.to_string_lossy().into_owned()),
            session_dir: Some(session_dir.to_string_lossy().into_owned()),
            cleanup_prefix: planned.prefix.clone(),
            cleanup_reason: None,
            cleanup_started_at_ms: None,
            cleanup_term_sent: false,
            cleanup_kill_sent_at_ms: None,
            cleanup_runtime_stop_called: false,
            cleanup_last_stop_ms: None,
            launch_receipt_path: None,
            next_event_seq: 0,
        };
        session.event(
            "session-created",
            "idempotent Play created one managed session",
        );
        self.acquire_reservation(&mut session);
        // Spawn runtime process group. The runtime script execs the canonical
        // launch command; host owns PID/PGID/start identity.
        let stdout_log = session_dir.join("runtime.stdout.log");
        let stderr_log = session_dir.join("runtime.stderr.log");
        let open_log = |path: &Path| -> std::io::Result<fs::File> {
            let file = fs::File::create(path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
            }
            Ok(file)
        };
        let spawn_result = {
            let runtime = self.config.runtime.as_ref().expect("checked");
            let mut command = Command::new(runtime);
            command
                .arg("start")
                .arg(&plan_path)
                .env("LOAM_LIFECYCLE_PLAN", &plan_path)
                .env("LOAM_LIFECYCLE_TITLE", title_id)
                .env("LOAM_LIFECYCLE_SESSION", &session_id)
                .env(
                    "LOAM_LIFECYCLE_DISPLAY",
                    self.config.display.as_deref().unwrap_or(""),
                )
                .env("LOAM_LIFECYCLE_MANAGED", "1")
                .env("CANVAS_SESSION_MANAGED", "1")
                .stdin(Stdio::null());
            for (key, value) in &planned.env {
                command.env(key, value);
            }
            if let Ok(out) = open_log(&stdout_log) {
                command.stdout(Stdio::from(out));
            } else {
                command.stdout(Stdio::null());
            }
            if let Ok(err) = open_log(&stderr_log) {
                command.stderr(Stdio::from(err));
            } else {
                command.stderr(Stdio::null());
            }
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                command.process_group(0);
            }
            command.spawn()
        };
        match spawn_result {
            Ok(child) => {
                let pid = child.id() as i32;
                session.pid = Some(pid);
                session.pgid = Some(pid);
                session.start_ticks = process_start_ticks(pid);
                session.child_live = true;
                session.started_at_ms = Some(now_ms());
                session.status = "waiting-for-frame".into();
                session.event(
                    "session-launched",
                    "owned process group launched; waiting for first frame or timeout",
                );
                inner.children.insert(session_id.clone(), child);
                inner.sessions.push(session);
                let projected = inner
                    .sessions
                    .last()
                    .map(ManagedSession::public_json)
                    .unwrap_or(Value::Null);
                self.persist(&inner);
                json!({
                    "schema": SCHEMA,
                    "ok": true,
                    "action": "started",
                    "catalog": catalog,
                    "session": projected,
                })
            }
            Err(error) => {
                // No process exists: actual end; reservation must not stay held.
                session.failure = Some(FailureInfo::new(
                    "runtime-spawn-failed",
                    &format!("Could not start lifecycle runtime: {error}"),
                    "Check runtime permissions/command, then Retry Play or Return to Library.",
                ));
                session.cleanup_verified = true;
                session.ended_at_ms = Some(now_ms());
                session.status = "failed".into();
                session.event(
                    "runtime-spawn-failed",
                    "runtime script did not start; no process was launched",
                );
                self.release_reservation(&mut session, "spawn-failed-no-process");
                inner.sessions.push(session);
                let projected = inner.sessions.last().map(ManagedSession::public_json);
                self.persist(&inner);
                Self::failure_result(
                    projected.as_ref().map(|_| inner.sessions.last().unwrap()),
                    FailureInfo {
                        code: "runtime-spawn-failed".into(),
                        message: format!("Could not start lifecycle runtime: {error}"),
                        action: "Check runtime permissions/command, then Retry Play or Return to Library.".into(),
                        retryable: true,
                        cleanup_required: false,
                    },
                    "runtime-spawn-failed",
                )
            }
        }
    }

    pub fn detach(&self, session_id: &str) -> std::result::Result<Value, String> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(index) = Self::session_index(&inner, session_id) else {
            return Err("unknown session".into());
        };
        let session = &mut inner.sessions[index];
        if !matches!(
            session.status.as_str(),
            "starting" | "waiting-for-frame" | "ready"
        ) {
            return Ok(json!({
                "schema": SCHEMA,
                "ok": false,
                "error": format!("session is {} and cannot detach", session.status),
                "session": session.public_json(),
            }));
        }
        let now = now_ms();
        session.client_attached = false;
        session.detached_at_ms = Some(now);
        session.reconnect_deadline_ms = Some(now + session.reconnect_grace_ms);
        session.status = "detached".into();
        let grace = session.reconnect_grace_ms;
        session.event(
            "client-detached",
            "client disconnected; process/reservation stay owned during reconnect grace",
        );
        let projected = session.public_json();
        self.persist(&inner);
        Ok(json!({
            "schema": SCHEMA,
            "ok": true,
            "action": "detached",
            "reconnect_grace_ms": grace,
            "session": projected,
        }))
    }

    pub fn quit(&self, session_id: &str) -> std::result::Result<Value, String> {
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(index) = Self::session_index(&inner, session_id) else {
                return Err("unknown session".into());
            };
            let session = &mut inner.sessions[index];
            if session.status != "stopped" && !session.cleanup_verified {
                session.event(
                    "quit-requested",
                    "explicit Quit requested; scoped cleanup started",
                );
                session.failure = None;
                session.cleanup_started_at_ms = None;
                self.begin_cleanup(session, "quit-requested");
            } else if session.status == "failed" && !session.cleanup_verified {
                self.begin_cleanup(session, "quit-retry-cleanup");
            }
            self.persist(&inner);
        }
        // Drive the tick loop synchronously without holding the state lock, so
        // monitor/API observers can see stopping + reservation still held.
        let deadline = now_ms() + self.config.quit_grace_ms + self.config.kill_grace_ms + 2000;
        loop {
            {
                let mut inner = self
                    .inner
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                self.tick(&mut inner);
                let index = Self::session_index(&inner, session_id)
                    .ok_or_else(|| "unknown session".to_owned())?;
                let session = &inner.sessions[index];
                if session.cleanup_verified || session.status == "stopped" {
                    break;
                }
                if session.status == "cleanup-pending" && now_ms() >= deadline {
                    break;
                }
                if now_ms() >= deadline {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let index =
            Self::session_index(&inner, session_id).ok_or_else(|| "unknown session".to_owned())?;
        let session = &inner.sessions[index];
        let projected = session.public_json();
        let ok = session.cleanup_verified;
        let failure = session.failure.clone().map(|value| json!(value));
        let status = session.status.clone();
        self.persist(&inner);
        Ok(json!({
            "schema": SCHEMA,
            "ok": ok,
            "action": if ok { "quit-cleaned" } else if status == "cleanup-pending" { "cleanup-pending" } else { "stopping" },
            "session": projected,
            "failure": failure,
        }))
    }

    pub fn status(&self, library: &Value, title_id: Option<&str>) -> Value {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.tick(&mut inner);
        let catalog = self.reconcile_library(library, &mut inner);
        self.persist(&inner);
        let sessions: Vec<Value> = inner
            .sessions
            .iter()
            .filter(|session| title_id.is_none_or(|id| session.title_id == id))
            .map(ManagedSession::public_json)
            .collect();
        json!({
            "schema": SCHEMA,
            "ok": true,
            "generated_at_ms": now_ms(),
            "runtime": {
                "configured": self.runtime_configured(),
                "host_lifecycle_configured": self.runtime_configured(),
                "game_ready_means": "verified first non-black frame from an owned managed game process; host lifecycle configured is not game readiness",
                "first_frame_timeout_ms": self.config.first_frame_timeout_ms,
                "reconnect_grace_ms": self.config.reconnect_grace_ms,
                "quit_grace_ms": self.config.quit_grace_ms,
                "render_watchdog_interval_ms": self.config.render_watchdog_interval_ms,
                "render_watchdog_misses": self.config.render_watchdog_misses,
            },
            "catalog": catalog,
            "sessions": sessions,
            "reservation_policy": "released only after verified scoped process exit",
        })
    }

    #[cfg(test)]
    fn session(&self, session_id: &str) -> Option<Value> {
        let inner = self.inner.lock().ok()?;
        let index = Self::session_index(&inner, session_id)?;
        Some(inner.sessions[index].public_json())
    }

    #[cfg(test)]
    fn wait_until<F: Fn(&Value) -> bool>(
        &self,
        session_id: &str,
        timeout_ms: u64,
        predicate: F,
    ) -> Value {
        let deadline = now_ms() + timeout_ms;
        loop {
            self.tick_now();
            if let Some(session) = self.session(session_id)
                && predicate(&session)
            {
                return session;
            }
            if now_ms() >= deadline {
                self.tick_now();
                return self.session(session_id).unwrap_or(Value::Null);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    #[cfg(test)]
    fn tick_now(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            self.tick(&mut inner);
        }
    }

    #[cfg(test)]
    fn monitor_disabled_config(mut config: LifecycleConfig) -> LifecycleConfig {
        // Tests call tick_now explicitly to avoid timing races; monitor thread
        // is not started in unit tests.
        config.monitor_interval_ms = 60_000;
        config
    }
}

fn session_id_title(title: &Value) -> Value {
    title.get("id").cloned().unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const FIXTURE: &str = include_str!("../../../scripts/arcade-lifecycle-fixture.py");

    struct Fixture {
        _temp: tempfile::TempDir,
        hub: Arc<ArcadeLifecycleHub>,
        library: Value,
        state_root: PathBuf,
    }

    fn setup(first_frame_timeout_ms: u64, reconnect_grace_ms: u64, quit_grace_ms: u64) -> Fixture {
        setup_with(
            first_frame_timeout_ms,
            reconnect_grace_ms,
            quit_grace_ms,
            2_000,
            3,
        )
    }

    fn setup_with(
        first_frame_timeout_ms: u64,
        reconnect_grace_ms: u64,
        quit_grace_ms: u64,
        render_watchdog_interval_ms: u64,
        render_watchdog_misses: u32,
    ) -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let fixture = root.join("arcade-lifecycle-fixture.py");
        fs::write(&fixture, FIXTURE).unwrap();
        fs::set_permissions(&fixture, fs::Permissions::from_mode(0o755)).unwrap();
        let session_root = root.join("session-root");
        let instance = session_root.join("arcade");
        fs::create_dir_all(&instance).unwrap();
        let apps = json!({"apps": [
            {"name": "Fixture Ready", "detached": [fixture, "noop"]},
            {"name": "Fixture Black", "detached": [fixture, "noop"]},
            {"name": "Fixture Black Audio", "detached": [fixture, "noop"]},
            {"name": "Fixture Render Loss", "detached": [fixture, "noop"]},
            {"name": "Fixture Ignore", "detached": [fixture, "noop"]},
            {"name": "Fixture Busy", "detached": [fixture, "noop"]},
            {"name": "Fixture Exec Fail", "detached": [fixture, "noop"]},
            {"name": "Fixture Signal Exit", "detached": [fixture, "noop"]},
            {"name": "Fixture Single Command", "detached": ["/usr/bin/retroarch -f -L /tmp/core.so /tmp/freedoom1.wad"]},
            {"name": "Fixture Other", "detached": [fixture, "noop"]}
        ]});
        fs::write(
            instance.join("apps.json"),
            serde_json::to_vec(&apps).unwrap(),
        )
        .unwrap();
        let state_file = root.join("state").join("sessions.json");
        let state_root = state_file.parent().unwrap().to_path_buf();
        fs::create_dir_all(&state_root).unwrap();
        let config = ArcadeLifecycleHub::monitor_disabled_config(LifecycleConfig {
            runtime: Some(fixture.clone()),
            state_file,
            session_root: Some(session_root),
            reservations_hook: None,
            first_frame_timeout_ms,
            reconnect_grace_ms,
            quit_grace_ms,
            kill_grace_ms: 180,
            monitor_interval_ms: 60_000,
            render_watchdog_interval_ms,
            render_watchdog_misses,
            display: None,
        });
        let hub = ArcadeLifecycleHub::new(config).unwrap();
        let lib = library(json!([
            {"id": "ready-fixture", "title": "Ready Fixture", "app": "Fixture Ready", "managed_apps": ["Fixture Ready"], "provider": "fixture", "store": "standalone", "launch_adapter": "fixture"},
            {"id": "black-screen-fixture", "title": "Black Screen Fixture", "app": "Fixture Black", "managed_apps": ["Fixture Black"], "provider": "fixture", "store": "standalone", "launch_adapter": "fixture"},
            {"id": "black-audio-fixture", "title": "Black Audio Fixture", "app": "Fixture Black Audio", "managed_apps": ["Fixture Black Audio"], "provider": "fixture", "store": "standalone", "launch_adapter": "fixture"},
            {"id": "render-loss-fixture", "title": "Render Loss Fixture", "app": "Fixture Render Loss", "managed_apps": ["Fixture Render Loss"], "provider": "fixture", "store": "standalone", "launch_adapter": "fixture"},
            {"id": "ignore-term-fixture", "title": "Ignore Term Fixture", "app": "Fixture Ignore", "managed_apps": ["Fixture Ignore"], "provider": "fixture", "store": "standalone", "launch_adapter": "fixture"},
            {"id": "busy-fixture", "title": "Busy Fixture", "app": "Fixture Busy", "managed_apps": ["Fixture Busy"], "provider": "fixture", "store": "standalone", "launch_adapter": "fixture"},
            {"id": "exec-fail-fixture", "title": "Exec Fail Fixture", "app": "Fixture Exec Fail", "managed_apps": ["Fixture Exec Fail"], "provider": "fixture", "store": "standalone", "launch_adapter": "fixture"},
            {"id": "signal-exit-fixture", "title": "Signal Exit Fixture", "app": "Fixture Signal Exit", "managed_apps": ["Fixture Signal Exit"], "provider": "fixture", "store": "standalone", "launch_adapter": "fixture"},
            {"id": "single-string-fixture", "title": "Single String Fixture", "app": "Fixture Single Command", "managed_apps": ["Fixture Single Command"], "provider": "fixture", "store": "standalone", "launch_adapter": "fixture"}
        ]));
        Fixture {
            _temp: temp,
            hub,
            library: lib,
            state_root,
        }
    }

    fn library(titles: Value) -> Value {
        json!({
            "schema": "fungos.arcade.library.v1",
            "catalog": {"available": true, "digest": "fixture-catalog-digest"},
            "titles": titles,
            "audit": {"managed_apps": {"title_apps": [], "non_title_apps": []}},
        })
    }

    fn play(hub: &Arc<ArcadeLifecycleHub>, library: &Value, title: &str) -> Value {
        hub.play(library, title)
    }

    fn session_id(value: &Value) -> String {
        value
            .pointer("/session/session_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    fn event_order(session: &Value) -> Vec<String> {
        session
            .get("events")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|event| {
                event
                    .get("kind")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .collect()
    }

    #[test]
    fn idempotent_play_reconnect_detach_quit_and_scoped_exit() {
        let f = setup(700, 400, 250);
        // Concurrent Play calls must collapse into one owned session/process.
        let mut handles = Vec::new();
        for _ in 0..4 {
            let hub = Arc::clone(&f.hub);
            let lib = f.library.clone();
            handles.push(std::thread::spawn(move || {
                play(&hub, &lib, "ready-fixture")
            }));
        }
        let results: Vec<Value> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert!(results.iter().all(|value| value["ok"] == true));
        let ids: HashSet<String> = results.iter().map(session_id).collect();
        assert_eq!(
            ids.len(),
            1,
            "concurrent Play created duplicates: {results:?}"
        );
        let sid = ids.into_iter().next().unwrap();
        let ready = f.hub.wait_until(&sid, 1500, |s| s["status"] == "ready");
        assert_eq!(ready["status"], "ready");
        assert_eq!(ready["launch_count"], 1);
        assert_eq!(ready["first_frame_seen"], true);
        assert_eq!(ready["game_ready"], true);
        assert_eq!(ready["reservation"]["held"], true);
        let launch_log = f
            .state_root
            .join("sessions")
            .join(&sid)
            .join("fixture-launch.log");
        assert_eq!(fs::read_to_string(&launch_log).unwrap().lines().count(), 1);

        // Disconnect keeps the owned process and reservation held.
        let detached = f.hub.detach(&sid).unwrap();
        assert_eq!(detached["action"], "detached");
        assert_eq!(detached["session"]["status"], "detached");
        assert_eq!(detached["session"]["reservation"]["held"], true);
        // Reconnect within grace reuses the exact session without relaunching.
        let reconnected = play(&f.hub, &f.library, "ready-fixture");
        assert_eq!(reconnected["action"], "reconnected");
        assert_eq!(session_id(&reconnected), sid);
        assert_eq!(reconnected["session"]["launch_count"], 1);
        assert_eq!(reconnected["session"]["reconnect_count"], 1);
        let ready = f.hub.wait_until(&sid, 1000, |s| s["status"] == "ready");
        assert_eq!(ready["status"], "ready");

        // An unrelated process must survive scoped cleanup untouched.
        let mut unrelated = Command::new("sleep").arg("30").spawn().unwrap();
        let unrelated_pid = unrelated.id() as i32;
        let quit = f.hub.quit(&sid).unwrap();
        assert_eq!(quit["ok"], true);
        assert_eq!(quit["action"], "quit-cleaned");
        let stopped = quit["session"].clone();
        assert_eq!(stopped["status"], "stopped");
        assert_eq!(stopped["cleanup_verified"], true);
        assert_eq!(stopped["reservation"]["held"], false);
        assert_eq!(stopped["reservation"]["release_reason"], "quit-requested");
        let events = event_order(&stopped);
        let verified = events
            .iter()
            .position(|event| event == "cleanup-verified")
            .unwrap();
        let released = events
            .iter()
            .position(|event| event == "reservation-released")
            .unwrap();
        assert!(
            verified < released,
            "reservation released before verified exit: {events:?}"
        );
        assert!(
            process_alive(unrelated_pid),
            "scoped cleanup killed unrelated process"
        );
        let _ = unrelated.kill();
        let _ = unrelated.wait();

        // Explicit quit/retry starts a fresh session only after verified end.
        let retry = play(&f.hub, &f.library, "ready-fixture");
        assert_eq!(retry["action"], "started");
        assert_ne!(session_id(&retry), sid);
        let retry_sid = session_id(&retry);
        let _ = f
            .hub
            .wait_until(&retry_sid, 1500, |s| s["status"] == "ready");
        let _ = f.hub.quit(&retry_sid).unwrap();
    }

    #[test]
    fn disconnect_grace_expiry_cleans_up_and_releases_after_exit() {
        let f = setup(700, 120, 180);
        let started = play(&f.hub, &f.library, "ready-fixture");
        let sid = session_id(&started);
        let _ = f.hub.wait_until(&sid, 1500, |s| s["status"] == "ready");
        let _ = f.hub.detach(&sid).unwrap();
        let failed = f.hub.wait_until(&sid, 2000, |s| {
            s["status"] == "failed" && s["cleanup_verified"] == true
        });
        assert_eq!(failed["failure"]["code"], "reconnect-grace-expired");
        assert_eq!(failed["cleanup_verified"], true);
        assert_eq!(failed["reservation"]["held"], false);
        let events = event_order(&failed);
        assert!(
            events.iter().position(|e| e == "cleanup-verified").unwrap()
                < events
                    .iter()
                    .position(|e| e == "reservation-released")
                    .unwrap()
        );
    }

    #[test]
    fn black_screen_times_out_with_actionable_failure_and_cleans_up() {
        let f = setup(180, 300, 180);
        let started = play(&f.hub, &f.library, "black-screen-fixture");
        assert_eq!(started["ok"], true);
        let sid = session_id(&started);
        let failed = f.hub.wait_until(&sid, 3000, |s| {
            s["status"] == "failed" && s["cleanup_verified"] == true
        });
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["game_ready"], false);
        assert_eq!(failed["failure"]["code"], "first-frame-timeout");
        assert!(
            failed["failure"]["message"]
                .as_str()
                .unwrap()
                .contains("no first frame")
        );
        assert!(
            failed["failure"]["action"]
                .as_str()
                .unwrap()
                .contains("Retry")
        );
        assert_eq!(failed["failure"]["reservation_held"], false);
        assert_eq!(failed["reservation"]["held"], false);
        assert_eq!(failed["cleanup_verified"], true);
        let events = event_order(&failed);
        assert!(
            events.iter().position(|e| e == "cleanup-verified").unwrap()
                < events
                    .iter()
                    .position(|e| e == "reservation-released")
                    .unwrap()
        );
    }

    #[test]
    fn ignore_term_cleanup_escalates_only_owned_group_and_holds_reservation_until_exit() {
        let f = setup(700, 300, 2000);
        let started = play(&f.hub, &f.library, "ignore-term-fixture");
        let sid = session_id(&started);
        let ready = f.hub.wait_until(&sid, 1500, |s| s["status"] == "ready");
        assert_eq!(ready["status"], "ready");
        let hub = Arc::clone(&f.hub);
        let sid2 = sid.clone();
        let quit_handle = std::thread::spawn(move || hub.quit(&sid2).unwrap());
        // While stopping, cleanup is unverified and the reservation must remain held.
        let stopping = f.hub.wait_until(&sid, 1500, |s| s["status"] == "stopping");
        assert_eq!(stopping["reservation"]["held"], true);
        let quit = quit_handle.join().unwrap();
        assert_eq!(quit["ok"], true);
        let stopped = quit["session"].clone();
        assert_eq!(stopped["status"], "stopped");
        assert_eq!(stopped["cleanup_verified"], true);
        assert_eq!(stopped["reservation"]["held"], false);
        let events = event_order(&stopped);
        assert!(events.iter().any(|e| e == "scoped-sigkill"));
        assert!(
            events.iter().position(|e| e == "cleanup-verified").unwrap()
                < events
                    .iter()
                    .position(|e| e == "reservation-released")
                    .unwrap()
        );
    }

    #[test]
    fn busy_preflight_prevents_duplicate_unmanaged_launch() {
        let f = setup(700, 300, 180);
        let busy_dir = f.state_root.join("sessions");
        fs::create_dir_all(&busy_dir).unwrap();
        fs::write(busy_dir.join("busy-busy-fixture"), b"busy").unwrap();
        let result = play(&f.hub, &f.library, "busy-fixture");
        assert_eq!(result["ok"], false);
        assert_eq!(result["action"], "existing-unmanaged-instance");
        assert_eq!(result["failure"]["code"], "existing-unmanaged-instance");
        assert!(
            f.state_root
                .join("sessions")
                .read_dir()
                .unwrap()
                .all(|entry| { entry.unwrap().file_name() != std::ffi::OsStr::new("") })
        );
        let sessions = f.hub.status(&f.library, Some("busy-fixture"));
        assert_eq!(sessions["sessions"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn live_catalog_reconciliation_handles_missing_title_and_sunshine_app() {
        let f = setup(700, 300, 180);
        let started = play(&f.hub, &f.library, "ready-fixture");
        let sid = session_id(&started);
        let _ = f.hub.wait_until(&sid, 1500, |s| s["status"] == "ready");
        // Remove the title from the live catalog projection.
        let missing_title = library(json!([]));
        let projection = f.hub.projection(&missing_title);
        let session = projection["by_title"]["ready-fixture"].clone();
        assert_eq!(session["failure"]["code"], "catalog-title-missing");
        let failed = f.hub.wait_until(&sid, 1500, |s| {
            s["status"] == "failed" && s["cleanup_verified"] == true
        });
        assert_eq!(failed["failure"]["code"], "catalog-title-missing");
        assert_eq!(failed["reservation"]["held"], false);

        // Fresh session then remove its live Sunshine app from apps.json.
        let started = play(&f.hub, &f.library, "ready-fixture");
        let sid = session_id(&started);
        let _ = f.hub.wait_until(&sid, 1500, |s| s["status"] == "ready");
        let apps_path = f._temp.path().join("session-root/arcade/apps.json");
        let mut apps: Value = serde_json::from_slice(&fs::read(&apps_path).unwrap()).unwrap();
        apps["apps"] = json!([]);
        fs::write(&apps_path, serde_json::to_vec(&apps).unwrap()).unwrap();
        let projection = f.hub.projection(&f.library);
        let session = projection["by_title"]["ready-fixture"].clone();
        assert_eq!(session["failure"]["code"], "sunshine-app-missing");
        let failed = f
            .hub
            .wait_until(&sid, 1500, |s| s["cleanup_verified"] == true);
        assert_eq!(failed["reservation"]["held"], false);
    }

    #[test]
    fn black_screen_with_audio_times_out_and_cleans_up() {
        let f = setup(320, 300, 180);
        let started = play(&f.hub, &f.library, "black-audio-fixture");
        assert_eq!(started["ok"], true);
        let sid = session_id(&started);
        let session_dir = f.state_root.join("sessions").join(&sid);
        let audio_active = session_dir.join("fixture-audio-active");
        let deadline = now_ms() + 1500;
        while !audio_active.exists() && now_ms() < deadline {
            f.hub.tick_now();
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            audio_active.exists(),
            "fixture did not simulate active audio: {audio_active:?}"
        );
        let failed = f.hub.wait_until(&sid, 2500, |s| {
            s["status"] == "failed" && s["cleanup_verified"] == true
        });
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["failure"]["code"], "first-frame-timeout");
        assert_eq!(failed["failure"]["reservation_held"], false);
        assert_eq!(failed["cleanup_verified"], true);
        assert_eq!(failed["reservation"]["held"], false);
        let events = event_order(&failed);
        assert!(
            events.iter().position(|e| e == "cleanup-verified").unwrap()
                < events
                    .iter()
                    .position(|e| e == "reservation-released")
                    .unwrap()
        );
    }

    #[test]
    fn render_watchdog_after_ready_fails_actionably_and_cleans_up() {
        let f = setup_with(5000, 300, 180, 60, 2);
        let started = play(&f.hub, &f.library, "render-loss-fixture");
        assert_eq!(started["ok"], true);
        let sid = session_id(&started);
        let ready = f.hub.wait_until(&sid, 3000, |s| s["status"] == "ready");
        assert_eq!(ready["status"], "ready");
        let failed = f.hub.wait_until(&sid, 5000, |s| {
            s["status"] == "failed" && s["cleanup_verified"] == true
        });
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["failure"]["code"], "render-lost");
        assert!(
            failed["failure"]["message"]
                .as_str()
                .unwrap()
                .contains("Audio may still be playing")
        );
        assert_eq!(failed["failure"]["reservation_held"], false);
        assert_eq!(failed["cleanup_verified"], true);
        assert_eq!(failed["reservation"]["held"], false);
        let events = event_order(&failed);
        assert!(events.iter().any(|e| e == "render-lost"));
        assert!(
            events.iter().position(|e| e == "cleanup-verified").unwrap()
                < events
                    .iter()
                    .position(|e| e == "reservation-released")
                    .unwrap()
        );
    }

    #[test]
    fn durable_state_recovers_live_session_after_restart_and_releases_after_exit() {
        let f = setup(1500, 300, 180);
        let started = play(&f.hub, &f.library, "ready-fixture");
        let sid = session_id(&started);
        let ready = f.hub.wait_until(&sid, 1500, |s| s["status"] == "ready");
        assert_eq!(ready["status"], "ready");
        let persisted: Value =
            serde_json::from_slice(&fs::read(&f.hub.config.state_file).unwrap()).unwrap();
        assert_eq!(persisted["schema"], STATE_SCHEMA);
        assert!(persisted["revision"].as_u64().unwrap() >= 1);
        assert_eq!(persisted["sessions"][0]["session_id"], sid.as_str());

        // Recreate the hub from the durable state file while the process remains
        // alive, simulating a daemon restart without losing ownership.
        let restarted = ArcadeLifecycleHub::new(f.hub.config.clone()).unwrap();
        let recovered = restarted.status(&f.library, Some("ready-fixture"));
        assert_eq!(recovered["sessions"][0]["session_id"], sid.as_str());
        assert_eq!(recovered["sessions"][0]["process_owned"], true);
        assert_eq!(recovered["sessions"][0]["launch_count"], 1);
        assert!(
            event_order(&recovered["sessions"][0])
                .iter()
                .any(|event| event == "state-recovered")
        );
        let stopped = restarted.quit(&sid).unwrap();
        assert_eq!(stopped["ok"], true);
        assert_eq!(stopped["session"]["status"], "stopped");
        assert_eq!(stopped["session"]["cleanup_verified"], true);
        assert_eq!(stopped["session"]["reservation"]["held"], false);
    }

    #[test]
    fn corrupt_durable_state_fails_closed_and_backup_state_recovers() {
        let f = setup(700, 300, 180);
        let state_file = f.hub.config.state_file.clone();
        fs::write(&state_file, b"{not valid json").unwrap();
        assert!(
            ArcadeLifecycleHub::new(f.hub.config.clone()).is_err(),
            "corrupt lifecycle state without backup must fail closed"
        );
        let backup = state_file.with_extension("json.bak");
        let valid = json!({
            "schema": STATE_SCHEMA,
            "revision": 7,
            "updated_at_ms": now_ms(),
            "sessions": []
        });
        fs::write(&backup, serde_json::to_vec(&valid).unwrap()).unwrap();
        let restarted = ArcadeLifecycleHub::new(f.hub.config.clone()).unwrap();
        let sessions = restarted.status(&f.library, None);
        assert_eq!(sessions["sessions"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn cmd_wrapper_plan_extracts_prefix_markers_and_managed_env() {
        let f = setup(700, 300, 180);
        let root = f._temp.path();
        let wrapper = root.join("wrapper.sh");
        let prefix = root.join("prefixes/house-party");
        let game = root.join("HouseParty.exe");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/bash\nWINE_PREFIX=\"${{WINE_PREFIX:-{}}}\nGAME=\"{}\"\n# SUNSHINE_LOG CLIENT DISCONNECTED watchdog\n",
                prefix.display(),
                game.display()
            ),
        )
        .unwrap();
        let apps_path = root.join("session-root/arcade/apps.json");
        let mut apps: Value = serde_json::from_slice(&fs::read(&apps_path).unwrap()).unwrap();
        let items = apps["apps"].as_array_mut().unwrap();
        items.push(json!({"name": "Fixture Wrapper", "cmd": wrapper.to_string_lossy()}));
        fs::write(&apps_path, serde_json::to_vec(&apps).unwrap()).unwrap();
        let title = json!({
            "id": "wrapper-fixture",
            "title": "Wrapper Fixture",
            "app": "Fixture Wrapper",
            "managed_apps": ["Fixture Wrapper"],
            "provider": "fixture",
            "store": "standalone",
            "launch_adapter": "fixture"
        });
        let planned = f.hub.plan_app_command(&title).unwrap();
        assert_eq!(
            planned.prefix.as_deref(),
            Some(prefix.to_string_lossy().as_ref())
        );
        assert!(
            planned
                .markers
                .contains(&wrapper.to_string_lossy().into_owned())
        );
        assert!(
            planned
                .markers
                .contains(&game.to_string_lossy().into_owned())
        );
        assert_eq!(
            planned.env.get("SUNSHINE_LOG").map(String::as_str),
            Some("/dev/null")
        );
        assert_eq!(
            planned
                .env
                .get("LOAM_LIFECYCLE_MANAGED")
                .map(String::as_str),
            Some("1")
        );

        #[cfg(target_os = "linux")]
        {
            // A stale process carrying the wrapper marker must be refused as an
            // existing unmanaged instance and must not be signalled by preflight.
            let mut stale = Command::new("/bin/bash")
                .arg("-c")
                .arg("sleep 30; :")
                .arg(wrapper.to_string_lossy().into_owned())
                .spawn()
                .unwrap();
            let stale_pid = stale.id() as i32;
            let prod_runtime = root.join("canvas-session-lifecycle.py");
            fs::write(
                &prod_runtime,
                include_str!("../../../scripts/canvas-session-lifecycle.py"),
            )
            .unwrap();
            fs::set_permissions(&prod_runtime, fs::Permissions::from_mode(0o755)).unwrap();
            let mut config = f.hub.config.clone();
            config.runtime = Some(prod_runtime);
            let prod_hub = Arc::new(ArcadeLifecycleHub::new(config).unwrap());
            let mut lib = f.library.clone();
            lib["titles"].as_array_mut().unwrap().push(title.clone());
            let refused = prod_hub.play(&lib, "wrapper-fixture");
            assert_eq!(refused["ok"], false);
            assert_eq!(refused["failure"]["code"], "existing-unmanaged-instance");
            assert_eq!(refused["action"], "existing-unmanaged-instance");
            assert!(process_alive(stale_pid));
            let _ = stale.kill();
            let _ = stale.wait();
        }
    }

    #[test]
    fn single_string_detached_command_is_split_for_launch() {
        let f = setup(700, 300, 180);
        let title = json!({
            "id": "single-string-fixture",
            "title": "Single String Fixture",
            "app": "Fixture Single Command",
            "managed_apps": ["Fixture Single Command"],
            "provider": "fixture",
            "store": "standalone",
            "launch_adapter": "fixture"
        });
        let planned = f.hub.plan_app_command(&title).unwrap();
        assert_eq!(planned.argv.len(), 5, "argv: {:?}", planned.argv);
        assert_eq!(planned.argv[0], "/usr/bin/retroarch");
        assert_eq!(planned.argv[1], "-f");
        assert_eq!(planned.argv[2], "-L");
        assert_eq!(planned.argv[3], "/tmp/core.so");
        assert_eq!(planned.argv[4], "/tmp/freedoom1.wad");
        assert!(planned.requires_owned_window);
        assert!(
            planned
                .markers
                .iter()
                .any(|marker| marker == "/tmp/freedoom1.wad")
        );
    }

    #[test]
    fn runtime_bridge_exec_failure_writes_receipt_and_stderr() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let bridge = root.join("canvas-session-lifecycle.py");
        fs::write(
            &bridge,
            include_str!("../../../scripts/canvas-session-lifecycle.py"),
        )
        .unwrap();
        fs::set_permissions(&bridge, fs::Permissions::from_mode(0o755)).unwrap();
        let session_dir = root.join("session");
        fs::create_dir_all(&session_dir).unwrap();
        let plan = json!({
            "schema": "fungos.arcade.lifecycle_plan.v1",
            "title_id": "freedoom",
            "session_id": "arc-diag",
            "command": ["/no/such/arcade-command"],
            "display": ":94",
            "session_dir": session_dir,
            "cleanup_prefix": null,
        });
        let plan_path = session_dir.join("plan.json");
        fs::write(&plan_path, serde_json::to_vec(&plan).unwrap()).unwrap();
        let output = Command::new("python3")
            .arg(&bridge)
            .arg("start")
            .arg(&plan_path)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(127));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("FileNotFoundError"), "stderr: {stderr}");
        let receipt: Value =
            serde_json::from_slice(&fs::read(session_dir.join("launch-receipt.json")).unwrap())
                .unwrap();
        assert_eq!(receipt["status"], "exec-failed");
        assert_eq!(receipt["error_code"], "ENOENT");
        assert!(
            receipt["error"]
                .as_str()
                .unwrap()
                .contains("FileNotFoundError")
        );
    }

    #[test]
    fn exec_failed_launch_is_actionable_with_redacted_receipt_and_no_path_leak() {
        let f = setup(700, 300, 180);
        let started = play(&f.hub, &f.library, "exec-fail-fixture");
        assert_eq!(started["ok"], true);
        let sid = session_id(&started);
        let failed = f.hub.wait_until(&sid, 2000, |s| {
            s["status"] == "failed" && s["cleanup_verified"] == true
        });
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["game_ready"], false);
        assert_eq!(failed["failure"]["code"], "launch-exec-failed");
        assert!(
            failed["failure"]["message"]
                .as_str()
                .unwrap()
                .contains("could not execute")
        );
        assert_eq!(failed["launch_receipt"]["status"], "exec-failed");
        assert_eq!(failed["launch_receipt"]["error_code"], "ENOENT");
        assert_eq!(failed["launch_receipt"]["exit_code"], 127);
        let serialized = serde_json::to_string(&failed).unwrap();
        assert!(
            serialized.contains("<host-path>"),
            "stderr not redacted: {serialized}"
        );
        assert!(
            !serialized.contains("/home/secret"),
            "host path leaked: {serialized}"
        );
        assert_eq!(failed["reservation"]["held"], false);
        let session_dir = f.state_root.join("sessions").join(&sid);
        assert!(
            !session_dir.exists(),
            "session dir should be cleaned after verified exit"
        );
        let receipts = f.state_root.join("receipts").join(format!("{sid}.json"));
        assert!(
            receipts.is_file(),
            "durable launch receipt missing: {receipts:?}"
        );
        let durable: Value = serde_json::from_slice(&fs::read(&receipts).unwrap()).unwrap();
        assert_eq!(durable["launch_receipt"]["error_code"], "ENOENT");
        let status = f.hub.status(&f.library, Some("exec-fail-fixture"));
        assert_eq!(status["runtime"]["host_lifecycle_configured"], true);
        assert_eq!(status["runtime"]["configured"], true);
        assert!(
            status["runtime"]["game_ready_means"]
                .as_str()
                .unwrap()
                .contains("host lifecycle configured is not game readiness")
        );
    }

    #[test]
    fn signal_exit_preserves_signal_semantics_and_never_fabricates_exit_code() {
        let f = setup(700, 300, 180);
        let started = play(&f.hub, &f.library, "signal-exit-fixture");
        assert_eq!(started["ok"], true);
        let sid = session_id(&started);
        let failed = f.hub.wait_until(&sid, 2000, |s| {
            s["status"] == "failed" && s["cleanup_verified"] == true
        });
        assert_eq!(failed["failure"]["code"], "process-exited");
        let message = failed["failure"]["message"].as_str().unwrap();
        assert!(
            message.contains("signal 15"),
            "signal exit not preserved in message: {message}"
        );
        assert!(failed["process_exit_code"].is_null());
        assert_eq!(failed["process_exit_signal"], 15);
        assert!(
            !failed["failure"]["message"]
                .as_str()
                .unwrap()
                .contains("/home/secret")
        );
        assert_eq!(failed["reservation"]["held"], false);
    }

    #[test]
    fn display_busy_preflight_refuses_overlap_without_signalling_anything() {
        let f = setup(700, 300, 180);
        let sessions = f.state_root.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::write(sessions.join("display-busy-busy-fixture"), b"busy").unwrap();
        let result = play(&f.hub, &f.library, "busy-fixture");
        assert_eq!(result["ok"], false);
        assert_eq!(result["action"], "display-busy");
        assert_eq!(result["failure"]["code"], "display-busy");
        assert_eq!(result["failure"]["reservation_held"], false);
    }
}
