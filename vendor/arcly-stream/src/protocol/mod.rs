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

/// Test-only TLS material shared by the RTMP and RTSP listener tests: a fresh
/// self-signed certificate plus rustls server/client configs that trust it.
#[cfg(test)]
pub(crate) mod tls_test {
    use std::sync::Arc;

    /// `(server, client)` — the client trusts the freshly minted certificate.
    pub(crate) fn pair() -> (Arc<rustls::ServerConfig>, Arc<rustls::ClientConfig>) {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_der = certified.cert.der().clone();
        let key_der =
            rustls::pki_types::PrivateKeyDer::Pkcs8(certified.key_pair.serialize_der().into());
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let versions: &[&'static rustls::SupportedProtocolVersion] =
            &[&rustls::version::TLS12, &rustls::version::TLS13];
        let server = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(versions)
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert_der).unwrap();
        let client = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(versions)
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        (Arc::new(server), Arc::new(client))
    }
}
