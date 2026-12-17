wit_bindgen::generate!({
    path: "wit",
    world: "provider",
    generate_all,
});

use soil::vpn::ipc as vpn;

const PROVIDER: &str = "host-vpn-provider";
const ERR: u64 = 1 << 60;
const SOME: u64 = 2 << 60;
const TRUE: u64 = 3 << 60;

fn err_code(error: vpn::Error) -> u64 {
    ERR | match error {
        vpn::Error::Denied => 1,
        vpn::Error::Invalid => 2,
        vpn::Error::Unavailable => 3,
        vpn::Error::OverBudget => 4,
        vpn::Error::Stale => 5,
        vpn::Error::Cancelled => 6,
        vpn::Error::Busy => 7,
        vpn::Error::Expired => 8,
        vpn::Error::Conflict => 9,
        vpn::Error::TunnelLost => 10,
        vpn::Error::NotIsolated => 11,
        vpn::Error::Io => 12,
    }
}

fn status_code(status: vpn::BrokerStatus) -> u64 {
    let phase = match status.phase {
        vpn::Phase::Stopped => 0,
        vpn::Phase::Starting => 1,
        vpn::Phase::Up => 2,
        vpn::Phase::Degraded => 3,
        vpn::Phase::Failed => 4,
    };
    TRUE | status.generation
        | ((phase as u64) << 32)
        | ((status.qualified as u64) << 40)
        | ((status.active_leases as u64) << 48)
}

struct Component;

impl Guest for Component {
    fn probe() -> u32 {
        1
    }

    fn control(op: u32, arg: u64, arg2: u64) -> u64 {
        match op {
            20 => {
                let bad = arg2 != 0;
                let attestation = vpn::Attestation {
                    provider_id: PROVIDER.to_string(),
                    generation: arg,
                    namespace: "acq-vpn-corp-wg".to_string(),
                    tunnel_up: true,
                    default_deny_verified: true,
                    dns_leak_blocked: true,
                    ipv6_leak_blocked: true,
                    udp_leak_blocked: true,
                    direct_fallback_used: bad,
                    host_network_mutated: false,
                    tunnel_loss_failed_closed: true,
                };
                match vpn::qualify_provider(&attestation) {
                    Ok(status) => status_code(status),
                    Err(error) => err_code(error),
                }
            }
            21 => match vpn::heartbeat(PROVIDER, arg, arg2) {
                Ok(expires) => TRUE | expires,
                Err(error) => err_code(error),
            },
            22 => match vpn::next_request(PROVIDER, arg) {
                Ok(Some(request)) => SOME | request.request_id,
                Ok(None) => 0,
                Err(error) => err_code(error),
            },
            23 | 25 => {
                let request_id = arg;
                let generation = arg2 & 0xffff_ffff;
                let granted = (arg2 >> 32) != 0;
                let reply = vpn::Reply {
                    request_id,
                    provider_id: PROVIDER.to_string(),
                    generation,
                    granted,
                    lease_id: None,
                    detail: "ok".to_string(),
                    payload: Vec::new(),
                };
                match vpn::complete_request(&reply) {
                    Ok(status) => status_code(status),
                    Err(error) => err_code(error),
                }
            }
            24 => {
                let request_id = arg;
                let generation = arg2 & 0xffff_ffff;
                let granted = (arg2 >> 32) != 0;
                let reply = vpn::Reply {
                    request_id,
                    provider_id: PROVIDER.to_string(),
                    generation,
                    granted,
                    lease_id: None,
                    detail: "ok".to_string(),
                    payload: Vec::new(),
                };
                match vpn::complete_request(&reply) {
                    Ok(status) => status_code(status),
                    Err(error) => err_code(error),
                }
            }
            26 => {
                let request_id = arg;
                let generation = arg2 & 0xffff_ffff;
                let granted = (arg2 >> 32) != 0;
                let reply = vpn::Reply {
                    request_id,
                    provider_id: PROVIDER.to_string(),
                    generation,
                    granted,
                    lease_id: None,
                    detail: "ok".to_string(),
                    payload: vec![b'x'; 5000],
                };
                match vpn::complete_request(&reply) {
                    Ok(status) => status_code(status),
                    Err(error) => err_code(error),
                }
            }
            27 => match vpn::broker_state(PROVIDER) {
                Ok(status) => status_code(status),
                Err(error) => err_code(error),
            },
            _ => ERR | 255,
        }
    }
}

export!(Component);
