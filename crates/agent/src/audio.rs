use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{mpsc::Sender, Arc};
use std::time::Duration;

use screen_spy_proto::{live_frame, FRAME_LIVE_AUDIO};

use crate::config::Config;
use crate::encoder::{AUDIO_BYTES_PER_SAMPLE, AUDIO_CHANNELS, AUDIO_RATE};
use crate::state::{AudioChunk, Shared};
use crate::util::now_ms;

/// 20 ms of 48 kHz stereo s16le.
const CHUNK_MS: usize = 20;
const CHUNK_BYTES: usize =
    (AUDIO_RATE as usize * CHUNK_MS / 1000) * AUDIO_CHANNELS as usize * AUDIO_BYTES_PER_SAMPLE;

enum Spec {
    Argv(Vec<String>),
    Shell(String),
}

impl Spec {
    fn spawn(&self) -> std::io::Result<Child> {
        let mut cmd = match self {
            Spec::Argv(argv) => {
                let (program, args) = argv.split_first().expect("audio argv is non-empty");
                let mut c = Command::new(program);
                c.args(args);
                c
            }
            Spec::Shell(line) => {
                #[cfg(windows)]
                {
                    let mut c = Command::new("cmd");
                    c.args(["/C", line]);
                    c
                }
                #[cfg(not(windows))]
                {
                    let mut c = Command::new("sh");
                    c.args(["-c", line]);
                    c
                }
            }
        };
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
    }
}

pub fn spawn(
    state: Arc<Shared>,
    cfg: Config,
    tx: Sender<AudioChunk>,
) -> Option<std::thread::JoinHandle<()>> {
    if !cfg.audio.enabled {
        tracing::info!("audio capture disabled by config");
        return None;
    }
    let (spec, description) = resolve_source(&cfg)?;
    *state.audio_source.write().unwrap() = Some(description.clone());
    tracing::info!(source = %description, "starting system audio capture");

    std::thread::Builder::new()
        .name("audio".into())
        .spawn(move || {
            let mut backoff = Duration::from_secs(1);
            while state.running.load(Ordering::Relaxed) {
                let mut child = match spec.spawn() {
                    Ok(child) => child,
                    Err(err) => {
                        state.audio_available.store(false, Ordering::Relaxed);
                        tracing::warn!(error = %err, "could not start audio capture");
                        sleep_running(&state, backoff);
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                        continue;
                    }
                };
                state.audio_available.store(true, Ordering::Relaxed);
                backoff = Duration::from_secs(1);
                let Some(mut stdout) = child.stdout.take() else {
                    continue;
                };
                loop {
                    if !state.running.load(Ordering::Relaxed) {
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                    let mut buf = vec![0u8; CHUNK_BYTES];
                    match stdout.read_exact(&mut buf) {
                        Ok(()) => {
                            let ts = now_ms();
                            if state.live_audio.load(Ordering::Relaxed) {
                                let _ = state.live_tx.send(live_frame(FRAME_LIVE_AUDIO, ts, &buf));
                            }
                            let chunk = AudioChunk {
                                ts_ms: ts,
                                pcm: buf,
                            };
                            // Fan out to any media publisher without disturbing
                            // the existing single-consumer archive path.
                            let _ = state.audio_tx.send(chunk.clone());
                            if tx.send(chunk).is_err() {
                                // Capture thread is gone; nothing left to do.
                                let _ = child.kill();
                                let _ = child.wait();
                                return;
                            }
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "audio source ended");
                            break;
                        }
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
                state.audio_available.store(false, Ordering::Relaxed);
                sleep_running(&state, Duration::from_secs(3));
            }
        })
        .ok()
}

fn sleep_running(state: &Shared, mut duration: Duration) {
    let slice = Duration::from_millis(200);
    while !duration.is_zero() && state.running.load(Ordering::Relaxed) {
        let step = duration.min(slice);
        std::thread::sleep(step);
        duration -= step;
    }
}

fn resolve_source(cfg: &Config) -> Option<(Spec, String)> {
    if let Some(command) = &cfg.audio.command {
        return Some((Spec::Shell(command.clone()), format!("command: {command}")));
    }
    #[cfg(target_os = "linux")]
    {
        if let Some((source, argv)) = detect_linux_monitor() {
            return Some((Spec::Argv(argv), format!("parec: {source}")));
        }
        if let Some((source, argv)) = detect_pipewire_monitor() {
            return Some((Spec::Argv(argv), format!("pw-record: {source}")));
        }
        tracing::warn!(
            "no PulseAudio/PipeWire monitor source found; set [audio] command explicitly"
        );
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        tracing::warn!(
            "system audio capture is not auto-detected on this OS; set [audio] command \
             (raw s16le, 48 kHz, stereo on stdout)"
        );
        None
    }
}

#[cfg(target_os = "linux")]
fn detect_linux_monitor() -> Option<(String, Vec<String>)> {
    if !command_exists("parec") {
        return None;
    }
    let mut source = None;
    if let Ok(out) = Command::new("pactl").args(["get-default-sink"]).output() {
        if out.status.success() {
            let sink = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !sink.is_empty() {
                source = Some(format!("{sink}.monitor"));
            }
        }
    }
    if source.is_none() {
        if let Ok(out) = Command::new("pactl")
            .args(["list", "short", "sources"])
            .output()
        {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let fields: Vec<&str> = line.split_whitespace().collect();
                if let Some(name) = fields.get(1) {
                    if name.ends_with(".monitor") {
                        source = Some((*name).to_string());
                        break;
                    }
                }
            }
        }
    }
    let source = source?;
    let argv = vec![
        "parec".to_string(),
        format!("--device={source}"),
        "--format=s16le".to_string(),
        format!("--rate={AUDIO_RATE}"),
        format!("--channels={AUDIO_CHANNELS}"),
        "--raw".to_string(),
        "--latency-msec=20".to_string(),
    ];
    Some((source, argv))
}

#[cfg(target_os = "linux")]
fn detect_pipewire_monitor() -> Option<(String, Vec<String>)> {
    if !command_exists("pw-record") || !command_exists("pactl") {
        return None;
    }
    let out = Command::new("pactl")
        .args(["list", "short", "sources"])
        .output()
        .ok()?;
    let source = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .find(|name| name.ends_with(".monitor"))?
        .to_string();
    let argv = vec![
        "pw-record".to_string(),
        format!("--target={source}"),
        format!("--rate={AUDIO_RATE}"),
        format!("--channels={AUDIO_CHANNELS}"),
        "--format=s16".to_string(),
        "--raw".to_string(),
        "-".to_string(),
    ];
    Some((source, argv))
}

#[cfg(target_os = "linux")]
fn command_exists(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| {
                let candidate = dir.join(name);
                candidate.is_file()
            })
        })
        .unwrap_or(false)
}
