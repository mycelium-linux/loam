//! Native live-image-to-live-image VPN control IPC.
//!
//! Two separate Loam live images (a VPN provider image and an acquisition
//! image) import `soil:vpn/ipc@0.1.0`. The host broker sits between them with a
//! bounded MPSC queue, host-assigned request ids, explicit cancellation,
//! admission ACL, provider generation fencing, qualified reactivation, and
//! expiring positive network leases. Only tiny control metadata crosses the
//! mailbox; payload traffic stays in the isolated data plane.
//!
//! The broker is deliberately testable with a memory enforcer and can be
//! attached to the kernel-resident [`crate::vpn_netns`] enforcer for a real
//! disposable namespace.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use wasmtime::component::{HasSelf, Linker};

use crate::{host::WasiHost, vpn_netns};

wasmtime::component::bindgen!({
    path: "../../wit/soil-vpn.wit",
    world: "host",
});

pub use self::soil::vpn::ipc as api;

/// Largest control record either side may put in the mailbox. This is not a
/// data-plane ceiling: payload bytes must never cross this interface.
pub const MAX_CONTROL_BYTES: usize = 4 * 1024;
/// Default bounded MPSC queue depth.
pub const DEFAULT_QUEUE_CAPACITY: usize = 8;
/// Largest positive lease TTL accepted by the broker.
pub const MAX_LEASE_TTL_MS: u64 = 60 * 60 * 1000;
/// Maximum positive lease lifetime granted by the broker.
pub const MAX_PROVIDER_HEARTBEAT_MS: u64 = 60 * 1000;

#[derive(Clone, Debug)]
pub struct ProfileGrant {
    pub profile_id: String,
    pub allowed_cidrs: Vec<String>,
    pub max_ttl_ms: u64,
}

#[derive(Clone, Debug)]
pub struct BrokerConfig {
    pub provider_id: String,
    pub allowed_consumers: BTreeSet<String>,
    pub profiles: BTreeMap<String, ProfileGrant>,
    pub queue_capacity: usize,
    pub initial_generation: u64,
}

impl BrokerConfig {
    pub fn new(provider_id: impl Into<String>) -> Self {
        Self {
            provider_id: provider_id.into(),
            allowed_consumers: BTreeSet::new(),
            profiles: BTreeMap::new(),
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            initial_generation: 1,
        }
    }

    pub fn allow_consumer(mut self, principal: impl Into<String>) -> Self {
        self.allowed_consumers.insert(principal.into());
        self
    }

    pub fn profile(
        mut self,
        profile_id: impl Into<String>,
        allowed_cidrs: impl IntoIterator<Item = String>,
        max_ttl_ms: u64,
    ) -> Self {
        let profile_id = profile_id.into();
        self.profiles.insert(
            profile_id.clone(),
            ProfileGrant {
                profile_id,
                allowed_cidrs: allowed_cidrs.into_iter().collect(),
                max_ttl_ms: max_ttl_ms.clamp(1, MAX_LEASE_TTL_MS),
            },
        );
        self
    }

    pub fn queue_capacity(mut self, capacity: usize) -> Self {
        self.queue_capacity = capacity.clamp(1, 256);
        self
    }
}

/// Host-attested endpoint role. Set by the Loam host when linking a live image,
/// never by guest input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VpnRole {
    Consumer,
    Provider,
}

/// One live image's host-owned link to the broker.
#[derive(Clone)]
pub struct VpnLink {
    pub broker: Arc<VpnBroker>,
    pub role: VpnRole,
    pub principal: String,
    pub provider_id: String,
    pub generation: u64,
}

impl std::fmt::Debug for VpnLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VpnLink")
            .field("role", &self.role)
            .field("principal", &self.principal)
            .field("provider_id", &self.provider_id)
            .field("generation", &self.generation)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaseGrant {
    pub lease_id: String,
    pub provider_id: String,
    pub profile_id: String,
    pub consumer: String,
    pub generation: u64,
    pub allowed_cidrs: Vec<String>,
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
}

/// Independent host/kernel egress switch. A real deployment uses the netns
/// implementation; tests can inspect the memory implementation.
pub trait EgressEnforcer: Send + Sync {
    fn prepare(
        &self,
        provider_id: &str,
        generation: u64,
        allowed_cidrs: &[String],
    ) -> Result<(), String>;
    fn grant(&self, lease: &LeaseGrant, ttl_ms: u64) -> Result<(), String>;
    fn renew(&self, lease: &LeaseGrant, ttl_ms: u64) -> Result<(), String>;
    fn revoke(&self, lease: &LeaseGrant) -> Result<(), String>;
    fn revoke_all(&self, provider_id: &str, generation: u64) -> Result<(), String>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnforcerEvent {
    Prepare {
        provider_id: String,
        generation: u64,
    },
    Grant {
        lease_id: String,
        ttl_ms: u64,
        cidrs: Vec<String>,
    },
    Renew {
        lease_id: String,
        ttl_ms: u64,
    },
    Revoke {
        lease_id: String,
    },
    RevokeAll {
        provider_id: String,
        generation: u64,
    },
}

/// In-memory dead switch used by unit tests and deterministic proofs.
#[derive(Default)]
pub struct MemoryEnforcer {
    events: Mutex<Vec<EnforcerEvent>>,
    active: Mutex<BTreeMap<String, Vec<String>>>,
}

impl MemoryEnforcer {
    pub fn events(&self) -> Vec<EnforcerEvent> {
        self.events
            .lock()
            .map(|events| events.clone())
            .unwrap_or_default()
    }

    pub fn active(&self) -> BTreeMap<String, Vec<String>> {
        self.active
            .lock()
            .map(|active| active.clone())
            .unwrap_or_default()
    }
}

impl EgressEnforcer for MemoryEnforcer {
    fn prepare(
        &self,
        provider_id: &str,
        generation: u64,
        _allowed: &[String],
    ) -> Result<(), String> {
        self.events
            .lock()
            .map_err(|_| "enforcer poisoned".to_string())?
            .push(EnforcerEvent::Prepare {
                provider_id: provider_id.to_string(),
                generation,
            });
        Ok(())
    }

    fn grant(&self, lease: &LeaseGrant, ttl_ms: u64) -> Result<(), String> {
        self.events
            .lock()
            .map_err(|_| "enforcer poisoned".to_string())?
            .push(EnforcerEvent::Grant {
                lease_id: lease.lease_id.clone(),
                ttl_ms,
                cidrs: lease.allowed_cidrs.clone(),
            });
        self.active
            .lock()
            .map_err(|_| "enforcer poisoned".to_string())?
            .insert(lease.lease_id.clone(), lease.allowed_cidrs.clone());
        Ok(())
    }

    fn renew(&self, lease: &LeaseGrant, ttl_ms: u64) -> Result<(), String> {
        self.events
            .lock()
            .map_err(|_| "enforcer poisoned".to_string())?
            .push(EnforcerEvent::Renew {
                lease_id: lease.lease_id.clone(),
                ttl_ms,
            });
        Ok(())
    }

    fn revoke(&self, lease: &LeaseGrant) -> Result<(), String> {
        self.events
            .lock()
            .map_err(|_| "enforcer poisoned".to_string())?
            .push(EnforcerEvent::Revoke {
                lease_id: lease.lease_id.clone(),
            });
        self.active
            .lock()
            .map_err(|_| "enforcer poisoned".to_string())?
            .remove(&lease.lease_id);
        Ok(())
    }

    fn revoke_all(&self, provider_id: &str, generation: u64) -> Result<(), String> {
        self.events
            .lock()
            .map_err(|_| "enforcer poisoned".to_string())?
            .push(EnforcerEvent::RevokeAll {
                provider_id: provider_id.to_string(),
                generation,
            });
        self.active
            .lock()
            .map_err(|_| "enforcer poisoned".to_string())?
            .clear();
        Ok(())
    }
}

/// Kernel nftables enforcer bound to one disposable namespace.
pub struct NetnsEgressEnforcer {
    namespace: String,
    tunnel_if: String,
    underlay_if: String,
    endpoint: String,
    endpoint_port: u16,
}

impl NetnsEgressEnforcer {
    pub fn new(
        namespace: impl Into<String>,
        tunnel_if: impl Into<String>,
        underlay_if: impl Into<String>,
        endpoint: impl Into<String>,
        endpoint_port: u16,
    ) -> Self {
        Self {
            namespace: namespace.into(),
            tunnel_if: tunnel_if.into(),
            underlay_if: underlay_if.into(),
            endpoint: endpoint.into(),
            endpoint_port,
        }
    }

    pub fn init(&self) -> Result<String, String> {
        vpn_netns::init(
            &self.namespace,
            &self.tunnel_if,
            &self.underlay_if,
            &self.endpoint,
            self.endpoint_port,
        )
    }
}

impl EgressEnforcer for NetnsEgressEnforcer {
    fn prepare(
        &self,
        _provider_id: &str,
        _generation: u64,
        _allowed: &[String],
    ) -> Result<(), String> {
        self.init().map(|_| ())
    }

    fn grant(&self, lease: &LeaseGrant, ttl_ms: u64) -> Result<(), String> {
        vpn_netns::grant(&self.namespace, &lease.allowed_cidrs, ttl_ms).map(|_| ())
    }

    fn renew(&self, lease: &LeaseGrant, ttl_ms: u64) -> Result<(), String> {
        vpn_netns::grant(&self.namespace, &lease.allowed_cidrs, ttl_ms).map(|_| ())
    }

    fn revoke(&self, lease: &LeaseGrant) -> Result<(), String> {
        vpn_netns::revoke(&self.namespace, &lease.allowed_cidrs).map(|_| ())
    }

    fn revoke_all(&self, _provider_id: &str, _generation: u64) -> Result<(), String> {
        vpn_netns::revoke_all(&self.namespace).map(|_| ())
    }
}

#[derive(Clone, Debug)]
struct PendingRequest {
    request: api::Request,
    consumer: String,
}

#[derive(Clone, Debug)]
struct LeaseRecord {
    lease: LeaseGrant,
    ttl_ms: u64,
}

struct BrokerState {
    config: BrokerConfig,
    generation: u64,
    phase: api::Phase,
    qualified: bool,
    heartbeat_expires_at_ms: Option<u64>,
    queue: VecDeque<u64>,
    pending: BTreeMap<u64, PendingRequest>,
    terminal: BTreeMap<u64, Result<Option<api::Reply>, api::Error>>,
    leases: BTreeMap<String, LeaseRecord>,
    next_request_id: u64,
    next_lease_id: u64,
}

/// Host-owned broker. One broker can serve multiple consumer link handles and
/// one active provider generation; MPSC is represented by the bounded queue of
/// consumer request ids and a single provider drain.
pub struct VpnBroker {
    state: Mutex<BrokerState>,
    enforcer: Arc<dyn EgressEnforcer>,
}

impl VpnBroker {
    pub fn new(config: BrokerConfig, enforcer: Arc<dyn EgressEnforcer>) -> Arc<Self> {
        let capacity = config.queue_capacity.clamp(1, 256);
        let generation = config.initial_generation.max(1);
        Arc::new(Self {
            state: Mutex::new(BrokerState {
                config,
                generation,
                phase: api::Phase::Stopped,
                qualified: false,
                heartbeat_expires_at_ms: None,
                queue: VecDeque::with_capacity(capacity),
                pending: BTreeMap::new(),
                terminal: BTreeMap::new(),
                leases: BTreeMap::new(),
                next_request_id: 1,
                next_lease_id: 1,
            }),
            enforcer,
        })
    }

    pub fn provider_id(&self) -> String {
        self.state
            .lock()
            .map(|state| state.config.provider_id.clone())
            .unwrap_or_default()
    }

    pub fn current_generation(&self) -> u64 {
        self.state.lock().map(|state| state.generation).unwrap_or(0)
    }

    pub fn queue_capacity(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.config.queue_capacity)
            .unwrap_or(0)
    }

    pub fn tick(&self) {
        self.tick_at(now_ms());
    }

    pub fn tick_at(&self, now: u64) {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return,
        };
        let expired_leases: Vec<String> = state
            .leases
            .iter()
            .filter(|(_, record)| record.lease.expires_at_ms <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for lease_id in expired_leases {
            if let Some(record) = state.leases.remove(&lease_id) {
                let _ = self.enforcer.revoke(&record.lease);
            }
        }
        if state.qualified
            && state
                .heartbeat_expires_at_ms
                .is_some_and(|expires| expires <= now)
        {
            state.heartbeat_expires_at_ms = None;
            fence_locked(&mut state, &self.enforcer);
        }
    }

    /// Explicit provider restart / tunnel loss / heartbeat expiry fence. The
    /// caller decides why; the broker advances generation, drops qualification,
    /// cancels pending work, and revokes every positive lease.
    pub fn restart_provider(&self) -> u64 {
        self.fence("restart")
    }

    pub fn tunnel_lost(&self) -> u64 {
        self.fence("tunnel-loss")
    }

    pub fn provider_lost(&self) -> u64 {
        self.fence("provider-lost")
    }

    pub fn supervisor_crash(&self) -> u64 {
        self.fence("supervisor-crash")
    }

    fn fence(&self, _reason: &str) -> u64 {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return 0,
        };
        fence_locked(&mut state, &self.enforcer);
        state.generation
    }

    pub fn disconnect_consumer(&self, principal: &str) {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return,
        };
        let leases: Vec<String> = state
            .leases
            .iter()
            .filter(|(_, record)| record.lease.consumer == principal)
            .map(|(id, _)| id.clone())
            .collect();
        for lease_id in leases {
            if let Some(record) = state.leases.remove(&lease_id) {
                let _ = self.enforcer.revoke(&record.lease);
            }
        }
        let pending: Vec<u64> = state
            .pending
            .iter()
            .filter(|(_, request)| request.consumer == principal)
            .map(|(id, _)| *id)
            .collect();
        for id in pending {
            state.pending.remove(&id);
            state.terminal.insert(id, Err(api::Error::Unavailable));
        }
        let alive: BTreeSet<u64> = state.pending.keys().copied().collect();
        state.queue.retain(|id| alive.contains(id));
    }

    pub fn active_lease_count(&self) -> usize {
        self.state
            .lock()
            .map(|mut state| {
                let now = now_ms();
                state
                    .leases
                    .retain(|_, record| record.lease.expires_at_ms > now);
                state.leases.len()
            })
            .unwrap_or(0)
    }

    pub fn enforcer(&self) -> &Arc<dyn EgressEnforcer> {
        &self.enforcer
    }
}

fn fence_locked(state: &mut BrokerState, enforcer: &Arc<dyn EgressEnforcer>) {
    state.generation = state.generation.saturating_add(1);
    state.phase = api::Phase::Failed;
    state.qualified = false;
    state.heartbeat_expires_at_ms = None;
    let _ = enforcer.revoke_all(&state.config.provider_id, state.generation);
    state.leases.clear();
    state.queue.clear();
    let pending: Vec<u64> = state.pending.keys().copied().collect();
    for id in pending {
        state.pending.remove(&id);
        state.terminal.insert(id, Err(api::Error::Stale));
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn validate_bounded(value: &str, _what: &str) -> Result<(), api::Error> {
    if value.is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
        return Err(api::Error::Invalid);
    }
    Ok(())
}

fn validate_payload(payload: &[u8]) -> Result<(), api::Error> {
    if payload.len() > MAX_CONTROL_BYTES {
        return Err(api::Error::OverBudget);
    }
    Ok(())
}

fn role_error() -> api::Error {
    api::Error::Denied
}

fn link_role(link: &VpnLink) -> api::Role {
    match link.role {
        VpnRole::Consumer => api::Role::Consumer,
        VpnRole::Provider => api::Role::Provider,
    }
}

fn require_current_generation(link: &VpnLink, state: &BrokerState) -> Result<(), api::Error> {
    if link.provider_id != state.config.provider_id {
        return Err(api::Error::Denied);
    }
    if link.generation != state.generation {
        return Err(api::Error::Stale);
    }
    Ok(())
}

/// `soil:vpn/ipc` host implementation for one live image link.
#[derive(Clone)]
pub struct VpnHost {
    link: VpnLink,
}

impl VpnHost {
    pub fn new(link: VpnLink) -> Self {
        Self { link }
    }
}

pub fn add_to_linker<T>(linker: &mut Linker<T>) -> anyhow::Result<()>
where
    T: api::Host + 'static,
{
    api::add_to_linker::<T, HasSelf<T>>(linker, |state| state)?;
    Ok(())
}

impl api::Host for VpnHost {
    fn submit(&mut self, request: api::SubmitRequest) -> Result<api::Submitted, api::Error> {
        self.link.broker.tick();
        let now = now_ms();
        let mut state = self.link.broker.state.lock().map_err(|_| api::Error::Io)?;
        authorize_consumer_with_enforcer(&self.link, &mut state, now, &self.link.broker.enforcer)?;
        validate_bounded(&request.provider_id, "provider-id")?;
        validate_bounded(&request.profile_id, "profile-id")?;
        validate_payload(&request.payload)?;
        if request.provider_id != state.config.provider_id {
            return Err(api::Error::Denied);
        }
        let profile = state
            .config
            .profiles
            .get(&request.profile_id)
            .cloned()
            .ok_or(api::Error::Denied)?;
        if request.ttl_ms == 0 || request.ttl_ms > profile.max_ttl_ms {
            return Err(api::Error::Invalid);
        }
        if request.generation != state.generation {
            return Err(api::Error::Stale);
        }
        if state.pending.len() >= state.config.queue_capacity
            || state.queue.len() >= state.config.queue_capacity
        {
            return Err(api::Error::Busy);
        }
        let request_id = state.next_request_id;
        state.next_request_id = state.next_request_id.saturating_add(1);
        let queued = api::Request {
            request_id,
            provider_id: request.provider_id.clone(),
            profile_id: request.profile_id.clone(),
            generation: request.generation,
            operation: request.operation,
            lease_id: request.lease_id.clone(),
            ttl_ms: request.ttl_ms,
            payload: request.payload.clone(),
        };
        state.pending.insert(
            request_id,
            PendingRequest {
                request: queued,
                consumer: self.link.principal.clone(),
            },
        );
        state.queue.push_back(request_id);
        Ok(api::Submitted {
            request_id,
            provider_id: self.link.provider_id.clone(),
            generation: state.generation,
        })
    }

    fn poll(&mut self, request_id: u64) -> Result<Option<api::Reply>, api::Error> {
        self.link.broker.tick();
        let mut state = self.link.broker.state.lock().map_err(|_| api::Error::Io)?;
        if self.link.role != VpnRole::Consumer {
            return Err(role_error());
        }
        if let Some(result) = state.terminal.remove(&request_id) {
            if let Some(pending) = state.pending.remove(&request_id)
                && pending.consumer != self.link.principal
            {
                state.pending.insert(request_id, pending);
                return Err(api::Error::Denied);
            }
            state.queue.retain(|id| *id != request_id);
            return result;
        }
        match state.pending.get(&request_id) {
            Some(pending) if pending.consumer == self.link.principal => Ok(None),
            Some(_) => Err(api::Error::Denied),
            None => Err(api::Error::Stale),
        }
    }

    fn cancel(&mut self, request_id: u64, generation: u64) -> Result<bool, api::Error> {
        self.link.broker.tick();
        let mut state = self.link.broker.state.lock().map_err(|_| api::Error::Io)?;
        if self.link.role != VpnRole::Consumer {
            return Err(role_error());
        }
        require_current_generation(&self.link, &state)?;
        if generation != state.generation {
            return Err(api::Error::Stale);
        }
        let Some(pending) = state.pending.get(&request_id) else {
            return Ok(false);
        };
        if pending.consumer != self.link.principal {
            return Err(api::Error::Denied);
        }
        state.pending.remove(&request_id);
        state.queue.retain(|id| *id != request_id);
        state
            .terminal
            .insert(request_id, Err(api::Error::Cancelled));
        Ok(true)
    }

    fn renew_lease(
        &mut self,
        lease_id: String,
        generation: u64,
        ttl_ms: u64,
    ) -> Result<api::Lease, api::Error> {
        self.link.broker.tick();
        let now = now_ms();
        let mut state = self.link.broker.state.lock().map_err(|_| api::Error::Io)?;
        authorize_consumer_with_enforcer(&self.link, &mut state, now, &self.link.broker.enforcer)?;
        if generation != state.generation {
            return Err(api::Error::Stale);
        }
        let Some(record) = state.leases.get(&lease_id) else {
            return Err(api::Error::Expired);
        };
        if record.lease.consumer != self.link.principal
            || record.lease.generation != state.generation
        {
            return Err(api::Error::Stale);
        }
        let Some(profile) = state.config.profiles.get(&record.lease.profile_id) else {
            return Err(api::Error::Denied);
        };
        if ttl_ms == 0 || ttl_ms > profile.max_ttl_ms {
            return Err(api::Error::Invalid);
        }
        let mut lease = record.lease.clone();
        lease.expires_at_ms = now.saturating_add(ttl_ms);
        let enforcer = Arc::clone(&self.link.broker.enforcer);
        enforcer.renew(&lease, ttl_ms).map_err(|_| api::Error::Io)?;
        if let Some(record) = state.leases.get_mut(&lease_id) {
            record.lease = lease.clone();
            record.ttl_ms = ttl_ms;
        }
        Ok(lease_into_api(lease))
    }

    fn revoke_lease(&mut self, lease_id: String, generation: u64) -> Result<bool, api::Error> {
        self.link.broker.tick();
        let mut state = self.link.broker.state.lock().map_err(|_| api::Error::Io)?;
        if self.link.role != VpnRole::Consumer {
            return Err(role_error());
        }
        require_current_generation(&self.link, &state)?;
        if generation != state.generation {
            return Err(api::Error::Stale);
        }
        let Some(record) = state.leases.get(&lease_id).cloned() else {
            return Ok(false);
        };
        if record.lease.consumer != self.link.principal {
            return Err(api::Error::Denied);
        }
        let enforcer = Arc::clone(&self.link.broker.enforcer);
        enforcer.revoke(&record.lease).map_err(|_| api::Error::Io)?;
        state.leases.remove(&lease_id);
        Ok(true)
    }

    fn qualify_provider(
        &mut self,
        attestation: api::Attestation,
    ) -> Result<api::BrokerStatus, api::Error> {
        self.link.broker.tick();
        let mut state = self.link.broker.state.lock().map_err(|_| api::Error::Io)?;
        if self.link.role != VpnRole::Provider {
            return Err(role_error());
        }
        if self.link.provider_id != state.config.provider_id
            || attestation.provider_id != state.config.provider_id
        {
            return Err(api::Error::Denied);
        }
        if self.link.generation != state.generation || attestation.generation != state.generation {
            return Err(api::Error::Stale);
        }
        if attestation.namespace.is_empty()
            || attestation.namespace == "host"
            || attestation.namespace == "1"
        {
            return Err(api::Error::NotIsolated);
        }
        if !attestation.tunnel_up
            || !attestation.default_deny_verified
            || !attestation.dns_leak_blocked
            || !attestation.ipv6_leak_blocked
            || !attestation.udp_leak_blocked
            || attestation.direct_fallback_used
            || attestation.host_network_mutated
            || !attestation.tunnel_loss_failed_closed
        {
            return Err(api::Error::TunnelLost);
        }
        let allowed: Vec<String> = state
            .config
            .profiles
            .values()
            .flat_map(|profile| profile.allowed_cidrs.iter().cloned())
            .collect();
        self.link
            .broker
            .enforcer
            .prepare(&state.config.provider_id, state.generation, &allowed)
            .map_err(|_| api::Error::Io)?;
        state.qualified = true;
        state.phase = api::Phase::Up;
        Ok(status_locked(&state, &self.link.principal))
    }

    fn heartbeat(
        &mut self,
        provider_id: String,
        generation: u64,
        ttl_ms: u64,
    ) -> Result<u64, api::Error> {
        self.link.broker.tick();
        let now = now_ms();
        let mut state = self.link.broker.state.lock().map_err(|_| api::Error::Io)?;
        if self.link.role != VpnRole::Provider {
            return Err(role_error());
        }
        if provider_id != state.config.provider_id || provider_id != self.link.provider_id {
            return Err(api::Error::Denied);
        }
        require_current_generation(&self.link, &state)?;
        if generation != state.generation {
            return Err(api::Error::Stale);
        }
        if !state.qualified {
            return Err(api::Error::Unavailable);
        }
        if ttl_ms == 0 || ttl_ms > MAX_PROVIDER_HEARTBEAT_MS {
            return Err(api::Error::Invalid);
        }
        let expires = now.saturating_add(ttl_ms);
        state.heartbeat_expires_at_ms = Some(expires);
        Ok(expires)
    }

    fn next_request(
        &mut self,
        provider_id: String,
        generation: u64,
    ) -> Result<Option<api::Request>, api::Error> {
        self.link.broker.tick();
        let now = now_ms();
        let mut state = self.link.broker.state.lock().map_err(|_| api::Error::Io)?;
        if self.link.role != VpnRole::Provider {
            return Err(role_error());
        }
        if provider_id != state.config.provider_id || provider_id != self.link.provider_id {
            return Err(api::Error::Denied);
        }
        require_current_generation(&self.link, &state)?;
        if generation != state.generation {
            return Err(api::Error::Stale);
        }
        if !state.qualified || state.phase != api::Phase::Up {
            return Err(api::Error::Unavailable);
        }
        if state
            .heartbeat_expires_at_ms
            .is_none_or(|expires| expires <= now)
        {
            fence_locked(&mut state, &self.link.broker.enforcer);
            return Err(api::Error::Expired);
        }
        while let Some(request_id) = state.queue.pop_front() {
            let Some(pending) = state.pending.get(&request_id) else {
                continue;
            };
            if pending.request.generation != state.generation {
                state.pending.remove(&request_id);
                state.terminal.insert(request_id, Err(api::Error::Stale));
                continue;
            }
            return Ok(Some(pending.request.clone()));
        }
        Ok(None)
    }

    fn complete_request(&mut self, reply: api::Reply) -> Result<api::BrokerStatus, api::Error> {
        self.link.broker.tick();
        let now = now_ms();
        let mut state = self.link.broker.state.lock().map_err(|_| api::Error::Io)?;
        if self.link.role != VpnRole::Provider {
            return Err(role_error());
        }
        if self.link.provider_id != state.config.provider_id
            || reply.provider_id != state.config.provider_id
        {
            return Err(api::Error::Denied);
        }
        require_current_generation(&self.link, &state)?;
        if reply.generation != state.generation {
            return Err(api::Error::Stale);
        }
        validate_payload(&reply.payload)?;
        if reply.detail.len() > 256 || reply.detail.chars().any(char::is_control) {
            return Err(api::Error::Invalid);
        }
        let Some(pending) = state.pending.get(&reply.request_id).cloned() else {
            return Err(api::Error::Conflict);
        };
        if pending.request.generation != state.generation {
            state.pending.remove(&reply.request_id);
            state
                .terminal
                .insert(reply.request_id, Err(api::Error::Stale));
            return Err(api::Error::Stale);
        }
        if !state.qualified || state.phase != api::Phase::Up {
            return Err(api::Error::Unavailable);
        }
        if state
            .heartbeat_expires_at_ms
            .is_none_or(|expires| expires <= now)
        {
            fence_locked(&mut state, &self.link.broker.enforcer);
            return Err(api::Error::Expired);
        }
        let mut out_reply = reply.clone();
        if pending.request.operation == api::Operation::AcquireLease && reply.granted {
            let Some(profile) = state
                .config
                .profiles
                .get(&pending.request.profile_id)
                .cloned()
            else {
                state.pending.remove(&reply.request_id);
                state
                    .terminal
                    .insert(reply.request_id, Err(api::Error::Denied));
                return Err(api::Error::Denied);
            };
            if pending.request.ttl_ms == 0 || pending.request.ttl_ms > profile.max_ttl_ms {
                state.pending.remove(&reply.request_id);
                state
                    .terminal
                    .insert(reply.request_id, Err(api::Error::Invalid));
                return Err(api::Error::Invalid);
            }
            let lease_id = format!("lease-{}", state.next_lease_id);
            state.next_lease_id = state.next_lease_id.saturating_add(1);
            let lease = LeaseGrant {
                lease_id: lease_id.clone(),
                provider_id: state.config.provider_id.clone(),
                profile_id: pending.request.profile_id.clone(),
                consumer: pending.consumer.clone(),
                generation: state.generation,
                allowed_cidrs: profile.allowed_cidrs.clone(),
                issued_at_ms: now,
                expires_at_ms: now.saturating_add(pending.request.ttl_ms),
            };
            self.link
                .broker
                .enforcer
                .grant(&lease, pending.request.ttl_ms)
                .map_err(|_| api::Error::Io)?;
            state.leases.insert(
                lease_id.clone(),
                LeaseRecord {
                    lease,
                    ttl_ms: pending.request.ttl_ms,
                },
            );
            out_reply.lease_id = Some(lease_id);
        }
        state.pending.remove(&reply.request_id);
        state.queue.retain(|id| *id != reply.request_id);
        state.terminal.insert(reply.request_id, Ok(Some(out_reply)));
        Ok(status_locked(&state, &self.link.principal))
    }

    fn broker_state(&mut self, provider_id: String) -> Result<api::BrokerStatus, api::Error> {
        self.link.broker.tick();
        let state = self.link.broker.state.lock().map_err(|_| api::Error::Io)?;
        if provider_id != state.config.provider_id {
            return Err(api::Error::Denied);
        }
        match self.link.role {
            VpnRole::Consumer => {
                if !state
                    .config
                    .allowed_consumers
                    .contains(&self.link.principal)
                {
                    return Err(api::Error::Denied);
                }
            }
            VpnRole::Provider => {
                if self.link.provider_id != provider_id {
                    return Err(api::Error::Denied);
                }
            }
        }
        Ok(status_locked(&state, &self.link.principal))
    }
}

fn authorize_consumer_with_enforcer(
    link: &VpnLink,
    state: &mut BrokerState,
    now: u64,
    enforcer: &Arc<dyn EgressEnforcer>,
) -> Result<(), api::Error> {
    if link.role != VpnRole::Consumer {
        return Err(role_error());
    }
    require_current_generation(link, state)?;
    if !state.config.allowed_consumers.contains(&link.principal) {
        return Err(api::Error::Denied);
    }
    if state.phase != api::Phase::Up || !state.qualified {
        return Err(api::Error::Unavailable);
    }
    if state
        .heartbeat_expires_at_ms
        .is_none_or(|expires| expires <= now)
    {
        fence_locked(state, enforcer);
        return Err(api::Error::Expired);
    }
    Ok(())
}

fn lease_into_api(lease: LeaseGrant) -> api::Lease {
    api::Lease {
        lease_id: lease.lease_id,
        provider_id: lease.provider_id,
        profile_id: lease.profile_id,
        consumer: lease.consumer,
        generation: lease.generation,
        issued_at_ms: lease.issued_at_ms,
        expires_at_ms: lease.expires_at_ms,
    }
}

fn status_locked(state: &BrokerState, principal: &str) -> api::BrokerStatus {
    api::BrokerStatus {
        provider_id: state.config.provider_id.clone(),
        generation: state.generation,
        phase: state.phase,
        qualified: state.qualified,
        active_leases: u32::try_from(state.leases.len()).unwrap_or(u32::MAX),
        queued: u32::try_from(state.queue.len()).unwrap_or(u32::MAX),
        capacity: u32::try_from(state.config.queue_capacity).unwrap_or(u32::MAX),
        consumer: principal.to_string(),
    }
}

impl api::Host for WasiHost {
    fn submit(&mut self, request: api::SubmitRequest) -> Result<api::Submitted, api::Error> {
        api::Host::submit(self.vpn_ipc.as_mut().ok_or(api::Error::Denied)?, request)
    }
    fn poll(&mut self, request_id: u64) -> Result<Option<api::Reply>, api::Error> {
        api::Host::poll(self.vpn_ipc.as_mut().ok_or(api::Error::Denied)?, request_id)
    }
    fn cancel(&mut self, request_id: u64, generation: u64) -> Result<bool, api::Error> {
        api::Host::cancel(
            self.vpn_ipc.as_mut().ok_or(api::Error::Denied)?,
            request_id,
            generation,
        )
    }
    fn renew_lease(
        &mut self,
        lease_id: String,
        generation: u64,
        ttl_ms: u64,
    ) -> Result<api::Lease, api::Error> {
        api::Host::renew_lease(
            self.vpn_ipc.as_mut().ok_or(api::Error::Denied)?,
            lease_id,
            generation,
            ttl_ms,
        )
    }
    fn revoke_lease(&mut self, lease_id: String, generation: u64) -> Result<bool, api::Error> {
        api::Host::revoke_lease(
            self.vpn_ipc.as_mut().ok_or(api::Error::Denied)?,
            lease_id,
            generation,
        )
    }
    fn qualify_provider(
        &mut self,
        attestation: api::Attestation,
    ) -> Result<api::BrokerStatus, api::Error> {
        api::Host::qualify_provider(
            self.vpn_ipc.as_mut().ok_or(api::Error::Denied)?,
            attestation,
        )
    }
    fn heartbeat(
        &mut self,
        provider_id: String,
        generation: u64,
        ttl_ms: u64,
    ) -> Result<u64, api::Error> {
        api::Host::heartbeat(
            self.vpn_ipc.as_mut().ok_or(api::Error::Denied)?,
            provider_id,
            generation,
            ttl_ms,
        )
    }
    fn next_request(
        &mut self,
        provider_id: String,
        generation: u64,
    ) -> Result<Option<api::Request>, api::Error> {
        api::Host::next_request(
            self.vpn_ipc.as_mut().ok_or(api::Error::Denied)?,
            provider_id,
            generation,
        )
    }
    fn complete_request(&mut self, reply: api::Reply) -> Result<api::BrokerStatus, api::Error> {
        api::Host::complete_request(self.vpn_ipc.as_mut().ok_or(api::Error::Denied)?, reply)
    }
    fn broker_state(&mut self, provider_id: String) -> Result<api::BrokerStatus, api::Error> {
        api::Host::broker_state(
            self.vpn_ipc.as_mut().ok_or(api::Error::Denied)?,
            provider_id,
        )
    }
}

// Keep the compiler aware of the roles helper without enabling dead code in
// release builds.
#[allow(dead_code)]
fn _role_name(role: VpnRole) -> &'static str {
    match role {
        VpnRole::Consumer => "consumer",
        VpnRole::Provider => "provider",
    }
}

// A tiny helper for CLI/qualification binaries to construct the host attestation
// that a provider image would normally produce after real leak probes.
pub fn qualified_attestation(
    provider_id: &str,
    generation: u64,
    namespace: &str,
) -> api::Attestation {
    api::Attestation {
        provider_id: provider_id.to_string(),
        generation,
        namespace: namespace.to_string(),
        tunnel_up: true,
        default_deny_verified: true,
        dns_leak_blocked: true,
        ipv6_leak_blocked: true,
        udp_leak_blocked: true,
        direct_fallback_used: false,
        host_network_mutated: false,
        tunnel_loss_failed_closed: true,
    }
}

#[allow(dead_code)]
fn _link_role(link: &VpnLink) -> api::Role {
    link_role(link)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        command::plugin::PluginRegistry,
        image::ImageHostPlan,
        live_image::{LiveImage, LivePolicy},
    };
    use std::path::Path;

    const CONSUMER_WASM: &[u8] = include_bytes!("../tests/fixtures/vpn-consumer.wasm");
    const PROVIDER_WASM: &[u8] = include_bytes!("../tests/fixtures/vpn-provider.wasm");
    const ERR: u64 = 1 << 60;
    const SOME: u64 = 2 << 60;
    const TRUE: u64 = 3 << 60;

    fn err_code(value: u64) -> u64 {
        value & 0xff
    }

    fn package(root: &Path, name: &str, wasm: &[u8]) -> std::path::PathBuf {
        let package = root.join(name);
        std::fs::create_dir_all(package.join("signatures")).unwrap();
        std::fs::write(package.join("module.wasm"), wasm).unwrap();
        std::fs::write(
            package.join("spore.toml"),
            format!(
                "schema = 1\n[spore]\nid = \"test.{name}\"\nname = \"{name}\"\nversion = \"0.1.0\"\nlicense = \"MIT\"\nsummary = \"vpn ipc fixture\"\n[engine]\nsoil = \">=0.1\"\ntarget = \"wasm32-wasip2\"\n[module]\npath = \"module.wasm\"\n[launch]\ndefault = \"native\"\nsurfaces = [\"native\"]\n[grants]\n\"soil:vpn\" = \"vpn control ipc\"\n"
            ),
        )
        .unwrap();
        let manifest = crate::spore::load_source(&package).unwrap();
        let lock = crate::spore::compute_lock(&package, &manifest).unwrap();
        std::fs::write(package.join("spore.lock"), lock.render()).unwrap();
        std::fs::write(package.join("signatures/test.asc"), b"test").unwrap();
        package
    }

    fn broker(enforcer: Arc<dyn EgressEnforcer>, capacity: usize) -> Arc<VpnBroker> {
        let config = BrokerConfig::new("host-vpn-provider")
            .allow_consumer("acquisition@example.invalid")
            .profile("corp-wg", ["10.88.0.1/32".to_string()], 5000)
            .queue_capacity(capacity);
        VpnBroker::new(config, enforcer)
    }

    fn start_pair(dir: &Path, broker: &Arc<VpnBroker>, generation: u64) -> (LiveImage, LiveImage) {
        let provider_pkg = package(dir, "provider", PROVIDER_WASM);
        let consumer_pkg = package(dir, "consumer", CONSUMER_WASM);
        let provider_plan = ImageHostPlan::build(&provider_pkg, &PluginRegistry::empty()).unwrap();
        let consumer_plan = ImageHostPlan::build(&consumer_pkg, &PluginRegistry::empty()).unwrap();
        assert!(
            provider_plan
                .host_interfaces()
                .iter()
                .any(|iface| iface.starts_with("soil:vpn/"))
        );
        assert!(
            consumer_plan
                .host_interfaces()
                .iter()
                .any(|iface| iface.starts_with("soil:vpn/"))
        );
        let provider_link = VpnLink {
            broker: Arc::clone(broker),
            role: VpnRole::Provider,
            principal: "provider@example.invalid".into(),
            provider_id: "host-vpn-provider".into(),
            generation,
        };
        let consumer_link = VpnLink {
            broker: Arc::clone(broker),
            role: VpnRole::Consumer,
            principal: "acquisition@example.invalid".into(),
            provider_id: "host-vpn-provider".into(),
            generation,
        };
        let provider = LiveImage::start_with_vpn(
            &provider_plan,
            None,
            None,
            Some("provider@example.invalid"),
            None,
            &LivePolicy::all(),
            Some(provider_link),
        )
        .unwrap();
        let consumer = LiveImage::start_with_vpn(
            &consumer_plan,
            None,
            None,
            Some("acquisition@example.invalid"),
            None,
            &LivePolicy::all(),
            Some(consumer_link),
        )
        .unwrap();
        (provider, consumer)
    }

    fn qualify_and_heartbeat(provider: &mut LiveImage, generation: u64, ttl_ms: u64) {
        let qualified = provider.call_control(20, generation, 0).unwrap();
        assert_ne!(qualified >> 60, 1, "qualify failed: {qualified:#x}");
        let beat = provider.call_control(21, generation, ttl_ms).unwrap();
        assert_ne!(beat >> 60, 1, "heartbeat failed: {beat:#x}");
    }

    fn acquire(provider: &mut LiveImage, consumer: &mut LiveImage, generation: u64) -> (u64, u64) {
        let submitted = consumer.call_control(1, 5000, generation).unwrap();
        assert_eq!(submitted & ERR, 0, "submit failed: {submitted:#x}");
        let next = provider.call_control(22, generation, 0).unwrap();
        assert_eq!(next & (0xf << 60), SOME);
        let request_id = next & 0x00ff_ffff;
        assert_eq!(request_id, submitted);
        let completed = provider
            .call_control(23, request_id, generation | (1u64 << 32))
            .unwrap();
        assert_ne!(completed >> 60, 1, "complete failed: {completed:#x}");
        let polled = consumer.call_control(2, request_id, 0).unwrap();
        assert_eq!(polled & (0xf << 60), SOME, "poll failed: {polled:#x}");
        let lease = polled & 0xffff_ffff;
        assert_eq!((polled >> 32) & 1, 1);
        (request_id, lease)
    }

    #[test]
    fn real_live_images_exchange_typed_requests_and_issue_expiring_lease() {
        let dir = tempfile::tempdir().unwrap();
        let enforcer = Arc::new(MemoryEnforcer::default());
        let broker = broker(enforcer.clone(), 4);
        let (mut provider, mut consumer) = start_pair(dir.path(), &broker, 1);
        qualify_and_heartbeat(&mut provider, 1, 5000);
        let (_req, lease) = acquire(&mut provider, &mut consumer, 1);
        assert_eq!(lease, 1);
        assert_eq!(broker.active_lease_count(), 1);
        assert!(enforcer.events().iter().any(
            |event| matches!(event, EnforcerEvent::Grant { lease_id, .. } if lease_id == "lease-1")
        ));
        let renewed = consumer.call_control(4, 1 | (1u64 << 32), 5000).unwrap();
        assert_eq!(renewed & (0xf << 60), SOME);
        let lease_renewed = consumer.call_control(5, 1 | (1u64 << 32), 0).unwrap();
        assert_eq!(lease_renewed & (0xf << 60), TRUE);
        assert_eq!(lease_renewed & 1, 1);
        assert_eq!(broker.active_lease_count(), 0);
    }

    #[test]
    fn bounded_queue_backpressure_cancellation_and_stale_reply_fencing() {
        let dir = tempfile::tempdir().unwrap();
        let enforcer = Arc::new(MemoryEnforcer::default());
        let broker = broker(enforcer.clone(), 2);
        let (mut provider, mut consumer) = start_pair(dir.path(), &broker, 1);
        qualify_and_heartbeat(&mut provider, 1, 5000);

        let first = consumer.call_control(1, 5000, 1).unwrap();
        let second = consumer.call_control(1, 5000, 1).unwrap();
        let saturated = consumer.call_control(1, 5000, 1).unwrap();
        assert_eq!(saturated & ERR, ERR);
        assert_eq!(err_code(saturated), 7, "queue full must return busy");

        let cancelled = consumer.call_control(3, first, 1).unwrap();
        assert_eq!(cancelled, TRUE | 1);
        let cancelled_poll = consumer.call_control(2, first, 0).unwrap();
        assert_eq!(cancelled_poll & ERR, ERR);
        assert_eq!(err_code(cancelled_poll), 6);
        let stale_poll = consumer.call_control(2, first, 0).unwrap();
        assert_eq!(stale_poll & ERR, ERR);
        assert_eq!(err_code(stale_poll), 5);
        // The provider skips the cancelled request and sees the second one.
        let next = provider.call_control(22, 1, 0).unwrap();
        assert_eq!(next & (0xf << 60), SOME);
        assert_eq!(next & 0x00ff_ffff, second);
        // A late provider reply for the cancelled request is not accepted.
        let late = provider.call_control(23, first, 1 | (1u64 << 32)).unwrap();
        assert_eq!(late & ERR, ERR);
        assert_eq!(err_code(late), 9, "late reply is a conflict");
        // Completing the same live request twice is a stale replay.
        let completed = provider.call_control(23, second, 1 | (1u64 << 32)).unwrap();
        assert_ne!(completed >> 60, 1);
        let duplicate = provider.call_control(25, second, 1 | (1u64 << 32)).unwrap();
        assert_eq!(duplicate & ERR, ERR);
        assert_eq!(err_code(duplicate), 9);
        // Control mailbox rejects bulk payload bytes in both directions.
        let oversize = consumer
            .call_control(6, (MAX_CONTROL_BYTES + 1) as u64, 1)
            .unwrap();
        assert_eq!(oversize & ERR, ERR);
        assert_eq!(err_code(oversize), 4);
        let third = consumer.call_control(1, 5000, 1).unwrap();
        let next = provider.call_control(22, 1, 0).unwrap();
        assert_eq!(next & 0x00ff_ffff, third);
        let provider_bulk = provider.call_control(26, third, 1 | (1u64 << 32)).unwrap();
        assert_eq!(provider_bulk & ERR, ERR);
        assert_eq!(err_code(provider_bulk), 4);
    }

    #[test]
    fn admission_acl_role_fence_heartbeat_expiry_and_consumer_death() {
        let dir = tempfile::tempdir().unwrap();
        let enforcer = Arc::new(MemoryEnforcer::default());
        let broker = broker(enforcer.clone(), 4);
        let (mut provider, mut consumer) = start_pair(dir.path(), &broker, 1);
        qualify_and_heartbeat(&mut provider, 1, 5_000);
        let (_req, _lease) = acquire(&mut provider, &mut consumer, 1);

        // An image with a different host-attested principal is denied.
        let consumer_pkg = dir.path().join("consumer");
        let plan = ImageHostPlan::build(&consumer_pkg, &PluginRegistry::empty()).unwrap();
        let mut untrusted = LiveImage::start_with_vpn(
            &plan,
            None,
            None,
            Some("untrusted@example.invalid"),
            None,
            &LivePolicy::all(),
            Some(VpnLink {
                broker: Arc::clone(&broker),
                role: VpnRole::Consumer,
                principal: "untrusted@example.invalid".into(),
                provider_id: "host-vpn-provider".into(),
                generation: 1,
            }),
        )
        .unwrap();
        let denied = untrusted.call_control(1, 5000, 1).unwrap();
        assert_eq!(denied & ERR, ERR);
        assert_eq!(err_code(denied), 1);

        // Role is host-attested: a provider link cannot submit as consumer.
        let provider_host = VpnHost::new(VpnLink {
            broker: Arc::clone(&broker),
            role: VpnRole::Provider,
            principal: "provider@example.invalid".into(),
            provider_id: "host-vpn-provider".into(),
            generation: 1,
        });
        let wrong_role = api::Host::submit(
            &mut provider_host.clone(),
            api::SubmitRequest {
                provider_id: "host-vpn-provider".into(),
                profile_id: "corp-wg".into(),
                generation: 1,
                operation: api::Operation::Health,
                lease_id: None,
                ttl_ms: 100,
                payload: Vec::new(),
            },
        );
        assert_eq!(wrong_role.unwrap_err(), api::Error::Denied);

        // Consumer death revokes its leases immediately.
        broker.disconnect_consumer("acquisition@example.invalid");
        assert_eq!(broker.active_lease_count(), 0);
        assert!(
            enforcer
                .events()
                .iter()
                .any(|event| matches!(event, EnforcerEvent::Revoke { .. }))
        );

        // Heartbeat expiry fences generation and requires new qualification.
        let (_req, _lease) = acquire(&mut provider, &mut consumer, 1);
        let before = broker.current_generation();
        broker.tick_at(now_ms() + 60_000);
        assert_eq!(broker.current_generation(), before + 1);
        assert_eq!(broker.active_lease_count(), 0);
        let stale = consumer.call_control(1, 5000, 1).unwrap();
        assert_eq!(stale & ERR, ERR);
        assert_eq!(err_code(stale), 5);
    }

    #[test]
    fn provider_death_supervisor_crash_and_restart_require_requalification() {
        let dir = tempfile::tempdir().unwrap();
        let enforcer = Arc::new(MemoryEnforcer::default());
        let broker = broker(enforcer.clone(), 4);
        let (mut provider, mut consumer) = start_pair(dir.path(), &broker, 1);
        qualify_and_heartbeat(&mut provider, 1, 5000);
        let (_req, _lease) = acquire(&mut provider, &mut consumer, 1);

        // Provider image death revokes and fences; the surviving consumer
        // image is stale and must not silently continue.
        drop(provider);
        let gen_after_provider = broker.provider_lost();
        assert_eq!(gen_after_provider, 2);
        assert_eq!(broker.active_lease_count(), 0);
        let stale = consumer.call_control(1, 5000, 1).unwrap();
        assert_eq!(stale & ERR, ERR);
        assert_eq!(err_code(stale), 5);

        // Restart/requalification with a new pair works on generation 2.
        let (mut provider2, mut consumer2) = start_pair(dir.path(), &broker, gen_after_provider);
        qualify_and_heartbeat(&mut provider2, gen_after_provider, 5000);
        let (_req, _lease) = acquire(&mut provider2, &mut consumer2, gen_after_provider);

        // A supervisor crash fences both live images and revokes the lease.
        let gen_after_supervisor = broker.supervisor_crash();
        assert_eq!(gen_after_supervisor, 3);
        assert_eq!(broker.active_lease_count(), 0);
        assert_eq!(
            provider2
                .call_control(21, gen_after_provider, 5000)
                .unwrap()
                & ERR,
            ERR
        );
        assert_eq!(
            consumer2.call_control(1, 5000, gen_after_provider).unwrap() & ERR,
            ERR
        );
        let (mut provider3, mut consumer3) = start_pair(dir.path(), &broker, gen_after_supervisor);
        qualify_and_heartbeat(&mut provider3, gen_after_supervisor, 5000);
        let (_req, lease3) = acquire(&mut provider3, &mut consumer3, gen_after_supervisor);
        assert_eq!(lease3, 3);
    }

    #[test]
    fn vpn_import_without_host_binding_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let consumer_pkg = package(dir.path(), "consumer", CONSUMER_WASM);
        let plan = ImageHostPlan::build(&consumer_pkg, &PluginRegistry::empty()).unwrap();
        let error = LiveImage::start(
            &plan,
            None,
            None,
            Some("acquisition@example.invalid"),
            None,
            &LivePolicy::all(),
        )
        .err()
        .expect("missing vpn binding must fail closed");
        assert!(format!("{error:#}").contains("soil:vpn"), "{error:#}");
    }

    #[test]
    fn restart_tunnel_loss_requalification_and_stale_image_fencing() {
        let dir = tempfile::tempdir().unwrap();
        let enforcer = Arc::new(MemoryEnforcer::default());
        let broker = broker(enforcer.clone(), 4);
        let (mut provider1, mut consumer1) = start_pair(dir.path(), &broker, 1);
        qualify_and_heartbeat(&mut provider1, 1, 5000);
        let (request1, _lease1) = acquire(&mut provider1, &mut consumer1, 1);

        // Bad attestation fails closed and does not advance qualification.
        let restart_gen = broker.restart_provider();
        assert_eq!(restart_gen, 2);
        let (mut provider2, mut consumer2) = start_pair(dir.path(), &broker, restart_gen);
        let bad = provider2.call_control(20, restart_gen, 1).unwrap();
        assert_eq!(bad & ERR, ERR);
        assert_eq!(err_code(bad), 10, "leaky attestation is tunnel-lost");

        // Old provider and consumer links are stale after restart.
        let stale_provider = provider1.call_control(21, 1, 5000).unwrap();
        assert_eq!(stale_provider & ERR, ERR);
        assert_eq!(err_code(stale_provider), 5);
        let stale_consumer = consumer1.call_control(1, 5000, 1).unwrap();
        assert_eq!(stale_consumer & ERR, ERR);
        assert_eq!(err_code(stale_consumer), 5);
        let stale_reply = provider1
            .call_control(24, request1, 1 | (1u64 << 32))
            .unwrap();
        assert_eq!(stale_reply & ERR, ERR);
        assert_eq!(err_code(stale_reply), 5);

        qualify_and_heartbeat(&mut provider2, restart_gen, 5000);
        let (_req, lease2) = acquire(&mut provider2, &mut consumer2, restart_gen);
        assert_eq!(lease2, 2);

        // Tunnel loss advances generation, revokes leases, and fences image 2.
        let loss_gen = broker.tunnel_lost();
        assert_eq!(loss_gen, 3);
        assert_eq!(broker.active_lease_count(), 0);
        assert_eq!(
            provider2.call_control(21, restart_gen, 5000).unwrap() & ERR,
            ERR
        );
        assert_eq!(
            consumer2.call_control(1, 5000, restart_gen).unwrap() & ERR,
            ERR
        );

        // Explicit qualified reactivation on the new generation works.
        let (mut provider3, mut consumer3) = start_pair(dir.path(), &broker, loss_gen);
        qualify_and_heartbeat(&mut provider3, loss_gen, 5000);
        let (_req, lease3) = acquire(&mut provider3, &mut consumer3, loss_gen);
        assert_eq!(lease3, 3);
    }
}
