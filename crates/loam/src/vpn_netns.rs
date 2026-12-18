//! Kernel-resident default-deny egress enforcement for a disposable network
//! namespace.
//!
//! This module is deliberately a thin, bounded projection over `ip netns exec
//! <ns> nft -f -`. It never edits the host namespace: callers name an isolated
//! namespace. The base ruleset drops all output/input/forward traffic except
//! loopback, the declared tunnel interface for destinations present in the
//! kernel-expiring `leases4` set, and the literal VPN underlay endpoint. Lease
//! elements carry an nftables timeout, so a stalled or dead supervisor cannot
//! leave a permanent allow behind.

use std::{
    io::Write,
    net::Ipv4Addr,
    process::{Command, Stdio},
};

pub const NFT_TABLE: &str = "loam_vpn";
pub const LEASE_SET: &str = "leases4";

fn valid_name(value: &str) -> bool {
    !value.is_empty()
        && value != "host"
        && value != "1"
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

fn valid_iface(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 15
        && value != "lo"
        && value != "host"
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn parse_v4(value: &str) -> Result<Ipv4Addr, String> {
    value
        .parse::<Ipv4Addr>()
        .map_err(|_| format!("invalid IPv4 address {value:?}"))
}

fn parse_v4_32(cidr: &str) -> Result<Ipv4Addr, String> {
    let (addr, prefix) = cidr
        .split_once('/')
        .ok_or_else(|| format!("lease CIDR {cidr:?} must be /32"))?;
    if prefix != "32" {
        return Err(format!("lease CIDR {cidr:?} must be /32"));
    }
    parse_v4(addr)
}

fn run_nft(netns: &str, script: &str) -> Result<String, String> {
    if !valid_name(netns) {
        return Err("invalid network namespace name".into());
    }
    let mut child = Command::new("ip")
        .args(["netns", "exec", netns, "nft", "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("spawn nft in namespace {netns}: {error}"))?;
    child
        .stdin
        .as_mut()
        .ok_or_else(|| "nft stdin unavailable".to_string())?
        .write_all(script.as_bytes())
        .map_err(|error| format!("write nft script: {error}"))?;
    let output = child
        .wait_with_output()
        .map_err(|error| format!("wait nft: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "nft failed in namespace {netns}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Install a fresh default-deny table in `netns`. Any previous `loam_vpn`
/// table is removed first so re-qualification starts from a dead switch.
pub fn init(
    netns: &str,
    tunnel_if: &str,
    underlay_if: &str,
    endpoint: &str,
    endpoint_port: u16,
) -> Result<String, String> {
    if !valid_iface(tunnel_if) || !valid_iface(underlay_if) {
        return Err("invalid tunnel or underlay interface".into());
    }
    let endpoint = parse_v4(endpoint)?;
    if endpoint_port == 0 {
        return Err("underlay endpoint port must be nonzero".into());
    }
    let _ = run_nft(netns, &format!("delete table inet {NFT_TABLE}\n"));
    let script = format!(
        "add table inet {NFT_TABLE}\n\
         add chain inet {NFT_TABLE} output {{ type filter hook output priority 0; policy drop; }}\n\
         add chain inet {NFT_TABLE} input {{ type filter hook input priority 0; policy drop; }}\n\
         add chain inet {NFT_TABLE} forward {{ type filter hook forward priority 0; policy drop; }}\n\
         add set inet {NFT_TABLE} {LEASE_SET} {{ type ipv4_addr; timeout 1s; }}\n\
         add rule inet {NFT_TABLE} output oifname \"lo\" accept\n\
         add rule inet {NFT_TABLE} output oifname \"{tunnel_if}\" ip daddr @{LEASE_SET} accept\n\
         add rule inet {NFT_TABLE} output ip daddr {endpoint} udp dport {endpoint_port} accept\n\
         add rule inet {NFT_TABLE} output counter drop\n\
         add rule inet {NFT_TABLE} input iifname \"lo\" accept\n\
         add rule inet {NFT_TABLE} input iifname \"{tunnel_if}\" accept\n\
         add rule inet {NFT_TABLE} input iifname \"{underlay_if}\" ip saddr {endpoint} udp sport {endpoint_port} accept\n\
         add rule inet {NFT_TABLE} input counter drop\n\
         add rule inet {NFT_TABLE} forward counter drop\n"
    );
    run_nft(netns, &script)?;
    Ok(format!(
        "default-deny installed netns={netns} tunnel={tunnel_if} underlay={underlay_if} endpoint={endpoint}:{endpoint_port}"
    ))
}

/// Grant or renew a positive lease with a kernel timeout. Re-adding an existing
/// element updates its timeout, so a stalled supervisor eventually loses the
/// allowance without any userspace action.
pub fn grant(netns: &str, cidrs: &[String], ttl_ms: u64) -> Result<String, String> {
    if ttl_ms == 0 || ttl_ms > 3_600_000 {
        return Err("lease ttl must be 1ms..=1h".into());
    }
    if cidrs.is_empty() || cidrs.len() > 32 {
        return Err("lease needs 1..=32 allowed /32 destinations".into());
    }
    let seconds = ttl_ms.div_ceil(1000).max(1);
    let mut body = String::new();
    for cidr in cidrs {
        let addr = parse_v4_32(cidr)?;
        body.push_str(&format!(
            "add element inet {NFT_TABLE} {LEASE_SET} {{ {addr} timeout {seconds}s }}\n"
        ));
    }
    run_nft(netns, &body)?;
    Ok(format!(
        "granted {} destination(s) for {seconds}s",
        cidrs.len()
    ))
}

pub fn revoke(netns: &str, cidrs: &[String]) -> Result<String, String> {
    let mut body = String::new();
    for cidr in cidrs {
        let addr = parse_v4_32(cidr)?;
        body.push_str(&format!(
            "delete element inet {NFT_TABLE} {LEASE_SET} {{ {addr} }}\n"
        ));
    }
    match run_nft(netns, &body) {
        Ok(_) => Ok(format!("revoked {} destination(s)", cidrs.len())),
        Err(error) if error.contains("No such file") || error.contains("No such") => {
            Ok("already absent".into())
        }
        Err(error) => Err(error),
    }
}

pub fn revoke_all(netns: &str) -> Result<String, String> {
    match run_nft(netns, &format!("flush set inet {NFT_TABLE} {LEASE_SET}\n")) {
        Ok(_) => Ok("revoked all leases".into()),
        Err(error) if error.contains("No such file") || error.contains("No such") => {
            Ok("already absent".into())
        }
        Err(error) => Err(error),
    }
}

pub fn list(netns: &str) -> Result<String, String> {
    let child = Command::new("ip")
        .args([
            "netns", "exec", netns, "nft", "list", "table", "inet", NFT_TABLE,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("spawn nft list: {error}"))?;
    let output = child
        .wait_with_output()
        .map_err(|error| format!("wait nft list: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "nft list failed in namespace {netns}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_host_and_injection_names() {
        assert!(!valid_name("host"));
        assert!(!valid_name("../etc"));
        assert!(!valid_name("a b"));
        assert!(valid_name("acq-vpn-corp-wg"));
        assert!(!valid_iface("lo"));
        assert!(!valid_iface("wg0;flush ruleset"));
        assert!(parse_v4_32("10.88.0.1/32").is_ok());
        assert!(parse_v4_32("10.88.0.0/24").is_err());
    }
}
