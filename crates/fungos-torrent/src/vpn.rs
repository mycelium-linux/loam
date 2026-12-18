//! Bounded production VPN profile wiring for acquisition jobs.
//!
//! This module owns no credentials and creates no namespaces by itself. It
//! validates an explicit host provider profile configuration, requires a
//! host-held Geode reference for the tunnel credential, and refuses to resolve
//! a job profile unless the caller is already inside a qualified isolated
//! network namespace marked by the bounded job wrapper. The existing
//! `scripts/qualify-vpn-netns.sh` remains the namespace qualification authority.

use std::{
    collections::BTreeMap,
    env, fs,
    net::IpAddr,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{Error, ProtectedTransport};

pub const VPN_CONFIG_SCHEMA: &str = "mycelium.acquisition.vpn-profiles.v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VpnBackend {
    Wireguard,
    Openvpn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DnsPolicy {
    Disabled,
    TunnelOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Ipv6Policy {
    Denied,
    TunnelOnly,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VpnEndpoint {
    pub transport: String,
    pub address: IpAddr,
    pub port: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VpnProfile {
    pub id: String,
    pub backend: VpnBackend,
    pub label: String,
    #[serde(rename = "network-namespace")]
    pub network_namespace: String,
    #[serde(rename = "tunnel-interface")]
    pub tunnel_interface: String,
    #[serde(rename = "bind-address")]
    pub bind_address: IpAddr,
    #[serde(rename = "default-deny-egress")]
    pub default_deny_egress: bool,
    #[serde(rename = "dns-policy")]
    pub dns_policy: DnsPolicy,
    #[serde(rename = "ipv6-policy")]
    pub ipv6_policy: Ipv6Policy,
    #[serde(rename = "allowed-endpoints")]
    pub allowed_endpoints: Vec<VpnEndpoint>,
    /// Host-owned Geode reference. Inline credential material is rejected.
    pub credential: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VpnProvider {
    pub id: String,
    pub command: String,
    #[serde(rename = "qualification-script")]
    pub qualification_script: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VpnProviderConfig {
    pub schema: String,
    pub provider: VpnProvider,
    pub profiles: Vec<VpnProfile>,
}

impl VpnProviderConfig {
    pub fn profile(&self, id: &str) -> Option<&VpnProfile> {
        self.profiles.iter().find(|profile| profile.id == id)
    }
}

fn config_error(message: impl Into<String>) -> Error {
    Error::Transport(message.into())
}

fn safe_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

fn safe_interface(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 15
        && value != "lo"
        && value != "host"
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn valid_geode_ref(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("geode://") else {
        return false;
    };
    value.len() <= 240
        && !value.contains(char::is_whitespace)
        && !rest.is_empty()
        && rest.split('/').count() >= 2
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
}

fn resolve_path(base: &Path, value: &str) -> PathBuf {
    let path = PathBuf::from(value);
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

/// Load and validate an explicit provider profile configuration. Any missing,
/// malformed, unconfigured, or secret-bearing field fails closed.
pub fn load_provider_config(path: &Path) -> Result<VpnProviderConfig, Error> {
    let bytes = fs::read(path).map_err(|error| {
        config_error(format!(
            "read VPN provider config {}: {error}",
            path.display()
        ))
    })?;
    let config: VpnProviderConfig = serde_json::from_slice(&bytes).map_err(|error| {
        config_error(format!(
            "parse VPN provider config {}: {error}",
            path.display()
        ))
    })?;
    validate_provider_config(path, &config)?;
    Ok(config)
}

pub fn validate_provider_config(path: &Path, config: &VpnProviderConfig) -> Result<(), Error> {
    if config.schema != VPN_CONFIG_SCHEMA {
        return Err(config_error(format!(
            "VPN config schema must be {VPN_CONFIG_SCHEMA}"
        )));
    }
    if !safe_id(&config.provider.id) {
        return Err(config_error(
            "VPN provider id must be a bounded lowercase identifier",
        ));
    }
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    let command = resolve_path(base, &config.provider.command);
    let command_meta = fs::metadata(&command).map_err(|error| {
        config_error(format!(
            "configured VPN provider command {} is unavailable: {error}",
            command.display()
        ))
    })?;
    if !command_meta.is_file() {
        return Err(config_error(format!(
            "configured VPN provider command {} is not a file",
            command.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if command_meta.permissions().mode() & 0o111 == 0 {
            return Err(config_error(format!(
                "configured VPN provider command {} is not executable",
                command.display()
            )));
        }
    }
    let qualification = resolve_path(base, &config.provider.qualification_script);
    if !qualification.is_file() {
        return Err(config_error(format!(
            "configured VPN qualification script {} is unavailable",
            qualification.display()
        )));
    }
    if config.profiles.is_empty() {
        return Err(config_error("VPN provider config has no explicit profiles"));
    }
    let mut seen = BTreeMap::new();
    for profile in &config.profiles {
        validate_profile(profile)?;
        if seen.insert(profile.id.as_str(), ()).is_some() {
            return Err(config_error(format!(
                "duplicate VPN profile id {}",
                profile.id
            )));
        }
    }
    Ok(())
}

pub fn validate_profile(profile: &VpnProfile) -> Result<(), Error> {
    if !safe_id(&profile.id) {
        return Err(config_error(
            "VPN profile id must be a bounded lowercase identifier",
        ));
    }
    if profile.label.trim().is_empty() || profile.label.len() > 120 {
        return Err(config_error(format!(
            "VPN profile {} needs a bounded label",
            profile.id
        )));
    }
    if !profile.default_deny_egress {
        return Err(config_error(format!(
            "VPN profile {} refuses default-deny-egress=false",
            profile.id
        )));
    }
    if profile.network_namespace.is_empty()
        || profile.network_namespace == "host"
        || profile.network_namespace == "1"
        || profile.network_namespace.len() > 64
        || profile.network_namespace.contains('/')
    {
        return Err(config_error(format!(
            "VPN profile {} must name an isolated non-host network namespace",
            profile.id
        )));
    }
    if !safe_interface(&profile.tunnel_interface) {
        return Err(config_error(format!(
            "VPN profile {} has invalid tunnel interface {:?}",
            profile.id, profile.tunnel_interface
        )));
    }
    if profile.allowed_endpoints.is_empty() || profile.allowed_endpoints.len() > 32 {
        return Err(config_error(format!(
            "VPN profile {} must declare 1..=32 literal tunnel endpoints",
            profile.id
        )));
    }
    for endpoint in &profile.allowed_endpoints {
        if !matches!(endpoint.transport.as_str(), "tcp" | "udp") || endpoint.port == 0 {
            return Err(config_error(format!(
                "VPN profile {} has an invalid endpoint",
                profile.id
            )));
        }
    }
    let Some(credential) = profile.credential.as_deref() else {
        return Err(config_error(format!(
            "VPN profile {} requires a host-held Geode credential reference",
            profile.id
        )));
    };
    if !valid_geode_ref(credential) {
        return Err(config_error(format!(
            "VPN profile {} credential must be a bounded geode:// reference, never inline secret material",
            profile.id
        )));
    }
    Ok(())
}

/// Return the runtime `ProtectedTransport` for an explicit configured VPN
/// profile. The caller must be running inside the qualified isolated namespace
/// established by the bounded production job wrapper; the host namespace is
/// always refused.
pub fn resolve_runtime_profile(profile_id: &str) -> Result<ProtectedTransport, Error> {
    if !safe_id(profile_id) {
        return Err(config_error("vpn_profile must be a bounded profile id"));
    }
    let config_path = env::var_os("ACQUISITION_VPN_CONFIG")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or_else(|| {
            config_error(
                "profile=vpn requires ACQUISITION_VPN_CONFIG naming an explicit host VPN provider config",
            )
        })?;
    let config = load_provider_config(&config_path)?;
    let profile = config
        .profile(profile_id)
        .ok_or_else(|| config_error(format!("VPN profile {profile_id:?} is not configured")))?;
    validate_profile(profile)?;
    let qualified = env::var("ACQUISITION_VPN_QUALIFIED").unwrap_or_default();
    if qualified != "1" {
        return Err(config_error(
            "profile=vpn requires namespace qualification by the host VPN job wrapper",
        ));
    }
    let namespace = env::var("ACQUISITION_VPN_NAMESPACE").unwrap_or_default();
    if namespace != profile.network_namespace {
        return Err(config_error(format!(
            "profile=vpn namespace mismatch: process marker {:?} != profile {:?}",
            namespace, profile.network_namespace
        )));
    }
    require_isolated_netns()?;
    Ok(ProtectedTransport {
        interface: profile.tunnel_interface.clone(),
        bind_address: profile.bind_address,
        label: format!("vpn:{}", profile.id),
    })
}

#[cfg(target_os = "linux")]
fn require_isolated_netns() -> Result<(), Error> {
    let self_ns = fs::read_link("/proc/self/ns/net")
        .map_err(|error| config_error(format!("cannot read process network namespace: {error}")))?;
    let host_ns = fs::read_link("/proc/1/ns/net")
        .map_err(|error| config_error(format!("cannot read host network namespace: {error}")))?;
    if self_ns == host_ns {
        return Err(config_error(
            "profile=vpn refuses the host network namespace; run inside the qualified namespace wrapper",
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn require_isolated_netns() -> Result<(), Error> {
    Err(config_error(
        "profile=vpn requires Linux network-namespace isolation",
    ))
}

/// Resolve configured provider paths relative to the config file for scripts
/// and diagnostics. Never leaks credential values; only the reference is named.
pub fn provider_paths(path: &Path) -> Result<(PathBuf, PathBuf), Error> {
    let config = load_provider_config(path)?;
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    Ok((
        resolve_path(base, &config.provider.command),
        resolve_path(base, &config.provider.qualification_script),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> VpnProfile {
        VpnProfile {
            id: "corp-wg".into(),
            backend: VpnBackend::Wireguard,
            label: "Corp WireGuard".into(),
            network_namespace: "acq-vpn-corp-wg".into(),
            tunnel_interface: "wg0".into(),
            bind_address: "10.88.0.2".parse().unwrap(),
            default_deny_egress: true,
            dns_policy: DnsPolicy::TunnelOnly,
            ipv6_policy: Ipv6Policy::Denied,
            allowed_endpoints: vec![VpnEndpoint {
                transport: "udp".into(),
                address: "203.0.113.10".parse().unwrap(),
                port: 51820,
            }],
            credential: Some("geode://fungos/acquisition/vpn-corp-wg".into()),
        }
    }

    fn config(profile: VpnProfile) -> VpnProviderConfig {
        VpnProviderConfig {
            schema: VPN_CONFIG_SCHEMA.into(),
            provider: VpnProvider {
                id: "host-vpn".into(),
                command: "/bin/true".into(),
                qualification_script: "/bin/true".into(),
            },
            profiles: vec![profile],
        }
    }

    #[test]
    fn explicit_geode_profile_validates() {
        validate_profile(&profile()).unwrap();
        validate_provider_config(Path::new("/tmp/providers.json"), &config(profile())).unwrap();
    }

    #[test]
    fn fail_closed_profile_invariants() {
        let mut bad = profile();
        bad.default_deny_egress = false;
        assert!(
            validate_profile(&bad)
                .unwrap_err()
                .to_string()
                .contains("default-deny")
        );
        let mut bad = profile();
        bad.network_namespace = "host".into();
        assert!(
            validate_profile(&bad)
                .unwrap_err()
                .to_string()
                .contains("isolated")
        );
        let mut bad = profile();
        bad.tunnel_interface = "lo".into();
        assert!(
            validate_profile(&bad)
                .unwrap_err()
                .to_string()
                .contains("tunnel interface")
        );
        let mut bad = profile();
        bad.allowed_endpoints.clear();
        assert!(
            validate_profile(&bad)
                .unwrap_err()
                .to_string()
                .contains("literal tunnel endpoints")
        );
        let mut bad = profile();
        bad.credential = Some("inline-secret".into());
        assert!(
            validate_profile(&bad)
                .unwrap_err()
                .to_string()
                .contains("geode://")
        );
        let mut bad = profile();
        bad.credential = None;
        assert!(
            validate_profile(&bad)
                .unwrap_err()
                .to_string()
                .contains("Geode credential")
        );
    }

    #[test]
    fn missing_configured_provider_fails_closed() {
        let mut cfg = config(profile());
        cfg.provider.command = "/definitely/not/a/provider".into();
        let error = validate_provider_config(Path::new("/tmp/providers.json"), &cfg).unwrap_err();
        assert!(error.to_string().contains("provider command"));
        let mut cfg = config(profile());
        cfg.provider.qualification_script = "/definitely/not/qualify.sh".into();
        let error = validate_provider_config(Path::new("/tmp/providers.json"), &cfg).unwrap_err();
        assert!(error.to_string().contains("qualification script"));
    }

    #[test]
    fn explicit_profile_lookup_does_not_invent_defaults() {
        let cfg = config(profile());
        assert!(cfg.profile("corp-wg").is_some());
        assert!(cfg.profile("default").is_none());
    }
}
