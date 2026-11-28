//! Wire protocol shared by the screen-spy agent and control server.
//!
//! Agent <-> server is WebSocket: JSON control frames plus compact binary
//! frames for live media and file transfer. The same live-media framing is
//! forwarded verbatim to the browser UI.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_PORT: u16 = 8787;
pub const AGENT_PATH: &str = "/agent";
pub const UI_PATH: &str = "/ws";

/// Seconds between agent status heartbeats.
pub const HEARTBEAT_SECS: u64 = 10;
/// Live sessions end on their own if the operator never stops them.
pub const LIVE_IDLE_TIMEOUT_SECS: u64 = 900;
/// Defaults a viewer requests when it starts watching an agent.
pub const DEFAULT_LIVE_FPS: f32 = 5.0;
pub const DEFAULT_LIVE_MAX_WIDTH: u32 = 960;
pub const DEFAULT_LIVE_JPEG_QUALITY: u8 = 60;
pub const DEFAULT_LIVE_AUDIO: bool = true;
/// Upper bound on a single segment transfer.
pub const MAX_SEGMENT_BYTES: u64 = 512 * 1024 * 1024;
/// Chunk size used for segment transfer.
pub const FILE_CHUNK_SIZE: usize = 256 * 1024;
/// Defaults for `Command::StartMedia` when the server omits fields.
pub const DEFAULT_MEDIA_FPS: f32 = 10.0;
pub const DEFAULT_MEDIA_MAX_WIDTH: u32 = 1280;
pub const DEFAULT_MEDIA_BITRATE_KBPS: u32 = 2500;
pub const DEFAULT_MEDIA_AUDIO: bool = true;

pub const FRAME_LIVE_VIDEO: u8 = 1;
pub const FRAME_LIVE_AUDIO: u8 = 2;
pub const FRAME_FILE_CHUNK: u8 = 3;
pub const FRAME_FILE_END: u8 = 4;

pub const LIVE_HEADER_LEN: usize = 9;
pub const FILE_CHUNK_HEADER_LEN: usize = 13;
pub const FILE_END_LEN: usize = 10;

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Capabilities {
    pub live_video: bool,
    pub live_audio: bool,
    pub audio_capture: bool,
    pub synthetic: bool,
    /// Whether the agent can run an ffmpeg H.264/AAC publisher. Absent from
    /// older agents, so it defaults to false and old peers still parse.
    pub media: bool,
}

/// Live publisher state reported in [`AgentStatus`]. The publish URL (which
/// carries a short-lived token) is deliberately never included.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct MediaStatus {
    pub active: bool,
    /// Human-readable publisher label, e.g. `"ffmpeg"`.
    pub publisher: String,
    pub fps: f32,
    pub max_width: u32,
    pub bitrate_kbps: u32,
    pub audio: bool,
    pub started_ms: Option<u64>,
    pub frames_sent: u64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct AgentStatus {
    pub agent_id: String,
    pub hostname: String,
    pub os: String,
    pub version: String,
    pub paused: bool,
    pub capture_fps: f32,
    pub effective_fps: f32,
    pub crf: u8,
    pub width: u32,
    pub segment_secs: u64,
    pub encoder: String,
    pub monitor: String,
    pub audio_enabled: bool,
    pub audio_source: Option<String>,
    pub live: bool,
    pub live_fps: Option<f32>,
    pub current_segment: Option<String>,
    pub current_segment_bytes: u64,
    pub segments_total: u64,
    pub storage_bytes: u64,
    pub uptime_secs: u64,
    pub last_frame_ms: Option<u64>,
    pub last_error: Option<String>,
    /// Live RTMP publisher state. Absent from older agents.
    pub media: Option<MediaStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct SegmentInfo {
    pub name: String,
    pub started_ms: u64,
    pub ended_ms: u64,
    pub bytes: u64,
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub has_audio: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Command {
    Status,
    SetCapture {
        #[serde(default)]
        fps: Option<f32>,
        #[serde(default)]
        crf: Option<u8>,
        #[serde(default)]
        width: Option<u32>,
        #[serde(default)]
        paused: Option<bool>,
    },
    StartLive {
        #[serde(default = "default_live_fps")]
        fps: f32,
        #[serde(default = "default_live_width")]
        max_width: u32,
        #[serde(default = "default_live_quality")]
        jpeg_quality: u8,
        #[serde(default = "default_live_audio")]
        audio: bool,
    },
    StopLive,
    ListSegments {
        #[serde(default = "default_segment_limit")]
        limit: usize,
    },
    GetLogs {
        #[serde(default = "default_log_lines")]
        lines: usize,
    },
    FetchSegment {
        name: String,
        transfer_id: u64,
    },
    SetRetention {
        #[serde(default)]
        days: Option<u32>,
        #[serde(default)]
        max_bytes: Option<u64>,
    },
    /// Grab a single JPEG still from the live capture pipeline. `None` values
    /// select the agent's `[snapshot]` defaults.
    Screenshot {
        #[serde(default)]
        max_width: Option<u32>,
        #[serde(default)]
        quality: Option<u8>,
    },
    /// Start pushing H.264/AAC over RTMP. `publish_url` carries the server's
    /// short-lived arcly publish token and is sent only over the authenticated
    /// agent WebSocket.
    StartMedia {
        publish_url: String,
        #[serde(default = "default_media_fps")]
        fps: f32,
        #[serde(default = "default_media_width")]
        max_width: u32,
        #[serde(default = "default_media_bitrate")]
        bitrate_kbps: u32,
        #[serde(default = "default_media_audio")]
        audio: bool,
    },
    StopMedia,
}

fn default_live_fps() -> f32 {
    DEFAULT_LIVE_FPS
}
fn default_live_width() -> u32 {
    DEFAULT_LIVE_MAX_WIDTH
}
fn default_live_quality() -> u8 {
    DEFAULT_LIVE_JPEG_QUALITY
}
fn default_segment_limit() -> usize {
    200
}
fn default_log_lines() -> usize {
    200
}
fn default_live_audio() -> bool {
    DEFAULT_LIVE_AUDIO
}
fn default_media_fps() -> f32 {
    DEFAULT_MEDIA_FPS
}
fn default_media_width() -> u32 {
    DEFAULT_MEDIA_MAX_WIDTH
}
fn default_media_bitrate() -> u32 {
    DEFAULT_MEDIA_BITRATE_KBPS
}
fn default_media_audio() -> bool {
    DEFAULT_MEDIA_AUDIO
}

impl Command {
    pub fn is_live(&self) -> bool {
        matches!(self, Command::StartLive { .. })
    }
}

/// Messages sent from the agent to the control server.
// `Status` carries the full `AgentStatus`; the enum stays by value so every
// caller can keep matching/constructing it directly.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentMsg {
    Hello {
        agent_id: String,
        token: String,
        hostname: String,
        os: String,
        version: String,
        capabilities: Capabilities,
        /// Friendly name for this machine (e.g. "Weronika"). Older agents do
        /// not send it; the server falls back to the hostname.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_name: Option<String>,
    },
    Status {
        status: AgentStatus,
    },
    Response {
        id: u64,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<Value>,
    },
    Event {
        ts_ms: u64,
        level: String,
        message: String,
    },
    Pong {
        ts_ms: u64,
    },
}

/// Messages sent from the control server to the agent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Welcome {
        server_time_ms: u64,
        version: String,
    },
    Command {
        id: u64,
        command: Command,
    },
    Ping {
        ts_ms: u64,
    },
    Goodbye {
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiMsg {
    Watch {
        agent_id: String,
    },
    Unwatch,
    Command {
        agent_id: String,
        #[serde(default)]
        request_id: u64,
        command: Command,
    },
    Ping,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiEvent {
    Hello {
        version: String,
    },
    Agents {
        agents: Vec<AgentSummary>,
    },
    WatchOk {
        agent_id: String,
    },
    CommandResult {
        agent_id: String,
        request_id: u64,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<Value>,
    },
    AgentEvent {
        agent_id: String,
        ts_ms: u64,
        level: String,
        message: String,
    },
    Error {
        message: String,
    },
    Pong,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentSummary {
    pub agent_id: String,
    pub hostname: String,
    pub os: String,
    pub version: String,
    pub online: bool,
    pub status: AgentStatus,
    /// Friendly name. Absent from servers predating this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

/// Build a live video/audio frame: kind, epoch-ms, payload.
pub fn live_frame(kind: u8, ts_ms: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(LIVE_HEADER_LEN + payload.len());
    out.push(kind);
    out.extend_from_slice(&ts_ms.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Parse a live frame, returning `(kind, ts_ms, payload)`.
pub fn parse_live_frame(buf: &[u8]) -> Option<(u8, u64, &[u8])> {
    if buf.len() < LIVE_HEADER_LEN {
        return None;
    }
    let kind = buf[0];
    let ts = u64::from_be_bytes(buf[1..9].try_into().ok()?);
    Some((kind, ts, &buf[LIVE_HEADER_LEN..]))
}

/// Build a file-chunk frame: kind, transfer id, sequence, bytes.
pub fn file_chunk_frame(transfer_id: u64, seq: u32, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(FILE_CHUNK_HEADER_LEN + data.len());
    out.push(FRAME_FILE_CHUNK);
    out.extend_from_slice(&transfer_id.to_be_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(data);
    out
}

/// Build the terminating frame for a transfer.
pub fn file_end_frame(transfer_id: u64, error: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(FILE_END_LEN);
    out.push(FRAME_FILE_END);
    out.extend_from_slice(&transfer_id.to_be_bytes());
    out.push(u8::from(error));
    out
}

#[derive(Debug, PartialEq, Eq)]
pub struct FileChunk<'a> {
    pub transfer_id: u64,
    pub seq: u32,
    pub data: &'a [u8],
}

#[derive(Debug, PartialEq, Eq)]
pub struct FileEnd {
    pub transfer_id: u64,
    pub error: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum FileFrame<'a> {
    Chunk(FileChunk<'a>),
    End(FileEnd),
}

/// Parse a file-transfer frame. Returns `None` for non-file kinds or truncation.
pub fn parse_file_frame(buf: &[u8]) -> Option<FileFrame<'_>> {
    match buf.first().copied()? {
        FRAME_FILE_CHUNK => {
            if buf.len() < FILE_CHUNK_HEADER_LEN {
                return None;
            }
            Some(FileFrame::Chunk(FileChunk {
                transfer_id: u64::from_be_bytes(buf[1..9].try_into().ok()?),
                seq: u32::from_be_bytes(buf[9..13].try_into().ok()?),
                data: &buf[FILE_CHUNK_HEADER_LEN..],
            }))
        }
        FRAME_FILE_END => {
            if buf.len() < FILE_END_LEN {
                return None;
            }
            Some(FileFrame::End(FileEnd {
                transfer_id: u64::from_be_bytes(buf[1..9].try_into().ok()?),
                error: buf[9] != 0,
            }))
        }
        _ => None,
    }
}

/// A healthy segment name: no separators, no traversal, no leading dot.
pub fn valid_segment_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod tests {
    use super::*;

    #[cfg_attr(test, test)]
    fn command_roundtrip() {
        let cmd = Command::StartLive {
            fps: 7.5,
            max_width: 1280,
            jpeg_quality: 55,
            audio: true,
        };
        let s = serde_json::to_string(&cmd).unwrap();
        assert!(s.contains("\"action\":\"start_live\""));
        let back: Command = serde_json::from_str(&s).unwrap();
        assert_eq!(cmd, back);
    }

    #[cfg_attr(test, test)]
    fn command_defaults_are_applied() {
        let cmd: Command = serde_json::from_str(r#"{"action":"start_live"}"#).unwrap();
        assert_eq!(
            cmd,
            Command::StartLive {
                fps: 5.0,
                max_width: 960,
                jpeg_quality: 60,
                audio: true
            }
        );
    }

    #[cfg_attr(test, test)]
    fn agent_and_server_messages_roundtrip() {
        let msg = AgentMsg::Response {
            id: 9,
            ok: true,
            error: None,
            data: Some(serde_json::json!({"x": 1})),
        };
        let s = serde_json::to_string(&msg).unwrap();
        let back: AgentMsg = serde_json::from_str(&s).unwrap();
        assert_eq!(msg, back);

        let msg = ServerMsg::Command {
            id: 4,
            command: Command::StopLive,
        };
        let s = serde_json::to_string(&msg).unwrap();
        let back: ServerMsg = serde_json::from_str(&s).unwrap();
        assert_eq!(msg, back);
    }

    #[cfg_attr(test, test)]
    fn live_frame_roundtrip() {
        let buf = live_frame(FRAME_LIVE_VIDEO, 123456789, b"jpegdata");
        let (kind, ts, payload) = parse_live_frame(&buf).unwrap();
        assert_eq!(kind, FRAME_LIVE_VIDEO);
        assert_eq!(ts, 123456789);
        assert_eq!(payload, b"jpegdata");
        assert!(parse_live_frame(&buf[..8]).is_none());
    }

    #[cfg_attr(test, test)]
    fn file_frames_roundtrip() {
        let buf = file_chunk_frame(0xdead_beef, 7, b"chunk");
        match parse_file_frame(&buf).unwrap() {
            FileFrame::Chunk(c) => {
                assert_eq!(c.transfer_id, 0xdead_beef);
                assert_eq!(c.seq, 7);
                assert_eq!(c.data, b"chunk");
            }
            _ => panic!("expected chunk"),
        }
        let buf = file_end_frame(42, false);
        match parse_file_frame(&buf).unwrap() {
            FileFrame::End(e) => {
                assert_eq!(e.transfer_id, 42);
                assert!(!e.error);
            }
            _ => panic!("expected end"),
        }
        assert!(parse_file_frame(&[FRAME_FILE_CHUNK, 0, 0]).is_none());
    }

    #[cfg_attr(test, test)]
    fn screenshot_command_roundtrip_and_defaults() {
        let cmd = Command::Screenshot {
            max_width: Some(1024),
            quality: Some(70),
        };
        let s = serde_json::to_string(&cmd).unwrap();
        assert!(s.contains("\"action\":\"screenshot\""));
        let back: Command = serde_json::from_str(&s).unwrap();
        assert_eq!(cmd, back);

        let bare: Command = serde_json::from_str(r#"{"action":"screenshot"}"#).unwrap();
        assert_eq!(
            bare,
            Command::Screenshot {
                max_width: None,
                quality: None
            }
        );
    }

    #[cfg_attr(test, test)]
    fn media_commands_roundtrip_and_default() {
        let cmd = Command::StartMedia {
            publish_url: "rtmp://spy.lan:1935/live/cam?token=abc".into(),
            fps: 12.0,
            max_width: 1600,
            bitrate_kbps: 4000,
            audio: false,
        };
        let s = serde_json::to_string(&cmd).unwrap();
        assert!(s.contains("\"action\":\"start_media\""));
        let back: Command = serde_json::from_str(&s).unwrap();
        assert_eq!(cmd, back);

        // Omitted optional fields take the documented defaults.
        let bare: Command = serde_json::from_str(
            r#"{"action":"start_media","publish_url":"rtmp://spy.lan:1935/live/cam?token=abc"}"#,
        )
        .unwrap();
        assert_eq!(
            bare,
            Command::StartMedia {
                publish_url: "rtmp://spy.lan:1935/live/cam?token=abc".into(),
                fps: 10.0,
                max_width: 1280,
                bitrate_kbps: 2500,
                audio: true,
            }
        );

        let s = serde_json::to_string(&Command::StopMedia).unwrap();
        assert!(s.contains("\"action\":\"stop_media\""));
        let back: Command = serde_json::from_str(&s).unwrap();
        assert_eq!(back, Command::StopMedia);
    }

    #[cfg_attr(test, test)]
    fn legacy_messages_still_parse_without_media_fields() {
        // An old agent's hello has no `media` capability and an old status has
        // no `media` object; both must deserialize with safe defaults.
        let text = r#"{
            "type": "hello",
            "agent_id": "kid-pc",
            "token": "secret",
            "hostname": "kid-pc",
            "os": "linux",
            "version": "0.1.0",
            "capabilities": {"live_video": true, "live_audio": true}
        }"#;
        match serde_json::from_str::<AgentMsg>(text).unwrap() {
            AgentMsg::Hello { capabilities, .. } => assert!(!capabilities.media),
            other => panic!("expected hello, got {other:?}"),
        }

        let text = r#"{
            "agent_id": "kid-pc",
            "hostname": "kid-pc",
            "os": "linux",
            "version": "0.1.0",
            "capture_fps": 1.0
        }"#;
        let status: AgentStatus = serde_json::from_str(text).unwrap();
        assert_eq!(status.media, None);
    }

    #[cfg_attr(test, test)]
    fn media_status_roundtrips_without_a_url() {
        let status = MediaStatus {
            active: true,
            publisher: "ffmpeg".into(),
            fps: 10.0,
            max_width: 1280,
            bitrate_kbps: 2500,
            audio: true,
            started_ms: Some(1234),
            frames_sent: 42,
            last_error: None,
        };
        let value = serde_json::to_value(&status).unwrap();
        assert!(value.get("publish_url").is_none());
        assert!(value.get("url").is_none());
        let back: MediaStatus = serde_json::from_value(value).unwrap();
        assert_eq!(status, back);

        // A status object with every field omitted is valid and inert.
        let bare: MediaStatus = serde_json::from_str("{}").unwrap();
        assert_eq!(bare, MediaStatus::default());
        assert!(!bare.active);
    }

    #[cfg_attr(test, test)]
    fn old_hello_without_display_name_parses() {
        let text = r#"{
            "type": "hello",
            "agent_id": "kid-pc",
            "token": "secret",
            "hostname": "kid-pc",
            "os": "linux",
            "version": "0.1.0",
            "capabilities": {"live_video": true}
        }"#;
        let msg: AgentMsg = serde_json::from_str(text).unwrap();
        match msg {
            AgentMsg::Hello {
                agent_id,
                display_name,
                ..
            } => {
                assert_eq!(agent_id, "kid-pc");
                assert_eq!(display_name, None);
            }
            other => panic!("expected hello, got {other:?}"),
        }
    }

    #[cfg_attr(test, test)]
    fn segment_names_are_validated() {
        assert!(valid_segment_name("20261128-120000.webm"));
        assert!(!valid_segment_name("../etc/passwd"));
        assert!(!valid_segment_name("/etc/passwd"));
        assert!(!valid_segment_name(".hidden"));
        assert!(!valid_segment_name(""));
        assert!(!valid_segment_name("a/b"));
        assert!(!valid_segment_name("a\\b"));
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            ("command_roundtrip", command_roundtrip),
            ("command_defaults_are_applied", command_defaults_are_applied),
            (
                "agent_and_server_messages_roundtrip",
                agent_and_server_messages_roundtrip,
            ),
            ("live_frame_roundtrip", live_frame_roundtrip),
            ("file_frames_roundtrip", file_frames_roundtrip),
            (
                "screenshot_command_roundtrip_and_defaults",
                screenshot_command_roundtrip_and_defaults,
            ),
            (
                "media_commands_roundtrip_and_default",
                media_commands_roundtrip_and_default,
            ),
            (
                "legacy_messages_still_parse_without_media_fields",
                legacy_messages_still_parse_without_media_fields,
            ),
            (
                "media_status_roundtrips_without_a_url",
                media_status_roundtrips_without_a_url,
            ),
            (
                "old_hello_without_display_name_parses",
                old_hello_without_display_name_parses,
            ),
            ("segment_names_are_validated", segment_names_are_validated),
        ]
    }
}

#[cfg(feature = "test-support")]
pub fn test_cases() -> Vec<(&'static str, fn())> {
    tests::cases()
}
