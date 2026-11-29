//! WHEP probe client: a real str0m RecvOnly peer over UDP, plus a tiny HTTP
//! client for the signaling exchange (POST offer, PATCH trickle, DELETE).
//! Adapted from `prototype/whep-live/src/client.rs`. It never prints the URL or
//! the session path, because both carry the agent-scoped playback token.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use str0m::change::SdpAnswer;
use str0m::format::Codec;
use str0m::media::{Direction, MediaKind};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc, RtcConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::analyze::RtpStats;

pub struct ViewOpts {
    pub url: String,
    pub duration_secs: u64,
    pub trickle: bool,
    pub expect_pt: Option<u8>,
}

#[derive(Clone)]
struct ParsedUrl {
    host: String,
    port: u16,
    path: String,
    origin: String,
}

impl ParsedUrl {
    fn parse(url: &str) -> Result<Self> {
        let rest = url
            .strip_prefix("http://")
            .ok_or_else(|| anyhow!("only http:// URLs are supported: {url}"))?;
        let (hostport, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse::<u16>().context("URL port")?),
            None => (hostport.to_string(), 80),
        };
        Ok(Self {
            host,
            port,
            path: path.to_string(),
            origin: format!("http://{hostport}"),
        })
    }

    fn from_origin_path(origin: &str, path: &str) -> Result<Self> {
        Self::parse(&format!("{origin}{path}"))
    }
}

struct HttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn body_str(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }
}

async fn http_request(
    method: &str,
    url: &ParsedUrl,
    content_type: &str,
    body: &[u8],
) -> Result<HttpResponse> {
    let mut stream = TcpStream::connect((url.host.as_str(), url.port))
        .await
        .with_context(|| format!("connecting to {}:{}", url.host, url.port))?;
    let head = format!(
        "{method} {} HTTP/1.1\r\nHost: {}:{}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        url.path,
        url.host,
        url.port,
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    parse_http_response(&raw)
}

fn parse_http_response(raw: &[u8]) -> Result<HttpResponse> {
    let split =
        find_subslice(raw, b"\r\n\r\n").ok_or_else(|| anyhow!("no HTTP header terminator"))?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let body_raw = &raw[split + 4..];
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or_else(|| anyhow!("empty HTTP response"))?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow!("malformed status line: {status_line}"))?
        .parse::<u16>()
        .context("HTTP status")?;
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let chunked = headers
        .get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);
    let body = if chunked {
        decode_chunked(body_raw)?
    } else {
        body_raw.to_vec()
    };
    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn decode_chunked(mut data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = find_subslice(data, b"\r\n").ok_or_else(|| anyhow!("bad chunk header"))?;
        let size_line = String::from_utf8_lossy(&data[..line_end]);
        let size = usize::from_str_radix(size_line.trim().split(';').next().unwrap_or("0"), 16)
            .context("chunk size")?;
        data = &data[line_end + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size + 2 {
            bail!("truncated chunk body");
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
    Ok(out)
}

fn build_offer(
    add_local: Option<std::net::SocketAddr>,
) -> Result<(Rtc, str0m::change::SdpPendingOffer, String)> {
    let mut rtc = RtcConfig::new()
        .set_rtp_mode(true)
        .clear_codecs()
        .enable_h264(true)
        .set_stats_interval(Some(Duration::from_secs(1)))
        .build(Instant::now());
    if let Some(local) = add_local {
        rtc.add_local_candidate(Candidate::host(local, "udp")?)
            .ok_or_else(|| anyhow!("str0m rejected the local ICE candidate"))?;
    }
    let mut api = rtc.sdp_api();
    let _mid = api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    let (offer, pending) = api
        .apply()
        .ok_or_else(|| anyhow!("str0m produced no offer"))?;
    Ok((rtc, pending, offer.to_sdp_string()))
}

fn negotiated_h264_pt(rtc: &mut Rtc) -> Option<u8> {
    rtc.codec_config()
        .iter()
        .find(|p| p.spec().codec == Codec::H264)
        .map(|p| *p.pt())
}

/// POST a genuine or deliberately broken offer and report the status without
/// ever driving media. Used for the gate's known-negative controls.
pub async fn probe(url: &str, offer_kind: &str, expect_status: u16) -> Result<bool> {
    let parsed = ParsedUrl::parse(url)?;
    let (_, _, offer) = build_offer(None)?;
    let body: Vec<u8> = match offer_kind {
        "real" => offer.into_bytes(),
        "garbage" => b"this is not an sdp offer\r\n".to_vec(),
        other => bail!("unknown offer kind {other:?} (want real|garbage)"),
    };
    let resp = http_request("POST", &parsed, "application/sdp", &body).await?;
    let answer_present = resp.body_str().contains("m=video");
    println!(
        "PROBE status={} expected={} offer={} answer_present={} connected=false",
        resp.status, expect_status, offer_kind, answer_present
    );
    let ok = resp.status == expect_status && !answer_present;
    println!("PROBE_RESULT {}", if ok { "PASS" } else { "FAIL" });
    Ok(ok)
}

pub async fn view(opts: ViewOpts) -> Result<bool> {
    let url = ParsedUrl::parse(&opts.url)?;

    // Trickle mode: the offer carries no candidate; we PATCH it after the
    // answer. Otherwise the candidate is in the offer from the start.
    let sock = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let local = sock.local_addr()?;
    let (mut rtc, pending, offer_sdp) = build_offer(if opts.trickle { None } else { Some(local) })?;

    let t_post = Instant::now();
    let resp = http_request("POST", &url, "application/sdp", offer_sdp.as_bytes()).await?;
    println!("POST_STATUS {}", resp.status);
    if resp.status != 201 {
        println!("POST_BODY {}", resp.body_str().trim());
        println!("RESULT FAIL");
        return Ok(false);
    }
    let location = resp
        .headers
        .get("location")
        .cloned()
        .ok_or_else(|| anyhow!("answer had no Location header"))?;
    // Never print the Location path: it carries the playback token.
    let session = location.rsplit('/').next().unwrap_or("").to_string();
    println!("SESSION_ID {session}");
    let answer = SdpAnswer::from_sdp_string(&resp.body_str()).context("parse str0m answer")?;
    rtc.sdp_api()
        .accept_answer(pending, answer)
        .context("accept str0m answer")?;

    let pt = negotiated_h264_pt(&mut rtc)
        .ok_or_else(|| anyhow!("no H.264 payload type was negotiated"))?;
    println!("NEGOTIATED_PT {pt}");

    // Genuine trickle: advertise this viewer's host candidate over WHEP PATCH,
    // after the answer, via arcly's `parse_trickle` path on the server.
    let patch_ok = if opts.trickle {
        let candidate = format!(
            "0 1 UDP 2130706431 {} {} typ host",
            local.ip(),
            local.port()
        );
        let fragment = format!("a=ice-ufrag:viewer\r\na=mid:0\r\na=candidate:{candidate}\r\n");
        let patch_url = ParsedUrl::from_origin_path(&url.origin, &location)?;
        let presp = http_request(
            "PATCH",
            &patch_url,
            "application/trickle-ice-sdpfrag",
            fragment.as_bytes(),
        )
        .await?;
        println!("PATCH_STATUS {}", presp.status);
        if presp.status != 200 {
            println!("PATCH_BODY {}", presp.body_str().trim());
            false
        } else {
            rtc.add_local_candidate(Candidate::host(local, "udp")?)
                .ok_or_else(|| anyhow!("str0m rejected the local ICE candidate"))?;
            true
        }
    } else {
        true
    };

    let duration = Duration::from_secs(opts.duration_secs.max(1));
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut stats = RtpStats::new(pt);
    let mut first_rtp_at: Option<Instant> = None;
    let mut ice_connected = false;
    let mut dtls_connected = false;
    let mut last_rtt: Option<Duration> = None;
    let mut last_bwe: Option<u64> = None;
    let mut buf = vec![0u8; 2048];

    loop {
        // Drain every pending output.
        let timeout_at = loop {
            match rtc.poll_output().context("str0m poll_output")? {
                Output::Timeout(t) => break t,
                Output::Transmit(v) => {
                    sock.send_to(&v.contents, v.destination).await.ok();
                }
                Output::Event(event) => match event {
                    Event::Connected => {
                        ice_connected = true;
                        dtls_connected = true;
                    }
                    Event::IceConnectionStateChange(str0m::IceConnectionState::Connected) => {
                        ice_connected = true;
                    }
                    Event::RtpPacket(p) => {
                        let now = Instant::now();
                        if first_rtp_at.is_none() {
                            first_rtp_at = Some(now);
                        }
                        stats.observe_rtp(
                            *p.header.payload_type,
                            p.header.sequence_number,
                            p.header.marker,
                            &p.payload,
                        );
                    }
                    Event::MediaData(md) => {
                        stats.observe_media_data(md.is_keyframe());
                    }
                    Event::PeerStats(ps) => {
                        last_rtt = ps.rtt;
                        last_bwe = ps.bwe_tx.map(|b| b.as_u64());
                    }
                    _ => {}
                },
            }
        };

        if let Some(first) = first_rtp_at {
            if first.elapsed() >= duration {
                break;
            }
        }
        if Instant::now() >= deadline {
            break;
        }

        let wait = timeout_at
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(20));
        tokio::select! {
            r = sock.recv_from(&mut buf) => {
                if let Ok((n, source)) = r {
                    let destination = sock.local_addr()?;
                    if let Ok(contents) = (&buf[..n]).try_into() {
                        let _ = rtc.handle_input(Input::Receive(
                            Instant::now(),
                            Receive {
                                proto: Protocol::Udp,
                                source,
                                destination,
                                contents,
                            },
                        ));
                    }
                }
            }
            _ = tokio::time::sleep(wait) => {
                let _ = rtc.handle_input(Input::Timeout(Instant::now()));
            }
        }
    }

    // Teardown: prove the DELETE route removes the session.
    let delete_status = {
        let del_url = ParsedUrl::from_origin_path(&url.origin, &location)?;
        match http_request("DELETE", &del_url, "text/plain", b"").await {
            Ok(r) => Some(r.status),
            Err(err) => {
                println!("DELETE_ERROR {err}");
                None
            }
        }
    };
    if let Some(status) = delete_status {
        println!("DELETE_STATUS {status}");
    }

    let elapsed = first_rtp_at
        .map(|t| t.elapsed())
        .unwrap_or_else(|| duration);
    let fps = if elapsed.as_secs_f64() > 0.0 {
        stats.frames as f64 / elapsed.as_secs_f64()
    } else {
        0.0
    };
    let first_rtp_ms = first_rtp_at.map(|t| (t - t_post).as_millis());
    if let Some(bwe) = last_bwe {
        println!("BWE_BPS {bwe}");
    }
    if let Some(rtt) = last_rtt {
        println!("RTT_MS {}", rtt.as_millis());
    }
    println!("PACKETS {}", stats.packets);
    println!("BYTES {}", stats.bytes);
    println!("FRAMES {}", stats.frames);
    println!("MEDIA_FRAMES {}", stats.media_frames);
    println!("KEYFRAME_FRAMES {}", stats.keyframe_frames);
    println!("SEQ_VIOLATIONS {}", stats.seq_violations);
    println!("WRONG_PT_PACKETS {}", stats.wrong_pt_packets);
    println!("NAL_TYPES {}", stats.nal_list());
    println!(
        "FIRST_RTP_MS {}",
        first_rtp_ms
            .map(|v| v.to_string())
            .unwrap_or_else(|| "none".into())
    );
    println!("FPS {fps:.2}");

    let ice_ok = ice_connected;
    let dtls_ok = dtls_connected;
    let pt_ok = stats.packets > 0 && stats.wrong_pt_packets == 0;
    let seq_ok = stats.packets > 50 && stats.seq_violations == 0;
    let nal_ok = stats.has_nal(7) && stats.has_nal(8) && stats.has_nal(5) && stats.has_nal(1);
    let flow_ok = first_rtp_at.is_some() && stats.frames >= 30 && fps >= 5.0;
    let delete_ok = delete_status == Some(200);
    let expected_pt_ok = opts
        .expect_pt
        .map(|want| want == stats.expected_pt())
        .unwrap_or(true);

    println!(
        "check ice-connected {}",
        if ice_ok { "PASS" } else { "FAIL" }
    );
    println!(
        "check dtls-connected {}",
        if dtls_ok { "PASS" } else { "FAIL" }
    );
    println!(
        "check pt-matches {} pt={} wrong_pt_packets={}",
        if pt_ok && expected_pt_ok {
            "PASS"
        } else {
            "FAIL"
        },
        stats.expected_pt(),
        stats.wrong_pt_packets
    );
    println!(
        "check seq-monotonic {} packets={} violations={}",
        if seq_ok { "PASS" } else { "FAIL" },
        stats.packets,
        stats.seq_violations
    );
    println!(
        "check nal-types {} observed={}",
        if nal_ok { "PASS" } else { "FAIL" },
        stats.nal_list()
    );
    println!(
        "check media-flow {} frames={} fps={:.2} first_rtp_ms={}",
        if flow_ok { "PASS" } else { "FAIL" },
        stats.frames,
        fps,
        first_rtp_ms
            .map(|v| v.to_string())
            .unwrap_or_else(|| "none".into())
    );
    println!(
        "check patch-trickle {} status={}",
        if patch_ok { "PASS" } else { "FAIL" },
        if opts.trickle { "200" } else { "skipped" }
    );
    println!(
        "check delete-teardown {} status={}",
        if delete_ok { "PASS" } else { "FAIL" },
        delete_status
            .map(|s| s.to_string())
            .unwrap_or_else(|| "error".into())
    );

    let pass = ice_ok
        && dtls_ok
        && pt_ok
        && expected_pt_ok
        && seq_ok
        && nal_ok
        && flow_ok
        && patch_ok
        && delete_ok;
    println!("RESULT {}", if pass { "PASS" } else { "FAIL" });
    Ok(pass)
}
