// SPDX-License-Identifier: MIT OR Apache-2.0
//! Bounded default-deny egress control for a disposable network namespace.

use anyhow::{Context, Result, bail};

fn usage() -> &'static str {
    "usage: loam-vpn-netns init --netns NS --tunnel IF --underlay IF --endpoint IP --port N\n\
     \x20      loam-vpn-netns grant --netns NS --ttl-ms N CIDR...\n\
     \x20      loam-vpn-netns revoke --netns NS CIDR...\n\
     \x20      loam-vpn-netns revoke-all --netns NS\n\
     \x20      loam-vpn-netns list --netns NS"
}

fn main() {
    if let Err(error) = run() {
        eprintln!("loam-vpn-netns: {error:#}");
        std::process::exit(1);
    }
}

fn flag(args: &[String], index: &mut usize, name: &str) -> Result<String> {
    let value = args
        .get(*index + 1)
        .with_context(|| format!("{name} VALUE"))?
        .clone();
    *index += 2;
    Ok(value)
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first().map(String::as_str) else {
        bail!(usage());
    };
    match command {
        "-h" | "--help" | "help" => {
            println!("{}", usage());
            Ok(())
        }
        "init" => {
            let mut netns = None;
            let mut tunnel = None;
            let mut underlay = None;
            let mut endpoint = None;
            let mut port = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--netns" => netns = Some(flag(&args, &mut i, "--netns")?),
                    "--tunnel" => tunnel = Some(flag(&args, &mut i, "--tunnel")?),
                    "--underlay" => underlay = Some(flag(&args, &mut i, "--underlay")?),
                    "--endpoint" => endpoint = Some(flag(&args, &mut i, "--endpoint")?),
                    "--port" => port = Some(flag(&args, &mut i, "--port")?.parse::<u16>()?),
                    other => bail!("unknown init argument {other}"),
                }
            }
            println!(
                "{}",
                soil::vpn_netns::init(
                    netns.as_deref().context("--netns NS")?,
                    tunnel.as_deref().context("--tunnel IF")?,
                    underlay.as_deref().context("--underlay IF")?,
                    endpoint.as_deref().context("--endpoint IP")?,
                    port.context("--port N")?,
                )
                .map_err(anyhow::Error::msg)?
            );
            Ok(())
        }
        "grant" => {
            let mut netns = None;
            let mut ttl = None;
            let mut cidrs = Vec::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--netns" => netns = Some(flag(&args, &mut i, "--netns")?),
                    "--ttl-ms" => ttl = Some(flag(&args, &mut i, "--ttl-ms")?.parse::<u64>()?),
                    value if value.starts_with("--") => bail!("unknown grant argument {value}"),
                    value => {
                        cidrs.push(value.to_string());
                        i += 1;
                    }
                }
            }
            println!(
                "{}",
                soil::vpn_netns::grant(
                    netns.as_deref().context("--netns NS")?,
                    &cidrs,
                    ttl.context("--ttl-ms N")?,
                )
                .map_err(anyhow::Error::msg)?
            );
            Ok(())
        }
        "revoke" => {
            let mut netns = None;
            let mut cidrs = Vec::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--netns" => netns = Some(flag(&args, &mut i, "--netns")?),
                    value if value.starts_with("--") => bail!("unknown revoke argument {value}"),
                    value => {
                        cidrs.push(value.to_string());
                        i += 1;
                    }
                }
            }
            println!(
                "{}",
                soil::vpn_netns::revoke(netns.as_deref().context("--netns NS")?, &cidrs)
                    .map_err(anyhow::Error::msg)?
            );
            Ok(())
        }
        "revoke-all" => {
            let mut netns = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--netns" => netns = Some(flag(&args, &mut i, "--netns")?),
                    other => bail!("unknown revoke-all argument {other}"),
                }
            }
            println!(
                "{}",
                soil::vpn_netns::revoke_all(netns.as_deref().context("--netns NS")?)
                    .map_err(anyhow::Error::msg)?
            );
            Ok(())
        }
        "list" => {
            let mut netns = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--netns" => netns = Some(flag(&args, &mut i, "--netns")?),
                    other => bail!("unknown list argument {other}"),
                }
            }
            println!(
                "{}",
                soil::vpn_netns::list(netns.as_deref().context("--netns NS")?)
                    .map_err(anyhow::Error::msg)?
            );
            Ok(())
        }
        other => bail!("unknown command {other}\n{}", usage()),
    }
}
