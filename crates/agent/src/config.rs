use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_SERVER_URL: &str = "ws://127.0.0.1:8787/agent";
pub const DEFAULT_SEGMENT_SECONDS: u64 = 600;
pub const DEFAULT_CAPTURE_FPS: f32 = 1.0;
pub const DEFAULT_CAPTURE_WIDTH: u32 = 1280;
pub const DEFAULT_CRF: u8 = 42;
pub const DEFAULT_AUDIO_BITRATE_KBPS: u32 = 32;
pub const DEFAULT_RETENTION_DAYS: u32 = 7;
pub const DEFAULT_MAX_BYTES: u64 = 20 * 1024 * 1024 * 1024;
pub const DEFAULT_SNAPSHOT_MAX_WIDTH: u32 = 1280;
pub const DEFAULT_SNAPSHOT_QUALITY: u8 = 80;
pub const DEFAULT_SNAPSHOT_TIMEOUT_MS: u64 = 2000;
pub const DEFAULT_MEDIA_FPS: f32 = 10.0;
pub const DEFAULT_MEDIA_MAX_WIDTH: u32 = 1280;
pub const DEFAULT_MEDIA_BITRATE_KBPS: u32 = 2500;
pub const DEFAULT_MEDIA_AUDIO: bool = true;
pub const DEFAULT_MEDIA_PRESET: &str = "ultrafast";
pub const DEFAULT_MEDIA_GOP_SECS: u32 = 2;
pub const DEFAULT_MEDIA_AUDIO_BITRATE_KBPS: u32 = 128;
pub const DEFAULT_FB_DEVICE: &str = "/dev/fb0";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    /// Control server websocket, e.g. ws://192.168.0.208:8787/agent
    pub server_url: String,
    /// Defaults to the machine hostname.
    pub agent_id: Option<String>,
    /// Friendly name shown in the server UI and Home Assistant. Defaults to
    /// `agent_id` (which itself defaults to the hostname).
    pub display_name: Option<String>,
    /// Shared bearer token. Required.
    pub token: String,
    /// Defaults to ~/.local/share/screen-spy.
    pub data_dir: Option<PathBuf>,
    /// "primary", "all", or a zero-based monitor index. Ignored on Wayland,
    /// where the portal asks which screen to share.
    pub monitor: String,
    /// auto | wayland | x11 | fbgrab | kmsgrab. "auto" follows the session
    /// type; "wayland" drives the xdg-desktop-portal ScreenCast portal;
    /// "fbgrab" reads the raw kernel framebuffer and "kmsgrab" reads the KMS
    /// scanout buffer (both Linux only, neither needs a display server or a
    /// consent dialog).
    pub capture_backend: String,
    /// Framebuffer device used by `capture_backend = "fbgrab"`.
    pub fb_device: PathBuf,
    /// DRM card used by `capture_backend = "kmsgrab"`. Defaults to the first
    /// `/dev/dri/cardN` with an active scanout.
    pub drm_device: Option<PathBuf>,
    /// Detile a tiled KMS scanout through the GPU (EGL + GL). On by default;
    /// turning it off makes a tiled scanout an error instead of a GPU import.
    pub kmsgrab_detile: bool,
    pub capture_fps: f32,
    pub capture_width: u32,
    pub crf: u8,
    pub segment_seconds: u64,
    /// auto | libvpx-vp9 | libsvtav1 | libaom-av1 | libx265 | libx264
    pub encoder: String,
    pub paused: bool,
    /// Render a synthetic clock instead of the screen. For testing.
    pub synthetic: bool,
    pub audio: AudioConfig,
    pub retention: RetentionConfig,
    pub live: LiveConfig,
    pub snapshot: SnapshotConfig,
    pub media: MediaConfig,
    pub tls: TlsConfig,
}

/// TLS settings for `wss://`. `ca_cert` is required; the client identity is
/// optional unless the server requires mTLS.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct TlsConfig {
    pub ca_cert: Option<PathBuf>,
    pub client_cert: Option<PathBuf>,
    pub client_key: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct AudioConfig {
    pub enabled: bool,
    /// Raw s16le/48 kHz/stereo on stdout. Auto-detected on Linux (Pulse/PipeWire
    /// monitor). Set explicitly on other platforms.
    pub command: Option<String>,
    pub bitrate_kbps: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct RetentionConfig {
    pub days: u32,
    pub max_bytes: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct LiveConfig {
    pub max_fps: f32,
    pub max_width: u32,
    pub jpeg_quality: u8,
    pub timeout_secs: u64,
}

/// On-demand stills served over the control plane and MQTT.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct SnapshotConfig {
    pub max_width: u32,
    pub quality: u8,
    pub timeout_ms: u64,
}

/// Defaults for the on-demand RTMP H.264/AAC publisher. The server may
/// override fps/width/bitrate/audio per `StartMedia` command.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct MediaConfig {
    pub fps: f32,
    pub max_width: u32,
    pub bitrate_kbps: u32,
    pub audio: bool,
    pub preset: String,
    pub gop_secs: u32,
    pub audio_bitrate_kbps: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server_url: DEFAULT_SERVER_URL.to_string(),
            agent_id: None,
            display_name: None,
            token: String::new(),
            data_dir: None,
            monitor: "primary".to_string(),
            capture_backend: "auto".to_string(),
            fb_device: PathBuf::from(DEFAULT_FB_DEVICE),
            drm_device: None,
            kmsgrab_detile: true,
            capture_fps: DEFAULT_CAPTURE_FPS,
            capture_width: DEFAULT_CAPTURE_WIDTH,
            crf: DEFAULT_CRF,
            segment_seconds: DEFAULT_SEGMENT_SECONDS,
            encoder: "auto".to_string(),
            paused: false,
            synthetic: false,
            audio: AudioConfig::default(),
            retention: RetentionConfig::default(),
            live: LiveConfig::default(),
            snapshot: SnapshotConfig::default(),
            media: MediaConfig::default(),
            tls: TlsConfig::default(),
        }
    }
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            command: None,
            bitrate_kbps: DEFAULT_AUDIO_BITRATE_KBPS,
        }
    }
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            days: DEFAULT_RETENTION_DAYS,
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }
}

impl Default for LiveConfig {
    fn default() -> Self {
        Self {
            max_fps: 15.0,
            max_width: 1280,
            jpeg_quality: 65,
            timeout_secs: screen_spy_proto::LIVE_IDLE_TIMEOUT_SECS,
        }
    }
}

impl Default for SnapshotConfig {
    fn default() -> Self {
        Self {
            max_width: DEFAULT_SNAPSHOT_MAX_WIDTH,
            quality: DEFAULT_SNAPSHOT_QUALITY,
            timeout_ms: DEFAULT_SNAPSHOT_TIMEOUT_MS,
        }
    }
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            fps: DEFAULT_MEDIA_FPS,
            max_width: DEFAULT_MEDIA_MAX_WIDTH,
            bitrate_kbps: DEFAULT_MEDIA_BITRATE_KBPS,
            audio: DEFAULT_MEDIA_AUDIO,
            preset: DEFAULT_MEDIA_PRESET.to_string(),
            gop_secs: DEFAULT_MEDIA_GOP_SECS,
            audio_bitrate_kbps: DEFAULT_MEDIA_AUDIO_BITRATE_KBPS,
        }
    }
}

impl Config {
    pub fn data_dir(&self) -> PathBuf {
        self.data_dir.clone().unwrap_or_else(default_data_dir)
    }

    pub fn segments_dir(&self) -> PathBuf {
        self.data_dir().join("segments")
    }

    /// Clamp untrusted values into sane ranges. Returns a list of adjustments
    /// so the caller can log them rather than silently accepting nonsense.
    pub fn normalize(&mut self) -> Vec<String> {
        let mut notes = Vec::new();
        let fps = self.capture_fps.clamp(0.2, 5.0);
        if fps != self.capture_fps {
            notes.push(format!("capture_fps {} clamped to {fps}", self.capture_fps));
            self.capture_fps = fps;
        }
        let width = if self.capture_width == 0 {
            DEFAULT_CAPTURE_WIDTH
        } else {
            self.capture_width.clamp(320, 3840)
        };
        if width != self.capture_width {
            notes.push(format!(
                "capture_width {} clamped to {width}",
                self.capture_width
            ));
            self.capture_width = width;
        }
        let crf = self.crf.clamp(10, 63);
        if crf != self.crf {
            notes.push(format!("crf {} clamped to {crf}", self.crf));
            self.crf = crf;
        }
        let seg = self.segment_seconds.clamp(30, 3600);
        if seg != self.segment_seconds {
            notes.push(format!(
                "segment_seconds {} clamped to {seg}",
                self.segment_seconds
            ));
            self.segment_seconds = seg;
        }
        self.live.max_fps = self.live.max_fps.clamp(1.0, 30.0);
        self.live.max_width = self.live.max_width.clamp(320, 2560);
        self.live.jpeg_quality = self.live.jpeg_quality.clamp(10, 95);
        self.snapshot.max_width = self.snapshot.max_width.clamp(320, 2560);
        self.snapshot.quality = self.snapshot.quality.clamp(10, 95);
        self.snapshot.timeout_ms = self.snapshot.timeout_ms.clamp(100, 10_000);
        self.audio.bitrate_kbps = self.audio.bitrate_kbps.clamp(8, 128);

        let media_fps = self.media.fps.clamp(1.0, 30.0);
        if media_fps != self.media.fps {
            notes.push(format!(
                "media.fps {} clamped to {media_fps}",
                self.media.fps
            ));
            self.media.fps = media_fps;
        }
        let media_width = self.media.max_width.clamp(320, 3840);
        if media_width != self.media.max_width {
            notes.push(format!(
                "media.max_width {} clamped to {media_width}",
                self.media.max_width
            ));
            self.media.max_width = media_width;
        }
        let media_bitrate = self.media.bitrate_kbps.clamp(200, 20_000);
        if media_bitrate != self.media.bitrate_kbps {
            notes.push(format!(
                "media.bitrate_kbps {} clamped to {media_bitrate}",
                self.media.bitrate_kbps
            ));
            self.media.bitrate_kbps = media_bitrate;
        }
        let media_gop = self.media.gop_secs.clamp(1, 10);
        if media_gop != self.media.gop_secs {
            notes.push(format!(
                "media.gop_secs {} clamped to {media_gop}",
                self.media.gop_secs
            ));
            self.media.gop_secs = media_gop;
        }
        notes
    }

    pub fn validate(&self) -> Result<()> {
        if self.token.trim().is_empty() {
            bail!(
                "token is empty; set [token] in the agent config or pass --token. \
                 The control server refuses unauthenticated agents."
            );
        }
        if !self.server_url.starts_with("ws://") && !self.server_url.starts_with("wss://") {
            bail!("server_url must start with ws:// or wss://");
        }
        match self.capture_backend.trim().to_ascii_lowercase().as_str() {
            "auto" | "wayland" | "portal" | "x11" | "xorg" => {}
            #[cfg(target_os = "linux")]
            "fbgrab" | "fbdev" | "fb" | "framebuffer" => {}
            #[cfg(target_os = "linux")]
            "kmsgrab" | "kms" | "drm" => {}
            _ => bail!(
                "capture_backend must be auto, wayland, x11, fbgrab, or kmsgrab \
                 (fbgrab and kmsgrab are Linux only; got {:?})",
                self.capture_backend
            ),
        }
        if self.server_url.starts_with("wss://") {
            if self.tls.ca_cert.is_none() {
                bail!(
                    "wss:// requires tls.ca_cert (the CA that signed the server certificate); \
                     mount the CA and set it in agent.toml"
                );
            }
            match (&self.tls.client_cert, &self.tls.client_key) {
                (Some(_), Some(_)) | (None, None) => {}
                _ => bail!(
                    "wss:// client identity is incomplete: set both tls.client_cert and \
                     tls.client_key, or neither when the server does not require mTLS"
                ),
            }
        }
        Ok(())
    }
}

pub fn default_config_path() -> PathBuf {
    screen_spy_common::config_dir().join("agent.toml")
}

pub fn default_data_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("screen-spy")
}

/// Load the config from `path` when given, else `$SCREEN_SPY_CONFIG`, else the
/// XDG default. A missing file yields defaults so `--server-url`/`--token`
/// overrides work for a quick run.
pub fn load(path: Option<&Path>) -> Result<(Config, Option<PathBuf>)> {
    let explicit = path
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("SCREEN_SPY_CONFIG").map(PathBuf::from));
    let path = explicit.clone().unwrap_or_else(default_config_path);
    if path.exists() {
        let cfg: Config = screen_spy_common::read_toml(&path)?;
        Ok((cfg, Some(path)))
    } else if explicit.is_some() {
        bail!("config file not found: {}", path.display());
    } else {
        Ok((Config::default(), None))
    }
}

/// Write a commented starter config (used by the installer and `--init-config`).
pub fn write_example(path: &Path, token: &str) -> Result<()> {
    let text = format!(
        r#"# screen-spy agent configuration
server_url = "ws://127.0.0.1:8787/agent"
# agent_id = "benjamin-x260"
# display_name = "Benjamin"    # defaults to agent_id / hostname
token = "{token}"
# data_dir = "/home/benjamin/.local/share/screen-spy"
monitor = "primary"          # "primary", "all", or a monitor index
capture_backend = "auto"     # auto | wayland | x11 | fbgrab | kmsgrab (Linux)
# fb_device = "/dev/fb0"     # only used by capture_backend = "fbgrab"
# drm_device = "/dev/dri/card1"  # only used by capture_backend = "kmsgrab"
# kmsgrab_detile = true      # detile a tiled scanout through the GPU
capture_fps = 1.0            # archival cadence; one frame per second is plenty
capture_width = 1280         # downscale width; 0 means 1280
crf = 42                     # higher = smaller files
segment_seconds = 600        # one VP9 keyframe per segment
encoder = "auto"             # auto | libvpx-vp9 | libsvtav1 | libaom-av1 | libx265 | libx264
paused = false

[audio]
enabled = true
# command = "parec --device=... --format=s16le --rate=48000 --channels=2 --raw"
bitrate_kbps = 32

[retention]
days = 7
max_bytes = 21474836480      # 20 GiB

[live]
max_fps = 15.0
max_width = 1280
jpeg_quality = 65
timeout_secs = 900

[snapshot]
max_width = 1280
quality = 80
timeout_ms = 2000

[media]                      # on-demand RTMP H.264/AAC publisher
fps = 10
max_width = 1280
bitrate_kbps = 2500
audio = true
preset = "ultrafast"
gop_secs = 2
audio_bitrate_kbps = 128

[tls]                        # only used when server_url starts with wss://
# ca_cert = "/etc/screen-spy/ca.crt"
# client_cert = "/etc/screen-spy/agent.crt"
# client_key = "/etc/screen-spy/agent.key"
"#
    );
    screen_spy_common::write_private_file(path, text)?;
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod tests {
    use super::*;

    #[cfg_attr(test, test)]
    fn defaults_are_valid_after_normalize() {
        let mut c = Config {
            token: "x".into(),
            ..Config::default()
        };
        c.capture_fps = 100.0;
        c.crf = 99;
        let notes = c.normalize();
        assert_eq!(c.capture_fps, 5.0);
        assert_eq!(c.crf, 63);
        assert_eq!(notes.len(), 2);
        c.validate().unwrap();
    }

    #[cfg_attr(test, test)]
    fn empty_token_is_rejected() {
        assert!(Config::default().validate().is_err());
    }

    #[cfg_attr(test, test)]
    fn media_defaults_and_normalization() {
        let cfg = Config::default();
        assert_eq!(cfg.media.fps, 10.0);
        assert_eq!(cfg.media.max_width, 1280);
        assert_eq!(cfg.media.bitrate_kbps, 2500);
        assert!(cfg.media.audio);
        assert_eq!(cfg.media.preset, "ultrafast");
        assert_eq!(cfg.media.gop_secs, 2);
        assert_eq!(cfg.media.audio_bitrate_kbps, 128);

        let mut cfg = Config {
            token: "x".into(),
            ..Config::default()
        };
        cfg.media.fps = 120.0;
        cfg.media.max_width = 1;
        cfg.media.bitrate_kbps = 1;
        cfg.media.gop_secs = 99;
        let notes = cfg.normalize();
        assert_eq!(cfg.media.fps, 30.0);
        assert_eq!(cfg.media.max_width, 320);
        assert_eq!(cfg.media.bitrate_kbps, 200);
        assert_eq!(cfg.media.gop_secs, 10);
        assert_eq!(notes.len(), 4, "each clamp is reported: {notes:?}");
    }

    #[cfg_attr(test, test)]
    fn toml_roundtrip() {
        let c = Config {
            token: "abc".into(),
            capture_fps: 0.5,
            display_name: Some("Weronika".into()),
            ..Config::default()
        };
        let s = toml::to_string(&c).unwrap();
        let back: Config = toml::from_str(&s).unwrap();
        assert_eq!(back.token, "abc");
        assert!((back.capture_fps - 0.5).abs() < f32::EPSILON);
        assert_eq!(back.display_name.as_deref(), Some("Weronika"));
        assert_eq!(back.snapshot.max_width, DEFAULT_SNAPSHOT_MAX_WIDTH);
        assert_eq!(back.snapshot.quality, DEFAULT_SNAPSHOT_QUALITY);
        assert_eq!(back.snapshot.timeout_ms, DEFAULT_SNAPSHOT_TIMEOUT_MS);
    }

    #[cfg_attr(test, test)]
    fn kmsgrab_detile_defaults_on_and_is_configurable() {
        assert!(Config::default().kmsgrab_detile);
        let cfg: Config = toml::from_str("token = \"x\"\nkmsgrab_detile = false").unwrap();
        assert!(!cfg.kmsgrab_detile);

        // The example config must mention the knob, or nobody finds it. Write
        // into a fresh directory: `write_example` chmods the parent to 0700,
        // which fails on /tmp itself.
        let dir = std::env::temp_dir().join(format!("screen-spy-example-{}", std::process::id()));
        let path = dir.join("agent.toml");
        write_example(&path, "t").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(text.contains("kmsgrab_detile"));
    }

    #[cfg_attr(test, test)]
    fn wss_requires_ca_and_complete_client_identity() {
        let base = Config {
            token: "x".into(),
            server_url: "wss://spy.lan:8787/agent".into(),
            ..Config::default()
        };
        let error = base.validate().unwrap_err().to_string();
        assert!(error.contains("tls.ca_cert"), "unexpected error: {error}");

        let mut with_ca = base.clone();
        with_ca.tls.ca_cert = Some(PathBuf::from("/etc/spy/ca.crt"));
        with_ca.validate().unwrap();

        let mut half_identity = with_ca.clone();
        half_identity.tls.client_cert = Some(PathBuf::from("/etc/spy/agent.crt"));
        let error = half_identity.validate().unwrap_err().to_string();
        assert!(
            error.contains("tls.client_key"),
            "unexpected error: {error}"
        );

        let mut full_identity = half_identity.clone();
        full_identity.tls.client_key = Some(PathBuf::from("/etc/spy/agent.key"));
        full_identity.validate().unwrap();

        // Plain ws keeps working with no [tls] table at all.
        let plain = Config {
            token: "x".into(),
            ..Config::default()
        };
        plain.validate().unwrap();
        assert!(Config::default().tls.ca_cert.is_none());
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            (
                "defaults_are_valid_after_normalize",
                defaults_are_valid_after_normalize,
            ),
            ("empty_token_is_rejected", empty_token_is_rejected),
            (
                "media_defaults_and_normalization",
                media_defaults_and_normalization,
            ),
            ("toml_roundtrip", toml_roundtrip),
            (
                "kmsgrab_detile_defaults_on_and_is_configurable",
                kmsgrab_detile_defaults_on_and_is_configurable,
            ),
            (
                "wss_requires_ca_and_complete_client_identity",
                wss_requires_ca_and_complete_client_identity,
            ),
        ]
    }
}
