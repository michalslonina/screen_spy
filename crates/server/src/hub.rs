use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use screen_spy_proto::{
    AgentMsg, AgentStatus, AgentSummary, Capabilities, Command, ServerMsg, UiEvent,
    DEFAULT_LIVE_AUDIO, DEFAULT_LIVE_FPS, DEFAULT_LIVE_JPEG_QUALITY, DEFAULT_LIVE_MAX_WIDTH,
};
use subtle::ConstantTimeEq;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
pub const LIVE_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

pub enum TransferEvent {
    Chunk(Vec<u8>),
    End(Option<String>),
}

type PendingResponses =
    Mutex<HashMap<u64, oneshot::Sender<Result<Option<serde_json::Value>, String>>>>;

pub struct AgentHandle {
    pub id: String,
    pub conn_id: u64,
    pub hostname: String,
    pub os: String,
    pub version: String,
    /// Friendly name reported by the agent, if it sent one.
    pub display_name: Option<String>,
    pub capabilities: Capabilities,
    pub tx: mpsc::Sender<ServerMsg>,
    pub pending: PendingResponses,
    pub live_tx: broadcast::Sender<Vec<u8>>,
    pub status: Mutex<AgentStatus>,
    pub connected_at: Instant,
    pub last_seen: Mutex<Instant>,
    pub watchers: AtomicUsize,
    pub shutdown: CancellationToken,
}

impl AgentHandle {
    pub fn touch(&self) {
        *self.last_seen.lock().unwrap() = Instant::now();
    }

    pub fn summary(&self) -> AgentSummary {
        AgentSummary {
            agent_id: self.id.clone(),
            hostname: self.hostname.clone(),
            os: self.os.clone(),
            version: self.version.clone(),
            online: true,
            status: self.status.lock().unwrap().clone(),
            display_name: Some(self.resolved_display_name()),
        }
    }

    /// Explicit name, else the hostname, else the agent id. This keeps old
    /// agents (and old stored summaries) working.
    pub fn resolved_display_name(&self) -> String {
        if let Some(name) = self.display_name.as_ref().filter(|n| !n.trim().is_empty()) {
            return name.clone();
        }
        if !self.hostname.trim().is_empty() {
            return self.hostname.clone();
        }
        self.id.clone()
    }
}

pub struct Hub {
    pub token: String,
    pub agents: DashMap<String, Arc<AgentHandle>>,
    pub transfers: DashMap<u64, mpsc::UnboundedSender<TransferEvent>>,
    pub ui_tx: broadcast::Sender<UiEvent>,
    pub next_id: AtomicU64,
    pub started: Instant,
    /// Started live media plane, when `[media].enabled = true`.
    media: OnceLock<Arc<screen_spy_media::MediaPlane>>,
    /// Media configuration, recorded even when the plane is disabled so the
    /// media routes can distinguish "disabled" from "not started".
    media_config: OnceLock<screen_spy_media::MediaConfig>,
}

impl Hub {
    pub fn new(token: String) -> Self {
        let (ui_tx, _) = broadcast::channel(256);
        Self {
            token,
            agents: DashMap::new(),
            transfers: DashMap::new(),
            ui_tx,
            next_id: AtomicU64::new(1),
            started: Instant::now(),
            media: OnceLock::new(),
            media_config: OnceLock::new(),
        }
    }

    /// Attach the started media plane. Called once during server startup.
    pub fn set_media(&self, plane: Arc<screen_spy_media::MediaPlane>) -> bool {
        self.media.set(plane).is_ok()
    }

    /// The started media plane, or `None` when `[media]` is disabled.
    pub fn media(&self) -> Option<&Arc<screen_spy_media::MediaPlane>> {
        self.media.get()
    }

    /// Record the media configuration. Called once during startup, whether or
    /// not the plane is enabled.
    pub fn set_media_config(&self, config: screen_spy_media::MediaConfig) -> bool {
        self.media_config.set(config).is_ok()
    }

    /// The media configuration, if the server recorded one.
    pub fn media_config(&self) -> Option<&screen_spy_media::MediaConfig> {
        self.media_config.get()
    }

    pub fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn summaries(&self) -> Vec<AgentSummary> {
        let mut list: Vec<AgentSummary> = self
            .agents
            .iter()
            .map(|entry| entry.value().summary())
            .collect();
        list.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));
        list
    }

    pub fn broadcast_agents(&self) {
        let _ = self.ui_tx.send(UiEvent::Agents {
            agents: self.summaries(),
        });
    }

    pub async fn command(
        &self,
        agent_id: &str,
        command: Command,
        wait: Duration,
    ) -> Result<Option<serde_json::Value>, String> {
        let handle = self
            .agents
            .get(agent_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| format!("agent {agent_id} is offline"))?;
        let id = self.next_id();
        let (tx, rx) = oneshot::channel();
        handle.pending.lock().unwrap().insert(id, tx);
        if handle
            .tx
            .send(ServerMsg::Command { id, command })
            .await
            .is_err()
        {
            handle.pending.lock().unwrap().remove(&id);
            return Err(format!("agent {agent_id} connection lost"));
        }
        match timeout(wait, rx).await {
            Ok(Ok(Ok(data))) => Ok(data),
            Ok(Ok(Err(err))) => Err(err),
            Ok(Err(_)) => Err(format!("agent {agent_id} disconnected")),
            Err(_) => {
                handle.pending.lock().unwrap().remove(&id);
                Err(format!("agent {agent_id} did not respond in time"))
            }
        }
    }

    /// Subscribe a viewer and, for the first viewer, ask the agent to start a
    /// low-rate live stream.
    pub async fn watch(&self, agent_id: &str) -> Result<broadcast::Receiver<Vec<u8>>, String> {
        let handle = self
            .agents
            .get(agent_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| format!("agent {agent_id} is offline"))?;
        let rx = handle.live_tx.subscribe();
        let previous = handle.watchers.fetch_add(1, Ordering::SeqCst);
        if previous == 0 {
            let command = Command::StartLive {
                fps: DEFAULT_LIVE_FPS,
                max_width: DEFAULT_LIVE_MAX_WIDTH,
                jpeg_quality: DEFAULT_LIVE_JPEG_QUALITY,
                audio: DEFAULT_LIVE_AUDIO,
            };
            if let Err(err) = self.command(agent_id, command, LIVE_COMMAND_TIMEOUT).await {
                let now = handle.watchers.fetch_sub(1, Ordering::SeqCst);
                if now == 1 {
                    let _ = self
                        .command(agent_id, Command::StopLive, LIVE_COMMAND_TIMEOUT)
                        .await;
                }
                return Err(err);
            }
        }
        Ok(rx)
    }

    /// Release a viewer; the last one stops the agent's live stream.
    pub async fn unwatch(&self, agent_id: &str) {
        let Some(handle) = self
            .agents
            .get(agent_id)
            .map(|entry| Arc::clone(entry.value()))
        else {
            return;
        };
        let mut current = handle.watchers.load(Ordering::SeqCst);
        loop {
            if current == 0 {
                return;
            }
            match handle.watchers.compare_exchange(
                current,
                current - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    if current == 1 {
                        let _ = self
                            .command(agent_id, Command::StopLive, LIVE_COMMAND_TIMEOUT)
                            .await;
                    }
                    return;
                }
                Err(actual) => current = actual,
            }
        }
    }

    pub fn resolve_response(
        &self,
        handle: &AgentHandle,
        id: u64,
        ok: bool,
        error: Option<String>,
        data: Option<serde_json::Value>,
    ) {
        if let Some(sender) = handle.pending.lock().unwrap().remove(&id) {
            let outcome = if ok {
                Ok(data)
            } else {
                Err(error.unwrap_or_else(|| "agent reported an error".to_string()))
            };
            let _ = sender.send(outcome);
        }
    }

    pub fn handle_agent_message(&self, handle: &Arc<AgentHandle>, message: AgentMsg) {
        match message {
            AgentMsg::Response {
                id,
                ok,
                error,
                data,
            } => self.resolve_response(handle, id, ok, error, data),
            AgentMsg::Status { status } => {
                *handle.status.lock().unwrap() = status;
                self.broadcast_agents();
            }
            AgentMsg::Event {
                ts_ms,
                level,
                message,
            } => {
                let _ = self.ui_tx.send(UiEvent::AgentEvent {
                    agent_id: handle.id.clone(),
                    ts_ms,
                    level,
                    message,
                });
            }
            AgentMsg::Pong { .. } => {}
            AgentMsg::Hello { .. } => {}
        }
    }
}

pub fn token_matches(expected: &str, provided: Option<&str>) -> bool {
    let Some(provided) = provided else {
        return false;
    };
    if expected.is_empty() || expected.len() != provided.len() {
        return false;
    }
    expected.as_bytes().ct_eq(provided.as_bytes()).into()
}

pub fn token_from_headers_or_query(
    headers: &axum::http::HeaderMap,
    uri: &axum::http::Uri,
) -> Option<String> {
    if let Some(value) = headers.get(axum::http::header::AUTHORIZATION) {
        if let Ok(text) = value.to_str() {
            if let Some(token) = text.strip_prefix("Bearer ") {
                return Some(token.to_string());
            }
        }
    }
    query_param(uri.query(), "token")
}

pub fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    let query = query?;
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if k == key {
            return Some(v.to_string());
        }
    }
    None
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod tests {
    use super::*;

    #[cfg_attr(test, test)]
    fn tokens_compare_constant_time() {
        assert!(token_matches("abc", Some("abc")));
        assert!(!token_matches("abc", Some("abd")));
        assert!(!token_matches("abc", Some("ab")));
        assert!(!token_matches("", Some("")));
        assert!(!token_matches("abc", None));
    }

    #[cfg_attr(test, test)]
    fn query_parsing() {
        assert_eq!(
            query_param(Some("a=1&token=deadbeef"), "token"),
            Some("deadbeef".to_string())
        );
        assert_eq!(query_param(Some("a=1"), "token"), None);
        assert_eq!(query_param(None, "token"), None);
    }

    #[cfg_attr(test, test)]
    fn summaries_are_sorted() {
        let hub = Hub::new("t".into());
        assert!(hub.summaries().is_empty());
        assert_eq!(hub.next_id(), 1);
        assert_eq!(hub.next_id(), 2);
    }

    fn handle(agent_id: &str, hostname: &str, display_name: Option<&str>) -> AgentHandle {
        let (tx, _rx) = mpsc::channel(1);
        let (live_tx, _) = broadcast::channel(1);
        AgentHandle {
            id: agent_id.to_string(),
            conn_id: 1,
            hostname: hostname.to_string(),
            os: "test".to_string(),
            version: "0.0.0".to_string(),
            display_name: display_name.map(str::to_string),
            capabilities: Capabilities::default(),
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
    fn summary_display_name_falls_back_to_hostname_then_id() {
        let named = handle("kid-pc", "kid-pc", Some("Weronika")).summary();
        assert_eq!(named.display_name.as_deref(), Some("Weronika"));

        let old = handle("kid-pc", "kid-pc", None).summary();
        assert_eq!(old.display_name.as_deref(), Some("kid-pc"));

        let nameless = handle("kid-pc", "   ", None).summary();
        assert_eq!(nameless.display_name.as_deref(), Some("kid-pc"));
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            ("tokens_compare_constant_time", tokens_compare_constant_time),
            ("query_parsing", query_parsing),
            ("summaries_are_sorted", summaries_are_sorted),
            (
                "summary_display_name_falls_back_to_hostname_then_id",
                summary_display_name_falls_back_to_hostname_then_id,
            ),
        ]
    }
}
