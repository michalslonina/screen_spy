//! Home Assistant MQTT discovery and command bridge.
//!
//! The bridge is deliberately split into pure pieces (discovery builders and
//! command parsing) plus a thin [`MqttSink`] abstraction. Production uses
//! `rumqttc`; tests use [`RecordingSink`], so no broker is needed to exercise
//! discovery, parsing, birth handling, or disconnect behaviour.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS, TlsConfiguration, Transport};
use screen_spy_proto::{
    AgentSummary, Command, UiEvent, DEFAULT_LIVE_AUDIO, DEFAULT_LIVE_FPS,
    DEFAULT_LIVE_JPEG_QUALITY, DEFAULT_LIVE_MAX_WIDTH, DEFAULT_MEDIA_AUDIO,
    DEFAULT_MEDIA_BITRATE_KBPS, DEFAULT_MEDIA_FPS, DEFAULT_MEDIA_MAX_WIDTH,
};
use serde_json::{json, Value};
use tokio::sync::{broadcast, Mutex as AsyncMutex};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::config::MqttConfig;
use crate::Hub;

const STATUS_INTERVAL_SECS: u64 = 30;
const MQTT_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const SNAPSHOT_COMMAND_WAIT: Duration = Duration::from_secs(5);
const SNAPSHOT_HARD_TIMEOUT: Duration = Duration::from_secs(8);
/// The bridge subscribes to `<base>/+/#`, which includes the camera snapshot
/// topic it publishes to itself, and MQTT 3.1.1 has no no-local option. A
/// full-screen JPEG easily exceeds `rumqttc`'s 10 KiB default inbound limit,
/// which would otherwise disconnect the bridge on the first still.
const MAX_INCOMING_PACKET_SIZE: usize = 16 * 1024 * 1024;
const MAX_OUTGOING_PACKET_SIZE: usize = 16 * 1024 * 1024;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// ------------------------------------------------------------------- transport

/// What the bridge cares about from the broker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incoming {
    Connected,
    Publish { topic: String, payload: Vec<u8> },
    Disconnected,
}

/// Minimal publish/subscribe surface. Implemented by `rumqttc` in production
/// and by [`RecordingSink`] in tests.
pub trait MqttSink: Send + Sync {
    fn publish<'a>(
        &'a self,
        topic: &'a str,
        payload: &'a [u8],
        retain: bool,
    ) -> BoxFuture<'a, Result<()>>;

    fn subscribe<'a>(&'a self, filter: &'a str) -> BoxFuture<'a, Result<()>>;

    fn next_event<'a>(&'a self) -> BoxFuture<'a, Option<Incoming>>;
}

/// `rumqttc`-backed sink. The event loop is behind an async mutex because
/// `poll()` needs `&mut self` while publishes only need the cloneable client.
pub struct RumqttSink {
    client: AsyncClient,
    eventloop: AsyncMutex<rumqttc::EventLoop>,
}

/// Build the `MqttOptions` for a connection, including the TLS transport when
/// `[mqtt].tls` is set. Split out so the transport can be built (and tested)
/// without opening a socket.
fn build_options(cfg: &MqttConfig) -> Result<MqttOptions> {
    cfg.validate()?;
    let mut options = MqttOptions::new(cfg.client_id.clone(), cfg.host.clone(), cfg.port);
    options.set_keep_alive(Duration::from_secs(30));
    options.set_max_packet_size(MAX_INCOMING_PACKET_SIZE, MAX_OUTGOING_PACKET_SIZE);
    if !cfg.username.is_empty() {
        options.set_credentials(cfg.username.clone(), cfg.password.clone());
    }
    if cfg.tls {
        let client_config = crate::tls::build_mqtt_client_config(cfg)?;
        options.set_transport(Transport::tls_with_config(TlsConfiguration::Rustls(
            client_config,
        )));
    }
    Ok(options)
}

impl RumqttSink {
    pub async fn connect(cfg: &MqttConfig) -> Result<Self> {
        let options = build_options(cfg)?;
        let (client, eventloop) = AsyncClient::new(options, 64);
        Ok(Self {
            client,
            eventloop: AsyncMutex::new(eventloop),
        })
    }
}

impl MqttSink for RumqttSink {
    fn publish<'a>(
        &'a self,
        topic: &'a str,
        payload: &'a [u8],
        retain: bool,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.client
                .publish(topic, QoS::AtMostOnce, retain, payload.to_vec())
                .await?;
            Ok(())
        })
    }

    fn subscribe<'a>(&'a self, filter: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.client
                .subscribe(filter.to_string(), QoS::AtLeastOnce)
                .await?;
            Ok(())
        })
    }

    fn next_event<'a>(&'a self) -> BoxFuture<'a, Option<Incoming>> {
        Box::pin(async move {
            let mut eventloop = self.eventloop.lock().await;
            loop {
                match eventloop.poll().await {
                    Ok(Event::Incoming(Packet::ConnAck(_))) => return Some(Incoming::Connected),
                    Ok(Event::Incoming(Packet::Publish(publish))) => {
                        return Some(Incoming::Publish {
                            topic: publish.topic,
                            payload: publish.payload.to_vec(),
                        })
                    }
                    Ok(_) => {}
                    Err(err) => {
                        warn!(error = %err, "mqtt event loop failed");
                        return Some(Incoming::Disconnected);
                    }
                }
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub topic: String,
    pub payload: Vec<u8>,
    pub retain: bool,
}

#[derive(Default)]
struct RecordingInner {
    published: Vec<Published>,
    subscriptions: Vec<String>,
    incoming: VecDeque<Incoming>,
}

/// Test sink: records everything and replays a scripted inbound queue.
#[derive(Default)]
pub struct RecordingSink {
    inner: Mutex<RecordingInner>,
}

impl RecordingSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_incoming(&self, event: Incoming) {
        self.inner.lock().unwrap().incoming.push_back(event);
    }

    pub fn published(&self) -> Vec<Published> {
        self.inner.lock().unwrap().published.clone()
    }

    pub fn subscriptions(&self) -> Vec<String> {
        self.inner.lock().unwrap().subscriptions.clone()
    }

    pub fn clear(&self) {
        self.inner.lock().unwrap().published.clear();
    }
}

impl MqttSink for RecordingSink {
    fn publish<'a>(
        &'a self,
        topic: &'a str,
        payload: &'a [u8],
        retain: bool,
    ) -> BoxFuture<'a, Result<()>> {
        self.inner.lock().unwrap().published.push(Published {
            topic: topic.to_string(),
            payload: payload.to_vec(),
            retain,
        });
        Box::pin(async { Ok(()) })
    }

    fn subscribe<'a>(&'a self, filter: &'a str) -> BoxFuture<'a, Result<()>> {
        self.inner
            .lock()
            .unwrap()
            .subscriptions
            .push(filter.to_string());
        Box::pin(async { Ok(()) })
    }

    fn next_event<'a>(&'a self) -> BoxFuture<'a, Option<Incoming>> {
        let event = self.inner.lock().unwrap().incoming.pop_front();
        Box::pin(async move {
            match event {
                Some(event) => Some(event),
                None => std::future::pending::<Option<Incoming>>().await,
            }
        })
    }
}

// --------------------------------------------------------------------- topics

fn trim_prefix(value: &str) -> &str {
    value.trim_end_matches('/')
}

pub fn agent_base(cfg: &MqttConfig, agent_id: &str) -> String {
    format!("{}/{}", trim_prefix(&cfg.base_topic), agent_id)
}

pub fn availability_topic(cfg: &MqttConfig, agent_id: &str) -> String {
    format!("{}/availability", agent_base(cfg, agent_id))
}

pub fn state_topic(cfg: &MqttConfig, agent_id: &str) -> String {
    format!("{}/state", agent_base(cfg, agent_id))
}

pub fn snapshot_topic(cfg: &MqttConfig, agent_id: &str) -> String {
    format!("{}/snapshot", agent_base(cfg, agent_id))
}

pub fn command_result_topic(cfg: &MqttConfig, agent_id: &str) -> String {
    format!("{}/command_result", agent_base(cfg, agent_id))
}

pub fn ha_status_topic(cfg: &MqttConfig) -> String {
    format!("{}/status", trim_prefix(&cfg.discovery_prefix))
}

pub fn subscription_filters(cfg: &MqttConfig) -> Vec<String> {
    vec![
        format!("{}/+/#", trim_prefix(&cfg.base_topic)),
        ha_status_topic(cfg),
    ]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Publication {
    pub topic: String,
    pub payload: Vec<u8>,
    pub retain: bool,
}

// ---------------------------------------------------------------- discovery

pub fn summary_display_name(agent: &AgentSummary) -> String {
    agent
        .display_name
        .as_ref()
        .filter(|name| !name.trim().is_empty())
        .cloned()
        .or_else(|| (!agent.hostname.trim().is_empty()).then(|| agent.hostname.clone()))
        .unwrap_or_else(|| agent.agent_id.clone())
}

pub fn availability_publication(cfg: &MqttConfig, agent_id: &str, online: bool) -> Publication {
    Publication {
        topic: availability_topic(cfg, agent_id),
        payload: if online {
            b"online".to_vec()
        } else {
            b"offline".to_vec()
        },
        retain: true,
    }
}

pub fn state_publication(cfg: &MqttConfig, agent: &AgentSummary) -> Publication {
    Publication {
        topic: state_topic(cfg, &agent.agent_id),
        payload: serde_json::to_vec(&agent.status).expect("AgentStatus serializes"),
        retain: true,
    }
}

pub fn snapshot_publication(cfg: &MqttConfig, agent_id: &str, jpeg: Vec<u8>) -> Publication {
    Publication {
        topic: snapshot_topic(cfg, agent_id),
        payload: jpeg,
        retain: false,
    }
}

/// Build every retained discovery document for one agent. No credentials or
/// private material are ever placed here.
pub fn discovery_publications(cfg: &MqttConfig, agent: &AgentSummary) -> Vec<Publication> {
    let base = agent_base(cfg, &agent.agent_id);
    let availability = availability_topic(cfg, &agent.agent_id);
    let state = state_topic(cfg, &agent.agent_id);
    let snapshot = snapshot_topic(cfg, &agent.agent_id);
    let device = json!({
        "identifiers": [format!("screen_spy_{}", agent.agent_id)],
        "name": format!("Screen Spy {}", summary_display_name(agent)),
        "manufacturer": "screen-spy",
        "model": "Screen Spy Agent",
        "sw_version": agent.version,
    });
    let origin = json!({
        "name": "screen-spy",
        "sw_version": screen_spy_proto::VERSION,
    });

    let entities: Vec<(&str, &str, Value)> = vec![
        (
            "binary_sensor",
            "online",
            json!({
                "name": "Online",
                "state_topic": availability,
                "payload_on": "online",
                "payload_off": "offline",
                "device_class": "connectivity",
            }),
        ),
        (
            "switch",
            "paused",
            json!({
                "name": "Paused",
                "state_topic": state,
                "value_template": "{{ 'ON' if value_json.paused else 'OFF' }}",
                "command_topic": format!("{base}/set/paused"),
                "payload_on": "ON",
                "payload_off": "OFF",
            }),
        ),
        (
            "number",
            "capture_fps",
            json!({
                "name": "Capture FPS",
                "state_topic": state,
                "value_template": "{{ value_json.capture_fps }}",
                "command_topic": format!("{base}/set/capture_fps"),
                "min": 0.2,
                "max": 5.0,
                "step": 0.1,
                "mode": "box",
                "unit_of_measurement": "fps",
            }),
        ),
        (
            "number",
            "crf",
            json!({
                "name": "CRF",
                "state_topic": state,
                "value_template": "{{ value_json.crf }}",
                "command_topic": format!("{base}/set/crf"),
                "min": 10,
                "max": 63,
                "step": 1,
                "mode": "box",
            }),
        ),
        (
            "number",
            "width",
            json!({
                "name": "Capture Width",
                "state_topic": state,
                "value_template": "{{ value_json.width }}",
                "command_topic": format!("{base}/set/width"),
                "min": 320,
                "max": 3840,
                "step": 2,
                "mode": "box",
                "unit_of_measurement": "px",
            }),
        ),
        (
            "sensor",
            "effective_fps",
            json!({
                "name": "Effective FPS",
                "state_topic": state,
                "value_template": "{{ value_json.effective_fps }}",
                "unit_of_measurement": "fps",
            }),
        ),
        (
            "sensor",
            "segments_total",
            json!({
                "name": "Segments",
                "state_topic": state,
                "value_template": "{{ value_json.segments_total }}",
                "state_class": "total_increasing",
            }),
        ),
        (
            "sensor",
            "storage_bytes",
            json!({
                "name": "Storage",
                "state_topic": state,
                "value_template": "{{ value_json.storage_bytes }}",
                "unit_of_measurement": "B",
                "state_class": "total_increasing",
            }),
        ),
        (
            "sensor",
            "current_segment",
            json!({
                "name": "Current Segment",
                "state_topic": state,
                "value_template": "{{ value_json.current_segment or 'none' }}",
            }),
        ),
        (
            "sensor",
            "last_error",
            json!({
                "name": "Last Error",
                "state_topic": state,
                "value_template": "{{ value_json.last_error or 'none' }}",
            }),
        ),
        (
            "button",
            "snapshot",
            json!({
                "name": "Snapshot",
                "command_topic": format!("{base}/snapshot"),
                "payload_press": "PRESS",
            }),
        ),
        (
            "button",
            "live_start",
            json!({
                "name": "Start Live",
                "command_topic": format!("{base}/live/start"),
                "payload_press": "PRESS",
            }),
        ),
        (
            "button",
            "live_stop",
            json!({
                "name": "Stop Live",
                "command_topic": format!("{base}/live/stop"),
                "payload_press": "PRESS",
            }),
        ),
        (
            "button",
            "media_start",
            json!({
                "name": "Start Media",
                "command_topic": format!("{base}/media/start"),
                "payload_press": "PRESS",
            }),
        ),
        (
            "button",
            "media_stop",
            json!({
                "name": "Stop Media",
                "command_topic": format!("{base}/media/stop"),
                "payload_press": "PRESS",
            }),
        ),
        (
            "binary_sensor",
            "media_active",
            json!({
                "name": "Media Active",
                "state_topic": state,
                "value_template": "{{ 'ON' if value_json.media is defined and value_json.media is not none and value_json.media.active else 'OFF' }}",
                "device_class": "running",
            }),
        ),
        (
            "sensor",
            "media_fps",
            json!({
                "name": "Media FPS",
                "state_topic": state,
                "value_template": "{{ value_json.media.fps if value_json.media is defined and value_json.media is not none else none }}",
                "unit_of_measurement": "fps",
            }),
        ),
        (
            "sensor",
            "media_bitrate_kbps",
            json!({
                "name": "Media Bitrate",
                "state_topic": state,
                "value_template": "{{ value_json.media.bitrate_kbps if value_json.media is defined and value_json.media is not none else none }}",
                "unit_of_measurement": "kbit/s",
            }),
        ),
        (
            "camera",
            "camera",
            json!({
                "name": "Camera",
                "topic": snapshot,
                "image_topic": snapshot,
                "availability_topic": availability,
            }),
        ),
    ];

    entities
        .into_iter()
        .map(|(component, object, mut body)| {
            let unique_id = format!("screen_spy_{}_{}", agent.agent_id, object);
            body["unique_id"] = json!(unique_id);
            body["availability_topic"] = json!(availability);
            body["device"] = device.clone();
            body["origin"] = origin.clone();
            body["qos"] = json!(0);
            let topic = format!(
                "{}/{}/{}/config",
                trim_prefix(&cfg.discovery_prefix),
                component,
                unique_id
            );
            Publication {
                topic,
                payload: serde_json::to_vec(&body).expect("discovery JSON serializes"),
                retain: true,
            }
        })
        .collect()
}

// ------------------------------------------------------------- command parsing

#[derive(Debug, Clone, PartialEq)]
pub enum ParsedCommand {
    Command {
        agent_id: String,
        command: Command,
    },
    /// Start the agent's RTMP publisher. The tokenized `publish_url` cannot be
    /// built from the payload alone, so the bridge mints it at dispatch time
    /// from [`Hub`] and its media plane.
    MediaStart {
        agent_id: String,
    },
    Invalid {
        agent_id: String,
        error: String,
    },
}

fn set_capture(
    fps: Option<f32>,
    crf: Option<u8>,
    width: Option<u32>,
    paused: Option<bool>,
) -> Command {
    Command::SetCapture {
        fps,
        crf,
        width,
        paused,
    }
}

/// Parse one inbound MQTT message. Returns `None` for topics the bridge
/// publishes itself (state, availability, command results) or that it does not
/// understand. Numeric inputs are parsed strictly; bad values become
/// [`ParsedCommand::Invalid`] rather than being silently coerced.
pub fn parse_command(base_topic: &str, topic: &str, payload: &[u8]) -> Option<ParsedCommand> {
    let prefix = format!("{}/", trim_prefix(base_topic));
    let rest = topic.strip_prefix(&prefix)?;
    let (agent_id, action) = rest.split_once('/')?;
    if agent_id.is_empty() || agent_id.contains('/') {
        return None;
    }
    let text = String::from_utf8_lossy(payload).trim().to_string();

    let command = |command: Command| {
        Some(ParsedCommand::Command {
            agent_id: agent_id.to_string(),
            command,
        })
    };
    let invalid = |message: String| {
        Some(ParsedCommand::Invalid {
            agent_id: agent_id.to_string(),
            error: message,
        })
    };

    match action {
        "set/paused" => match text.to_ascii_uppercase().as_str() {
            "ON" => command(set_capture(None, None, None, Some(true))),
            "OFF" => command(set_capture(None, None, None, Some(false))),
            other => invalid(format!("paused expects ON or OFF, got {other:?}")),
        },
        "set/capture_fps" => match text.parse::<f32>() {
            Ok(value) if value.is_finite() => command(set_capture(Some(value), None, None, None)),
            _ => invalid(format!("capture_fps expects a number, got {text:?}")),
        },
        "set/crf" => match text.parse::<u8>() {
            Ok(value) => command(set_capture(None, Some(value), None, None)),
            Err(_) => invalid(format!("crf expects a number 0-255, got {text:?}")),
        },
        "set/width" => match text.parse::<u32>() {
            Ok(value) => command(set_capture(None, None, Some(value), None)),
            Err(_) => invalid(format!("width expects a positive integer, got {text:?}")),
        },
        "set/retention_days" => match text.parse::<u32>() {
            Ok(value) => command(Command::SetRetention {
                days: Some(value),
                max_bytes: None,
            }),
            Err(_) => invalid(format!("retention_days expects an integer, got {text:?}")),
        },
        "set/retention_max_bytes" => match text.parse::<u64>() {
            Ok(value) => command(Command::SetRetention {
                days: None,
                max_bytes: Some(value),
            }),
            Err(_) => invalid(format!(
                "retention_max_bytes expects an integer, got {text:?}"
            )),
        },
        // The snapshot topic also carries JPEG stills published by this
        // bridge. Only a button press (or an empty payload) is a command;
        // binary image payloads must not loop back as requests.
        "snapshot" => {
            if text.is_empty() || text.eq_ignore_ascii_case("PRESS") {
                command(Command::Screenshot {
                    max_width: None,
                    quality: None,
                })
            } else {
                None
            }
        }
        "live/start" => command(Command::StartLive {
            fps: DEFAULT_LIVE_FPS,
            max_width: DEFAULT_LIVE_MAX_WIDTH,
            jpeg_quality: DEFAULT_LIVE_JPEG_QUALITY,
            audio: DEFAULT_LIVE_AUDIO,
        }),
        "live/stop" => command(Command::StopLive),
        "media/start" => {
            if text.is_empty() || text.eq_ignore_ascii_case("PRESS") {
                Some(ParsedCommand::MediaStart {
                    agent_id: agent_id.to_string(),
                })
            } else {
                invalid(format!("media/start expects PRESS, got {text:?}"))
            }
        }
        "media/stop" => {
            if text.is_empty() || text.eq_ignore_ascii_case("PRESS") {
                command(Command::StopMedia)
            } else {
                invalid(format!("media/stop expects PRESS, got {text:?}"))
            }
        }
        _ => None,
    }
}

// ---------------------------------------------------------------- bridge state

/// Pure reconciliation state: which agents we have announced and what to
/// publish when the roster changes.
pub struct Bridge {
    cfg: MqttConfig,
    known: BTreeMap<String, AgentSummary>,
}

impl Bridge {
    pub fn new(cfg: MqttConfig) -> Self {
        Self {
            cfg,
            known: BTreeMap::new(),
        }
    }

    /// Full discovery + availability + state, used on broker connect and HA
    /// birth.
    pub fn republish_all(&self, agents: &[AgentSummary]) -> Vec<Publication> {
        let mut out = Vec::new();
        for agent in agents {
            out.extend(discovery_publications(&self.cfg, agent));
            out.push(availability_publication(&self.cfg, &agent.agent_id, true));
            out.push(state_publication(&self.cfg, agent));
        }
        out
    }

    /// Reconcile against the hub's current roster: discover new, upgraded, or
    /// renamed agents, refresh state, and publish `offline` for agents that
    /// vanished.
    pub fn reconcile(&mut self, agents: &[AgentSummary]) -> Vec<Publication> {
        let mut out = Vec::new();
        for agent in agents {
            let changed_identity = self
                .known
                .get(&agent.agent_id)
                .map(|old| {
                    old.version != agent.version
                        || old.display_name != agent.display_name
                        || old.hostname != agent.hostname
                })
                .unwrap_or(true);
            if changed_identity {
                out.extend(discovery_publications(&self.cfg, agent));
                out.push(availability_publication(&self.cfg, &agent.agent_id, true));
            }
            out.push(state_publication(&self.cfg, agent));
        }
        for agent_id in self.known.keys() {
            if !agents.iter().any(|agent| &agent.agent_id == agent_id) {
                out.push(availability_publication(&self.cfg, agent_id, false));
            }
        }
        self.known = agents
            .iter()
            .map(|agent| (agent.agent_id.clone(), agent.clone()))
            .collect();
        out
    }

    pub fn state_publications(&self, agents: &[AgentSummary]) -> Vec<Publication> {
        agents
            .iter()
            .map(|agent| state_publication(&self.cfg, agent))
            .collect()
    }

    /// `offline` for every agent we announced, used on a clean server
    /// shutdown while the broker link is still up.
    pub fn offline_publications(&self) -> Vec<Publication> {
        self.known
            .keys()
            .map(|agent_id| availability_publication(&self.cfg, agent_id, false))
            .collect()
    }
}

// ---------------------------------------------------------------- live bridge

pub fn spawn(
    hub: Arc<Hub>,
    cfg: MqttConfig,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move { run(hub, cfg, cancel).await })
}

pub async fn run(hub: Arc<Hub>, cfg: MqttConfig, cancel: CancellationToken) {
    if !cfg.enabled {
        return;
    }
    info!(
        host = %cfg.host,
        port = cfg.port,
        discovery_prefix = %cfg.discovery_prefix,
        "mqtt bridge enabled"
    );
    let mut backoff = Duration::from_secs(1);
    loop {
        if cancel.is_cancelled() {
            return;
        }
        match connect_once(&hub, &cfg, &cancel).await {
            Ok(()) => backoff = Duration::from_secs(1),
            Err(err) => {
                if !cancel.is_cancelled() {
                    warn!(error = %err, "mqtt bridge disconnected; retrying");
                }
            }
        }
        if cancel.is_cancelled() {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = cancel.cancelled() => return,
        }
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
}

async fn connect_once(hub: &Arc<Hub>, cfg: &MqttConfig, cancel: &CancellationToken) -> Result<()> {
    let sink: Arc<dyn MqttSink> = Arc::new(RumqttSink::connect(cfg).await?);
    for filter in subscription_filters(cfg) {
        sink.subscribe(&filter).await?;
    }

    let connected = timeout(Duration::from_secs(15), async {
        loop {
            match sink.next_event().await {
                Some(Incoming::Connected) => break true,
                Some(Incoming::Disconnected) | None => break false,
                Some(Incoming::Publish { .. }) => {}
            }
        }
    })
    .await
    .unwrap_or(false);
    if !connected {
        bail!("broker did not confirm the connection");
    }

    let mut bridge = Bridge::new(cfg.clone());
    // Subscribe before snapshotting the roster so no connect/disconnect event
    // can slip through between the two.
    let mut ui_rx = hub.ui_tx.subscribe();
    let agents = hub.summaries();
    bridge.reconcile(&agents);
    publish_all(&sink, &bridge.republish_all(&agents)).await?;

    let mut tick = tokio::time::interval(Duration::from_secs(STATUS_INTERVAL_SECS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut snapshot_timer = (cfg.snapshot_interval_secs > 0).then(|| {
        let mut interval = tokio::time::interval(Duration::from_secs(cfg.snapshot_interval_secs));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval
    });

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = publish_all(&sink, &bridge.offline_publications()).await;
                info!("mqtt bridge stopping; published offline availability");
                return Ok(());
            }
            event = sink.next_event() => {
                match event {
                    Some(Incoming::Connected) => {
                        let agents = hub.summaries();
                        bridge.reconcile(&agents);
                        publish_all(&sink, &bridge.republish_all(&agents)).await?;
                    }
                    Some(Incoming::Publish { topic, payload }) => {
                        handle_incoming(hub, &sink, cfg, &mut bridge, &topic, &payload).await;
                    }
                    Some(Incoming::Disconnected) | None => bail!("connection lost"),
                }
            }
            changed = ui_rx.recv() => {
                match changed {
                    Ok(UiEvent::Agents { agents }) => {
                        let publications = bridge.reconcile(&agents);
                        publish_all(&sink, &publications).await?;
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let agents = hub.summaries();
                        let publications = bridge.reconcile(&agents);
                        publish_all(&sink, &publications).await?;
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
            _ = tick.tick() => {
                let agents = hub.summaries();
                let publications = bridge.state_publications(&agents);
                publish_all(&sink, &publications).await?;
                bridge.reconcile(&agents);
            }
            _ = async {
                match snapshot_timer.as_mut() {
                    Some(timer) => timer.tick().await,
                    None => std::future::pending::<tokio::time::Instant>().await,
                }
            } => {
                let agents = hub.summaries();
                let sink = sink.clone();
                let cfg = cfg.clone();
                let hub = hub.clone();
                // Off the main loop so a slow or failed still cannot stall
                // command handling or another agent's snapshot.
                tokio::spawn(async move {
                    capture_periodic_snapshots(hub, sink, cfg, agents).await;
                });
            }
        }
    }
}

async fn publish_all(sink: &Arc<dyn MqttSink>, publications: &[Publication]) -> Result<()> {
    for publication in publications {
        sink.publish(&publication.topic, &publication.payload, publication.retain)
            .await?;
    }
    Ok(())
}

/// A command as it may safely appear in `command_result`. `StartMedia`'s
/// `publish_url` carries a short-lived token; the whole value is replaced so
/// no part of the URL (and never `token=`) reaches the broker.
pub fn redacted_command(command: &Command) -> Value {
    let mut value = serde_json::to_value(command).unwrap_or(Value::Null);
    if matches!(command, Command::StartMedia { .. }) {
        value["publish_url"] = json!("[redacted]");
    }
    value
}

/// The MQTT bridge has no HTTP `Host` header to fall back on. When
/// `public_rtmp_url`/`public_rtmps_url` is unset and the matching bind is a
/// wildcard address, [`screen_spy_media::publish_url`] would return a loopback
/// URL the remote agent cannot reach, so refuse instead.
fn media_start_needs_public_rtmp(config: &screen_spy_media::MediaConfig) -> bool {
    // RTMPS is preferred when configured; otherwise the plaintext RTMP path.
    if config.rtmps_bind.is_some() {
        let has_public = config
            .public_rtmps_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_some();
        if has_public {
            return false;
        }
        return config
            .rtmps_bind
            .as_deref()
            .and_then(|bind| bind.parse::<std::net::SocketAddr>().ok())
            .map(|addr| addr.ip().is_unspecified())
            .unwrap_or(false);
    }
    let has_public = config
        .public_rtmp_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_some();
    if has_public {
        return false;
    }
    config
        .rtmp_bind
        .parse::<std::net::SocketAddr>()
        .map(|addr| addr.ip().is_unspecified())
        .unwrap_or(false)
}

/// Resolve a `media/start` MQTT request into a `StartMedia` command with the
/// same defaults as the REST endpoint. Errors are safe to publish: they never
/// contain a minted token.
fn media_start_command(hub: &Hub, agent_id: &str) -> Result<Command, String> {
    let config = hub
        .media_config()
        .ok_or_else(|| "live media plane is not enabled".to_string())?;
    if !config.enabled {
        return Err("live media plane is not enabled".to_string());
    }
    if media_start_needs_public_rtmp(config) {
        return Err(
            "media public_rtmp_url/public_rtmps_url is not configured; MQTT cannot infer a \
             reachable RTMP(S) host (set [media].public_rtmp_url or [media].public_rtmps_url, \
             or rtmp_bind/rtmps_bind to a concrete address)"
                .to_string(),
        );
    }
    let plane = hub
        .media()
        .ok_or_else(|| "live media plane is not enabled".to_string())?;
    let publish_url = plane
        .publish_url(&hub.token, agent_id, None, screen_spy_common::now_ms())
        .map_err(|err| format!("could not derive a media publish URL: {err}"))?;
    Ok(Command::StartMedia {
        publish_url,
        fps: DEFAULT_MEDIA_FPS,
        max_width: DEFAULT_MEDIA_MAX_WIDTH,
        bitrate_kbps: DEFAULT_MEDIA_BITRATE_KBPS,
        audio: DEFAULT_MEDIA_AUDIO,
    })
}

async fn handle_incoming(
    hub: &Arc<Hub>,
    sink: &Arc<dyn MqttSink>,
    cfg: &MqttConfig,
    bridge: &mut Bridge,
    topic: &str,
    payload: &[u8],
) {
    if topic == ha_status_topic(cfg) {
        if String::from_utf8_lossy(payload)
            .trim()
            .eq_ignore_ascii_case("online")
        {
            let agents = hub.summaries();
            bridge.reconcile(&agents);
            let _ = publish_all(sink, &bridge.republish_all(&agents)).await;
            info!("home assistant birth message received; republished discovery");
        }
        return;
    }

    match parse_command(&cfg.base_topic, topic, payload) {
        Some(ParsedCommand::Command { agent_id, command }) => {
            dispatch_command(hub, sink, cfg, &agent_id, command).await;
        }
        Some(ParsedCommand::MediaStart { agent_id }) => match media_start_command(hub, &agent_id) {
            Ok(command) => dispatch_command(hub, sink, cfg, &agent_id, command).await,
            Err(error) => publish_error_result(sink, cfg, &agent_id, error).await,
        },
        Some(ParsedCommand::Invalid { agent_id, error }) => {
            publish_error_result(sink, cfg, &agent_id, error).await;
        }
        None => {}
    }
}

async fn dispatch_command(
    hub: &Arc<Hub>,
    sink: &Arc<dyn MqttSink>,
    cfg: &MqttConfig,
    agent_id: &str,
    command: Command,
) {
    let outcome = hub
        .command(agent_id, command.clone(), MQTT_COMMAND_TIMEOUT)
        .await;
    let (result, state) = match outcome {
        Ok(data) => (
            json!({
                "ok": true,
                "agent_id": agent_id,
                "command": redacted_command(&command),
                "data": data,
            }),
            None,
        ),
        Err(error) => {
            // Record the failure so the state entity reflects it, but release
            // the map reference before broadcasting.
            let state = hub.agents.get(agent_id).map(|handle| {
                let mut guard = handle.status.lock().unwrap();
                guard.last_error = Some(error.clone());
                guard.clone()
            });
            if state.is_some() {
                hub.broadcast_agents();
            }
            (
                json!({
                    "ok": false,
                    "agent_id": agent_id,
                    "command": redacted_command(&command),
                    "error": error,
                }),
                state,
            )
        }
    };
    let topic = command_result_topic(cfg, agent_id);
    let payload = serde_json::to_vec(&result).unwrap_or_default();
    let _ = sink.publish(&topic, &payload, false).await;
    if let Some(status) = state {
        let payload = serde_json::to_vec(&status).unwrap_or_default();
        let _ = sink
            .publish(&state_topic(cfg, agent_id), &payload, true)
            .await;
    }
}

async fn publish_error_result(
    sink: &Arc<dyn MqttSink>,
    cfg: &MqttConfig,
    agent_id: &str,
    error: String,
) {
    let result = json!({"ok": false, "agent_id": agent_id, "error": error});
    let topic = command_result_topic(cfg, agent_id);
    let payload = serde_json::to_vec(&result).unwrap_or_default();
    let _ = sink.publish(&topic, &payload, false).await;
}

async fn capture_periodic_snapshots(
    hub: Arc<Hub>,
    sink: Arc<dyn MqttSink>,
    cfg: MqttConfig,
    agents: Vec<AgentSummary>,
) {
    for agent in agents {
        let command = Command::Screenshot {
            max_width: None,
            quality: None,
        };
        let outcome = timeout(
            SNAPSHOT_HARD_TIMEOUT,
            hub.command(&agent.agent_id, command, SNAPSHOT_COMMAND_WAIT),
        )
        .await;
        let Ok(Ok(Some(data))) = outcome else {
            continue;
        };
        let Some(encoded) = data.get("jpeg_base64").and_then(Value::as_str) else {
            continue;
        };
        let Ok(jpeg) = BASE64.decode(encoded) else {
            continue;
        };
        let publication = snapshot_publication(&cfg, &agent.agent_id, jpeg);
        let _ = sink
            .publish(&publication.topic, &publication.payload, publication.retain)
            .await;
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod tests {
    use super::*;
    use crate::hub::AgentHandle;
    use screen_spy_proto::AgentStatus;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;
    use tokio::sync::mpsc;

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime")
            .block_on(future)
    }

    fn agent(agent_id: &str, hostname: &str, display: Option<&str>) -> AgentSummary {
        AgentSummary {
            agent_id: agent_id.to_string(),
            hostname: hostname.to_string(),
            os: "linux".to_string(),
            version: "0.1.0".to_string(),
            online: true,
            status: AgentStatus {
                agent_id: agent_id.to_string(),
                hostname: hostname.to_string(),
                capture_fps: 1.0,
                ..Default::default()
            },
            display_name: display.map(str::to_string),
        }
    }

    fn find<'a>(pubs: &'a [Publication], component: &str, unique_id: &str) -> &'a Publication {
        let topic = format!("homeassistant/{component}/{unique_id}/config");
        pubs.iter()
            .find(|publication| publication.topic == topic)
            .unwrap_or_else(|| {
                panic!(
                    "missing {topic}; have {:?}",
                    pubs.iter().map(|p| &p.topic).collect::<Vec<_>>()
                )
            })
    }

    fn handle(agent_id: &str, hostname: &str, display: Option<&str>) -> AgentHandle {
        let (tx, _rx) = mpsc::channel(1);
        let (live_tx, _) = broadcast::channel(1);
        AgentHandle {
            id: agent_id.to_string(),
            conn_id: 1,
            hostname: hostname.to_string(),
            os: "linux".to_string(),
            version: "0.1.0".to_string(),
            display_name: display.map(str::to_string),
            capabilities: Default::default(),
            tx,
            pending: Mutex::new(HashMap::new()),
            live_tx,
            status: Mutex::new(AgentStatus::default()),
            connected_at: Instant::now(),
            last_seen: Mutex::new(Instant::now()),
            watchers: AtomicUsize::new(0),
            shutdown: CancellationToken::new(),
        }
    }

    #[cfg_attr(test, test)]
    fn discovery_covers_two_agents_without_secrets() {
        let cfg = MqttConfig {
            username: "mqtt-user".to_string(),
            password: "broker-password-must-not-leak".to_string(),
            ..MqttConfig::default()
        };
        let weronika = agent("weronika-t570", "weronika-t570", Some("Weronika"));
        let benjamin = agent("benjamin-x260", "benjamin-x260", Some("Benjamin"));

        let weronika_pubs = discovery_publications(&cfg, &weronika);
        let benjamin_pubs = discovery_publications(&cfg, &benjamin);
        assert_eq!(weronika_pubs.len(), 19);
        assert_eq!(benjamin_pubs.len(), 19);

        for pubs in [&weronika_pubs, &benjamin_pubs] {
            let mut unique = std::collections::HashSet::new();
            for publication in pubs {
                assert!(publication.retain, "discovery is always retained");
                let text = String::from_utf8_lossy(&publication.payload);
                assert!(!text.contains("broker-password-must-not-leak"));
                assert!(!text.contains("mqtt-user"));
                let value: Value = serde_json::from_slice(&publication.payload).unwrap();
                assert_eq!(value["origin"]["name"], "screen-spy");
                assert_eq!(value["origin"]["sw_version"], screen_spy_proto::VERSION);
                assert_eq!(value["qos"], 0);
                let unique_id = value["unique_id"].as_str().unwrap();
                assert!(
                    unique.insert(unique_id.to_string()),
                    "duplicate {unique_id}"
                );
            }
        }

        let wer_camera = find(&weronika_pubs, "camera", "screen_spy_weronika-t570_camera");
        let camera: Value = serde_json::from_slice(&wer_camera.payload).unwrap();
        assert_eq!(camera["device"]["name"], "Screen Spy Weronika");
        assert_eq!(
            camera["device"]["identifiers"][0],
            "screen_spy_weronika-t570"
        );
        assert_eq!(camera["device"]["manufacturer"], "screen-spy");
        assert_eq!(camera["device"]["model"], "Screen Spy Agent");
        assert_eq!(camera["image_topic"], "screen-spy/weronika-t570/snapshot");
        assert_eq!(camera["topic"], "screen-spy/weronika-t570/snapshot");
        assert_eq!(
            camera["availability_topic"],
            "screen-spy/weronika-t570/availability"
        );

        let ben_device = find(
            &benjamin_pubs,
            "binary_sensor",
            "screen_spy_benjamin-x260_online",
        );
        let value: Value = serde_json::from_slice(&ben_device.payload).unwrap();
        assert_eq!(value["device"]["name"], "Screen Spy Benjamin");
        assert_eq!(
            value["device"]["identifiers"][0],
            "screen_spy_benjamin-x260"
        );
        assert_eq!(
            value["state_topic"],
            "screen-spy/benjamin-x260/availability"
        );

        let paused = find(&benjamin_pubs, "switch", "screen_spy_benjamin-x260_paused");
        let value: Value = serde_json::from_slice(&paused.payload).unwrap();
        assert_eq!(
            value["command_topic"],
            "screen-spy/benjamin-x260/set/paused"
        );
        assert_eq!(value["state_topic"], "screen-spy/benjamin-x260/state");
        assert!(value["value_template"].as_str().unwrap().contains("paused"));

        // Media controls live on the same device and never carry a token or a
        // publish URL.
        let media_start = find(
            &weronika_pubs,
            "button",
            "screen_spy_weronika-t570_media_start",
        );
        let value: Value = serde_json::from_slice(&media_start.payload).unwrap();
        assert_eq!(
            value["command_topic"],
            "screen-spy/weronika-t570/media/start"
        );
        assert_eq!(value["payload_press"], "PRESS");
        assert_eq!(
            value["device"]["identifiers"][0],
            "screen_spy_weronika-t570"
        );

        let media_stop = find(
            &weronika_pubs,
            "button",
            "screen_spy_weronika-t570_media_stop",
        );
        let value: Value = serde_json::from_slice(&media_stop.payload).unwrap();
        assert_eq!(
            value["command_topic"],
            "screen-spy/weronika-t570/media/stop"
        );
        assert_eq!(value["payload_press"], "PRESS");

        let media_active = find(
            &weronika_pubs,
            "binary_sensor",
            "screen_spy_weronika-t570_media_active",
        );
        let value: Value = serde_json::from_slice(&media_active.payload).unwrap();
        assert_eq!(value["state_topic"], "screen-spy/weronika-t570/state");
        let template = value["value_template"].as_str().unwrap();
        assert!(template.contains("value_json.media"));
        assert!(template.contains("is not none"));
        assert!(template.contains("media.active"));
        for object in ["media_fps", "media_bitrate_kbps"] {
            let sensor = find(
                &weronika_pubs,
                "sensor",
                &format!("screen_spy_weronika-t570_{object}"),
            );
            let value: Value = serde_json::from_slice(&sensor.payload).unwrap();
            assert_eq!(value["state_topic"], "screen-spy/weronika-t570/state");
            assert!(value["value_template"]
                .as_str()
                .unwrap()
                .contains("value_json.media"));
        }
    }

    #[cfg_attr(test, test)]
    fn command_parsing_covers_topics_and_rejects_bad_input() {
        let base = "screen-spy";
        let agent_id = "weronika-t570";
        let parse = |suffix: &str, payload: &str| {
            parse_command(
                base,
                &format!("{base}/{agent_id}/{suffix}"),
                payload.as_bytes(),
            )
        };
        let expect = |suffix: &str, payload: &str, command: Command| {
            assert_eq!(
                parse(suffix, payload),
                Some(ParsedCommand::Command {
                    agent_id: agent_id.to_string(),
                    command
                })
            );
        };

        expect(
            "set/paused",
            "ON",
            set_capture(None, None, None, Some(true)),
        );
        expect(
            "set/paused",
            "off",
            set_capture(None, None, None, Some(false)),
        );
        expect(
            "set/capture_fps",
            "2.5",
            set_capture(Some(2.5), None, None, None),
        );
        expect("set/crf", "30", set_capture(None, Some(30), None, None));
        expect(
            "set/width",
            "1920",
            set_capture(None, None, Some(1920), None),
        );
        expect(
            "set/retention_days",
            "14",
            Command::SetRetention {
                days: Some(14),
                max_bytes: None,
            },
        );
        expect(
            "set/retention_max_bytes",
            "1073741824",
            Command::SetRetention {
                days: None,
                max_bytes: Some(1_073_741_824),
            },
        );
        expect(
            "snapshot",
            "PRESS",
            Command::Screenshot {
                max_width: None,
                quality: None,
            },
        );
        expect(
            "snapshot",
            "",
            Command::Screenshot {
                max_width: None,
                quality: None,
            },
        );
        expect(
            "live/start",
            "PRESS",
            Command::StartLive {
                fps: DEFAULT_LIVE_FPS,
                max_width: DEFAULT_LIVE_MAX_WIDTH,
                jpeg_quality: DEFAULT_LIVE_JPEG_QUALITY,
                audio: DEFAULT_LIVE_AUDIO,
            },
        );
        expect("live/stop", "PRESS", Command::StopLive);
        expect("media/stop", "PRESS", Command::StopMedia);
        expect("media/stop", "", Command::StopMedia);
        assert_eq!(
            parse("media/start", "PRESS"),
            Some(ParsedCommand::MediaStart {
                agent_id: agent_id.to_string()
            })
        );
        assert_eq!(
            parse("media/start", ""),
            Some(ParsedCommand::MediaStart {
                agent_id: agent_id.to_string()
            })
        );

        for (suffix, payload) in [
            ("set/paused", "MAYBE"),
            ("set/capture_fps", "NaN"),
            ("set/capture_fps", "fast"),
            ("set/crf", "abc"),
            ("set/crf", "999"),
            ("set/width", "-5"),
            ("set/retention_days", "x"),
            ("set/retention_max_bytes", "1.5"),
            ("media/start", "GARBAGE"),
            ("media/stop", "GARBAGE"),
        ] {
            match parse(suffix, payload) {
                Some(ParsedCommand::Invalid {
                    agent_id: id,
                    error,
                }) => {
                    assert_eq!(id, agent_id);
                    assert!(!error.is_empty());
                }
                other => panic!("{suffix}={payload:?} should be rejected, got {other:?}"),
            }
        }

        assert_eq!(parse("state", "{}"), None);
        assert_eq!(parse("availability", "online"), None);
        assert_eq!(parse("command_result", "{}"), None);
        assert_eq!(
            parse_command(base, &format!("{base}/other/unknown"), b"x"),
            None
        );
        // A JPEG published to the shared camera topic must not look like a
        // button press.
        assert_eq!(
            parse_command(
                base,
                &format!("{base}/{agent_id}/snapshot"),
                &[0xFF, 0xD8, 0xFF, 0xD9]
            ),
            None
        );
    }

    #[cfg_attr(test, test)]
    fn state_and_discovery_payloads_contain_no_master_token() {
        let cfg = MqttConfig::default();
        let mut summary = agent("cam", "cam", Some("Cam"));
        summary.status.media = Some(screen_spy_proto::MediaStatus {
            active: true,
            ..Default::default()
        });

        let secret = "master-token-must-not-leak";
        let state = state_publication(&cfg, &summary);
        let text = String::from_utf8_lossy(&state.payload);
        assert!(
            !text.contains(secret),
            "MQTT state payload leaked the master token"
        );
        assert!(
            !text.contains("token="),
            "MQTT state payload leaked a token"
        );
        assert!(
            !text.contains("rtsp://"),
            "MQTT state payload leaked an RTSP URL"
        );
        assert!(
            !text.contains("/media/hls/"),
            "MQTT state payload leaked an HLS URL"
        );

        for publication in discovery_publications(&cfg, &summary) {
            let text = String::from_utf8_lossy(&publication.payload);
            assert!(
                !text.contains(secret),
                "MQTT discovery payload leaked the master token"
            );
            assert!(
                !text.contains("token="),
                "MQTT discovery payload leaked a token"
            );
            assert!(!text.contains("rtsp://"));
            assert!(!text.contains("/media/hls/"));
            assert!(!text.contains("snapshot?token="));
        }
    }

    #[cfg_attr(test, test)]
    fn state_json_contains_template_fields() {
        let cfg = MqttConfig::default();
        let mut summary = agent("weronika-t570", "weronika-t570", Some("Weronika"));
        summary.status = AgentStatus {
            agent_id: "weronika-t570".to_string(),
            hostname: "weronika-t570".to_string(),
            paused: true,
            capture_fps: 1.0,
            effective_fps: 2.0,
            crf: 42,
            width: 1280,
            segments_total: 3,
            storage_bytes: 1234,
            current_segment: Some("20260101-000000.webm".to_string()),
            last_error: Some("boom".to_string()),
            ..Default::default()
        };
        let publication = state_publication(&cfg, &summary);
        assert!(publication.retain);
        assert_eq!(publication.topic, "screen-spy/weronika-t570/state");
        let value: Value = serde_json::from_slice(&publication.payload).unwrap();
        for key in [
            "paused",
            "capture_fps",
            "effective_fps",
            "crf",
            "width",
            "segments_total",
            "storage_bytes",
            "current_segment",
            "last_error",
        ] {
            assert!(value.get(key).is_some(), "state is missing {key}");
        }
        assert_eq!(value["paused"], true);
        assert_eq!(value["current_segment"], "20260101-000000.webm");
    }

    #[cfg_attr(test, test)]
    fn birth_message_triggers_republish() {
        block_on(async {
            let cfg = MqttConfig::default();
            let hub = Arc::new(Hub::new("test-token".to_string()));
            hub.agents.insert(
                "weronika-t570".to_string(),
                Arc::new(handle("weronika-t570", "weronika-t570", Some("Weronika"))),
            );
            let agents = hub.summaries();
            let mut bridge = Bridge::new(cfg.clone());
            bridge.reconcile(&agents);

            let recording = Arc::new(RecordingSink::new());
            let sink: Arc<dyn MqttSink> = recording.clone();

            handle_incoming(
                &hub,
                &sink,
                &cfg,
                &mut bridge,
                &ha_status_topic(&cfg),
                b"online",
            )
            .await;

            let published = recording.published();
            assert!(
                published
                    .iter()
                    .any(|p| p.topic
                        == "homeassistant/camera/screen_spy_weronika-t570_camera/config"),
                "birth should republish discovery"
            );
            assert!(
                published
                    .iter()
                    .any(|p| p.topic == "screen-spy/weronika-t570/availability"
                        && p.payload.as_slice() == b"online"
                        && p.retain),
                "birth should republish online availability"
            );
            assert!(
                published
                    .iter()
                    .any(|p| p.topic == "screen-spy/weronika-t570/state"),
                "birth should republish state"
            );

            // A birth payload other than online is ignored.
            recording.clear();
            handle_incoming(
                &hub,
                &sink,
                &cfg,
                &mut bridge,
                &ha_status_topic(&cfg),
                b"offline",
            )
            .await;
            assert!(recording.published().is_empty());
        });
    }

    #[cfg_attr(test, test)]
    fn disconnect_publishes_offline_availability() {
        let cfg = MqttConfig::default();
        let weronika = agent("weronika-t570", "weronika-t570", Some("Weronika"));
        let ben = agent("benjamin-x260", "benjamin-x260", Some("Benjamin"));
        let mut bridge = Bridge::new(cfg.clone());
        bridge.reconcile(&[weronika.clone(), ben.clone()]);

        let publications = bridge.reconcile(&[weronika]);
        let offline = publications
            .iter()
            .find(|p| p.topic == "screen-spy/benjamin-x260/availability")
            .expect("missing offline availability");
        assert_eq!(offline.payload.as_slice(), b"offline");
        assert!(offline.retain);

        let shutdown = bridge.offline_publications();
        assert!(shutdown
            .iter()
            .any(|p| p.topic == "screen-spy/weronika-t570/availability"
                && p.payload.as_slice() == b"offline"));
    }

    #[cfg_attr(test, test)]
    fn rename_republishes_discovery() {
        let cfg = MqttConfig::default();
        let mut bridge = Bridge::new(cfg.clone());
        bridge.reconcile(&[agent("weronika-t570", "weronika-t570", Some("Weronika"))]);

        let renamed = [agent(
            "weronika-t570",
            "weronika-t570",
            Some("Weronika T570"),
        )];
        let publications = bridge.reconcile(&renamed);
        let config = publications
            .iter()
            .find(|p| {
                p.topic == "homeassistant/binary_sensor/screen_spy_weronika-t570_online/config"
            })
            .expect("renaming an agent should republish discovery");
        let value: Value = serde_json::from_slice(&config.payload).unwrap();
        assert_eq!(value["device"]["name"], "Screen Spy Weronika T570");
    }

    fn last_command_result(recording: &RecordingSink) -> Value {
        let published = recording.published();
        let publication = published
            .iter()
            .rev()
            .find(|p| p.topic.ends_with("/command_result"))
            .expect("no command_result was published");
        serde_json::from_slice(&publication.payload).unwrap()
    }

    #[cfg_attr(test, test)]
    fn media_start_command_result_is_token_and_url_free() {
        let minted = "supersecret-minted-token";
        let command = Command::StartMedia {
            publish_url: format!("rtmp://spy.lan:1935/live/cam?token={minted}"),
            fps: DEFAULT_MEDIA_FPS,
            max_width: DEFAULT_MEDIA_MAX_WIDTH,
            bitrate_kbps: DEFAULT_MEDIA_BITRATE_KBPS,
            audio: DEFAULT_MEDIA_AUDIO,
        };
        let result = json!({
            "ok": true,
            "agent_id": "cam",
            "command": redacted_command(&command),
            "data": {"media": {"active": true}},
        });
        let text = result.to_string();
        assert!(
            !text.contains("token="),
            "command_result leaked token=: {text}"
        );
        assert!(
            !text.contains(minted),
            "command_result leaked the token: {text}"
        );
        assert!(
            !text.contains("rtmp://"),
            "command_result leaked the URL: {text}"
        );
        assert_eq!(result["command"]["publish_url"], "[redacted]");
        assert_eq!(result["command"]["action"], "start_media");
        assert_eq!(result["command"]["fps"], 10.0);
        assert_eq!(result["command"]["max_width"], 1280);
        assert_eq!(result["command"]["bitrate_kbps"], 2500);
        assert_eq!(result["command"]["audio"], true);

        // Commands without a URL pass through unchanged.
        assert_eq!(
            redacted_command(&Command::StopMedia)["action"],
            "stop_media"
        );
    }

    #[cfg_attr(test, test)]
    fn media_start_guard_reports_clear_errors_without_a_url() {
        block_on(async {
            let cfg = MqttConfig::default();
            let topic = "screen-spy/cam/media/start";

            // No media configuration at all.
            let hub = Arc::new(Hub::new("secret".into()));
            let recording = Arc::new(RecordingSink::new());
            let sink: Arc<dyn MqttSink> = recording.clone();
            let mut bridge = Bridge::new(cfg.clone());
            handle_incoming(&hub, &sink, &cfg, &mut bridge, topic, b"PRESS").await;
            let result = last_command_result(&recording);
            assert_eq!(result["ok"], false);
            assert!(result["error"].as_str().unwrap().contains("not enabled"));

            // Enabled, but the wildcard RTMP bind cannot be reached by a
            // remote agent and no public origin is set.
            let hub = Arc::new(Hub::new("secret".into()));
            assert!(hub.set_media_config(screen_spy_media::MediaConfig {
                enabled: true,
                rtmp_bind: "0.0.0.0:1935".into(),
                ..Default::default()
            }));
            let recording = Arc::new(RecordingSink::new());
            let sink: Arc<dyn MqttSink> = recording.clone();
            let mut bridge = Bridge::new(cfg.clone());
            handle_incoming(&hub, &sink, &cfg, &mut bridge, topic, b"PRESS").await;
            let result = last_command_result(&recording);
            assert_eq!(result["ok"], false);
            assert!(result["error"]
                .as_str()
                .unwrap()
                .contains("public_rtmp_url"));
            for publication in recording.published() {
                let text = String::from_utf8_lossy(&publication.payload);
                assert!(!text.contains("token="));
                assert!(!text.contains("rtmp://"));
            }

            // A configured public origin passes the guard; without a started
            // plane the bridge still refuses rather than minting a URL.
            let hub = Arc::new(Hub::new("secret".into()));
            assert!(hub.set_media_config(screen_spy_media::MediaConfig {
                enabled: true,
                rtmp_bind: "0.0.0.0:1935".into(),
                public_rtmp_url: Some("rtmp://spy.lan:1935".into()),
                ..Default::default()
            }));
            let recording = Arc::new(RecordingSink::new());
            let sink: Arc<dyn MqttSink> = recording.clone();
            let mut bridge = Bridge::new(cfg.clone());
            handle_incoming(&hub, &sink, &cfg, &mut bridge, topic, b"PRESS").await;
            let result = last_command_result(&recording);
            assert_eq!(result["ok"], false);
            assert!(result["error"].as_str().unwrap().contains("not enabled"));
        });
    }

    #[cfg_attr(test, test)]
    fn media_start_guard_flags_only_wildcard_binds() {
        let mut config = screen_spy_media::MediaConfig {
            enabled: true,
            rtmp_bind: "0.0.0.0:1935".into(),
            ..Default::default()
        };
        assert!(media_start_needs_public_rtmp(&config));
        config.public_rtmp_url = Some("rtmp://spy.lan:1935".into());
        assert!(!media_start_needs_public_rtmp(&config));
        config.public_rtmp_url = None;
        config.rtmp_bind = "192.168.0.10:1935".into();
        assert!(!media_start_needs_public_rtmp(&config));
        config.rtmp_bind = "not-an-address".into();
        assert!(!media_start_needs_public_rtmp(&config));
    }

    #[cfg_attr(test, test)]
    fn media_start_guard_flags_rtmps_wildcard_binds() {
        let mut config = screen_spy_media::MediaConfig {
            enabled: true,
            rtmp_bind: "0.0.0.0:1935".into(),
            rtmps_bind: Some("0.0.0.0:1936".into()),
            ..Default::default()
        };
        assert!(media_start_needs_public_rtmp(&config));
        config.public_rtmps_url = Some("rtmps://spy.lan:1936".into());
        assert!(!media_start_needs_public_rtmp(&config));
        config.public_rtmps_url = None;
        config.rtmps_bind = Some("192.168.0.10:1936".into());
        assert!(!media_start_needs_public_rtmp(&config));
        config.rtmps_bind = Some("not-an-address".into());
        assert!(!media_start_needs_public_rtmp(&config));
    }

    #[cfg(feature = "test-support")]
    #[cfg_attr(test, test)]
    fn mqtt_transport_builder_accepts_ca_signed_client_pair() {
        let dir = std::env::temp_dir().join(format!(
            "screen-spy-mqtt-tls-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let pki = crate::tls::test_support::generate(&dir, &["localhost"]).unwrap();
        let cfg = MqttConfig {
            tls: true,
            ca_file: Some(pki.ca_cert.clone()),
            client_cert: Some(pki.client_cert.clone()),
            client_key: Some(pki.client_key.clone()),
            ..MqttConfig::default()
        };
        let options =
            super::build_options(&cfg).expect("TLS transport builder should accept the pair");
        drop(options);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            (
                "discovery_covers_two_agents_without_secrets",
                discovery_covers_two_agents_without_secrets,
            ),
            ("rename_republishes_discovery", rename_republishes_discovery),
            (
                "command_parsing_covers_topics_and_rejects_bad_input",
                command_parsing_covers_topics_and_rejects_bad_input,
            ),
            (
                "state_json_contains_template_fields",
                state_json_contains_template_fields,
            ),
            (
                "state_and_discovery_payloads_contain_no_master_token",
                state_and_discovery_payloads_contain_no_master_token,
            ),
            (
                "birth_message_triggers_republish",
                birth_message_triggers_republish,
            ),
            (
                "disconnect_publishes_offline_availability",
                disconnect_publishes_offline_availability,
            ),
            (
                "media_start_command_result_is_token_and_url_free",
                media_start_command_result_is_token_and_url_free,
            ),
            (
                "media_start_guard_reports_clear_errors_without_a_url",
                media_start_guard_reports_clear_errors_without_a_url,
            ),
            (
                "media_start_guard_flags_only_wildcard_binds",
                media_start_guard_flags_only_wildcard_binds,
            ),
            (
                "media_start_guard_flags_rtmps_wildcard_binds",
                media_start_guard_flags_rtmps_wildcard_binds,
            ),
            (
                "mqtt_transport_builder_accepts_ca_signed_client_pair",
                mqtt_transport_builder_accepts_ca_signed_client_pair,
            ),
        ]
    }
}
