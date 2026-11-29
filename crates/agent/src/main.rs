use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Parser;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use screen_spy_agent::logs::LogBuffer;
use screen_spy_agent::state::Shared;
use screen_spy_agent::{audio, capture, client, config, encoder, media, store, util};

#[derive(Debug, Parser)]
#[command(
    name = "screen-spy-agent",
    version,
    about = "Captures the screen into long-GOP VP9/Opus WebM segments and takes orders from a screen-spy server"
)]
struct Args {
    /// Path to agent.toml (default: $XDG_CONFIG_HOME/screen-spy/agent.toml).
    #[arg(long)]
    config: Option<PathBuf>,
    /// Override server_url from the config file.
    #[arg(long)]
    server_url: Option<String>,
    /// Override the shared token.
    #[arg(long)]
    token: Option<String>,
    /// Override the data directory.
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Render a synthetic desktop instead of the real screen (testing).
    #[arg(long)]
    synthetic: bool,
    /// Print available monitors and exit.
    #[arg(long)]
    list_monitors: bool,
    /// Write a starter config with a fresh token, then exit.
    #[arg(long)]
    init_config: bool,
    /// Capture synthetic frames for N seconds, verify the output, then exit.
    #[arg(long, value_name = "SECONDS")]
    self_test: Option<u64>,
}

fn main() {
    if let Err(err) = real_main() {
        eprintln!("screen-spy-agent: {err:#}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<()> {
    let args = Args::parse();
    let (mut cfg, cfg_path) = config::load(args.config.as_deref())?;
    if let Some(url) = args.server_url.clone() {
        cfg.server_url = url;
    }
    if let Some(token) = args.token.clone() {
        cfg.token = token;
    }
    if let Some(dir) = args.data_dir.clone() {
        cfg.data_dir = Some(dir);
    }
    if args.synthetic {
        cfg.synthetic = true;
    }

    let logs = LogBuffer::default();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(logs.clone())
        .with_ansi(false)
        .init();

    if args.init_config {
        let path = cfg_path.unwrap_or_else(config::default_config_path);
        if path.exists() {
            bail!("refusing to overwrite existing config {}", path.display());
        }
        let token = if cfg.token.trim().is_empty() {
            screen_spy_common::new_token()
        } else {
            cfg.token.clone()
        };
        config::write_example(&path, &token)?;
        println!("wrote {}", path.display());
        println!("token: {token}");
        println!("Next: put the same token in the server config, then start both.");
        return Ok(());
    }

    if args.list_monitors {
        return list_monitors(&cfg);
    }

    let notes = cfg.normalize();
    for note in notes {
        warn!("{note}");
    }

    if let Some(secs) = args.self_test {
        return self_test(cfg, secs, logs);
    }

    cfg.validate()?;

    let data_dir = cfg.data_dir();
    std::fs::create_dir_all(&data_dir)
        .with_context(|| format!("creating {}", data_dir.display()))?;
    util::set_private_dir(&data_dir)?;
    let store = Arc::new(store::Store::open(&data_dir)?);
    if let Err(err) = encoder::recover_orphans(&store) {
        warn!(error = %format!("{err:#}"), "orphan recovery failed");
    }

    let hostname = hostname::get()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    let agent_id = cfg.agent_id.clone().unwrap_or_else(|| hostname.clone());
    let state = Arc::new(Shared::new(&cfg, store, logs, hostname, agent_id));

    let (audio_tx, audio_rx) = std::sync::mpsc::channel();
    *state.audio_rx.lock().unwrap() = Some(audio_rx);
    let audio_thread = audio::spawn(state.clone(), cfg.clone(), audio_tx);

    info!(
        agent = %state.agent_id,
        data_dir = %data_dir.display(),
        "screen-spy agent starting"
    );
    let capture_thread = capture::spawn(state.clone(), cfg.clone());

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building tokio runtime")?;

    runtime.block_on(async {
        let client_state = state.clone();
        let client_cfg = cfg.clone();
        let client_task = tokio::spawn(async move { client::run(client_state, client_cfg).await });
        tokio::select! {
            _ = screen_spy_common::shutdown_signal() => info!("shutdown signal received"),
            _ = client_task => warn!("control client exited unexpectedly"),
        }
        // Kill the publisher first: it owns an ffmpeg process, a loopback
        // socket, and a worker thread that must not outlive capture.
        let media_state = state.clone();
        let _ = tokio::task::spawn_blocking(move || media::shutdown(&media_state)).await;
        state.running.store(false, Ordering::SeqCst);
        let join = tokio::task::spawn_blocking(move || {
            let _ = capture_thread.join();
        });
        let _ = tokio::time::timeout(Duration::from_secs(30), join).await;
    });

    drop(audio_thread);
    info!("screen-spy agent stopped");
    Ok(())
}

fn list_monitors(cfg: &config::Config) -> Result<()> {
    for monitor in capture::monitor_summaries(&cfg.capture_backend)? {
        println!(
            "{}\t{}\t{}x{}\t{}",
            monitor.index,
            if monitor.primary { "primary" } else { "-" },
            monitor.width,
            monitor.height,
            monitor.name
        );
    }
    Ok(())
}

fn self_test(mut cfg: config::Config, secs: u64, logs: LogBuffer) -> Result<()> {
    cfg.synthetic = true;
    cfg.audio.enabled = false;
    cfg.token = "self-test".into();
    let dir = std::env::temp_dir().join(format!("screen-spy-selftest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    cfg.data_dir = Some(dir.clone());
    cfg.normalize();

    let store = Arc::new(store::Store::open(&dir)?);
    let state = Arc::new(Shared::new(
        &cfg,
        store.clone(),
        logs,
        "self-test".to_string(),
        "self-test".to_string(),
    ));
    let capture_thread = capture::spawn(state.clone(), cfg.clone());

    let deadline = Instant::now() + Duration::from_secs(secs.max(2));
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    state.running.store(false, Ordering::SeqCst);
    let _ = capture_thread.join();

    let segments = store.list_segments(20)?;
    if segments.is_empty() {
        bail!("self-test produced no segments (encoder failed; see the log above)");
    }
    let total: u64 = segments.iter().map(|s| s.bytes).sum();
    if total == 0 {
        bail!("self-test segments are empty");
    }

    let mut probed = 0usize;
    for segment in &segments {
        let Some((path, _)) = store.find_segment(&segment.name)? else {
            continue;
        };
        let output = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=codec_name,width,height,nb_frames",
                "-of",
                "default=noprint_wrappers=1",
            ])
            .arg(&path)
            .output()
            .context("running ffprobe (is ffprobe installed?)")?;
        let text = String::from_utf8_lossy(&output.stdout);
        if output.status.success() && text.contains("codec_name=") {
            probed += 1;
        }
        println!(
            "segment {} ({}):\n{}",
            segment.name,
            util::human_bytes(segment.bytes),
            text.trim()
        );
    }
    if probed == 0 {
        bail!("ffprobe could not decode any self-test segment");
    }
    println!(
        "self-test OK: {} segment(s), {} total, encoder {}",
        segments.len(),
        util::human_bytes(total),
        state.encoder_name.read().unwrap()
    );
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
