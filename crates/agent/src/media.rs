//! On-demand RTMP publisher: raw RGB24 video on stdin and, when audio is
//! available, s16le/48 kHz/stereo PCM over a loopback TCP socket.
//!
//! The capture thread owns acquisition and resizing; this module only starts
//! one ffmpeg process per requested session, writes frames, and fans PCM from
//! the shared audio broadcast into ffmpeg. The publish URL carries a short-lived
//! token, so it is never logged: [`redact_url`] strips it from stderr lines.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

use crate::config::MediaConfig;
use crate::state::{AudioChunk, MediaFrame, MediaSettings, Shared};
use crate::util::now_ms;

/// Small bounded hand-off; capture drops frames instead of blocking.
const FRAME_QUEUE: usize = 2;
const POLL: Duration = Duration::from_millis(100);
const AUDIO_POLL: Duration = Duration::from_millis(10);
const JOIN_TIMEOUT: Duration = Duration::from_secs(3);
const TAIL_LIMIT: usize = 240;

/// Best-effort check that an ffmpeg binary is runnable. Used only to advertise
/// the `media` capability; actual failures surface when a publisher starts.
pub fn ffmpeg_available() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Whether a media frame is due. `last_elapsed_secs` is the time since the
/// previous media frame; `None` means the first frame after a start.
pub(crate) fn frame_due(last_elapsed_secs: Option<f32>, fps: f32) -> bool {
    let fps = fps.clamp(0.1, 60.0);
    match last_elapsed_secs {
        Some(elapsed) => elapsed >= 1.0 / fps - 0.005,
        None => true,
    }
}

/// Validate a server-issued publish URL without parsing the token. The stream
/// path must contain the agent id as one segment. `rtmps://` is accepted in
/// addition to `rtmp://`: the server mints the scheme, and ffmpeg supports both.
pub(crate) fn validate_publish_url(url: &str, agent_id: &str) -> Result<()> {
    let Some(rest) = url
        .strip_prefix("rtmps://")
        .or_else(|| url.strip_prefix("rtmp://"))
    else {
        bail!("publish_url must start with rtmp:// or rtmps://");
    };
    let (authority, tail) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        bail!("publish_url has no host");
    }
    let path = tail.split(['?', '#']).next().unwrap_or("");
    if agent_id.is_empty() || !path.split('/').any(|segment| segment == agent_id) {
        bail!("publish_url stream path does not contain the agent id");
    }
    Ok(())
}

/// Strip a publish URL's token so it is safe to log.
pub(crate) fn redact_url(value: &str) -> String {
    match value.split_once("token=") {
        Some((head, _)) => format!("{head}token=REDACTED"),
        None => value.to_string(),
    }
}

/// Build the ffmpeg argv. No shell is involved; `audio_port` is the loopback
/// listener the PCM writer accepts on, or `None` for a video-only session.
pub(crate) fn ffmpeg_args(
    settings: &MediaSettings,
    width: u32,
    height: u32,
    audio_port: Option<u16>,
    config: &MediaConfig,
    publish_url: &str,
) -> Vec<String> {
    let gop = ((settings.fps * config.gop_secs as f32).round() as u32).max(1);
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "rgb24".into(),
        "-s".into(),
        format!("{width}x{height}"),
        "-r".into(),
        format!("{:.3}", settings.fps),
        "-i".into(),
        "pipe:0".into(),
    ];
    if let Some(port) = audio_port {
        args.extend([
            "-f".into(),
            "s16le".into(),
            "-ar".into(),
            "48000".into(),
            "-ac".into(),
            "2".into(),
            "-i".into(),
            format!("tcp://127.0.0.1:{port}"),
        ]);
    }
    args.extend([
        "-c:v".into(),
        "libx264".into(),
        "-preset".into(),
        config.preset.clone(),
        "-tune".into(),
        "zerolatency".into(),
        "-g".into(),
        gop.to_string(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-b:v".into(),
        format!("{}k", settings.bitrate_kbps),
        "-maxrate".into(),
        format!("{}k", settings.bitrate_kbps),
        "-bufsize".into(),
        format!("{}k", settings.bitrate_kbps.saturating_mul(2)),
    ]);
    if audio_port.is_some() {
        args.extend([
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            format!("{}k", config.audio_bitrate_kbps),
        ]);
    }
    args.extend(["-f".into(), "flv".into(), publish_url.to_string()]);
    args
}

/// Start (or keep) the publisher for `request`. Same settings while active is
/// idempotent; changed settings restart the process. Audio falls back to
/// video-only when no capture source is available. `publish_url` carries a
/// token and must never be logged.
pub fn start(state: &Arc<Shared>, publish_url: String, request: MediaSettings) -> Result<()> {
    let mut settings = request;
    let mut audio_fallback = false;
    if settings.audio && !state.audio_available.load(Ordering::Relaxed) {
        settings.audio = false;
        audio_fallback = true;
    }

    let current = state.media_settings();
    if current.as_ref() == Some(&settings) && state.media_status().active {
        return Ok(());
    }

    stop(state);

    let (tx, rx): (SyncSender<MediaFrame>, Receiver<MediaFrame>) =
        std::sync::mpsc::sync_channel(FRAME_QUEUE);
    state.set_media_frame_tx(Some(tx));
    state.begin_media(settings.clone(), now_ms());
    if audio_fallback {
        // Record why the session is silent without failing it.
        state.media_status.write().unwrap().last_error =
            Some("audio requested but no capture source; publishing video only".into());
    }

    let worker_state = Arc::clone(state);
    let config = state.media_config.clone();
    let worker_settings = settings.clone();
    let worker = thread::Builder::new()
        .name("media".into())
        .spawn(move || {
            if let Err(err) = run_publisher(
                worker_state.clone(),
                config,
                worker_settings,
                publish_url,
                rx,
            ) {
                let message = format!("{err:#}");
                warn!(error = %message, "media publisher stopped");
                worker_state.fail_media(message);
            }
        })
        .context("spawning media publisher thread")?;
    state.set_media_worker(Some(worker));

    info!(
        fps = settings.fps,
        width = settings.max_width,
        bitrate_kbps = settings.bitrate_kbps,
        audio = settings.audio,
        "media publisher requested"
    );
    Ok(())
}

/// Stop the publisher, kill ffmpeg, close the audio socket, and join the
/// worker with a bounded wait. Clears the reported status.
pub fn stop(state: &Arc<Shared>) {
    state.end_media();
    state.set_media_frame_tx(None);
    if let Some(worker) = state.take_media_worker() {
        join_timeout(worker, JOIN_TIMEOUT);
    }
}

/// Stop the publisher during process shutdown. Same as [`stop`].
pub fn shutdown(state: &Arc<Shared>) {
    stop(state);
}

fn join_timeout(handle: JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            warn!("media publisher thread did not stop promptly");
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let _ = handle.join();
}

fn run_publisher(
    state: Arc<Shared>,
    config: MediaConfig,
    settings: MediaSettings,
    publish_url: String,
    rx: Receiver<MediaFrame>,
) -> Result<()> {
    let mut publisher: Option<Publisher> = None;
    loop {
        if !state.running.load(Ordering::Relaxed)
            || state.media_settings().as_ref() != Some(&settings)
        {
            break;
        }
        match rx.recv_timeout(POLL) {
            Ok(frame) => {
                let stale_dims = publisher
                    .as_ref()
                    .map(|p| p.dims != (frame.width, frame.height))
                    .unwrap_or(false);
                if stale_dims {
                    publisher = None;
                }
                if publisher.is_none() {
                    let spawned = Publisher::spawn(
                        &state,
                        &config,
                        &settings,
                        (frame.width, frame.height),
                        &publish_url,
                    )?;
                    publisher = Some(spawned);
                }
                if let Some(p) = publisher.as_mut() {
                    if let Err(err) = p.write_frame(&frame.rgb) {
                        let message = format!("writing to ffmpeg failed: {err:#}");
                        state.fail_media(&message);
                        return Err(err);
                    }
                    state.record_media_frame();
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(p) = publisher.as_mut() {
                    if let Some(status) = p.check_exit() {
                        let message = p
                            .tail()
                            .unwrap_or_else(|| format!("ffmpeg exited ({status})"));
                        state.fail_media(message);
                        return Ok(());
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    drop(publisher);
    Ok(())
}

struct Publisher {
    child: Child,
    stdin: Option<ChildStdin>,
    dims: (u32, u32),
    tail: Arc<Mutex<String>>,
    stderr: Option<JoinHandle<()>>,
    audio_stop: Option<Arc<AtomicBool>>,
    audio: Option<JoinHandle<()>>,
}

impl Publisher {
    fn spawn(
        state: &Arc<Shared>,
        config: &MediaConfig,
        settings: &MediaSettings,
        dims: (u32, u32),
        publish_url: &str,
    ) -> Result<Self> {
        // Bind the loopback audio listener before ffmpeg starts; ffmpeg is the
        // TCP client (`tcp://127.0.0.1:port`).
        let audio_listener = if settings.audio {
            let listener =
                TcpListener::bind("127.0.0.1:0").context("binding the media audio listener")?;
            listener
                .set_nonblocking(true)
                .context("making the media audio listener non-blocking")?;
            Some(listener)
        } else {
            None
        };
        let audio_port = audio_listener
            .as_ref()
            .map(|listener| listener.local_addr().map(|addr| addr.port()))
            .transpose()
            .context("reading the media audio port")?;

        let args = ffmpeg_args(settings, dims.0, dims.1, audio_port, config, publish_url);

        let mut child = Command::new("ffmpeg")
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawning ffmpeg for the media publisher (is ffmpeg on PATH?)")?;
        let stdin = child.stdin.take().context("ffmpeg stdin unavailable")?;
        let stderr_pipe = child.stderr.take().context("ffmpeg stderr unavailable")?;

        let tail = Arc::new(Mutex::new(String::new()));
        let tail_writer = Arc::clone(&tail);
        let stderr = thread::Builder::new()
            .name("media-stderr".into())
            .spawn(move || {
                for line in BufReader::new(stderr_pipe).lines().map_while(Result::ok) {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let redacted = redact_url(&line);
                    let lower = redacted.to_ascii_lowercase();
                    if lower.contains("error")
                        || lower.contains("failed")
                        || lower.contains("invalid")
                    {
                        warn!(line = %redacted, "media ffmpeg");
                    } else {
                        debug!(line = %redacted, "media ffmpeg");
                    }
                    let mut guard = tail_writer.lock().unwrap();
                    *guard = redacted.chars().take(TAIL_LIMIT).collect();
                }
            })
            .context("spawning the media stderr reader")?;

        let (audio_stop, audio) = match audio_listener {
            Some(listener) => {
                let stop = Arc::new(AtomicBool::new(false));
                let flag = Arc::clone(&stop);
                let receiver = state.audio_tx.subscribe();
                let handle = thread::Builder::new()
                    .name("media-audio".into())
                    .spawn(move || audio_writer(listener, receiver, flag))
                    .context("spawning the media audio writer")?;
                (Some(stop), Some(handle))
            }
            None => (None, None),
        };

        info!(
            width = dims.0,
            height = dims.1,
            fps = settings.fps,
            audio = settings.audio,
            "media publisher started"
        );
        Ok(Self {
            child,
            stdin: Some(stdin),
            dims,
            tail,
            stderr: Some(stderr),
            audio_stop,
            audio,
        })
    }

    fn write_frame(&mut self, rgb: &[u8]) -> Result<()> {
        let stdin = self.stdin.as_mut().context("ffmpeg stdin is closed")?;
        stdin.write_all(rgb).context("writing a frame to ffmpeg")
    }

    fn check_exit(&mut self) -> Option<std::process::ExitStatus> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(status),
            _ => None,
        }
    }

    fn tail(&self) -> Option<String> {
        let text = self.tail.lock().unwrap().clone();
        (!text.is_empty()).then_some(text)
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(stop) = self.audio_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        if let Some(handle) = self.audio.take() {
            let _ = handle.join();
        }
        // The stderr pipe closes once the child is gone.
        if let Some(handle) = self.stderr.take() {
            let _ = handle.join();
        }
    }
}

fn audio_writer(
    listener: TcpListener,
    mut receiver: broadcast::Receiver<AudioChunk>,
    stop: Arc<AtomicBool>,
) {
    let mut stream: Option<TcpStream> = None;
    while !stop.load(Ordering::Relaxed) {
        if stream.is_none() {
            match listener.accept() {
                Ok((socket, _)) => {
                    let _ = socket.set_write_timeout(Some(Duration::from_secs(1)));
                    stream = Some(socket);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(AUDIO_POLL);
                }
                Err(err) => {
                    debug!(error = %err, "media audio accept failed");
                    thread::sleep(AUDIO_POLL);
                }
            }
            continue;
        }
        match receiver.try_recv() {
            Ok(chunk) => {
                if let Some(socket) = stream.as_mut() {
                    if socket.write_all(&chunk.pcm).is_err() {
                        stream = None;
                    }
                }
            }
            Err(broadcast::error::TryRecvError::Lagged(dropped)) => {
                debug!(dropped, "media audio lagged; old chunks dropped");
            }
            Err(broadcast::error::TryRecvError::Empty) => thread::sleep(AUDIO_POLL),
            Err(broadcast::error::TryRecvError::Closed) => break,
        }
    }
    drop(stream);
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod tests {
    use super::*;
    use crate::logs::LogBuffer;
    use crate::store::Store;

    #[cfg_attr(test, test)]
    fn frame_gating_matches_the_requested_rate() {
        assert!(frame_due(None, 10.0));
        assert!(frame_due(Some(0.100), 10.0));
        assert!(!frame_due(Some(0.050), 10.0));
        assert!(frame_due(Some(0.034), 30.0));
        assert!(!frame_due(Some(0.020), 30.0));
        // Degenerate rates are clamped, never divide by zero.
        assert!(frame_due(Some(10.0), 0.0));
    }

    #[cfg_attr(test, test)]
    fn publish_url_validation_requires_rtmp_and_the_agent_path() {
        assert!(validate_publish_url("rtmp://spy.lan:1935/live/cam?token=abc", "cam").is_ok());
        assert!(validate_publish_url("rtmp://spy.lan/live/cam", "cam").is_ok());
        assert!(validate_publish_url("rtmps://spy.lan:1936/live/cam?token=abc", "cam").is_ok());
        assert!(validate_publish_url("rtmps://spy.lan/live/cam", "cam").is_ok());
        assert!(validate_publish_url("http://spy.lan/live/cam", "cam").is_err());
        assert!(validate_publish_url("https://spy.lan/live/cam", "cam").is_err());
        assert!(validate_publish_url("rtmp://spy.lan/live/other?token=x", "cam").is_err());
        assert!(validate_publish_url("rtmps://spy.lan/live/other?token=x", "cam").is_err());
        // The id must be a path segment, not merely somewhere in the query.
        assert!(validate_publish_url("rtmp://spy.lan/live/x?token=cam", "cam").is_err());
        assert!(validate_publish_url("rtmp:///live/cam", "cam").is_err());
        assert!(validate_publish_url("rtmps:///live/cam", "cam").is_err());
    }

    #[cfg_attr(test, test)]
    fn urls_are_redacted_before_logging() {
        let line = "rtmp://spy.lan:1935/live/cam?token=supersecret: connection refused";
        let redacted = redact_url(line);
        assert!(!redacted.contains("supersecret"));
        assert!(redacted.contains("token=REDACTED"));
        // rtmps:// URLs are redacted the same way.
        let tls = "rtmps://spy.lan:1936/live/cam?token=supersecret: connection refused";
        let redacted_tls = redact_url(tls);
        assert!(!redacted_tls.contains("supersecret"));
        assert!(redacted_tls.contains("token=REDACTED"));
        assert_eq!(redact_url("no url here"), "no url here");
    }

    #[cfg_attr(test, test)]
    fn ffmpeg_args_are_a_plain_argv_with_aac_only_for_audio() {
        let config = MediaConfig::default();
        let settings = MediaSettings {
            fps: 10.0,
            max_width: 640,
            bitrate_kbps: 800,
            audio: true,
        };
        let with_audio = ffmpeg_args(
            &settings,
            640,
            360,
            Some(45678),
            &config,
            "rtmp://spy/live/cam?token=t",
        );
        let joined = with_audio.join(" ");
        assert!(joined.starts_with("-hide_banner -loglevel warning"));
        assert!(joined.contains("-f rawvideo -pix_fmt rgb24 -s 640x360 -r 10.000 -i pipe:0"));
        assert!(joined.contains("-i tcp://127.0.0.1:45678"));
        assert!(joined.contains("-c:v libx264"));
        assert!(joined.contains("-preset ultrafast"));
        assert!(joined.contains("-tune zerolatency"));
        // gop = fps * gop_secs = 10 * 2
        assert!(joined.contains("-g 20"));
        assert!(joined.contains("-b:v 800k -maxrate 800k -bufsize 1600k"));
        assert!(joined.contains("-c:a aac -b:a 128k"));
        assert!(joined.ends_with("-f flv rtmp://spy/live/cam?token=t"));

        let video_only = ffmpeg_args(
            &settings,
            640,
            360,
            None,
            &config,
            "rtmp://spy/live/cam?token=t",
        );
        let joined = video_only.join(" ");
        assert!(!joined.contains("tcp://"));
        assert!(!joined.contains("-c:a aac"));
    }

    #[cfg_attr(test, test)]
    fn audio_broadcast_fans_out_cloned_chunks() {
        let (tx, mut rx1) = broadcast::channel::<AudioChunk>(8);
        let mut rx2 = tx.subscribe();
        let chunk = AudioChunk {
            ts_ms: 5,
            pcm: vec![1, 2, 3, 4],
        };
        tx.send(chunk.clone()).unwrap();
        assert_eq!(rx1.try_recv().unwrap().pcm, vec![1, 2, 3, 4]);
        assert_eq!(rx2.try_recv().unwrap().pcm, vec![1, 2, 3, 4]);
        assert_eq!(chunk.ts_ms, 5);
    }

    fn test_state() -> (Arc<Shared>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "screen-spy-media-state-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(&dir).unwrap());
        let cfg = crate::config::Config {
            token: "test".into(),
            synthetic: true,
            encoder: "libx264".into(),
            data_dir: Some(dir.clone()),
            ..crate::config::Config::default()
        };
        let state = Arc::new(Shared::new(
            &cfg,
            store,
            LogBuffer::default(),
            "host".into(),
            "agent".into(),
        ));
        (state, dir)
    }

    #[cfg_attr(test, test)]
    fn start_and_stop_update_the_reported_status() {
        let (state, dir) = test_state();
        let settings = MediaSettings {
            fps: 12.0,
            max_width: 640,
            bitrate_kbps: 900,
            audio: false,
        };
        state.begin_media(settings.clone(), 1234);
        let status = state.media_status();
        assert!(status.active);
        assert_eq!(status.publisher, "ffmpeg");
        assert_eq!(status.started_ms, Some(1234));
        assert_eq!(status.fps, 12.0);
        assert!(state.status().media.unwrap().active);
        // Media fps is reflected in the capture cadence.
        assert!(state.status().effective_fps >= 12.0);

        state.record_media_frame();
        assert_eq!(state.media_status().frames_sent, 1);

        state.fail_media("ffmpeg exited (exit status: 1)");
        let status = state.media_status();
        assert!(!status.active);
        assert!(status.last_error.unwrap().contains("ffmpeg exited"));

        state.end_media();
        let status = state.media_status();
        assert!(!status.active);
        assert_eq!(status.last_error, None);
        assert_eq!(state.media_settings(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            (
                "frame_gating_matches_the_requested_rate",
                frame_gating_matches_the_requested_rate,
            ),
            (
                "publish_url_validation_requires_rtmp_and_the_agent_path",
                publish_url_validation_requires_rtmp_and_the_agent_path,
            ),
            (
                "urls_are_redacted_before_logging",
                urls_are_redacted_before_logging,
            ),
            (
                "ffmpeg_args_are_a_plain_argv_with_aac_only_for_audio",
                ffmpeg_args_are_a_plain_argv_with_aac_only_for_audio,
            ),
            (
                "audio_broadcast_fans_out_cloned_chunks",
                audio_broadcast_fans_out_cloned_chunks,
            ),
            (
                "start_and_stop_update_the_reported_status",
                start_and_stop_update_the_reported_status,
            ),
        ]
    }
}
