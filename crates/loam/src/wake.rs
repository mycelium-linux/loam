//! Resident Unibus wake: exactly-once completion delivery in loamd.
//!
//! The director used to learn about worker completions from its own 2s
//! Records polling tick. This module is the resident subscriber that
//! replaces that tick for the wake path: it blocks on
//! [`Bus::wait_for_frames`] (condvar-notified on append, not a sleep
//! poll), drains completion frames from the retained log, dedupes by
//! `job_id`, and checkpoints cursor + seen-set to a state file after
//! each successful handler call.
//!
//! Exactly-once is an effect-layer property, built from at-least-once
//! delivery plus dedupe:
//!
//! - duplicate frames (hub echo of a locally retained publish, publisher
//!   retry) carry the same `job_id` and are dropped by the seen-set;
//! - a loamd restart reloads cursor + seen-set, resubscribes from the
//!   checkpointed cursor, and replays retained frames without
//!   re-delivering reviewed jobs;
//! - a handler failure checkpoints nothing for that frame, so it is
//!   redelivered on the next drain instead of being lost.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::unibus::{Bus, BusError, Frame};

/// Kind a worker completion is published as.
pub const COMPLETION_KIND: &str = "theseus.completion.v1";

/// Durable consumer state: where we are in the retained log, and which
/// jobs have already produced their one review effect.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct WakeState {
    pub cursor: Option<String>,
    pub seen: BTreeSet<String>,
}

impl WakeState {
    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Atomic checkpoint: write-then-rename so a crash mid-write keeps
    /// the previous state (replay + dedupe covers the gap).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(self).unwrap_or_default())?;
        std::fs::rename(&tmp, path)
    }
}

/// Dedupe key for one frame: the body's `job_id` (also `job-id`/`id`)
/// when present, else a content hash so identical republications still
/// dedupe.
pub fn dedupe_key(frame: &Frame) -> String {
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&frame.body) {
        for field in ["job_id", "job-id", "id"] {
            if let Some(job) = value.get(field).and_then(|v| v.as_str()) {
                if !job.is_empty() {
                    return format!("{}:{job}", frame.kind);
                }
            }
            if let Some(job) = value.get(field).and_then(|v| v.as_u64()) {
                return format!("{}:{job}", frame.kind);
            }
        }
    }
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in frame.kind.bytes().chain(frame.body.iter().copied()) {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{}:hash:{hash:016x}", frame.kind)
}

/// Outcome of one drain pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrainReport {
    /// Frames handed to the handler successfully.
    pub delivered: usize,
    /// Frames dropped because their job was already seen.
    pub deduped: usize,
    /// Cursor after the drain (checkpointed).
    pub cursor: Option<String>,
}

/// Resident wake subscriber over a retained bus.
pub struct WakeDispatcher {
    bus: Arc<dyn Bus>,
    kinds: Vec<String>,
    state_path: PathBuf,
    state: Mutex<WakeState>,
}

impl WakeDispatcher {
    pub fn new(bus: Arc<dyn Bus>, kinds: Vec<String>, state_path: PathBuf) -> Self {
        let state = WakeState::load(&state_path);
        Self {
            bus,
            kinds,
            state_path,
            state: Mutex::new(state),
        }
    }

    pub fn cursor(&self) -> Option<String> {
        self.state.lock().ok().and_then(|state| state.cursor.clone())
    }

    pub fn seen_count(&self) -> usize {
        self.state.lock().map(|state| state.seen.len()).unwrap_or(0)
    }

    /// Drain every retained frame past the cursor, one at a time so a
    /// handler failure checkpoints nothing for the failing frame.
    /// Stale cursor (predates retention) resets to the retained head;
    /// the seen-set still prevents double review of replayed jobs.
    pub fn drain_once(
        &self,
        handler: &mut dyn FnMut(&Frame) -> Result<(), String>,
    ) -> Result<DrainReport, BusError> {
        let mut report = DrainReport::default();
        loop {
            let cursor = self.cursor();
            let page = match self.bus.poll(&self.kinds, cursor.as_deref(), 1) {
                Ok(page) => page,
                Err(BusError::Stale) => {
                    if let Ok(mut state) = self.state.lock() {
                        state.cursor = None;
                        let _ = state.save(&self.state_path);
                    }
                    continue;
                }
                Err(error) => return Err(error),
            };
            let Some(frame) = page.frames.into_iter().next() else {
                // Caught up: checkpoint the tail cursor so a restart
                // resubscribes here instead of replaying the window.
                if page.next != cursor {
                    if let Ok(mut state) = self.state.lock() {
                        state.cursor = page.next.clone();
                        let _ = state.save(&self.state_path);
                    }
                }
                report.cursor = self.cursor();
                return Ok(report);
            };
            let key = dedupe_key(&frame);
            let already_seen = self
                .state
                .lock()
                .map(|state| state.seen.contains(&key))
                .unwrap_or(false);
            if already_seen {
                report.deduped += 1;
            } else {
                // Handler first, checkpoint after: a crash between the
                // effect and the checkpoint replays the frame, and the
                // review record itself is keyed by job_id downstream.
                handler(&frame).map_err(|_| BusError::Unavailable)?;
                report.delivered += 1;
            }
            if let Ok(mut state) = self.state.lock() {
                state.seen.insert(key);
                state.cursor = page.next.clone();
                let _ = state.save(&self.state_path);
            }
        }
    }

    /// Resident loop: block on the retained log, drain on wake.
    /// Returns when `stop` is set. Handler errors back off briefly and
    /// retry the same frame (nothing was checkpointed for it).
    pub fn run(
        &self,
        stop: &AtomicBool,
        handler: &mut dyn FnMut(&Frame) -> Result<(), String>,
    ) {
        while !stop.load(Ordering::Acquire) {
            match self.drain_once(handler) {
                Ok(_) => {
                    let cursor = self.cursor();
                    self.bus
                        .wait_for_frames(cursor.as_deref(), Duration::from_secs(30));
                }
                Err(BusError::Unavailable) => {
                    std::thread::sleep(Duration::from_millis(250));
                }
                Err(error) => {
                    tracing::warn!("wake drain failed: {error}");
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        }
    }

    /// Spawn the resident loop on its own thread.
    pub fn spawn<F>(self: Arc<Self>, handler: F) -> (Arc<AtomicBool>, std::thread::JoinHandle<()>)
    where
        F: FnMut(&Frame) -> Result<(), String> + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("unibus-wake".into())
            .spawn(move || {
                let mut handler = handler;
                self.run(&flag, &mut handler);
            })
            .expect("spawn unibus wake thread");
        (stop, handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unibus::MemoryBus;

    fn completion(job: &str) -> Vec<u8> {
        serde_json::json!({
            "job_id": job,
            "task_id": format!("task-{job}"),
            "status": "ACCEPTED",
            "evidence": "artifact x",
            "artifact": "cid-x",
        })
        .to_string()
        .into_bytes()
    }

    fn temp_state(tag: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        std::env::temp_dir().join(format!(
            "soil-wake-{tag}-{}-{stamp}.json",
            std::process::id()
        ))
    }

    #[test]
    fn duplicate_job_id_is_delivered_exactly_once() {
        let bus = Arc::new(MemoryBus::default());
        bus.publish(COMPLETION_KIND, &completion("job-1"), None, 0).unwrap();
        bus.publish(COMPLETION_KIND, &completion("job-1"), None, 0).unwrap();
        bus.publish(COMPLETION_KIND, &completion("job-2"), None, 0).unwrap();
        let path = temp_state("dedupe");
        let dispatcher = WakeDispatcher::new(
            bus as Arc<dyn Bus>,
            vec![COMPLETION_KIND.to_string()],
            path.clone(),
        );
        let mut reviewed = Vec::new();
        let report = dispatcher
            .drain_once(&mut |frame| {
                reviewed.push(dedupe_key(frame));
                Ok(())
            })
            .unwrap();
        assert_eq!(report.delivered, 2);
        assert_eq!(report.deduped, 1);
        assert_eq!(reviewed.len(), 2);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn restart_resubscribe_replays_without_double_review() {
        let bus = Arc::new(MemoryBus::default());
        // Frame published while the consumer is down: retained, not lost.
        bus.publish(COMPLETION_KIND, &completion("job-1"), None, 0).unwrap();
        let path = temp_state("restart");
        {
            let dispatcher = WakeDispatcher::new(
                Arc::clone(&bus) as Arc<dyn Bus>,
                vec![COMPLETION_KIND.to_string()],
                path.clone(),
            );
            let report = dispatcher.drain_once(&mut |_| Ok(())).unwrap();
            assert_eq!(report.delivered, 1);
        }
        // Simulated loamd restart + resubscribe from scratch cursor:
        // replay reaches the seen-set and dedupes.
        let mut state = WakeState::load(&path);
        state.cursor = Some("0".to_string());
        state.save(&path).unwrap();
        let dispatcher = WakeDispatcher::new(
            bus as Arc<dyn Bus>,
            vec![COMPLETION_KIND.to_string()],
            path.clone(),
        );
        let mut reviewed = 0;
        let report = dispatcher
            .drain_once(&mut |_| {
                reviewed += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(report.delivered, 0);
        assert_eq!(report.deduped, 1);
        assert_eq!(reviewed, 0);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn handler_failure_checkpoints_nothing_and_redelivers() {
        let bus = Arc::new(MemoryBus::default());
        bus.publish(COMPLETION_KIND, &completion("job-9"), None, 0).unwrap();
        let path = temp_state("failure");
        let dispatcher = WakeDispatcher::new(
            bus as Arc<dyn Bus>,
            vec![COMPLETION_KIND.to_string()],
            path.clone(),
        );
        assert!(dispatcher
            .drain_once(&mut |_| Err("review store down".to_string()))
            .is_err());
        assert_eq!(dispatcher.seen_count(), 0);
        let report = dispatcher.drain_once(&mut |_| Ok(())).unwrap();
        assert_eq!(report.delivered, 1);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn resident_loop_wakes_on_publish_not_on_tick() {
        let bus = Arc::new(MemoryBus::default());
        let path = temp_state("resident");
        let dispatcher = Arc::new(WakeDispatcher::new(
            Arc::clone(&bus) as Arc<dyn Bus>,
            vec![COMPLETION_KIND.to_string()],
            path.clone(),
        ));
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let (stop, handle) = dispatcher.spawn(move |frame| {
            let _ = tx.send(dedupe_key(frame));
            Ok(())
        });
        std::thread::sleep(Duration::from_millis(50));
        let started = std::time::Instant::now();
        bus.publish(COMPLETION_KIND, &completion("job-live"), None, 0).unwrap();
        let key = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("resident wake must deliver");
        assert!(key.contains("job-live"), "{key}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "wake latency {:?} looks like a polling tick",
            started.elapsed()
        );
        stop.store(true, Ordering::Release);
        // Nudge the waiter so the loop observes the stop flag.
        bus.publish(COMPLETION_KIND, &completion("job-stop"), None, 0).unwrap();
        let _ = handle.join();
        let _ = std::fs::remove_file(path);
    }
}
