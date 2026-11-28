use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use chrono::Local;
use screen_spy_proto::SegmentInfo;

use crate::state::CaptureSettings;
use crate::store::Store;
use crate::util::{now_ms, set_private_file};

pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;
pub const AUDIO_BYTES_PER_SAMPLE: usize = 2; // s16le

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncoderKind {
    Vp9,
    SvtAv1,
    AomAv1,
    X265,
    X264,
}

impl EncoderKind {
    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Vp9 => "libvpx-vp9",
            Self::SvtAv1 => "libsvtav1",
            Self::AomAv1 => "libaom-av1",
            Self::X265 => "libx265",
            Self::X264 => "libx264",
        }
    }

    pub fn label(self) -> &'static str {
        self.ffmpeg_name()
    }

    fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "libvpx-vp9" | "vp9" => Some(Self::Vp9),
            "libsvtav1" | "svt-av1" | "svtav1" => Some(Self::SvtAv1),
            "libaom-av1" | "aom-av1" | "aom" => Some(Self::AomAv1),
            "libx265" | "x265" | "hevc" => Some(Self::X265),
            "libx264" | "x264" | "h264" => Some(Self::X264),
            _ => None,
        }
    }
}

/// Resolve `encoder = "auto"` against the local ffmpeg build. Prefer VP9:
/// it pairs with Opus in WebM and is royalty-free. AV1/HEVC/H.264 remain
/// fallbacks for older ffmpeg builds.
pub fn detect_encoder(preference: &str) -> EncoderKind {
    if let Some(kind) = EncoderKind::parse(preference) {
        return kind;
    }
    let text = Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    if text.contains("libvpx-vp9") {
        EncoderKind::Vp9
    } else if text.contains("libsvtav1") {
        EncoderKind::SvtAv1
    } else if text.contains("libaom-av1") {
        EncoderKind::AomAv1
    } else if text.contains("libx265") {
        EncoderKind::X265
    } else {
        EncoderKind::X264
    }
}

struct Sink {
    child: Child,
    stdin: Option<ChildStdin>,
}

impl Sink {
    fn spawn(mut cmd: Command, what: &str) -> Result<Self> {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawning ffmpeg for {what} (is ffmpeg on PATH?)"))?;
        let stdin = child.stdin.take().context("ffmpeg stdin unavailable")?;
        Ok(Self {
            child,
            stdin: Some(stdin),
        })
    }

    fn write(&mut self, data: &[u8]) -> Result<()> {
        let stdin = self.stdin.as_mut().context("encoder already closed")?;
        stdin.write_all(data).context("writing to ffmpeg")?;
        Ok(())
    }

    fn finish(mut self, what: &str) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        tracing::warn!(%what, ?status, "ffmpeg exited with an error");
                    }
                    return;
                }
                Ok(None) if Instant::now() >= deadline => {
                    tracing::warn!(%what, "ffmpeg did not exit in time; killing it");
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(err) => {
                    tracing::warn!(%what, error = %err, "waiting for ffmpeg failed");
                    return;
                }
            }
        }
    }
}

fn encoder_args(kind: EncoderKind, crf: u8, gop: i32) -> Vec<String> {
    let crf = crf.to_string();
    let gop = gop.to_string();
    let mut a: Vec<String> = match kind {
        EncoderKind::Vp9 => vec![
            "-c:v".into(),
            "libvpx-vp9".into(),
            "-crf".into(),
            crf,
            "-b:v".into(),
            "0".into(),
            "-g".into(),
            gop.clone(),
            "-keyint_min".into(),
            gop,
            "-row-mt".into(),
            "1".into(),
            "-tile-columns".into(),
            "2".into(),
            "-frame-parallel".into(),
            "0".into(),
            "-deadline".into(),
            "good".into(),
            "-cpu-used".into(),
            "2".into(),
            "-tune-content".into(),
            "screen".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
        ],
        EncoderKind::SvtAv1 => vec![
            "-c:v".into(),
            "libsvtav1".into(),
            "-preset".into(),
            "8".into(),
            "-crf".into(),
            crf,
            "-b:v".into(),
            "0".into(),
            "-g".into(),
            gop.clone(),
            "-keyint_min".into(),
            gop,
            "-sc_threshold".into(),
            "0".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
            "-svtav1-params".into(),
            // Long GOP, no scene-cut keyframes, no grain synthesis: exactly
            // what a mostly-static desktop wants.
            "scd=0:film-grain=0".into(),
        ],
        EncoderKind::AomAv1 => vec![
            "-c:v".into(),
            "libaom-av1".into(),
            "-cpu-used".into(),
            "6".into(),
            "-crf".into(),
            crf,
            "-b:v".into(),
            "0".into(),
            "-g".into(),
            gop.clone(),
            "-keyint_min".into(),
            gop,
            "-row-mt".into(),
            "1".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
            "-aom-params".into(),
            "tune-content=screen:lag-in-frames=19:enable-keyframe-filtering=2".into(),
        ],
        EncoderKind::X265 => vec![
            "-c:v".into(),
            "libx265".into(),
            "-preset".into(),
            "slow".into(),
            "-crf".into(),
            crf,
            "-pix_fmt".into(),
            "yuv420p".into(),
            "-x265-params".into(),
            format!("keyint={gop}:min-keyint={gop}:scenecut=0:repeat-headers=1"),
        ],
        EncoderKind::X264 => vec![
            "-c:v".into(),
            "libx264".into(),
            "-preset".into(),
            "veryfast".into(),
            "-crf".into(),
            crf,
            "-g".into(),
            gop.clone(),
            "-keyint_min".into(),
            gop,
            "-sc_threshold".into(),
            "0".into(),
            "-tune".into(),
            "stillimage".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
        ],
    };
    a.shrink_to_fit();
    a
}

fn fps_str(fps: f32) -> String {
    format!("{fps:.3}")
}

pub struct SegmentEncoder {
    settings: CaptureSettings,
    #[allow(dead_code)]
    pub encoder: EncoderKind,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub started_ms: u64,
    pub frames: u64,
    segments_dir: PathBuf,
    video_path: PathBuf,
    audio_path: Option<PathBuf>,
    final_path: PathBuf,
    video: Sink,
    audio: Option<Sink>,
}

impl SegmentEncoder {
    pub fn start(
        settings: &CaptureSettings,
        width: u32,
        height: u32,
        segments_dir: &Path,
        encoder: EncoderKind,
        with_audio: bool,
    ) -> Result<Self> {
        std::fs::create_dir_all(segments_dir)?;
        let name = unique_name(segments_dir);
        let video_path = segments_dir.join(format!(".{name}.video.webm"));
        let wanted_audio_path =
            with_audio.then(|| segments_dir.join(format!(".{name}.audio.webm")));
        let final_path = segments_dir.join(format!("{name}.webm"));

        let gop = ((settings.fps as f64 * settings.segment_secs as f64).round() as i32 + 1).max(2);

        let mut video_cmd = Command::new("ffmpeg");
        video_cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-y",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-s",
            &format!("{width}x{height}"),
            "-r",
            &fps_str(settings.fps),
            "-i",
            "pipe:0",
            "-an",
        ]);
        video_cmd.args(encoder_args(encoder, settings.crf, gop));
        video_cmd.args(["-f", "webm"]).arg(&video_path);
        let video = Sink::spawn(video_cmd, "video")?;

        let audio = if let Some(path) = &wanted_audio_path {
            let mut audio_cmd = Command::new("ffmpeg");
            audio_cmd.args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-y",
                "-f",
                "s16le",
                "-ar",
                &AUDIO_RATE.to_string(),
                "-ac",
                &AUDIO_CHANNELS.to_string(),
                "-i",
                "pipe:0",
                "-c:a",
                "libopus",
                "-b:a",
                &format!("{}k", settings.audio_bitrate_kbps),
                "-application",
                "audio",
                "-f",
                "webm",
            ]);
            audio_cmd.arg(path);
            match Sink::spawn(audio_cmd, "audio") {
                Ok(sink) => Some(sink),
                Err(err) => {
                    tracing::warn!(error = %err, "audio encoder failed to start; video only");
                    None
                }
            }
        } else {
            None
        };
        // Keep the path only when the encoder process actually started.
        let audio_path = if audio.is_some() {
            wanted_audio_path
        } else {
            None
        };

        Ok(Self {
            settings: settings.clone(),
            encoder,
            name,
            width,
            height,
            started_ms: now_ms(),
            frames: 0,
            segments_dir: segments_dir.to_path_buf(),
            video_path,
            audio_path,
            final_path,
            video,
            audio,
        })
    }

    pub fn matches(&self, settings: &CaptureSettings, width: u32, height: u32) -> bool {
        !self.settings.needs_restart(settings) && self.width == width && self.height == height
    }

    pub fn write_video(&mut self, rgb: &[u8]) -> Result<()> {
        self.video.write(rgb)?;
        self.frames += 1;
        Ok(())
    }

    pub fn write_audio(&mut self, pcm: &[u8]) -> Result<()> {
        if let Some(audio) = self.audio.as_mut() {
            audio.write(pcm)?;
        }
        Ok(())
    }

    pub fn bytes_written(&self) -> u64 {
        let mut total = std::fs::metadata(&self.video_path)
            .map(|m| m.len())
            .unwrap_or(0);
        if let Some(path) = &self.audio_path {
            total += std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        }
        total
    }

    pub fn finish(mut self, store: &Store) -> Result<Option<SegmentInfo>> {
        let ended_ms = now_ms();
        self.video.finish("video");
        if let Some(audio) = self.audio.take() {
            audio.finish("audio");
        }

        let video_bytes = std::fs::metadata(&self.video_path)
            .map(|m| m.len())
            .unwrap_or(0);
        if video_bytes == 0 {
            tracing::warn!(segment = %self.name, "encoder produced no video; discarding");
            let _ = std::fs::remove_file(&self.video_path);
            if let Some(path) = &self.audio_path {
                let _ = std::fs::remove_file(path);
            }
            return Ok(None);
        }

        let audio_bytes = self
            .audio_path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .unwrap_or(0);
        let mut has_audio = false;

        if audio_bytes > 2048 {
            let mux_path = self.segments_dir.join(format!(".{}.mux.webm", self.name));
            match mux(
                &self.video_path,
                self.audio_path.as_ref().unwrap(),
                &mux_path,
            ) {
                Ok(()) => {
                    if let Err(err) = std::fs::rename(&mux_path, &self.final_path) {
                        tracing::warn!(error = %err, "could not move muxed segment into place");
                        let _ = std::fs::rename(&self.video_path, &self.final_path);
                    } else {
                        has_audio = true;
                    }
                    let _ = std::fs::remove_file(&mux_path);
                    let _ = std::fs::remove_file(&self.video_path);
                    let _ = std::fs::remove_file(self.audio_path.as_ref().unwrap());
                }
                Err(err) => {
                    tracing::warn!(error = %err, "audio mux failed; keeping silent video");
                    let _ = std::fs::rename(&self.video_path, &self.final_path);
                    let _ = std::fs::remove_file(self.audio_path.as_ref().unwrap());
                }
            }
        } else {
            std::fs::rename(&self.video_path, &self.final_path)
                .with_context(|| format!("finalizing {}", self.final_path.display()))?;
            if let Some(path) = &self.audio_path {
                let _ = std::fs::remove_file(path);
            }
        }

        let bytes = std::fs::metadata(&self.final_path)
            .map(|m| m.len())
            .unwrap_or(0);
        let _ = set_private_file(&self.final_path);
        let info = SegmentInfo {
            // The catalog stores the on-disk name, including the container
            // extension, so `find_segment` and REST downloads resolve it.
            name: format!("{}.webm", self.name),
            started_ms: self.started_ms,
            ended_ms,
            bytes,
            duration_ms: ended_ms.saturating_sub(self.started_ms),
            width: self.width,
            height: self.height,
            fps: self.settings.fps,
            has_audio,
        };
        store.insert_segment(&info)?;
        Ok(Some(info))
    }
}

fn mux(video: &Path, audio: &Path, out: &Path) -> Result<()> {
    let status = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-i"])
        .arg(video)
        .arg("-i")
        .arg(audio)
        .args(["-map", "0:v:0", "-map", "1:a:0", "-c", "copy", "-shortest"])
        .args(["-f", "webm"])
        .arg(out)
        .status()
        .context("running ffmpeg mux")?;
    if !status.success() {
        bail!("ffmpeg mux exited with {status}");
    }
    Ok(())
}

fn unique_name(dir: &Path) -> String {
    let base = Local::now().format("%Y%m%d-%H%M%S").to_string();
    for suffix in 0..1000 {
        let name = if suffix == 0 {
            base.clone()
        } else {
            format!("{base}-{suffix}")
        };
        let final_path = dir.join(format!("{name}.webm"));
        let temp = dir.join(format!(".{name}.video.webm"));
        if !final_path.exists() && !temp.exists() {
            return name;
        }
    }
    format!("{base}-{}", now_ms())
}

/// Mux and index leftovers from a crash. Called before capture starts.
pub fn recover_orphans(store: &Store) -> Result<usize> {
    let dir = store.segments_dir();
    let mut recovered = 0;
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(0),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(rest) = file_name.strip_prefix('.') else {
            continue;
        };
        let Some(name) = rest.strip_suffix(".video.webm") else {
            continue;
        };
        if !screen_spy_proto::valid_segment_name(name) {
            continue;
        }
        let final_path = dir.join(format!("{name}.webm"));
        if final_path.exists() {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let audio_path = dir.join(format!(".{name}.audio.webm"));
        let mtime_ms = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or_else(now_ms);

        let has_audio = if audio_path.exists() {
            let mux_path = dir.join(format!(".{name}.mux.webm"));
            match mux(&path, &audio_path, &mux_path) {
                Ok(()) => {
                    let _ = std::fs::rename(&mux_path, &final_path);
                    let _ = std::fs::remove_file(&path);
                    let _ = std::fs::remove_file(&audio_path);
                    true
                }
                Err(err) => {
                    tracing::warn!(segment = %name, error = %err, "orphan mux failed");
                    let _ = std::fs::rename(&path, &final_path);
                    let _ = std::fs::remove_file(&audio_path);
                    false
                }
            }
        } else {
            let _ = std::fs::rename(&path, &final_path);
            false
        };

        let bytes = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
        if bytes == 0 {
            let _ = std::fs::remove_file(&final_path);
            continue;
        }
        let _ = set_private_file(&final_path);
        store.insert_segment(&SegmentInfo {
            name: format!("{name}.webm"),
            started_ms: mtime_ms,
            ended_ms: mtime_ms,
            bytes,
            duration_ms: 0,
            width: 0,
            height: 0,
            fps: 0.0,
            has_audio,
        })?;
        recovered += 1;
        tracing::info!(segment = %name, "recovered orphaned segment");
    }
    Ok(recovered)
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod tests {
    use super::*;

    #[cfg_attr(test, test)]
    fn encoder_parse_and_detect() {
        assert_eq!(EncoderKind::parse("auto"), None);
        assert_eq!(EncoderKind::parse("vp9"), Some(EncoderKind::Vp9));
        assert_eq!(EncoderKind::parse("libvpx-vp9"), Some(EncoderKind::Vp9));
        assert_eq!(EncoderKind::parse("libsvtav1"), Some(EncoderKind::SvtAv1));
        assert_eq!(EncoderKind::parse("Libaom-AV1"), Some(EncoderKind::AomAv1));
        assert_eq!(EncoderKind::parse("x265"), Some(EncoderKind::X265));
        assert_eq!(EncoderKind::parse("h264"), Some(EncoderKind::X264));
    }

    #[cfg_attr(test, test)]
    fn gop_is_long_but_positive() {
        let args = encoder_args(EncoderKind::Vp9, 42, 601);
        let joined = args.join(" ");
        assert!(joined.contains("-c:v libvpx-vp9"));
        assert!(joined.contains("-g 601"));
        assert!(joined.contains("-keyint_min 601"));
        assert!(joined.contains("-tune-content screen"));
    }

    #[cfg_attr(test, test)]
    fn orphan_recovery_keeps_container_extension() {
        let dir = std::env::temp_dir().join(format!(
            "screen-spy-orphan-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        let base = "20260101-000000";
        std::fs::write(
            store.segments_dir().join(format!(".{base}.video.webm")),
            b"webm",
        )
        .unwrap();

        assert_eq!(recover_orphans(&store).unwrap(), 1);
        let segments = store.list_segments(10).unwrap();
        assert_eq!(segments[0].name, format!("{base}.webm"));
        assert!(store.find_segment(&segments[0].name).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            ("encoder_parse_and_detect", encoder_parse_and_detect),
            ("gop_is_long_but_positive", gop_is_long_but_positive),
            (
                "orphan_recovery_keeps_container_extension",
                orphan_recovery_keeps_container_extension,
            ),
        ]
    }
}
