use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::Instant;

use screen_spy_proto::{AgentStatus, Capabilities, MediaStatus};
use tokio::sync::broadcast;

use crate::config::{Config, LiveConfig, MediaConfig, RetentionConfig, SnapshotConfig};
use crate::logs::LogBuffer;
use crate::store::Store;
use crate::util::now_ms;

#[derive(Clone, Debug, PartialEq)]
pub struct CaptureSettings {
    pub fps: f32,
    pub width: u32,
    pub crf: u8,
    pub paused: bool,
    pub segment_secs: u64,
    pub encoder: String,
    pub audio_enabled: bool,
    pub audio_bitrate_kbps: u32,
}

impl CaptureSettings {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            fps: cfg.capture_fps,
            width: cfg.capture_width,
            crf: cfg.crf,
            paused: cfg.paused,
            segment_secs: cfg.segment_seconds,
            encoder: cfg.encoder.clone(),
            audio_enabled: cfg.audio.enabled,
            audio_bitrate_kbps: cfg.audio.bitrate_kbps,
        }
    }

    /// An encoder restart is required when any of these change.
    pub fn needs_restart(&self, other: &CaptureSettings) -> bool {
        (self.fps - other.fps).abs() > f32::EPSILON
            || self.width != other.width
            || self.crf != other.crf
            || self.encoder != other.encoder
            || self.audio_enabled != other.audio_enabled
            || self.audio_bitrate_kbps != other.audio_bitrate_kbps
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LiveSettings {
    pub fps: f32,
    pub max_width: u32,
    pub jpeg_quality: u8,
    pub audio: bool,
}

/// A pending on-demand still. `max_width`/`quality` have already had the
/// agent's `[snapshot]` defaults applied by the command handler. `seq` is the
/// request sequence the resulting still must carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotRequest {
    pub seq: u64,
    pub max_width: u32,
    pub quality: u8,
}

/// The most recently encoded still. `seq` is the request sequence and grows
/// monotonically; a command waits for a still whose `seq` is at least its own
/// request sequence, so it never accepts an older image.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub seq: u64,
    pub ts_ms: u64,
    pub width: u32,
    pub height: u32,
    pub jpeg: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct AudioChunk {
    #[allow(dead_code)]
    pub ts_ms: u64,
    pub pcm: Vec<u8>,
}

/// A captured frame prepared for the RTMP publisher: raw RGB24 plus the
/// dimensions the ffmpeg input was started with.
#[derive(Clone)]
pub struct MediaFrame {
    pub rgb: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// Active live-publisher settings. A change requires an ffmpeg restart.
#[derive(Clone, Debug, PartialEq)]
pub struct MediaSettings {
    pub fps: f32,
    pub max_width: u32,
    pub bitrate_kbps: u32,
    pub audio: bool,
}

pub struct Shared {
    pub settings: RwLock<CaptureSettings>,
    pub live: RwLock<Option<LiveSettings>>,
    /// Set when the capture thread must close the current segment and start a
    /// new one with fresh settings.
    pub restart: AtomicBool,
    pub running: AtomicBool,
    pub live_tx: broadcast::Sender<Vec<u8>>,
    /// Fan-out of captured PCM to every consumer (archive, live, publisher).
    /// Subscribers that fall behind get `Lagged` and drop old chunks.
    pub audio_tx: broadcast::Sender<AudioChunk>,
    pub live_audio: AtomicBool,
    pub live_started_ms: AtomicU64,
    pub audio_available: AtomicBool,
    pub audio_source: RwLock<Option<String>>,
    pub audio_rx: Mutex<Option<std::sync::mpsc::Receiver<AudioChunk>>>,
    pub encoder_name: RwLock<String>,
    pub monitor_label: RwLock<String>,
    pub current_segment: RwLock<Option<String>>,
    pub current_segment_bytes: AtomicU64,
    pub last_frame_ms: AtomicU64,
    pub frames_captured: AtomicU64,
    pub last_error: RwLock<Option<String>>,
    pub started: Instant,
    pub store: Arc<Store>,
    pub logs: LogBuffer,
    pub hostname: String,
    pub os: String,
    pub agent_id: String,
    /// Friendly name, defaulting to `agent_id` when unset.
    pub display_name: String,
    pub version: String,
    pub retention: RwLock<RetentionConfig>,
    pub live_config: LiveConfig,
    pub snapshot_config: SnapshotConfig,
    /// Set by `Command::Screenshot`; cleared by the capture thread when it
    /// encodes the still.
    pub snapshot_request: Mutex<Option<SnapshotRequest>>,
    pub snapshot_seq: AtomicU64,
    pub snapshot: RwLock<Option<Snapshot>>,

    /// Current RTMP publisher settings; `None` when stopped.
    pub media: RwLock<Option<MediaSettings>>,
    /// Live publisher state reported to the server (never carries a URL).
    pub media_status: RwLock<MediaStatus>,
    /// Bounded hand-off from the capture thread to the publisher. Frames are
    /// dropped when the publisher is behind, never blocking capture.
    pub media_frame_tx: Mutex<Option<SyncSender<MediaFrame>>>,
    pub media_worker: Mutex<Option<JoinHandle<()>>>,
    pub media_config: MediaConfig,

    #[allow(dead_code)]
    pub synthetic: bool,
    #[allow(dead_code)]
    pub monitor: String,
    pub capabilities: Capabilities,
}

impl Shared {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: &Config,
        store: Arc<Store>,
        logs: LogBuffer,
        hostname: String,
        agent_id: String,
    ) -> Self {
        let (live_tx, _) = broadcast::channel(128);
        // 20 ms chunks at 48 kHz: 64 slots is ~1.3 s, enough slack for a
        // slow publisher without unbounded growth.
        let (audio_tx, _) = broadcast::channel(64);
        let capabilities = Capabilities {
            live_video: true,
            live_audio: true,
            audio_capture: cfg.audio.enabled,
            synthetic: cfg.synthetic,
            media: crate::media::ffmpeg_available(),
        };
        Self {
            settings: RwLock::new(CaptureSettings::from_config(cfg)),
            live: RwLock::new(None),
            restart: AtomicBool::new(false),
            running: AtomicBool::new(true),
            live_tx,
            audio_tx,
            live_audio: AtomicBool::new(false),
            live_started_ms: AtomicU64::new(0),
            audio_available: AtomicBool::new(false),
            audio_source: RwLock::new(None),
            audio_rx: Mutex::new(None),
            encoder_name: RwLock::new("auto".to_string()),
            monitor_label: RwLock::new(if cfg.synthetic {
                "synthetic".to_string()
            } else {
                cfg.monitor.clone()
            }),
            current_segment: RwLock::new(None),
            current_segment_bytes: AtomicU64::new(0),
            last_frame_ms: AtomicU64::new(0),
            frames_captured: AtomicU64::new(0),
            last_error: RwLock::new(None),
            started: Instant::now(),
            store,
            logs,
            hostname,
            os: crate::util::os_name(),
            display_name: cfg
                .display_name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| agent_id.clone()),
            agent_id,
            version: screen_spy_proto::VERSION.to_string(),
            retention: RwLock::new(cfg.retention.clone()),
            live_config: cfg.live.clone(),
            snapshot_config: cfg.snapshot.clone(),
            snapshot_request: Mutex::new(None),
            snapshot_seq: AtomicU64::new(0),
            snapshot: RwLock::new(None),
            media: RwLock::new(None),
            media_status: RwLock::new(MediaStatus::default()),
            media_frame_tx: Mutex::new(None),
            media_worker: Mutex::new(None),
            media_config: cfg.media.clone(),
            synthetic: cfg.synthetic,
            monitor: cfg.monitor.clone(),
            capabilities,
        }
    }

    pub fn capture_settings(&self) -> CaptureSettings {
        self.settings.read().unwrap().clone()
    }

    pub fn live_settings(&self) -> Option<LiveSettings> {
        self.live.read().unwrap().clone()
    }

    pub fn set_live(&self, settings: LiveSettings) {
        self.live_started_ms.store(now_ms(), Ordering::SeqCst);
        self.live_audio.store(settings.audio, Ordering::SeqCst);
        *self.live.write().unwrap() = Some(settings);
    }

    pub fn stop_live(&self) {
        *self.live.write().unwrap() = None;
        self.live_audio.store(false, Ordering::SeqCst);
        self.live_started_ms.store(0, Ordering::SeqCst);
    }

    pub fn media_settings(&self) -> Option<MediaSettings> {
        self.media.read().unwrap().clone()
    }

    pub fn media_status(&self) -> MediaStatus {
        self.media_status.read().unwrap().clone()
    }

    /// Mark a publisher active. `last_error` is reset for the new session.
    pub fn begin_media(&self, settings: MediaSettings, started_ms: u64) {
        let status = MediaStatus {
            active: true,
            publisher: "ffmpeg".to_string(),
            fps: settings.fps,
            max_width: settings.max_width,
            bitrate_kbps: settings.bitrate_kbps,
            audio: settings.audio,
            started_ms: Some(started_ms),
            frames_sent: 0,
            last_error: None,
        };
        *self.media.write().unwrap() = Some(settings);
        *self.media_status.write().unwrap() = status;
    }

    /// Mark the publisher stopped and clear its status.
    pub fn end_media(&self) {
        *self.media.write().unwrap() = None;
        *self.media_status.write().unwrap() = MediaStatus::default();
    }

    pub fn record_media_frame(&self) {
        self.media_status.write().unwrap().frames_sent += 1;
    }

    /// The publisher exited or its input broke; keep the settings for display
    /// but mark it inactive with a bounded error message.
    pub fn fail_media(&self, message: impl Into<String>) {
        let message: String = message.into();
        let message: String = message.chars().take(240).collect();
        let mut status = self.media_status.write().unwrap();
        status.active = false;
        status.publisher.clear();
        status.started_ms = None;
        status.last_error = Some(message);
    }

    pub fn set_media_frame_tx(&self, tx: Option<SyncSender<MediaFrame>>) {
        *self.media_frame_tx.lock().unwrap() = tx;
    }

    /// Offer a frame to the publisher. The bounded channel drops it when the
    /// publisher is behind; capture never waits.
    pub fn send_media_frame(&self, frame: MediaFrame) {
        if let Some(tx) = self.media_frame_tx.lock().unwrap().as_ref() {
            let _ = tx.try_send(frame);
        }
    }

    pub fn set_media_worker(&self, worker: Option<JoinHandle<()>>) {
        *self.media_worker.lock().unwrap() = worker;
    }

    pub fn take_media_worker(&self) -> Option<JoinHandle<()>> {
        self.media_worker.lock().unwrap().take()
    }

    /// Arm a still and return its request sequence. The capture thread stamps
    /// the encoded image with this sequence.
    pub fn request_snapshot(&self, max_width: u32, quality: u8) -> u64 {
        let seq = self.snapshot_seq.fetch_add(1, Ordering::SeqCst) + 1;
        *self.snapshot_request.lock().unwrap() = Some(SnapshotRequest {
            seq,
            max_width,
            quality,
        });
        seq
    }

    pub fn take_snapshot_request(&self) -> Option<SnapshotRequest> {
        self.snapshot_request.lock().unwrap().take()
    }

    pub fn snapshot_pending(&self) -> bool {
        self.snapshot_request.lock().unwrap().is_some()
    }

    pub fn store_snapshot(&self, seq: u64, jpeg: Vec<u8>, width: u32, height: u32, ts_ms: u64) {
        *self.snapshot.write().unwrap() = Some(Snapshot {
            seq,
            ts_ms,
            width,
            height,
            jpeg,
        });
    }

    /// The latest still if it satisfies a request sequence at least `seq`.
    /// Snapshot sequences grow monotonically, so this can never return an image
    /// captured before the caller's request was armed.
    pub fn latest_snapshot_for(&self, seq: u64) -> Option<Snapshot> {
        self.snapshot
            .read()
            .unwrap()
            .as_ref()
            .filter(|snapshot| snapshot.seq >= seq)
            .cloned()
    }

    pub fn note_error(&self, message: impl Into<String>) {
        let message = message.into();
        tracing::warn!(%message, "capture error");
        *self.last_error.write().unwrap() = Some(message);
    }

    pub fn status(&self) -> AgentStatus {
        let settings = self.capture_settings();
        let live = self.live_settings();
        let media = self.media_settings();
        let (segments_total, storage_bytes) = self.store.stats().unwrap_or((0, 0));
        let last_frame = self.last_frame_ms.load(Ordering::Relaxed);
        let effective_fps = settings
            .fps
            .max(live.as_ref().map(|l| l.fps).unwrap_or(0.0))
            .max(media.as_ref().map(|m| m.fps).unwrap_or(0.0))
            .max(0.0);
        AgentStatus {
            agent_id: self.agent_id.clone(),
            hostname: self.hostname.clone(),
            os: self.os.clone(),
            version: self.version.clone(),
            paused: settings.paused,
            capture_fps: settings.fps,
            effective_fps,
            crf: settings.crf,
            width: settings.width,
            segment_secs: settings.segment_secs,
            encoder: self.encoder_name.read().unwrap().clone(),
            monitor: self.monitor_label.read().unwrap().clone(),
            audio_enabled: settings.audio_enabled && self.audio_available.load(Ordering::Relaxed),
            audio_source: self.audio_source.read().unwrap().clone(),
            live: live.is_some(),
            live_fps: live.map(|l| l.fps),
            current_segment: self.current_segment.read().unwrap().clone(),
            current_segment_bytes: self.current_segment_bytes.load(Ordering::Relaxed),
            segments_total,
            storage_bytes,
            uptime_secs: self.started.elapsed().as_secs(),
            last_frame_ms: (last_frame > 0).then_some(last_frame),
            last_error: self.last_error.read().unwrap().clone(),
            media: Some(self.media_status()),
        }
    }
}
