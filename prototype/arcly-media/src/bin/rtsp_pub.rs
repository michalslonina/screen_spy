//! Minimal controlled RTSP ANNOUNCE/RECORD publisher for the limits gate.
//!
//! ffmpeg's RTSP muxer aborts when the server rejects the audio SETUP (the
//! vendored fork returns 404 for a publisher's `streamid=1`). This publisher
//! lets the gate still prove the *RECORD* layer's behaviour: it ANNOUNCEs an
//! SDP with BOTH an H.264 video and an AAC audio track, SETUPs the video track,
//! optionally SETUPs the audio track (recording the server's status), RECORDs,
//! then sends real H.264 RTP on interleaved channel 0 and syntactically valid
//! AAC-hbr RTP on interleaved channel 2.
//!
//! The server publishes channel 0 only, so the HLS output is video-only even
//! though the publisher kept sending audio and received no error — exactly the
//! silent-drop claim.
//!
//! Prints machine-readable lines (`ANNOUNCE=200`, `SETUP_AUDIO=404`, ...).

use std::error::Error;
use std::path::PathBuf;
use std::time::Duration;

use arcly_stream::protocol::rtp::{AacPacketizer, RtpPacketizer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const PT_VIDEO: u8 = 96;
const PT_AUDIO: u8 = 97;
const SSRC_VIDEO: u32 = 0x5254_5350;
const SSRC_AUDIO: u32 = 0x5254_5341;

const AUDIO_ASC_HEX: &str = "119056E500"; // 48 kHz stereo AAC-LC

struct Opts {
    url: String,
    video: PathBuf,
    fps: u32,
    seconds: u64,
    setup_audio: bool,
}

fn need(
    it: &mut impl Iterator<Item = String>,
    flag: &str,
) -> std::result::Result<String, Box<dyn Error>> {
    it.next()
        .ok_or_else(|| format!("{flag} requires a value").into())
}

fn parse_args() -> std::result::Result<Opts, Box<dyn Error>> {
    let mut url = None;
    let mut video = None;
    let mut fps = 15u32;
    let mut seconds = 8u64;
    let mut setup_audio = true;
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--url" => url = Some(need(&mut it, &flag)?),
            "--video" => video = Some(PathBuf::from(need(&mut it, &flag)?)),
            "--fps" => fps = need(&mut it, &flag)?.parse()?,
            "--seconds" => seconds = need(&mut it, &flag)?.parse()?,
            "--no-audio-setup" => setup_audio = false,
            other => return Err(format!("unknown argument {other:?}").into()),
        }
    }
    Ok(Opts {
        url: url.ok_or("--url is required")?,
        video: video.ok_or("--video is required")?,
        fps,
        seconds,
        setup_audio,
    })
}

/// Split an Annex-B bytestream into NAL units (without start codes).
fn split_nals(data: &[u8]) -> Vec<Vec<u8>> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push((i, 3));
            i += 3;
        } else if i + 4 <= data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            starts.push((i, 4));
            i += 4;
        } else {
            i += 1;
        }
    }
    let mut nals = Vec::new();
    for (idx, &(pos, len)) in starts.iter().enumerate() {
        let start = pos + len;
        let end = starts.get(idx + 1).map(|s| s.0).unwrap_or(data.len());
        if end > start {
            nals.push(data[start..end].to_vec());
        }
    }
    nals
}

/// Group NAL units into access units: a new AU starts at a VCL NAL that
/// follows a VCL NAL (x264 emits SPS/PPS/SEI before the first IDR).
fn group_aus(nals: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut aus = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    let mut seen_vcl = false;
    for nal in nals {
        if nal.is_empty() {
            continue;
        }
        let nal_type = nal[0] & 0x1F;
        let is_vcl = (1..=5).contains(&nal_type);
        if is_vcl && seen_vcl {
            aus.push(std::mem::take(&mut current));
            seen_vcl = false;
        }
        current.extend_from_slice(&[0, 0, 0, 1]);
        current.extend_from_slice(&nal);
        if is_vcl {
            seen_vcl = true;
        }
    }
    if !current.is_empty() {
        aus.push(current);
    }
    aus
}

fn sdp() -> String {
    format!(
        "v=0\r\n\
         o=- 0 0 IN IP4 127.0.0.1\r\n\
         s=raw-publisher\r\n\
         c=IN IP4 127.0.0.1\r\n\
         t=0 0\r\n\
         m=video 0 RTP/AVP {PT_VIDEO}\r\n\
         a=rtpmap:{PT_VIDEO} H264/90000\r\n\
         a=control:streamid=0\r\n\
         m=audio 0 RTP/AVP {PT_AUDIO}\r\n\
         a=rtpmap:{PT_AUDIO} MPEG4-GENERIC/48000/2\r\n\
         a=fmtp:{PT_AUDIO} streamtype=5;profile-level-id=1;mode=AAC-hbr;\
         sizelength=13;indexlength=3;indexdeltalength=3;config={AUDIO_ASC_HEX}\r\n\
         a=control:streamid=1\r\n"
    )
}

async fn request(stream: &mut TcpStream, text: &str) -> std::io::Result<String> {
    stream.write_all(text.as_bytes()).await?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn status(resp: &str) -> String {
    resp.lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("none")
        .to_string()
}

fn frame_interleaved(channel: u8, rtp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + rtp.len());
    out.push(b'$');
    out.push(channel);
    out.extend_from_slice(&(rtp.len() as u16).to_be_bytes());
    out.extend_from_slice(rtp);
    out
}

#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn Error>> {
    let opts = parse_args()?;
    let raw = tokio::fs::read(&opts.video).await?;
    let aus = group_aus(split_nals(&raw));
    if aus.is_empty() {
        return Err("no access units in the video file".into());
    }
    // Reject clearly if the file lacks a keyframe to start a segment.
    let has_keyframe = aus.iter().any(|au| {
        let mut i = 0;
        while i + 5 <= au.len() {
            if au[i..i + 4] == [0, 0, 0, 1] && (au[i + 4] & 0x1F) == 5 {
                return true;
            }
            i += 1;
        }
        false
    });
    if !has_keyframe {
        return Err("video file has no IDR keyframe".into());
    }

    let base = opts.url.trim_end_matches('/').to_string();
    let mut sock = TcpStream::connect(
        opts.url
            .strip_prefix("rtsp://")
            .and_then(|r| r.split('/').next())
            .ok_or("--url must be rtsp://host:port/app/stream")?,
    )
    .await?;

    let mut cseq = 0u32;
    let mut next = || {
        cseq += 1;
        cseq
    };

    let opts_req = format!("OPTIONS {base} RTSP/1.0\r\nCSeq: {}\r\n\r\n", next());
    let _ = request(&mut sock, &opts_req).await?;

    let body = sdp();
    let announce = format!(
        "ANNOUNCE {base} RTSP/1.0\r\nCSeq: {}\r\nContent-Type: application/sdp\r\n\
         Content-Length: {}\r\n\r\n{body}",
        next(),
        body.len()
    );
    let resp = request(&mut sock, &announce).await?;
    println!("ANNOUNCE={}", status(&resp));

    let setup_video = format!(
        "SETUP {base}/streamid=0 RTSP/1.0\r\nCSeq: {}\r\n\
         Transport: RTP/AVP/TCP;unicast;interleaved=0-1;mode=record\r\n\r\n",
        next()
    );
    let resp = request(&mut sock, &setup_video).await?;
    println!("SETUP_VIDEO={}", status(&resp));

    if opts.setup_audio {
        let setup_audio = format!(
            "SETUP {base}/streamid=1 RTSP/1.0\r\nCSeq: {}\r\n\
             Transport: RTP/AVP/TCP;unicast;interleaved=2-3;mode=record\r\n\r\n",
            next()
        );
        let resp = request(&mut sock, &setup_audio).await?;
        println!("SETUP_AUDIO={}", status(&resp));
    } else {
        println!("SETUP_AUDIO=skipped");
    }

    let record = format!("RECORD {base} RTSP/1.0\r\nCSeq: {}\r\n\r\n", next());
    let resp = request(&mut sock, &record).await?;
    let record_status = status(&resp);
    println!("RECORD={record_status}");
    if record_status != "200" {
        return Err(format!("RECORD failed: {resp}").into());
    }

    // Send real video AUs on channel 0 and AAC-hbr packets on channel 2 (the
    // audio interleaved channel this publisher asked for). Nothing selects the
    // channel server-side; `drain_record` keeps channel 0 and ignores the rest.
    let mut video_pkt = RtpPacketizer::new(PT_VIDEO, SSRC_VIDEO, 1400);
    let mut audio_pkt = AacPacketizer::new(PT_AUDIO, SSRC_AUDIO, 1400);
    let mut vpkts: Vec<Vec<u8>> = Vec::new();
    let mut apkts: Vec<Vec<u8>> = Vec::new();
    let audio_au = vec![0x21u8; 256];
    let per_frame = Duration::from_micros(1_000_000 / opts.fps.max(1) as u64);
    let mut sent_video = 0usize;
    let mut sent_audio = 0usize;
    let frames = (opts.seconds * opts.fps.max(1) as u64) as usize;

    for i in 0..frames {
        let au = &aus[i % aus.len()];
        let ts90 = (i as u64 * 1000 / opts.fps.max(1) as u64 * 90) as u32;
        video_pkt.packetize_into(au, ts90, &mut vpkts);
        let mut wire = Vec::new();
        for p in &vpkts {
            wire.extend_from_slice(&frame_interleaved(0, p));
            sent_video += 1;
        }
        // Three AAC packets per video frame ≈ 43/s at 15 fps.
        let ts48 = (i as u64 * 1000 * 48 / opts.fps.max(1) as u64) as u32;
        for k in 0..3u32 {
            audio_pkt.packetize_into(&audio_au, ts48.wrapping_add(k * 1024), &mut apkts);
            for p in &apkts {
                wire.extend_from_slice(&frame_interleaved(2, p));
                sent_audio += 1;
            }
        }
        sock.write_all(&wire).await?;
        tokio::time::sleep(per_frame).await;
    }
    sock.flush().await?;

    println!("VIDEO_AUS={}", aus.len());
    println!("VIDEO_PACKETS={sent_video}");
    println!("AUDIO_PACKETS={sent_audio}");
    println!("PUBLISH=DONE");

    // Give the server a moment to drain the last frames before the socket closes.
    tokio::time::sleep(Duration::from_millis(300)).await;
    Ok(())
}
