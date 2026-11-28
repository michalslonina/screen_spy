//! Reusable protocol scaffolding shared by ingest handlers (RTMP, RTSP, …).
//!
//! Gated behind `ingest`. Extracted from `sc-protocol-ingest`, with the global
//! metrics singleton removed — counters are the caller's concern.

mod ingest;

// Shared panic-free big-endian reader under every network parser. Internal.
#[cfg(any(feature = "_rtp", feature = "srt", feature = "rtmp"))]
pub(crate) mod byteops;

// Shared `scheme://host[:port]/path` URL helpers for the egress clients.
#[cfg(feature = "rtmp")]
pub(crate) mod url;

// Shared MPEG-TS demuxer for the TS-over-UDP transports (srt, udp). Gated by the
// internal `_mpegts` marker so either feature compiles it without the other.
#[cfg(feature = "_mpegts")]
#[cfg_attr(docsrs, doc(cfg(any(feature = "srt", feature = "udp"))))]
pub mod tsdemux;

pub use ingest::{
    find_nal_start, run_tcp_ingest_server, IngestRateLimit, KeyframeGate, NalStart,
    MAX_AUDIO_FRAME, MAX_VIDEO_FRAME,
};

#[cfg(feature = "rtmp")]
#[cfg_attr(docsrs, doc(cfg(feature = "rtmp")))]
pub mod rtmp;

#[cfg(feature = "_rtp")]
#[cfg_attr(docsrs, doc(cfg(any(feature = "rtsp", feature = "webrtc"))))]
pub mod rtp;

#[cfg(feature = "rtsp")]
#[cfg_attr(docsrs, doc(cfg(feature = "rtsp")))]
pub mod rtsp;

#[cfg(feature = "srt")]
#[cfg_attr(docsrs, doc(cfg(feature = "srt")))]
pub mod srt;

#[cfg(feature = "udp")]
#[cfg_attr(docsrs, doc(cfg(feature = "udp")))]
pub mod udp;

#[cfg(feature = "webrtc")]
#[cfg_attr(docsrs, doc(cfg(feature = "webrtc")))]
pub mod webrtc;
