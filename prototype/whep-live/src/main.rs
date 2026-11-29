//! WHEP live-playback assumptions gate for screen-spy / arcly-stream.
//!
//! One binary, four roles:
//!   * `serve`     — arcly RTMP ingest + WHEP signaling/egress over str0m
//!   * `view`      — a real str0m WHEP viewer that verifies decrypted H.264 RTP
//!   * `probe`     — HTTP signaling negative controls
//!   * `selfcheck` — known-positive/negative control for the RTP analyzer

mod analyze;
mod client;
mod server;

use std::collections::HashMap;
use std::net::IpAddr;

use anyhow::{bail, Context, Result};
use tokio::runtime::Runtime;

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first().cloned() else {
        usage();
        std::process::exit(2);
    };
    let flags = parse_flags(&args[1..]);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    if let Err(err) = run_command(&command, &flags, &runtime) {
        eprintln!("ERROR {err:#}");
        std::process::exit(1);
    }
}

fn run_command(command: &str, flags: &HashMap<String, String>, runtime: &Runtime) -> Result<()> {
    match command {
        "selfcheck" => match analyze::selfcheck() {
            Ok(detail) => {
                println!("SELFCHECK PASS {detail}");
                Ok(())
            }
            Err(err) => {
                println!("SELFCHECK FAIL {err}");
                Err(anyhow::anyhow!("analyzer selfcheck failed"))
            }
        },
        "serve" => {
            let opts = server::ServeOpts {
                rtmp_port: flag_u16(flags, "rtmp-port", 0)?,
                whep_port: flag_u16(flags, "whep-port", 0)?,
                bind_ip: flag(flags, "bind-ip", "127.0.0.1")
                    .parse::<IpAddr>()
                    .context("--bind-ip")?,
                secret: flag(flags, "secret", "whep-prototype-secret"),
                agent: flag(flags, "agent", "cam"),
            };
            runtime.block_on(server::run(opts))
        }
        "view" => {
            let url = flags
                .get("url")
                .cloned()
                .context("view requires --url <WHEP URL>")?;
            let opts = client::ViewOpts {
                url,
                duration_secs: flag_u64(flags, "duration", 5)?,
                trickle: !flags.contains_key("no-trickle"),
                expect_pt: flags
                    .get("expect-pt")
                    .map(|v| v.parse::<u8>())
                    .transpose()
                    .context("--expect-pt")?,
            };
            runtime.block_on(async {
                let pass = client::view(opts).await?;
                if pass {
                    Ok(())
                } else {
                    bail!("viewer checks failed")
                }
            })
        }
        "probe" => {
            let url = flags.get("url").cloned().context("probe requires --url")?;
            let offer = flag(flags, "offer", "real");
            let expect = flags
                .get("expect")
                .context("probe requires --expect <status>")?
                .parse::<u16>()
                .context("--expect")?;
            runtime.block_on(async {
                let pass = client::probe(&url, &offer, expect).await?;
                if pass {
                    Ok(())
                } else {
                    bail!("probe did not observe the expected status")
                }
            })
        }
        other => {
            eprintln!("unknown command {other:?}");
            usage();
            std::process::exit(2);
        }
    }
}

fn usage() {
    eprintln!(
        "usage:\n  whep-live serve [--rtmp-port N] [--whep-port N] [--bind-ip IP] [--secret S] [--agent ID]\n  whep-live view --url URL [--duration SECS] [--no-trickle] [--expect-pt N]\n  whep-live probe --url URL --offer real|garbage --expect STATUS\n  whep-live selfcheck"
    );
}

fn parse_flags(args: &[String]) -> HashMap<String, String> {
    let mut flags = HashMap::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if let Some(name) = arg.strip_prefix("--") {
            if let Some((k, v)) = name.split_once('=') {
                flags.insert(k.to_string(), v.to_string());
            } else if i + 1 < args.len() && !args[i + 1].starts_with("--") {
                flags.insert(name.to_string(), args[i + 1].clone());
                i += 1;
            } else {
                flags.insert(name.to_string(), "true".to_string());
            }
        }
        i += 1;
    }
    flags
}

fn flag(flags: &HashMap<String, String>, key: &str, default: &str) -> String {
    flags
        .get(key)
        .cloned()
        .unwrap_or_else(|| default.to_string())
}

fn flag_u16(flags: &HashMap<String, String>, key: &str, default: u16) -> Result<u16> {
    match flags.get(key) {
        Some(v) => v.parse::<u16>().with_context(|| format!("--{key}")),
        None => Ok(default),
    }
}

fn flag_u64(flags: &HashMap<String, String>, key: &str, default: u64) -> Result<u64> {
    match flags.get(key) {
        Some(v) => v.parse::<u64>().with_context(|| format!("--{key}")),
        None => Ok(default),
    }
}
