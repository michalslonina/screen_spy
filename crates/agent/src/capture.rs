use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, RgbaImage};
use screen_spy_proto::{live_frame, FRAME_LIVE_VIDEO};
use tracing::{info, warn};

use crate::config::Config;
use crate::encoder::{detect_encoder, SegmentEncoder};
#[cfg(target_os = "linux")]
use crate::fbgrab::{describe as describe_framebuffer, FbGrabSource};
#[cfg(target_os = "linux")]
use crate::kmsgrab::{describe as describe_scanout, KmsGrabSource};
use crate::state::{AudioChunk, LiveSettings, Shared};
use crate::synthetic;
use crate::util::{even, now_ms};
use crate::wayland::{use_wayland, WaylandSource};

/// True when `capture_backend` selects the raw framebuffer (`fbgrab`) path.
///
/// Parsed on every platform so a value can be recognised before it reaches
/// the Linux-only source; `config::validate` rejects it elsewhere.
pub fn use_fbgrab(explicit: &str) -> bool {
    matches!(
        explicit.trim().to_ascii_lowercase().as_str(),
        "fbgrab" | "fbdev" | "fb" | "framebuffer"
    )
}

/// True when `capture_backend` selects the KMS scanout (`kmsgrab`) path.
///
/// Same rule as `use_fbgrab`: recognised on every platform, rejected by
/// `config::validate` outside Linux.
pub fn use_kmsgrab(explicit: &str) -> bool {
    matches!(
        explicit.trim().to_ascii_lowercase().as_str(),
        "kmsgrab" | "kms" | "drm"
    )
}

pub fn spawn(state: Arc<Shared>, cfg: Config) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("capture".into())
        .spawn(move || {
            if let Err(err) = run(state.clone(), cfg) {
                state.note_error(format!("capture thread stopped: {err:#}"));
                tracing::error!(error = %format!("{err:#}"), "capture thread stopped");
            }
        })
        .expect("spawning capture thread")
}

fn run(state: Arc<Shared>, cfg: Config) -> Result<()> {
    let kind = detect_encoder(&cfg.encoder);
    *state.encoder_name.write().unwrap() = kind.label().to_string();
    info!(encoder = kind.label(), "capture encoder resolved");

    let source = loop {
        match Source::new(&cfg) {
            Ok(source) => break source,
            Err(err) => {
                state.note_error(format!("capture source unavailable: {err:#}"));
                sleep_interruptible(&state, Duration::from_secs(10));
                if !state.running.load(Ordering::Relaxed) {
                    return Ok(());
                }
            }
        }
    };
    *state.monitor_label.write().unwrap() = source.label();
    info!(source = %source.label(), "capture source ready");

    let segments_dir = cfg.segments_dir();
    let mut audio_rx = state.audio_rx.lock().unwrap().take();
    let mut enc: Option<SegmentEncoder> = None;
    let mut last_archive: Option<Instant> = None;
    let mut last_live: Option<Instant> = None;
    let mut last_media: Option<Instant> = None;
    let mut consecutive_errors: u32 = 0;
    let mut last_sweep = Instant::now();

    while state.running.load(Ordering::Relaxed) {
        // Snapshot requests are taken before the pause check so a still works
        // while archiving is paused and is served on the next capture, not on
        // the next archival tick.
        let snapshot_request = state.take_snapshot_request();
        let settings = state.capture_settings();
        let live = state.live_settings();
        let media = state.media_settings();

        if settings.paused && live.is_none() && media.is_none() && snapshot_request.is_none() {
            finalize(&mut enc, &state);
            drain_audio(&mut audio_rx, &mut enc);
            source.set_idle();
            sleep_interruptible(&state, Duration::from_millis(250));
            continue;
        }

        let effective_fps = settings
            .fps
            .max(live.as_ref().map(|l| l.fps).unwrap_or(0.0))
            .max(media.as_ref().map(|m| m.fps).unwrap_or(0.0))
            .clamp(0.2, 30.0);
        let period = Duration::from_secs_f32(1.0 / effective_fps);
        let tick = Instant::now();

        let frame = match source.capture() {
            Ok(frame) => {
                consecutive_errors = 0;
                frame
            }
            Err(err) => {
                consecutive_errors += 1;
                if consecutive_errors == 1 || consecutive_errors % 30 == 0 {
                    let msg = format!("screen capture failed: {err:#}");
                    state.note_error(&msg);
                    let _ = state.store.add_event(now_ms(), "error", &msg);
                }
                sleep_interruptible(&state, Duration::from_secs(2));
                continue;
            }
        };
        let frame_ms = now_ms();
        state.last_frame_ms.store(frame_ms, Ordering::Relaxed);
        state.frames_captured.fetch_add(1, Ordering::Relaxed);

        // Encode a requested still from this frame before the archive/live
        // paths so the caller gets it as soon as possible.
        if let Some(request) = snapshot_request {
            match encode_jpeg(&frame, request.max_width, request.quality) {
                Ok((jpeg, width, height)) => {
                    state.store_snapshot(request.seq, jpeg, width, height, frame_ms);
                    info!(width, height, "snapshot encoded");
                }
                Err(err) => state.note_error(format!("snapshot JPEG failed: {err:#}")),
            }
        }

        if !settings.paused {
            let interval = 1.0 / settings.fps;
            let archive_due = last_archive
                .map(|t| t.elapsed().as_secs_f32() >= interval - 0.02)
                .unwrap_or(true);
            let force_restart = state.restart.swap(false, Ordering::SeqCst);
            if archive_due || force_restart || enc.is_none() {
                let img = resize_to_width(&frame, settings.width);
                let (width, height) = img.dimensions();
                let mismatch = enc
                    .as_ref()
                    .map(|e| !e.matches(&settings, width, height))
                    .unwrap_or(false);
                if force_restart || mismatch {
                    finalize(&mut enc, &state);
                }
                if enc.is_none() {
                    match SegmentEncoder::start(
                        &settings,
                        width,
                        height,
                        &segments_dir,
                        kind,
                        settings.audio_enabled && state.audio_available.load(Ordering::Relaxed),
                    ) {
                        Ok(started) => {
                            info!(
                                segment = %started.name,
                                width,
                                height,
                                fps = settings.fps,
                                crf = settings.crf,
                                encoder = kind.label(),
                                "segment started"
                            );
                            *state.current_segment.write().unwrap() = Some(started.name.clone());
                            enc = Some(started);
                        }
                        Err(err) => {
                            state.note_error(format!("could not start encoder: {err:#}"));
                            sleep_interruptible(&state, Duration::from_secs(5));
                            continue;
                        }
                    }
                }
                if archive_due {
                    if let Some(encoder) = enc.as_mut() {
                        let rgb = rgba_to_rgb(&img);
                        if let Err(err) = encoder.write_video(&rgb) {
                            state.note_error(format!("encoder write failed: {err:#}"));
                            finalize(&mut enc, &state);
                        } else {
                            last_archive = Some(Instant::now());
                        }
                    }
                }
            }
        } else {
            // Paused with a live view open: keep streaming, stop archiving.
            finalize(&mut enc, &state);
        }

        drain_audio(&mut audio_rx, &mut enc);

        if let Some(encoder) = enc.as_ref() {
            *state.current_segment.write().unwrap() = Some(encoder.name.clone());
            state
                .current_segment_bytes
                .store(encoder.bytes_written(), Ordering::Relaxed);
        }

        if let Some(live) = live {
            let due = last_live
                .map(|t| t.elapsed().as_secs_f32() >= 1.0 / live.fps - 0.005)
                .unwrap_or(true);
            if due {
                match encode_live(&frame, &live) {
                    Ok(jpeg) => {
                        let _ = state
                            .live_tx
                            .send(live_frame(FRAME_LIVE_VIDEO, now_ms(), &jpeg));
                    }
                    Err(err) => state.note_error(format!("live JPEG failed: {err:#}")),
                }
                last_live = Some(Instant::now());
            }
            let started = state.live_started_ms.load(Ordering::Relaxed);
            if started > 0 && now_ms().saturating_sub(started) > cfg.live.timeout_secs * 1000 {
                info!(timeout = cfg.live.timeout_secs, "live session timed out");
                state.stop_live();
                let _ = state
                    .store
                    .add_event(now_ms(), "info", "live session timed out");
            }
        } else {
            last_live = None;
        }

        // RTMP publisher: gate at the media fps, downscale, and hand raw RGB to
        // the media thread. `try_send` drops instead of blocking capture.
        if let Some(media) = media {
            let due =
                crate::media::frame_due(last_media.map(|t| t.elapsed().as_secs_f32()), media.fps);
            if due {
                let img = resize_to_width(&frame, media.max_width);
                let (width, height) = img.dimensions();
                state.send_media_frame(crate::state::MediaFrame {
                    rgb: rgba_to_rgb(&img),
                    width,
                    height,
                });
                last_media = Some(Instant::now());
            }
        } else {
            last_media = None;
        }

        let rotate = enc
            .as_ref()
            .map(|e| now_ms().saturating_sub(e.started_ms) >= settings.segment_secs * 1000)
            .unwrap_or(false);
        if rotate || state.restart.swap(false, Ordering::SeqCst) {
            finalize(&mut enc, &state);
            last_archive = None;
        }

        if last_sweep.elapsed() >= Duration::from_secs(3600) {
            let retention = state.retention.read().unwrap().clone();
            match state
                .store
                .sweep(retention.days, retention.max_bytes, now_ms())
            {
                Ok(removed) if !removed.is_empty() => {
                    info!(count = removed.len(), "retention removed segments")
                }
                Err(err) => warn!(error = %err, "retention sweep failed"),
                _ => {}
            }
            last_sweep = Instant::now();
        }

        sleep_interruptible(&state, period.saturating_sub(tick.elapsed()));
    }

    finalize(&mut enc, &state);
    info!("capture thread stopped cleanly");
    Ok(())
}

fn finalize(slot: &mut Option<SegmentEncoder>, state: &Shared) {
    let Some(encoder) = slot.take() else {
        return;
    };
    let name = encoder.name.clone();
    match encoder.finish(&state.store) {
        Ok(Some(info)) => {
            tracing::info!(
                segment = %info.name,
                bytes = info.bytes,
                duration_ms = info.duration_ms,
                has_audio = info.has_audio,
                "segment finalized"
            );
            let _ = state.store.add_event(
                info.ended_ms,
                "info",
                &format!(
                    "segment {} finalized ({} bytes, audio={})",
                    info.name, info.bytes, info.has_audio
                ),
            );
        }
        Ok(None) => warn!(segment = %name, "segment discarded"),
        Err(err) => state.note_error(format!("finalizing segment: {err:#}")),
    }
    *state.current_segment.write().unwrap() = None;
    state.current_segment_bytes.store(0, Ordering::Relaxed);
    let retention = state.retention.read().unwrap().clone();
    match state
        .store
        .sweep(retention.days, retention.max_bytes, now_ms())
    {
        Ok(removed) if !removed.is_empty() => {
            tracing::info!(count = removed.len(), "retention removed segments")
        }
        Err(err) => warn!(error = %err, "retention sweep failed"),
        _ => {}
    }
}

fn drain_audio(rx: &mut Option<Receiver<AudioChunk>>, enc: &mut Option<SegmentEncoder>) {
    let Some(rx) = rx.as_mut() else {
        return;
    };
    while let Ok(chunk) = rx.try_recv() {
        if let Some(encoder) = enc.as_mut() {
            if let Err(err) = encoder.write_audio(&chunk.pcm) {
                warn!(error = %err, "audio write failed");
            }
        }
    }
}

pub(crate) fn rgba_to_rgb(img: &RgbaImage) -> Vec<u8> {
    let raw = img.as_raw();
    let mut out = Vec::with_capacity(raw.len() / 4 * 3);
    for px in raw.chunks_exact(4) {
        out.extend_from_slice(&px[..3]);
    }
    out
}

pub(crate) fn resize_to_width(img: &RgbaImage, target: u32) -> RgbaImage {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return img.clone();
    }
    let width = if target > 0 && target < w { target } else { w };
    let width = even(width).max(2);
    let height = even((h as f64 * width as f64 / w as f64).round() as u32).max(2);
    if width == w && height == h {
        return img.clone();
    }
    image::imageops::resize(img, width, height, FilterType::Triangle)
}

/// Encode an RGBA frame as JPEG, downscaling to `max_width` (never upscaling).
/// Returns the bytes and the encoded dimensions. Shared by the live view and
/// on-demand snapshots so the resize/encode path stays in one place.
pub fn encode_jpeg(frame: &RgbaImage, max_width: u32, quality: u8) -> Result<(Vec<u8>, u32, u32)> {
    let img = resize_to_width(frame, max_width);
    let (width, height) = img.dimensions();
    let rgb = DynamicImage::ImageRgba8(img).to_rgb8();
    let mut buf = Vec::with_capacity(96 * 1024);
    let mut encoder = JpegEncoder::new_with_quality(&mut buf, quality);
    encoder
        .encode_image(&rgb)
        .map_err(|e| anyhow::anyhow!("JPEG encode: {e}"))?;
    Ok((buf, width, height))
}

fn encode_live(frame: &RgbaImage, live: &LiveSettings) -> Result<Vec<u8>> {
    Ok(encode_jpeg(frame, live.max_width, live.jpeg_quality)?.0)
}

fn composite(images: Vec<RgbaImage>) -> RgbaImage {
    let target_h = images.iter().map(|i| i.height()).max().unwrap_or(2).max(2);
    let scaled: Vec<RgbaImage> = images
        .into_iter()
        .map(|img| {
            if img.height() == target_h {
                img
            } else {
                let w = ((img.width() as f64 * target_h as f64 / img.height() as f64).round()
                    as u32)
                    .max(2);
                image::imageops::resize(
                    &img,
                    even(w).max(2),
                    even(target_h).max(2),
                    FilterType::Triangle,
                )
            }
        })
        .collect();
    let total_w: u32 = scaled.iter().map(|i| i.width()).sum();
    let mut canvas = RgbaImage::new(even(total_w).max(2), even(target_h).max(2));
    let mut x = 0i64;
    for img in &scaled {
        image::imageops::overlay(&mut canvas, img, x, 0);
        x += img.width() as i64;
    }
    canvas
}

pub struct MonitorSummary {
    pub index: usize,
    pub primary: bool,
    pub width: u32,
    pub height: u32,
    pub name: String,
}

fn enumerate_monitors() -> Result<Vec<xcap::Monitor>> {
    let monitors =
        xcap::Monitor::all().map_err(|e| anyhow::anyhow!("enumerating monitors: {e}"))?;
    if monitors.is_empty() {
        bail!("no monitors found");
    }
    Ok(monitors)
}

fn monitor_name(monitor: &xcap::Monitor, index: usize) -> String {
    monitor
        .friendly_name()
        .unwrap_or_else(|_| format!("monitor {index}"))
}

/// Metadata for `--list-monitors`; capture selection still uses the handles.
///
/// On Wayland there is nothing to enumerate: xcap's enumeration is
/// libwayshot/wlr-screencopy, which GNOME does not implement, and the portal
/// asks the person at the machine which screen to share instead of letting us
/// pick. On the framebuffer path the device itself is the one screen.
pub fn monitor_summaries(cfg: &Config) -> Result<Vec<MonitorSummary>> {
    #[cfg(target_os = "linux")]
    if use_fbgrab(&cfg.capture_backend) {
        let (width, height, name) = describe_framebuffer(&cfg.fb_device)?;
        return Ok(vec![MonitorSummary {
            index: 0,
            primary: true,
            width,
            height,
            name,
        }]);
    }
    #[cfg(target_os = "linux")]
    if use_kmsgrab(&cfg.capture_backend) {
        let (width, height, name) = describe_scanout(cfg.drm_device.as_deref())?;
        return Ok(vec![MonitorSummary {
            index: 0,
            primary: true,
            width,
            height,
            name,
        }]);
    }
    if use_wayland(&cfg.capture_backend) {
        return Ok(vec![MonitorSummary {
            index: 0,
            primary: true,
            width: 0,
            height: 0,
            name: "wayland screencast (size chosen in the portal dialog)".to_string(),
        }]);
    }
    Ok(enumerate_monitors()?
        .iter()
        .enumerate()
        .map(|(index, monitor)| MonitorSummary {
            index,
            primary: monitor.is_primary().unwrap_or(false),
            width: monitor.width().unwrap_or(0),
            height: monitor.height().unwrap_or(0),
            name: monitor_name(monitor, index),
        })
        .collect())
}

enum Source {
    Synthetic {
        width: u32,
        height: u32,
    },
    Screen {
        monitors: Vec<xcap::Monitor>,
        label: String,
    },
    /// xdg-desktop-portal ScreenCast; the only path that works on GNOME
    /// Wayland (see `crate::wayland`).
    Wayland(WaylandSource),
    /// Raw kernel framebuffer (`/dev/fbN`), the `fbgrab` method.
    #[cfg(target_os = "linux")]
    FbGrab(FbGrabSource),
    /// KMS scanout buffer on a DRM card, the `kmsgrab` method.
    #[cfg(target_os = "linux")]
    KmsGrab(KmsGrabSource),
}

/// The device-level backends see the whole card, not one monitor. Say so
/// instead of silently ignoring `monitor`.
#[cfg(target_os = "linux")]
fn note_whole_screen(cfg: &Config, what: &str) {
    if !matches!(cfg.monitor.trim(), "primary" | "all" | "") {
        warn!(
            monitor = %cfg.monitor,
            "monitor selection is ignored: {what} is captured as one whole-screen image"
        );
    }
}

impl Source {
    fn new(cfg: &Config) -> Result<Self> {
        if cfg.synthetic {
            return Ok(Self::Synthetic {
                width: 1280,
                height: 720,
            });
        }

        #[cfg(target_os = "linux")]
        if use_fbgrab(&cfg.capture_backend) {
            note_whole_screen(cfg, "the framebuffer");
            return Ok(Self::FbGrab(FbGrabSource::new(&cfg.fb_device)?));
        }

        #[cfg(target_os = "linux")]
        if use_kmsgrab(&cfg.capture_backend) {
            note_whole_screen(cfg, "the KMS scanout");
            return Ok(Self::KmsGrab(KmsGrabSource::new(
                cfg.drm_device.as_deref(),
                cfg.kmsgrab_detile,
            )?));
        }

        if use_wayland(&cfg.capture_backend) {
            // The portal, not `monitor`, decides which screen is shared. Say so
            // instead of silently ignoring the setting.
            if !matches!(cfg.monitor.trim(), "primary" | "") {
                warn!(
                    monitor = %cfg.monitor,
                    "monitor selection is ignored on Wayland: the portal asks which screen to share"
                );
            }
            return Ok(Self::Wayland(WaylandSource::new(
                cfg.data_dir().join("wayland-restore-token"),
            )));
        }

        let mut monitors = enumerate_monitors()?;
        let selection = cfg.monitor.trim().to_ascii_lowercase();

        if selection == "all" {
            let names: Vec<String> = monitors
                .iter()
                .enumerate()
                .map(|(index, monitor)| monitor_name(monitor, index))
                .collect();
            let label = format!("all ({}): {}", monitors.len(), names.join(", "));
            return Ok(Self::Screen { monitors, label });
        }

        let index = if selection == "primary" {
            monitors
                .iter()
                .position(|m| m.is_primary().unwrap_or(false))
                .unwrap_or(0)
        } else {
            match selection.parse::<usize>() {
                Ok(index) if index < monitors.len() => index,
                Ok(index) => bail!(
                    "monitor index {index} out of range ({} monitor(s))",
                    monitors.len()
                ),
                Err(_) => bail!(
                    "invalid monitor selection {:?}; use \"primary\", \"all\", or an index",
                    cfg.monitor
                ),
            }
        };
        let name = monitor_name(&monitors[index], index);
        let label = if selection == "primary" {
            format!("primary: {name}")
        } else {
            format!("monitor {index}: {name}")
        };
        let monitor = monitors.swap_remove(index);
        Ok(Self::Screen {
            monitors: vec![monitor],
            label,
        })
    }

    fn label(&self) -> String {
        match self {
            Self::Synthetic { width, height } => format!("synthetic {width}x{height}"),
            Self::Screen { label, .. } => label.clone(),
            Self::Wayland(source) => source.label(),
            #[cfg(target_os = "linux")]
            Self::FbGrab(source) => source.label(),
            #[cfg(target_os = "linux")]
            Self::KmsGrab(source) => source.label(),
        }
    }

    /// Let a source that can be paused stop doing work while nothing wants a
    /// frame. Only the portal stream costs anything to leave running.
    fn set_idle(&self) {
        if let Self::Wayland(source) = self {
            source.set_active(false);
        }
    }

    fn capture(&self) -> Result<RgbaImage> {
        match self {
            Self::Synthetic { width, height } => Ok(synthetic::render(*width, *height, now_ms())),
            Self::Screen { monitors, .. } => {
                if monitors.len() == 1 {
                    monitors[0]
                        .capture_image()
                        .map_err(|e| anyhow::anyhow!("capturing monitor: {e}"))
                } else {
                    let mut images = Vec::with_capacity(monitors.len());
                    for (i, monitor) in monitors.iter().enumerate() {
                        let image = monitor
                            .capture_image()
                            .map_err(|e| anyhow::anyhow!("capturing monitor {i}: {e}"))?;
                        images.push(image);
                    }
                    Ok(composite(images))
                }
            }
            Self::Wayland(source) => source.capture(),
            #[cfg(target_os = "linux")]
            Self::FbGrab(source) => source.capture(),
            #[cfg(target_os = "linux")]
            Self::KmsGrab(source) => source.capture(),
        }
    }
}

fn sleep_interruptible(state: &Shared, mut duration: Duration) {
    // A snapshot request interrupts the nap within one slice so stills do not
    // wait for the next archival frame (default capture is 1 fps).
    let slice = Duration::from_millis(50);
    while !duration.is_zero() && state.running.load(Ordering::Relaxed) {
        if state.snapshot_pending() {
            return;
        }
        let step = duration.min(slice);
        std::thread::sleep(step);
        duration -= step;
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod tests {
    use super::*;

    #[cfg_attr(test, test)]
    fn resize_keeps_even_dimensions_and_aspect() {
        let img = RgbaImage::new(1920, 1081);
        let out = resize_to_width(&img, 1280);
        assert_eq!(out.width() % 2, 0);
        assert_eq!(out.height() % 2, 0);
        assert_eq!(out.width(), 1280);
        assert!((out.height() as i32 - 721).abs() <= 1);
    }

    #[cfg_attr(test, test)]
    fn no_upscale() {
        let img = RgbaImage::new(640, 360);
        let out = resize_to_width(&img, 1280);
        assert_eq!(out.dimensions(), (640, 360));
    }

    #[cfg_attr(test, test)]
    fn composite_stacks_side_by_side() {
        let a = RgbaImage::new(100, 100);
        let b = RgbaImage::new(50, 50);
        let out = composite(vec![a, b]);
        assert_eq!(out.height(), 100);
        // The 50x50 image is scaled up to the 100 px target height, so it
        // contributes 100 px of width: 100 + 100.
        assert_eq!(out.width(), 200);
    }

    #[cfg_attr(test, test)]
    fn synthetic_capture_encodes_a_decodable_jpeg() {
        let frame = crate::synthetic::render(1280, 720, 1_700_000_000_000);
        let (jpeg, width, height) = encode_jpeg(&frame, 1280, 80).unwrap();
        assert!(jpeg.len() > 1024, "JPEG is suspiciously small");
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8], "missing JPEG SOI");
        assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xD9], "missing JPEG EOI");
        let decoded = image::load_from_memory(&jpeg).expect("JPEG must decode");
        assert_eq!((decoded.width(), decoded.height()), (width, height));
        assert_eq!((width, height), (1280, 720));
    }

    #[cfg_attr(test, test)]
    fn paused_capture_serves_snapshot_promptly() {
        use crate::logs::LogBuffer;
        use crate::store::Store;

        let dir =
            std::env::temp_dir().join(format!("screen-spy-snapshot-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let store = Arc::new(Store::open(&dir).unwrap());
        let cfg = Config {
            token: "test".into(),
            synthetic: true,
            paused: true,
            // Resolved without probing ffmpeg.
            encoder: "libvpx-vp9".into(),
            data_dir: Some(dir.clone()),
            ..Config::default()
        };
        let state = Arc::new(Shared::new(
            &cfg,
            store,
            LogBuffer::default(),
            "test-host".into(),
            "test-agent".into(),
        ));
        let thread = spawn(state.clone(), cfg);

        // Let the thread enter its paused idle loop.
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        let seq = state.request_snapshot(320, 80);

        // The capture loop must notice the request within its interruptible
        // nap, not wait for an archival tick. This measures the loop pickup,
        // which is independent of how fast the test machine renders and
        // encodes a synthetic frame in an unoptimized test build.
        let mut picked = None;
        while started.elapsed() < Duration::from_secs(2) {
            if !state.snapshot_pending() {
                picked = Some(started.elapsed());
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let picked = picked.expect("capture loop never picked up the snapshot request");

        let snapshot = loop {
            if let Some(snapshot) = state.latest_snapshot_for(seq) {
                break snapshot;
            }
            if started.elapsed() > Duration::from_secs(5) {
                panic!("snapshot was not served while paused");
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let elapsed = started.elapsed();

        state.running.store(false, Ordering::SeqCst);
        let _ = thread.join();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(&snapshot.jpeg[..2], &[0xFF, 0xD8]);
        assert!(!snapshot.jpeg.is_empty());
        assert_eq!(snapshot.width, 320);
        assert!(
            picked < Duration::from_millis(250),
            "capture loop took {picked:?} to pick up a paused snapshot request"
        );
        // End-to-end latency target. Debug test builds are unoptimized, so
        // only assert the budget where the timing is representative.
        if !cfg!(debug_assertions) {
            assert!(
                elapsed < Duration::from_millis(300),
                "paused snapshot took {elapsed:?}; want under 300 ms"
            );
        }
    }

    #[cfg_attr(test, test)]
    fn rgb_conversion_drops_alpha() {
        let mut img = RgbaImage::new(2, 1);
        img.put_pixel(0, 0, image::Rgba([1, 2, 3, 4]));
        img.put_pixel(1, 0, image::Rgba([5, 6, 7, 8]));
        assert_eq!(rgba_to_rgb(&img), vec![1, 2, 3, 5, 6, 7]);
    }

    #[cfg_attr(test, test)]
    fn framebuffer_backend_is_selectable_not_implicit() {
        for value in ["fbgrab", "fbdev", "fb", "framebuffer", " FBgrab "] {
            assert!(use_fbgrab(value), "{value:?} must select the framebuffer");
        }
        for value in ["", "auto", "wayland", "x11"] {
            assert!(
                !use_fbgrab(value),
                "{value:?} must not select the framebuffer"
            );
        }
        // The explicit value must never fall through to the portal.
        assert!(!crate::wayland::use_wayland("fbgrab"));
    }

    #[cfg_attr(test, test)]
    fn scanout_backend_is_selectable_not_implicit() {
        for value in ["kmsgrab", "kms", "drm", " KMSgrab "] {
            assert!(use_kmsgrab(value), "{value:?} must select the KMS scanout");
        }
        for value in ["", "auto", "wayland", "x11", "fbgrab"] {
            assert!(
                !use_kmsgrab(value),
                "{value:?} must not select the KMS scanout"
            );
        }
        // The two direct backends must not claim each other's values, and
        // neither may fall through to the portal.
        assert!(!use_fbgrab("kmsgrab"));
        assert!(!use_kmsgrab("fbgrab"));
        assert!(!crate::wayland::use_wayland("kmsgrab"));
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            (
                "resize_keeps_even_dimensions_and_aspect",
                resize_keeps_even_dimensions_and_aspect,
            ),
            ("no_upscale", no_upscale),
            (
                "composite_stacks_side_by_side",
                composite_stacks_side_by_side,
            ),
            (
                "synthetic_capture_encodes_a_decodable_jpeg",
                synthetic_capture_encodes_a_decodable_jpeg,
            ),
            (
                "paused_capture_serves_snapshot_promptly",
                paused_capture_serves_snapshot_promptly,
            ),
            ("rgb_conversion_drops_alpha", rgb_conversion_drops_alpha),
            (
                "framebuffer_backend_is_selectable_not_implicit",
                framebuffer_backend_is_selectable_not_implicit,
            ),
            (
                "scanout_backend_is_selectable_not_implicit",
                scanout_backend_is_selectable_not_implicit,
            ),
        ]
    }
}
