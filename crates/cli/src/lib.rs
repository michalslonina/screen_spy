//! `screen-spy` command-line client: talks to the control server's REST API.
//!
//! HTTPS and mTLS are optional. [`client::build_client`] is the one place a CA
//! bundle and client identity are attached; [`pki`] creates the private CA and
//! leaf certificates those flags point at.

pub mod cli;
pub mod client;
pub mod config;
pub mod jpeg;
pub mod keygen;
pub mod output;
pub mod pki;

#[cfg(feature = "test-support")]
mod tests;

use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use screen_spy_proto::{
    valid_segment_name, AgentSummary, Command as AgentCommand, SegmentInfo, DEFAULT_LIVE_FPS,
    DEFAULT_LIVE_JPEG_QUALITY, DEFAULT_LIVE_MAX_WIDTH,
};
use serde_json::Value;

use cli::{Cli, Command, LiveAction, MediaAction, PkiAction};
use client::ApiClient;

pub fn run(cli: Cli) -> Result<()> {
    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(config::default_config_path);

    match &cli.command {
        Command::Init { force } => {
            let token = cli
                .token
                .clone()
                .filter(|token| !token.trim().is_empty())
                .or_else(|| std::env::var("SCREEN_SPY_TOKEN").ok())
                .filter(|token| !token.trim().is_empty())
                .map(|token| token.trim().to_string());
            let path = config::init_config(
                &config_path,
                cli.server.as_deref(),
                token.as_deref(),
                *force,
            )?;
            println!("wrote {}", path.display());
            if token.is_none() {
                println!(
                    "No token was written. Add `token = \"...\"` to the file or set \
                     SCREEN_SPY_TOKEN."
                );
            }
            println!(
                "Initialize the server first if you have not: screen-spy-server --init-config"
            );
            Ok(())
        }
        Command::Keygen { name } => {
            let dir = screen_spy_common::config_dir();
            let output = keygen::keygen(name, &dir)?;
            println!("wrote {}", output.key_path.display());
            println!("wrote {}", output.cert_path.display());
            println!("certificate SHA-256: {}", output.fingerprint);
            Ok(())
        }
        Command::Pki { action } => run_pki(action),
        _ => {
            let config = config::load_config(&config_path)?;
            let settings = config::resolve(
                config_path,
                config,
                config::Overrides {
                    server: cli.server.clone(),
                    token: cli.token.clone(),
                    ca_cert: cli.ca_cert.clone(),
                    client_cert: cli.client_cert.clone(),
                    client_key: cli.client_key.clone(),
                },
                std::env::var("SCREEN_SPY_SERVER").ok(),
                std::env::var("SCREEN_SPY_TOKEN").ok(),
            );
            let client = ApiClient::new(&settings)?;
            dispatch(&client, &cli.command, cli.json)
        }
    }
}

fn run_pki(action: &PkiAction) -> Result<()> {
    match action {
        PkiAction::InitCa { name, dir } => {
            let dir = dir.clone().unwrap_or_else(screen_spy_common::config_dir);
            let output = pki::init_ca(name, &dir)?;
            println!("wrote {}", output.key_path.display());
            println!("wrote {}", output.cert_path.display());
            println!("CA SHA-256: {}", output.fingerprint);
            Ok(())
        }
        PkiAction::Issue {
            name,
            ca,
            server_cert,
            client,
            san,
            san_ip,
            dir,
        } => {
            let kind = match (server_cert, client) {
                (true, true) => bail!("choose either --server or --client, not both"),
                (true, false) => pki::CertKind::Server,
                (false, true) => pki::CertKind::Client,
                (false, false) => bail!("pass --server or --client to say what the cert is for"),
            };
            let dir = dir.clone().unwrap_or_else(screen_spy_common::config_dir);
            let output = pki::issue(name, ca, kind, san, san_ip, &dir)?;
            println!("wrote {}", output.key_path.display());
            println!("wrote {}", output.cert_path.display());
            println!("certificate SHA-256: {}", output.fingerprint);
            Ok(())
        }
        PkiAction::Show { cert } => {
            let info = pki::show(cert)?;
            println!("subject: {}", info.subject);
            if info.sans.is_empty() {
                println!("SANs: none");
            } else {
                println!("SANs: {}", info.sans.join(", "));
            }
            println!("not_before: {}", info.not_before);
            println!("not_after: {}", info.not_after);
            println!("SHA-256: {}", info.fingerprint);
            Ok(())
        }
    }
}

fn dispatch(client: &ApiClient, command: &Command, json: bool) -> Result<()> {
    match command {
        Command::Health => {
            let value = client.get_public("/health")?;
            if json {
                print_json(&value);
            } else {
                println!("ok: {}", display(&value, "ok"));
                println!("version: {}", display(&value, "version"));
                println!("agents: {}", display(&value, "agents"));
                println!("uptime: {}s", display(&value, "uptime_secs"));
            }
            Ok(())
        }
        Command::Agents => {
            let value = client.get_json("/api/agents")?;
            if json {
                print_json(&value);
            } else {
                print_agents(&value)?;
            }
            Ok(())
        }
        Command::Status { agent } => {
            let value = client.get_json("/api/agents")?;
            let selected = find_agent(&value, agent)?.clone();
            if json {
                print_json(&selected);
            } else {
                let summary: AgentSummary = serde_json::from_value(selected)
                    .context("decoding the agent status response")?;
                print_status(&summary);
            }
            Ok(())
        }
        Command::Snapshot {
            agent,
            max_width,
            quality,
            output,
        } => {
            let query = query_string(&[
                ("max_width", max_width.map(|value| value.to_string())),
                ("quality", quality.map(|value| value.to_string())),
            ]);
            let path = with_query(&format!("/api/agents/{agent}/snapshot"), &query);
            let bytes = client.get_bytes(&path)?;
            let target =
                output::choose_output(output, || PathBuf::from(format!("snapshot-{agent}.jpg")));
            let written = output::write_binary(&target, &bytes)?;
            if let Some(path) = written {
                match jpeg::dimensions(&bytes) {
                    Some((width, height)) => {
                        println!("wrote {} ({width}x{height})", path.display())
                    }
                    None => println!("wrote {} ({} bytes)", path.display(), bytes.len()),
                }
            }
            Ok(())
        }
        Command::Segments { agent, limit } => {
            let query = query_string(&[("limit", limit.map(|value| value.to_string()))]);
            let path = with_query(&format!("/api/agents/{agent}/segments"), &query);
            let value = client.get_json(&path)?;
            if json {
                print_json(&value);
            } else {
                print_segments(&value)?;
            }
            Ok(())
        }
        Command::Logs { agent, lines } => {
            let query = query_string(&[("lines", lines.map(|value| value.to_string()))]);
            let path = with_query(&format!("/api/agents/{agent}/logs"), &query);
            let value = client.get_json(&path)?;
            if json {
                print_json(&value);
            } else {
                print_logs(&value);
            }
            Ok(())
        }
        Command::Download {
            agent,
            segment,
            output,
        } => {
            if !valid_segment_name(segment) {
                bail!("invalid segment name {segment:?}");
            }
            let path = format!("/api/agents/{agent}/segments/{segment}");
            let bytes = client.get_bytes(&path)?;
            let target = output::choose_output(output, || PathBuf::from(segment.as_str()));
            let written = output::write_binary(&target, &bytes)?;
            if let Some(path) = written {
                println!("wrote {} ({} bytes)", path.display(), bytes.len());
            }
            Ok(())
        }
        Command::Command { agent, payload } => {
            let parsed: AgentCommand = serde_json::from_str(payload)
                .with_context(|| format!("invalid command JSON: {payload}"))?;
            let body = serde_json::to_value(&parsed)?;
            let value = client.post_json(&format!("/api/agents/{agent}/command"), &body)?;
            print_json(&value);
            Ok(())
        }
        Command::Live { action } => {
            let (agent, command) = match action {
                LiveAction::Start {
                    agent,
                    fps,
                    width,
                    quality,
                    audio,
                } => (
                    agent,
                    AgentCommand::StartLive {
                        fps: fps.unwrap_or(DEFAULT_LIVE_FPS),
                        max_width: width.unwrap_or(DEFAULT_LIVE_MAX_WIDTH),
                        jpeg_quality: quality.unwrap_or(DEFAULT_LIVE_JPEG_QUALITY),
                        audio: *audio,
                    },
                ),
                LiveAction::Stop { agent } => (agent, AgentCommand::StopLive),
            };
            let body = serde_json::to_value(&command)?;
            let value = client.post_json(&format!("/api/agents/{agent}/command"), &body)?;
            print_json(&value);
            Ok(())
        }
        Command::Media { action } => match action {
            MediaAction::Info { agent } => {
                let value = client.get_json(&format!("/api/agents/{agent}/media"))?;
                print_json(&value);
                Ok(())
            }
            MediaAction::Start {
                agent,
                fps,
                width,
                bitrate,
                no_audio,
            } => {
                let mut body = serde_json::Map::new();
                if let Some(fps) = fps {
                    body.insert("fps".into(), Value::from(*fps));
                }
                if let Some(width) = width {
                    body.insert("max_width".into(), Value::from(*width));
                }
                if let Some(bitrate) = bitrate {
                    body.insert("bitrate_kbps".into(), Value::from(*bitrate));
                }
                if *no_audio {
                    body.insert("audio".into(), Value::Bool(false));
                }
                let value = client.post_json(
                    &format!("/api/agents/{agent}/media/start"),
                    &Value::Object(body),
                )?;
                print_json(&value);
                Ok(())
            }
            MediaAction::Stop { agent } => {
                let value = client.post_empty(&format!("/api/agents/{agent}/media/stop"))?;
                print_json(&value);
                Ok(())
            }
        },
        Command::Init { .. } | Command::Keygen { .. } | Command::Pki { .. } => {
            unreachable!("handled before client construction")
        }
    }
}

fn print_json(value: &Value) {
    match serde_json::to_string_pretty(value) {
        Ok(text) => println!("{text}"),
        Err(_) => println!("{value}"),
    }
}

fn display(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
        None => "?".to_string(),
    }
}

fn query_string(pairs: &[(&str, Option<String>)]) -> String {
    pairs
        .iter()
        .filter_map(|(key, value)| value.as_ref().map(|value| format!("{key}={value}")))
        .collect::<Vec<_>>()
        .join("&")
}

fn with_query(path: &str, query: &str) -> String {
    if query.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{query}")
    }
}

fn find_agent<'a>(agents: &'a Value, agent: &str) -> Result<&'a Value> {
    let list = agents
        .as_array()
        .context("the server did not return an agent list")?;
    list.iter()
        .find(|entry| entry.get("agent_id").and_then(Value::as_str) == Some(agent))
        .ok_or_else(|| {
            let known: Vec<&str> = list
                .iter()
                .filter_map(|entry| entry.get("agent_id").and_then(Value::as_str))
                .collect();
            if known.is_empty() {
                anyhow::anyhow!("agent {agent} is not connected (no agents online)")
            } else {
                anyhow::anyhow!(
                    "agent {agent} is not connected (online: {})",
                    known.join(", ")
                )
            }
        })
}

fn print_agents(value: &Value) -> Result<()> {
    let agents: Vec<AgentSummary> =
        serde_json::from_value(value.clone()).context("decoding the agent list")?;
    if agents.is_empty() {
        println!("no agents connected");
        return Ok(());
    }
    println!(
        "{:<24} {:<20} {:<8} {:<14} {:>6} {:<7}",
        "ID", "NAME", "ONLINE", "HOST", "FPS", "PAUSED"
    );
    for agent in agents {
        let name = agent
            .display_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(&agent.hostname);
        println!(
            "{:<24} {:<20} {:<8} {:<14} {:>6.1} {:<7}",
            agent.agent_id,
            name,
            if agent.online { "yes" } else { "no" },
            agent.hostname,
            agent.status.capture_fps,
            if agent.status.paused { "yes" } else { "no" },
        );
    }
    Ok(())
}

fn print_status(summary: &AgentSummary) {
    let status = &summary.status;
    println!("agent_id: {}", summary.agent_id);
    println!(
        "name: {}",
        summary
            .display_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(&summary.hostname)
    );
    println!("hostname: {}", summary.hostname);
    println!("os: {}", summary.os);
    println!("version: {}", summary.version);
    println!("online: {}", summary.online);
    println!("paused: {}", status.paused);
    println!("capture_fps: {}", status.capture_fps);
    println!("effective_fps: {}", status.effective_fps);
    println!("width: {}", status.width);
    println!("crf: {}", status.crf);
    println!("encoder: {}", status.encoder);
    println!("segments_total: {}", status.segments_total);
    println!("storage_bytes: {}", status.storage_bytes);
    println!("uptime_secs: {}", status.uptime_secs);
    if let Some(segment) = &status.current_segment {
        println!("current_segment: {segment}");
    }
    if let Some(error) = &status.last_error {
        println!("last_error: {error}");
    }
    match &status.media {
        Some(media) => {
            println!("media.active: {}", media.active);
            println!("media.fps: {}", media.fps);
            println!("media.bitrate_kbps: {}", media.bitrate_kbps);
            println!("media.audio: {}", media.audio);
        }
        None => println!("media: none"),
    }
}

fn print_segments(value: &Value) -> Result<()> {
    let segments: Vec<SegmentInfo> =
        serde_json::from_value(value.clone()).context("decoding the segment list")?;
    if segments.is_empty() {
        println!("no segments");
        return Ok(());
    }
    println!(
        "{:<28} {:>12} {:>10} {:>11} {:>6}",
        "NAME", "BYTES", "DURATION", "SIZE", "AUDIO"
    );
    for segment in segments {
        println!(
            "{:<28} {:>12} {:>9}ms {:>5}x{:<5} {:>6}",
            segment.name,
            segment.bytes,
            segment.duration_ms,
            segment.width,
            segment.height,
            if segment.has_audio { "yes" } else { "no" },
        );
    }
    Ok(())
}

fn print_logs(value: &Value) {
    let lines = value.get("lines").and_then(Value::as_array);
    match lines {
        Some(lines) if !lines.is_empty() => {
            for line in lines {
                match line.as_str() {
                    Some(text) => println!("{text}"),
                    None => println!("{line}"),
                }
            }
        }
        _ => println!("(no log lines)"),
    }
}

#[cfg(feature = "test-support")]
pub fn test_cases() -> Vec<(&'static str, fn())> {
    tests::cases()
}
