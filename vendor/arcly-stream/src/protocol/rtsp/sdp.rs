//! Minimal SDP parsing for RTSP `DESCRIBE` responses (RFC 4566 / RFC 2326).
//!
//! Only the fields ingest needs are decoded: the media lines (`m=`), their RTP
//! payload types, the `a=rtpmap` codec bindings, and the `a=control` track URLs
//! used to address `SETUP`.

/// A parsed media description (`m=` line plus its attributes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaDescription {
    /// Media kind: `"video"`, `"audio"`, …
    pub media: String,
    /// The first RTP payload type listed on the `m=` line.
    pub payload_type: u8,
    /// Encoding name from `a=rtpmap` (e.g. `"H264"`), if present.
    pub encoding: Option<String>,
    /// RTP clock rate from `a=rtpmap` (90000 for H.264, the sample rate for AAC).
    pub clock_rate: Option<u32>,
    /// `a=fmtp` AAC-hbr `sizelength` (bits of the AU-header size field), if given.
    pub aac_size_length: Option<u8>,
    /// `a=fmtp` AAC-hbr `indexlength` (bits of the AU-header index field), if given.
    pub aac_index_length: Option<u8>,
    /// `a=fmtp` `config=<hex>` — the raw AudioSpecificConfig for an AAC track,
    /// hex-decoded. This is the CONFIG access unit a packager needs before it can
    /// turn raw AAC AUs into ADTS (and hence into MPEG-TS).
    pub aac_config: Option<bytes::Bytes>,
    /// `a=control` value used to build the `SETUP` URL.
    pub control: Option<String>,
    /// Base64-encoded out-of-band parameter-set NALs from `a=fmtp`, in decode
    /// order: H.264 `sprop-parameter-sets=<sps>,<pps>`; H.265 `sprop-vps`,
    /// `sprop-sps`, `sprop-pps`. Empty when the encoder repeats them in-band.
    pub sprop_sets: Vec<String>,
}

/// Decode a lowercase/uppercase hex string into bytes. Returns `None` on an odd
/// length or a non-hex character (a malformed `config=` is ignored, not fatal).
fn hex_decode(s: &str) -> Option<bytes::Bytes> {
    let s = s.trim();
    if s.is_empty() || s.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for chunk in s.as_bytes().chunks_exact(2) {
        let hi = (chunk[0] as char).to_digit(16)?;
        let lo = (chunk[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(bytes::Bytes::from(out))
}

/// A parsed SDP session description (only the media plane is retained).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sdp {
    /// One entry per `m=` media line, in document order.
    pub media: Vec<MediaDescription>,
}

impl Sdp {
    /// Parse SDP text. Unknown lines are ignored; malformed media lines are
    /// skipped rather than failing the whole description.
    pub fn parse(text: &str) -> Sdp {
        let mut media: Vec<MediaDescription> = Vec::new();
        for line in text.lines() {
            let line = line.trim_end();
            if let Some(rest) = line.strip_prefix("m=") {
                // "video 0 RTP/AVP 96"
                let mut parts = rest.split(' ');
                let kind = parts.next().unwrap_or("").to_string();
                let pt = parts.nth(2).and_then(|p| p.parse().ok()).unwrap_or(0);
                media.push(MediaDescription {
                    media: kind,
                    payload_type: pt,
                    encoding: None,
                    clock_rate: None,
                    aac_size_length: None,
                    aac_index_length: None,
                    aac_config: None,
                    control: None,
                    sprop_sets: Vec::new(),
                });
            } else if let Some(rest) = line.strip_prefix("a=") {
                let Some(current) = media.last_mut() else {
                    continue;
                };
                if let Some(rtpmap) = rest.strip_prefix("rtpmap:") {
                    // "96 H264/90000" or "97 MPEG4-GENERIC/48000/2"
                    if let Some((_, enc)) = rtpmap.split_once(' ') {
                        let mut fields = enc.split('/');
                        current.encoding = fields.next().map(|s| s.to_string());
                        current.clock_rate = fields.next().and_then(|s| s.parse().ok());
                    }
                } else if let Some(fmtp) = rest.strip_prefix("fmtp:") {
                    // "97 streamtype=5;mode=AAC-hbr;sizelength=13;indexlength=3;..."
                    for param in fmtp.split([';', ' ']) {
                        let param = param.trim();
                        if let Some(v) = param.strip_prefix("sizelength=") {
                            current.aac_size_length = v.parse().ok();
                        } else if let Some(v) = param.strip_prefix("indexlength=") {
                            current.aac_index_length = v.parse().ok();
                        } else if let Some(v) = param.strip_prefix("config=") {
                            // AAC: hex-encoded AudioSpecificConfig.
                            current.aac_config = hex_decode(v);
                        } else if let Some(v) = param.strip_prefix("sprop-parameter-sets=") {
                            // H.264: comma-separated base64 SPS,PPS (decode order).
                            current
                                .sprop_sets
                                .extend(v.split(',').filter(|s| !s.is_empty()).map(String::from));
                        } else if let Some(v) = param
                            .strip_prefix("sprop-vps=")
                            .or_else(|| param.strip_prefix("sprop-sps="))
                            .or_else(|| param.strip_prefix("sprop-pps="))
                        {
                            // H.265: one base64 NAL per key; SDP lists VPS, SPS, PPS.
                            if !v.is_empty() {
                                current.sprop_sets.push(v.to_string());
                            }
                        }
                    }
                } else if let Some(control) = rest.strip_prefix("control:") {
                    current.control = Some(control.to_string());
                }
            }
        }
        Sdp { media }
    }

    /// Resolve the `SETUP` URL for the first track of `kind` (`"video"` /
    /// `"audio"`), joining its `a=control` value against `base_url` (absolute
    /// control URLs win).
    pub fn first_control(&self, kind: &str, base_url: &str) -> Option<String> {
        let media = self.media.iter().find(|m| m.media == kind)?;
        let control = media.control.as_deref().unwrap_or("");
        if control.is_empty() || control == "*" {
            Some(base_url.to_string())
        } else if control.starts_with("rtsp://") {
            Some(control.to_string())
        } else {
            Some(format!("{}/{}", base_url.trim_end_matches('/'), control))
        }
    }

    /// Resolve the `SETUP` URL for the first video track.
    pub fn first_video_control(&self, base_url: &str) -> Option<String> {
        self.first_control("video", base_url)
    }

    /// Resolve the `SETUP` URL for the first audio track, if the session has one.
    pub fn first_audio_control(&self, base_url: &str) -> Option<String> {
        self.first_control("audio", base_url)
    }

    /// The audio track's raw AudioSpecificConfig from the `a=fmtp` `config=<hex>`
    /// parameter, hex-decoded, if the session announced one.
    pub fn audio_config(&self) -> Option<bytes::Bytes> {
        self.media
            .iter()
            .find(|m| m.media == "audio")
            .and_then(|m| m.aac_config.clone())
    }

    /// The audio track's RTP clock rate from `a=rtpmap` (the AAC sample rate,
    /// e.g. 48000), used to convert RTP timestamps to milliseconds.
    pub fn audio_clock_rate(&self) -> Option<u32> {
        self.media
            .iter()
            .find(|m| m.media == "audio")
            .and_then(|m| m.clock_rate)
    }

    /// The AAC-hbr `(sizelength, indexlength)` from the audio track's `a=fmtp`,
    /// falling back to the RFC-3640 AAC-hbr defaults `(13, 3)` when unspecified.
    pub fn audio_aac_lengths(&self) -> (u8, u8) {
        let audio = self.media.iter().find(|m| m.media == "audio");
        let size = audio.and_then(|m| m.aac_size_length).unwrap_or(13);
        let index = audio.and_then(|m| m.aac_index_length).unwrap_or(3);
        (size, index)
    }

    /// The video track's out-of-band parameter sets (from `sprop-*`) as an
    /// Annex-B bytestream (`00 00 00 01` start codes), or `None` when the SDP
    /// carried none. This is the CONFIG access unit a fMP4/TS packager needs to
    /// build its init segment — encoders like ffmpeg's RTP muxer advertise the
    /// parameter sets here rather than repeating them in-band before each IDR.
    pub fn video_config_annexb(&self) -> Option<bytes::Bytes> {
        let video = self.media.iter().find(|m| m.media == "video")?;
        let mut out = Vec::new();
        for b64 in &video.sprop_sets {
            let nal = super::base64::decode(b64)?;
            if nal.is_empty() {
                continue;
            }
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&nal);
        }
        (!out.is_empty()).then(|| bytes::Bytes::from(out))
    }

    /// Whether the session advertises an AAC audio track (`MPEG4-GENERIC`).
    pub fn has_aac_audio(&self) -> bool {
        self.media.iter().any(|m| {
            m.media == "audio"
                && m.encoding
                    .as_deref()
                    .is_some_and(|e| e.eq_ignore_ascii_case("MPEG4-GENERIC"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "v=0\r\n\
o=- 0 0 IN IP4 127.0.0.1\r\n\
s=Session\r\n\
m=video 0 RTP/AVP 96\r\n\
a=rtpmap:96 H264/90000\r\n\
a=control:trackID=1\r\n\
m=audio 0 RTP/AVP 97\r\n\
a=rtpmap:97 MPEG4-GENERIC/48000/2\r\n\
a=fmtp:97 streamtype=5;profile-level-id=1;mode=AAC-hbr;sizelength=13;indexlength=3;indexdeltalength=3\r\n\
a=control:trackID=2\r\n";

    #[test]
    fn parses_both_media_tracks() {
        let sdp = Sdp::parse(SAMPLE);
        assert_eq!(sdp.media.len(), 2);
        let v = &sdp.media[0];
        assert_eq!(v.media, "video");
        assert_eq!(v.payload_type, 96);
        assert_eq!(v.encoding.as_deref(), Some("H264"));
        assert_eq!(v.control.as_deref(), Some("trackID=1"));
        assert_eq!(sdp.media[1].encoding.as_deref(), Some("MPEG4-GENERIC"));
    }

    #[test]
    fn parses_aac_fmtp_lengths_and_falls_back_to_defaults() {
        let sdp = Sdp::parse(SAMPLE);
        assert_eq!(sdp.media[1].aac_size_length, Some(13));
        assert_eq!(sdp.media[1].aac_index_length, Some(3));
        assert_eq!(sdp.audio_aac_lengths(), (13, 3));

        // Without an fmtp, the AAC-hbr defaults apply.
        let no_fmtp = Sdp::parse("m=audio 0 RTP/AVP 97\r\na=rtpmap:97 MPEG4-GENERIC/44100\r\n");
        assert_eq!(no_fmtp.audio_aac_lengths(), (13, 3));

        // Non-default widths are honored.
        let custom = Sdp::parse(
            "m=audio 0 RTP/AVP 97\r\na=fmtp:97 mode=AAC-hbr;sizelength=6;indexlength=2\r\n",
        );
        assert_eq!(custom.audio_aac_lengths(), (6, 2));
    }

    #[test]
    fn parses_audio_specific_config_from_fmtp() {
        let sdp = Sdp::parse(
            "m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n\
             m=audio 0 RTP/AVP 97\r\n\
             a=rtpmap:97 MPEG4-GENERIC/48000/2\r\n\
             a=fmtp:97 profile-level-id=1;mode=AAC-hbr;sizelength=13;\
             indexlength=3;indexdeltalength=3;config=1190\r\n",
        );
        assert_eq!(sdp.audio_config().as_deref(), Some(&[0x11, 0x90][..]));
        assert_eq!(sdp.audio_clock_rate(), Some(48_000));
        assert_eq!(sdp.audio_aac_lengths(), (13, 3));
        // Uppercase hex decodes identically.
        let upper = Sdp::parse(
            "m=audio 0 RTP/AVP 97\r\na=rtpmap:97 MPEG4-GENERIC/44100/2\r\n\
             a=fmtp:97 mode=AAC-hbr;config=1210\r\n",
        );
        assert_eq!(upper.audio_config().as_deref(), Some(&[0x12, 0x10][..]));
        assert_eq!(upper.audio_clock_rate(), Some(44_100));
    }

    #[test]
    fn malformed_config_is_ignored_not_fatal() {
        // Odd length and a non-hex digit both yield no config; the track still
        // parses so SETUP can still be answered.
        for value in ["119", "zz", ""] {
            let text = format!(
                "m=audio 0 RTP/AVP 97\r\na=rtpmap:97 MPEG4-GENERIC/48000/2\r\n\
                 a=fmtp:97 mode=AAC-hbr;config={value}\r\n"
            );
            let sdp = Sdp::parse(&text);
            assert_eq!(sdp.audio_config(), None, "config={value}");
            assert!(sdp.has_aac_audio());
        }
    }

    #[test]
    fn sample_without_config_parameter_has_no_audio_config() {
        let sdp = Sdp::parse(SAMPLE);
        assert_eq!(sdp.audio_config(), None);
        assert_eq!(sdp.audio_clock_rate(), Some(48_000));
    }

    #[test]
    fn builds_relative_control_url() {
        let sdp = Sdp::parse(SAMPLE);
        assert_eq!(
            sdp.first_video_control("rtsp://cam/stream"),
            Some("rtsp://cam/stream/trackID=1".to_string())
        );
    }

    #[test]
    fn absolute_control_url_overrides_base() {
        let sdp = Sdp::parse("m=video 0 RTP/AVP 96\r\na=control:rtsp://cam/abs\r\n");
        assert_eq!(
            sdp.first_video_control("rtsp://cam/stream"),
            Some("rtsp://cam/abs".to_string())
        );
    }

    #[test]
    fn empty_sdp_yields_no_media() {
        assert!(Sdp::parse("v=0\r\n").media.is_empty());
    }

    #[test]
    fn resolves_audio_control_and_detects_aac() {
        let sdp = Sdp::parse(SAMPLE);
        assert!(sdp.has_aac_audio());
        assert_eq!(
            sdp.first_audio_control("rtsp://cam/stream"),
            Some("rtsp://cam/stream/trackID=2".to_string())
        );
    }
}

#[cfg(test)]
mod ffmpeg_sprop_tests {
    use super::*;
    #[test]
    fn extracts_ffmpeg_h264_sprop() {
        let sdp = Sdp::parse("m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1; sprop-parameter-sets=Z0LADNoFB+wEQAAAAwBAAAAHg8UKqA==,aM4PyA==; profile-level-id=42C00C\r\n");
        let cfg = sdp.video_config_annexb().expect("config present");
        // Two NALs, each prefixed with 00 00 00 01; first is SPS (type 7).
        assert_eq!(&cfg[0..4], &[0, 0, 0, 1]);
        assert_eq!(cfg[4] & 0x1f, 7, "first NAL is SPS");
        assert!(
            cfg.windows(4).filter(|w| *w == [0, 0, 0, 1]).count() >= 2,
            "two start codes"
        );
    }
}
