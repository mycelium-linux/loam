wit_bindgen::generate!({
    path: "wit",
    world: "consumer",
    generate_all,
});

use soil::vpn::ipc as vpn;

const PROVIDER: &str = "host-vpn-provider";
const PROFILE: &str = "corp-wg";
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

fn lease_num(id: &str) -> u64 {
    id.strip_prefix("lease-")
        .and_then(|rest| rest.parse::<u64>().ok())
        .unwrap_or(0)
}

fn submit(op: vpn::Operation, generation: u64, ttl: u64, payload: Vec<u8>) -> u64 {
    let request = vpn::SubmitRequest {
        provider_id: PROVIDER.to_string(),
        profile_id: PROFILE.to_string(),
        generation,
        operation: op,
        lease_id: None,
        ttl_ms: ttl,
        payload,
    };
    match vpn::submit(&request) {
        Ok(submitted) => submitted.request_id,
        Err(error) => err_code(error),
    }
}

struct Component;

impl Guest for Component {
    fn probe() -> u32 {
        1
    }

    fn control(op: u32, arg: u64, arg2: u64) -> u64 {
        match op {
            1 => submit(vpn::Operation::AcquireLease, arg2, arg, b"ctl".to_vec()),
            2 => match vpn::poll(arg) {
                Ok(Some(reply)) => {
                    let lease = reply.lease_id.as_deref().map(lease_num).unwrap_or(0);
                    SOME | ((reply.granted as u64) << 32) | lease
                }
                Ok(None) => 0,
                Err(error) => err_code(error),
            },
            3 => match vpn::cancel(arg, arg2) {
                Ok(value) => TRUE | (value as u64),
                Err(error) => err_code(error),
            },
            4 => {
                let lease = format!("lease-{}", arg & 0xffff_ffff);
                let generation = arg >> 32;
                match vpn::renew_lease(&lease, generation, arg2) {
                    Ok(lease) => SOME | lease_num(&lease.lease_id),
                    Err(error) => err_code(error),
                }
            }
            5 => {
                let lease = format!("lease-{}", arg & 0xffff_ffff);
                let generation = arg >> 32;
                match vpn::revoke_lease(&lease, generation) {
                    Ok(value) => TRUE | (value as u64),
                    Err(error) => err_code(error),
                }
            }
            6 => submit(
                vpn::Operation::AcquireLease,
                arg2,
                arg2.max(1),
                vec![b'x'; arg as usize],
            ),
            7 => submit(vpn::Operation::Health, arg2, 1000, b"health".to_vec()),
            8 => match vpn::broker_state(PROVIDER) {
                Ok(status) => {
                    let phase = match status.phase {
                        vpn::Phase::Stopped => 0,
                        vpn::Phase::Starting => 1,
                        vpn::Phase::Up => 2,
                        vpn::Phase::Degraded => 3,
                        vpn::Phase::Failed => 4,
                    };
                    status.generation | ((phase as u64) << 32)
                        | ((status.qualified as u64) << 40)
                        | ((status.active_leases as u64) << 48)
                }
                Err(error) => err_code(error),
            },
            _ => ERR | 255,
        }
    }
}

export!(Component);
