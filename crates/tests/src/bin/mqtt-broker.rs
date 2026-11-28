//! Minimal MQTT 3.1.1 broker for the `scripts/ha-mqtt-e2e.sh` gate.
//!
//! Test-only: it implements exactly what the gate needs and nothing else —
//! CONNECT/CONNACK (with an optional username/password check), SUBSCRIBE/
//! SUBACK with `+`/`#` wildcards, PUBLISH QoS 0/1 with retained messages,
//! PINGREQ/PINGRESP, and DISCONNECT. No TLS, no sessions, no persistence.
//!
//! Usage: `mqtt-broker <addr> [username password]`

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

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

fn main() {
    let mut args = std::env::args().skip(1);
    let addr = args.next().unwrap_or_else(|| "127.0.0.1:1883".to_string());
    let username = args.next();
    let password = args.next();

    let listener = TcpListener::bind(&addr).unwrap_or_else(|err| {
        eprintln!("mqtt-broker: cannot bind {addr}: {err}");
        std::process::exit(2);
    });
    eprintln!(
        "mqtt-broker listening on {} (auth: {})",
        listener
            .local_addr()
            .map(|addr| addr.to_string())
            .unwrap_or(addr),
        if username.is_some() {
            "required"
        } else {
            "none"
        }
    );

    let shared = Arc::new(Mutex::new(Shared::default()));
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let shared = Arc::clone(&shared);
        let username = username.clone();
        let password = password.clone();
        thread::spawn(move || handle_client(stream, shared, username, password));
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

struct Connect {
    username: Option<Vec<u8>>,
    password: Option<Vec<u8>>,
}

fn parse_connect(body: &[u8]) -> Option<Connect> {
    let mut pos = 0;
    take_bytes(body, &mut pos)?; // protocol name
    let _ = *body.get(pos)?; // protocol level
    pos += 1;
    let flags = *body.get(pos)?;
    pos += 1;
    take_u16(body, &mut pos)?; // keep alive
    take_bytes(body, &mut pos)?; // client id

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
    Some(Connect { username, password })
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

fn read_packet(stream: &mut TcpStream) -> io::Result<Option<(u8, Vec<u8>)>> {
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
