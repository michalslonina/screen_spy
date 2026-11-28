//! Minimal MQTT 3.1.1 broker for the `scripts/ha-mqtt-e2e.sh` and
//! `scripts/mqtt-tls-e2e.sh` gates.
//!
//! Test-only: it implements exactly what the gates need and nothing else —
//! CONNECT/CONNACK (with an optional username/password check), SUBSCRIBE/
//! SUBACK with `+`/`#` wildcards, PUBLISH QoS 0/1 with retained messages,
//! PINGREQ/PINGRESP, and DISCONNECT.
//!
//! Plain TCP usage: `mqtt-broker <addr> [username password]`
//!
//! Optional TLS listener (rustls server side; the gate generates the
//! CA-signed certificate with `screen-spy pki`):
//! `mqtt-broker [<plain-addr> [username password]] \
//!    --tls <tls-addr> --tls-cert <server.crt> --tls-key <server.key> \
//!    [--tls-client-ca <ca.crt>]`
//!
//! `--tls-client-ca` turns on client-certificate authentication (`required`).
//! TLS clients are served in their own thread and do not participate in
//! cross-client publish forwarding — the gate uses a single TLS client and
//! observes discovery from this broker's own publish log lines. Every PUBLISH
//! is logged to stderr (`publish topic=...`) so the gate can assert a
//! broker-side observation rather than just a completed TCP connection.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use screen_spy_server::{build_server_config, ClientAuth, TlsConfig};

#[derive(Default)]
struct Shared {
    next_id: u64,
    clients: HashMap<u64, Client>,
    retained: HashMap<String, Vec<u8>>,
}

struct Client {
    writer: TcpStream,
    subscriptions: Vec<String>,
}

struct TlsOpts {
    addr: String,
    cert: PathBuf,
    key: PathBuf,
    client_ca: Option<PathBuf>,
}

struct BrokerOpts {
    plain: Option<String>,
    username: Option<String>,
    password: Option<String>,
    tls: Option<TlsOpts>,
}

fn parse_args(args: &[String]) -> Result<BrokerOpts, String> {
    let mut positional: Vec<String> = Vec::new();
    let mut tls_addr: Option<String> = None;
    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut tls_client_ca: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--tls" => {
                i += 1;
                tls_addr = Some(args.get(i).ok_or("--tls needs an address")?.clone());
            }
            "--tls-cert" => {
                i += 1;
                tls_cert = Some(PathBuf::from(args.get(i).ok_or("--tls-cert needs a path")?));
            }
            "--tls-key" => {
                i += 1;
                tls_key = Some(PathBuf::from(args.get(i).ok_or("--tls-key needs a path")?));
            }
            "--tls-client-ca" => {
                i += 1;
                tls_client_ca = Some(PathBuf::from(
                    args.get(i).ok_or("--tls-client-ca needs a path")?,
                ));
            }
            other => {
                if other.starts_with("--") {
                    return Err(format!("unknown flag {other}"));
                }
                positional.push(other.to_string());
            }
        }
        i += 1;
    }

    let (plain, username, password) = match positional.len() {
        0 => (None, None, None),
        1 => (Some(positional.remove(0)), None, None),
        3 => (
            Some(positional.remove(0)),
            Some(positional.remove(0)),
            Some(positional.remove(0)),
        ),
        _ => {
            return Err("usage: mqtt-broker [<addr> [username password]] \
                 [--tls <addr> --tls-cert <crt> --tls-key <key> [--tls-client-ca <ca>]]"
                .to_string())
        }
    };

    let tls_client_ca_set = tls_client_ca.is_some();
    let tls = match (tls_addr, tls_cert, tls_key) {
        (Some(addr), Some(cert), Some(key)) => Some(TlsOpts {
            addr,
            cert,
            key,
            client_ca: tls_client_ca,
        }),
        (None, None, None) => None,
        _ => return Err("--tls requires both --tls-cert and --tls-key".to_string()),
    };
    if tls_client_ca_set && tls.is_none() {
        return Err("--tls-client-ca requires --tls".to_string());
    }
    Ok(BrokerOpts {
        plain,
        username,
        password,
        tls,
    })
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match parse_args(&args) {
        Ok(opts) => opts,
        Err(message) => {
            eprintln!("mqtt-broker: {message}");
            std::process::exit(2);
        }
    };
    if opts.plain.is_none() && opts.tls.is_none() {
        eprintln!("mqtt-broker: need a plain listener (<addr>) or --tls <addr>");
        std::process::exit(2);
    }

    let shared = Arc::new(Mutex::new(Shared::default()));

    if let Some(addr) = &opts.plain {
        let listener = TcpListener::bind(addr).unwrap_or_else(|err| {
            eprintln!("mqtt-broker: cannot bind {addr}: {err}");
            std::process::exit(2);
        });
        eprintln!(
            "mqtt-broker listening on {} (plain, auth: {})",
            listener
                .local_addr()
                .map(|addr| addr.to_string())
                .unwrap_or_else(|_| addr.clone()),
            if opts.username.is_some() {
                "required"
            } else {
                "none"
            }
        );
        let shared = Arc::clone(&shared);
        let username = opts.username.clone();
        let password = opts.password.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let shared = Arc::clone(&shared);
                let username = username.clone();
                let password = password.clone();
                thread::spawn(move || handle_client(stream, shared, username, password));
            }
        });
    }

    if let Some(tls_opts) = opts.tls {
        let tls_addr = tls_opts.addr;
        let client_auth = if tls_opts.client_ca.is_some() {
            ClientAuth::Required
        } else {
            ClientAuth::None
        };
        let tls_config = TlsConfig {
            enabled: true,
            cert: Some(tls_opts.cert),
            key: Some(tls_opts.key),
            client_ca: tls_opts.client_ca,
            client_auth: Some(client_auth),
            min_version: None,
        };
        let server_config = build_server_config(&tls_config).unwrap_or_else(|err| {
            eprintln!("mqtt-broker: building TLS configuration: {err:#}");
            std::process::exit(2);
        });
        let listener = TcpListener::bind(&tls_addr).unwrap_or_else(|err| {
            eprintln!("mqtt-broker: cannot bind {tls_addr}: {err}");
            std::process::exit(2);
        });
        eprintln!(
            "mqtt-broker listening on {} (tls, client auth: {})",
            listener
                .local_addr()
                .map(|addr| addr.to_string())
                .unwrap_or_else(|_| tls_addr.clone()),
            if client_auth == ClientAuth::Required {
                "required"
            } else {
                "none"
            }
        );
        let shared = Arc::clone(&shared);
        let username = opts.username.clone();
        let password = opts.password.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let shared = Arc::clone(&shared);
                let server_config = Arc::clone(&server_config);
                let username = username.clone();
                let password = password.clone();
                thread::spawn(move || {
                    handle_tls_client(stream, shared, username, password, server_config)
                });
            }
        });
    }

    loop {
        thread::sleep(Duration::from_secs(60 * 60));
    }
}

fn handle_client(
    mut stream: TcpStream,
    shared: Arc<Mutex<Shared>>,
    expected_user: Option<String>,
    expected_password: Option<String>,
) {
    let Some((first, body)) = read_packet(&mut stream).ok().flatten() else {
        return;
    };
    if first >> 4 != 1 {
        return;
    }
    let Some(connect) = parse_connect(&body) else {
        return;
    };

    let authorized = match (&expected_user, &expected_password) {
        (Some(user), Some(pass)) => {
            connect.username.as_deref() == Some(user.as_bytes())
                && connect.password.as_deref() == Some(pass.as_bytes())
        }
        _ => true,
    };
    if !authorized {
        let _ = write_packet(&mut stream, 0x20, &[0x00, 0x04]);
        return;
    }
    if write_packet(&mut stream, 0x20, &[0x00, 0x00]).is_err() {
        return;
    }

    let writer = match stream.try_clone() {
        Ok(writer) => writer,
        Err(_) => return,
    };
    let id = {
        let mut shared = shared.lock().unwrap();
        shared.next_id += 1;
        let id = shared.next_id;
        shared.clients.insert(
            id,
            Client {
                writer,
                subscriptions: Vec::new(),
            },
        );
        id
    };
    eprintln!(
        "mqtt-broker: client {id} connected as {}",
        connect.client_id_text()
    );

    loop {
        match read_packet(&mut stream) {
            Ok(Some((first, body))) => match first >> 4 {
                8 => {
                    eprintln!("mqtt-broker: client {id} subscribe");
                    subscribe(id, &body, &shared)
                }
                3 => publish(id, first, &body, &shared),
                12 => {
                    let mut shared = shared.lock().unwrap();
                    if let Some(client) = shared.clients.get_mut(&id) {
                        let mut writer = &client.writer;
                        let _ = write_packet(&mut writer, 0xD0, &[]);
                    }
                }
                14 => break,
                kind => eprintln!("mqtt-broker: client {id} packet type {kind}"),
            },
            Ok(None) => {
                eprintln!("mqtt-broker: client {id} closed");
                break;
            }
            Err(err) => {
                eprintln!("mqtt-broker: client {id} read error: {err}");
                break;
            }
        }
    }

    shared.lock().unwrap().clients.remove(&id);
}

fn subscribe(id: u64, body: &[u8], shared: &Arc<Mutex<Shared>>) {
    let mut pos = 0;
    let Some(packet_id) = take_u16(body, &mut pos) else {
        return;
    };
    let mut filters = Vec::new();
    let mut granted = Vec::new();
    while pos < body.len() {
        let Some(filter) = take_bytes(body, &mut pos) else {
            return;
        };
        // Grant the requested QoS (QoS 2 is capped to 1; forwarding is QoS 0).
        let qos = body.get(pos).copied().unwrap_or(0).min(1);
        pos += 1;
        filters.push(String::from_utf8_lossy(filter).to_string());
        granted.push(qos);
    }

    let mut shared = shared.lock().unwrap();
    let retained: Vec<(String, Vec<u8>)> = shared
        .retained
        .iter()
        .filter(|(topic, _)| filters.iter().any(|filter| topic_matches(filter, topic)))
        .map(|(topic, payload)| (topic.clone(), payload.clone()))
        .collect();

    let Some(client) = shared.clients.get_mut(&id) else {
        return;
    };
    client.subscriptions.extend(filters.iter().cloned());

    let mut suback = packet_id.to_be_bytes().to_vec();
    suback.extend(granted);
    let mut writer = &client.writer;
    if write_packet(&mut writer, 0x90, &suback).is_err() {
        return;
    }
    for (topic, payload) in retained {
        let body = publish_body(&topic, &payload);
        let _ = write_packet(&mut writer, 0x31, &body);
    }
}

fn publish(id: u64, first: u8, body: &[u8], shared: &Arc<Mutex<Shared>>) {
    let qos = (first >> 1) & 0x03;
    let retain = first & 0x01 != 0;
    let mut pos = 0;
    let Some(topic) = take_bytes(body, &mut pos) else {
        return;
    };
    let topic = String::from_utf8_lossy(topic).to_string();
    let packet_id = if qos > 0 {
        take_u16(body, &mut pos)
    } else {
        None
    };
    let payload = body.get(pos..).unwrap_or_default();
    eprintln!("mqtt-broker: client {id} publish topic={topic} retain={retain}");

    let mut shared = shared.lock().unwrap();
    if retain {
        if payload.is_empty() {
            shared.retained.remove(&topic);
        } else {
            shared.retained.insert(topic.clone(), payload.to_vec());
        }
    }
    if let Some(packet_id) = packet_id {
        if let Some(client) = shared.clients.get_mut(&id) {
            let mut writer = &client.writer;
            let _ = write_packet(&mut writer, 0x40, &packet_id.to_be_bytes());
        }
    }

    let forwarding = publish_body(&topic, payload);
    for client in shared.clients.values_mut() {
        if client
            .subscriptions
            .iter()
            .any(|filter| topic_matches(filter, &topic))
        {
            let mut writer = &client.writer;
            let _ = write_packet(&mut writer, 0x30, &forwarding);
        }
    }
}

fn handle_tls_client(
    stream: TcpStream,
    shared: Arc<Mutex<Shared>>,
    expected_user: Option<String>,
    expected_password: Option<String>,
    server_config: Arc<rustls::ServerConfig>,
) {
    let conn = match rustls::ServerConnection::new(Arc::clone(&server_config)) {
        Ok(conn) => conn,
        Err(err) => {
            eprintln!("mqtt-broker: tls server connection failed: {err}");
            return;
        }
    };
    let mut tls = rustls::StreamOwned::new(conn, stream);
    while tls.conn.is_handshaking() {
        if let Err(err) = tls.conn.complete_io(&mut tls.sock) {
            eprintln!("mqtt-broker: tls handshake failed: {err}");
            return;
        }
    }
    eprintln!("mqtt-broker: tls handshake complete");

    let Some((first, body)) = read_packet(&mut tls).ok().flatten() else {
        return;
    };
    if first >> 4 != 1 {
        return;
    }
    let Some(connect) = parse_connect(&body) else {
        return;
    };

    let authorized = match (&expected_user, &expected_password) {
        (Some(user), Some(pass)) => {
            connect.username.as_deref() == Some(user.as_bytes())
                && connect.password.as_deref() == Some(pass.as_bytes())
        }
        _ => true,
    };
    if !authorized {
        let _ = write_packet(&mut tls, 0x20, &[0x00, 0x04]);
        return;
    }
    if write_packet(&mut tls, 0x20, &[0x00, 0x00]).is_err() {
        return;
    }
    eprintln!(
        "mqtt-broker: tls client connected as {}",
        connect.client_id_text()
    );

    loop {
        match read_packet(&mut tls) {
            Ok(Some((first, body))) => match first >> 4 {
                8 => tls_subscribe(&mut tls, &body, &shared),
                3 => tls_publish(&mut tls, first, &body, &shared),
                12 => {
                    let _ = write_packet(&mut tls, 0xD0, &[]);
                }
                14 => break,
                kind => eprintln!("mqtt-broker: tls client packet type {kind}"),
            },
            Ok(None) => {
                eprintln!("mqtt-broker: tls client closed");
                break;
            }
            Err(err) => {
                eprintln!("mqtt-broker: tls client read error: {err}");
                break;
            }
        }
    }
}

fn parse_subscribe(body: &[u8]) -> Option<(u16, Vec<String>, Vec<u8>)> {
    let mut pos = 0;
    let packet_id = take_u16(body, &mut pos)?;
    let mut filters = Vec::new();
    let mut granted = Vec::new();
    while pos < body.len() {
        let filter = take_bytes(body, &mut pos)?;
        let qos = body.get(pos).copied().unwrap_or(0).min(1);
        pos += 1;
        filters.push(String::from_utf8_lossy(filter).to_string());
        granted.push(qos);
    }
    Some((packet_id, filters, granted))
}

fn tls_subscribe<S: Read + Write>(stream: &mut S, body: &[u8], shared: &Arc<Mutex<Shared>>) {
    let Some((packet_id, filters, granted)) = parse_subscribe(body) else {
        return;
    };
    let retained: Vec<(String, Vec<u8>)> = shared
        .lock()
        .unwrap()
        .retained
        .iter()
        .filter(|(topic, _)| filters.iter().any(|filter| topic_matches(filter, topic)))
        .map(|(topic, payload)| (topic.clone(), payload.clone()))
        .collect();

    let mut suback = packet_id.to_be_bytes().to_vec();
    suback.extend(granted);
    if write_packet(stream, 0x90, &suback).is_err() {
        return;
    }
    for (topic, payload) in retained {
        let body = publish_body(&topic, &payload);
        let _ = write_packet(stream, 0x31, &body);
    }
}

fn tls_publish<S: Read + Write>(
    stream: &mut S,
    first: u8,
    body: &[u8],
    shared: &Arc<Mutex<Shared>>,
) {
    let qos = (first >> 1) & 0x03;
    let retain = first & 0x01 != 0;
    let mut pos = 0;
    let Some(topic) = take_bytes(body, &mut pos) else {
        return;
    };
    let topic = String::from_utf8_lossy(topic).to_string();
    let packet_id = if qos > 0 {
        take_u16(body, &mut pos)
    } else {
        None
    };
    let payload = body.get(pos..).unwrap_or_default();
    eprintln!("mqtt-broker: tls client publish topic={topic} retain={retain}");

    let mut shared = shared.lock().unwrap();
    if retain {
        if payload.is_empty() {
            shared.retained.remove(&topic);
        } else {
            shared.retained.insert(topic.clone(), payload.to_vec());
        }
    }
    if let Some(packet_id) = packet_id {
        let _ = write_packet(stream, 0x40, &packet_id.to_be_bytes());
    }
}

struct Connect {
    username: Option<Vec<u8>>,
    password: Option<Vec<u8>>,
    client_id: Option<Vec<u8>>,
}

impl Connect {
    fn client_id_text(&self) -> String {
        match &self.client_id {
            Some(id) => String::from_utf8_lossy(id).to_string(),
            None => "(none)".to_string(),
        }
    }
}

fn parse_connect(body: &[u8]) -> Option<Connect> {
    let mut pos = 0;
    take_bytes(body, &mut pos)?; // protocol name
    let _ = *body.get(pos)?; // protocol level
    pos += 1;
    let flags = *body.get(pos)?;
    pos += 1;
    take_u16(body, &mut pos)?; // keep alive
    let client_id = take_bytes(body, &mut pos).map(<[u8]>::to_vec);

    if flags & 0x04 != 0 {
        take_bytes(body, &mut pos)?; // will topic
        take_bytes(body, &mut pos)?; // will payload
    }
    let username = (flags & 0x80 != 0)
        .then(|| take_bytes(body, &mut pos).map(<[u8]>::to_vec))
        .flatten();
    let password = (flags & 0x40 != 0)
        .then(|| take_bytes(body, &mut pos).map(<[u8]>::to_vec))
        .flatten();
    Some(Connect {
        username,
        password,
        client_id,
    })
}

fn take_u16(buf: &[u8], pos: &mut usize) -> Option<u16> {
    let bytes = buf.get(*pos..*pos + 2)?;
    *pos += 2;
    Some(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn take_bytes<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let len = take_u16(buf, pos)? as usize;
    let bytes = buf.get(*pos..*pos + len)?;
    *pos += len;
    Some(bytes)
}

fn topic_matches(filter: &str, topic: &str) -> bool {
    let filter: Vec<&str> = filter.split('/').collect();
    let topic: Vec<&str> = topic.split('/').collect();
    let mut index = 0;
    while index < filter.len() {
        match filter[index] {
            "#" => return true,
            "+" => {
                if index >= topic.len() {
                    return false;
                }
            }
            literal => {
                if topic.get(index).copied() != Some(literal) {
                    return false;
                }
            }
        }
        index += 1;
    }
    index == topic.len()
}

fn publish_body(topic: &str, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(2 + topic.len() + payload.len());
    body.extend_from_slice(&(topic.len() as u16).to_be_bytes());
    body.extend_from_slice(topic.as_bytes());
    body.extend_from_slice(payload);
    body
}

fn read_packet<R: Read>(stream: &mut R) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut first = [0u8; 1];
    match stream.read(&mut first) {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(err) => return Err(err),
    }

    let mut length = 0usize;
    let mut multiplier = 1usize;
    loop {
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte)?;
        length += ((byte[0] & 0x7f) as usize) * multiplier;
        if byte[0] & 0x80 == 0 {
            break;
        }
        multiplier *= 128;
        if multiplier > 128 * 128 * 128 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "malformed remaining length",
            ));
        }
    }

    let mut body = vec![0u8; length];
    if length > 0 {
        stream.read_exact(&mut body)?;
    }
    Ok(Some((first[0], body)))
}

fn write_packet<W: Write>(stream: &mut W, first: u8, body: &[u8]) -> io::Result<()> {
    stream.write_all(&[first])?;
    let mut length = body.len();
    loop {
        let mut byte = (length % 128) as u8;
        length /= 128;
        if length > 0 {
            byte |= 0x80;
        }
        stream.write_all(&[byte])?;
        if length == 0 {
            break;
        }
    }
    stream.write_all(body)
}
