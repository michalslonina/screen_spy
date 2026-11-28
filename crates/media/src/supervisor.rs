//! Supervisor state machine derived from the phase-9 media gate prototype
//! (`prototype/arcly-media/src/lib.rs`).
//!
//! The gate proved this logic against arcly-stream 0.8.3; production keeps it
//! unchanged so the same tests pin the one-packager-per-live-stream guarantee.
//! The async driver lives in [`crate`]; the decision logic — which stream IDs
//! need an HLS packager and which must not get a second one — lives here so it
//! can be tested without an engine, sockets, or a runtime.

use std::collections::HashSet;

use arcly_stream::{AppName, StreamId, StreamKey};

/// Tracks which live streams currently have an HLS packager task.
///
/// The async driver polls the engine every 250 ms, reports the streams the
/// engine says are live and the packager tasks that have finished, and asks this
/// type which streams now need a packager spawned. It guarantees at most one
/// packager per live stream, and re-spawns after a publisher reconnects.
#[derive(Debug)]
pub struct Supervisor {
    app: AppName,
    running: HashSet<StreamId>,
}

impl Supervisor {
    /// Supervisor for streams in `app` (screen-spy uses `"live"`).
    pub fn new(app: impl Into<AppName>) -> Self {
        Self {
            app: app.into(),
            running: HashSet::new(),
        }
    }

    /// The application every discovered stream belongs to.
    pub fn app(&self) -> &AppName {
        &self.app
    }

    /// Build the engine key for a discovered stream ID.
    pub fn key_for(&self, stream_id: &StreamId) -> StreamKey {
        StreamKey::new(self.app.clone(), stream_id.clone())
    }

    /// Whether a packager is currently recorded as running for `stream_id`.
    pub fn is_running(&self, stream_id: &StreamId) -> bool {
        self.running.contains(stream_id)
    }

    /// Forget a stream without waiting for a task-end report.
    ///
    /// Used when the engine no longer has the stream by the time the driver
    /// tries to open its handle (a publish/end race inside one tick).
    pub fn mark_finished(&mut self, stream_id: &StreamId) {
        self.running.remove(stream_id);
    }

    /// Reconcile the engine's live set with the packager tasks that have ended.
    ///
    /// Returns the stream IDs that need a packager spawned *now*, in `live`
    /// order. `finished` is removed first, so a stream that ended and came back
    /// within one tick is treated as a reconnect and gets exactly one new
    /// packager. A stream already running is never returned again.
    pub fn reconcile(&mut self, live: &[StreamId], finished: &[StreamId]) -> Vec<StreamId> {
        for id in finished {
            self.running.remove(id);
        }
        let mut spawn = Vec::new();
        for id in live {
            if self.running.insert(id.clone()) {
                spawn.push(id.clone());
            }
        }
        spawn
    }
}

#[cfg(any(test, feature = "test-support"))]
mod tests {
    use super::*;

    fn id(s: &str) -> StreamId {
        StreamId::new(s)
    }

    #[cfg_attr(test, test)]
    fn key_uses_the_configured_app_and_discovered_id() {
        let sup = Supervisor::new("live");
        let key = sup.key_for(&id("cam"));
        assert_eq!(key, StreamKey::new("live", "cam"));
        assert_eq!(key.app.as_str(), "live");
        assert_eq!(key.stream_id.as_str(), "cam");
    }

    #[cfg_attr(test, test)]
    fn one_packager_per_live_stream() {
        let mut sup = Supervisor::new("live");
        assert_eq!(sup.reconcile(&[id("cam")], &[]), vec![id("cam")]);
        assert!(sup.is_running(&id("cam")));
        // Another poll of the same live set must not spawn a duplicate.
        assert!(sup.reconcile(&[id("cam")], &[]).is_empty());
        assert!(sup.reconcile(&[id("cam")], &[]).is_empty());
    }

    #[cfg_attr(test, test)]
    fn independent_streams_each_get_one_packager() {
        let mut sup = Supervisor::new("live");
        let spawn = sup.reconcile(&[id("cam"), id("cam2")], &[]);
        assert_eq!(spawn, vec![id("cam"), id("cam2")]);
        assert!(sup.reconcile(&[id("cam"), id("cam2")], &[]).is_empty());
    }

    #[cfg_attr(test, test)]
    fn restarts_after_publisher_reconnect() {
        let mut sup = Supervisor::new("live");
        assert_eq!(sup.reconcile(&[id("cam")], &[]), vec![id("cam")]);
        // Publisher leaves: the stream is no longer live and its task ends.
        assert!(sup.reconcile(&[], &[id("cam")]).is_empty());
        assert!(!sup.is_running(&id("cam")));
        // Publisher reconnects under the same id.
        assert_eq!(sup.reconcile(&[id("cam")], &[]), vec![id("cam")]);
    }

    #[cfg_attr(test, test)]
    fn same_tick_end_and_reappear_is_a_reconnect() {
        let mut sup = Supervisor::new("live");
        assert_eq!(sup.reconcile(&[id("cam")], &[]), vec![id("cam")]);
        // The old task finished *and* the id is live again in one poll.
        assert_eq!(
            sup.reconcile(&[id("cam")], &[id("cam")]),
            vec![id("cam")],
            "finished entry is cleared before the live scan, so one new packager spawns"
        );
        assert!(sup.reconcile(&[id("cam")], &[]).is_empty());
    }

    #[cfg_attr(test, test)]
    fn mark_finished_allows_respawn() {
        let mut sup = Supervisor::new("live");
        assert_eq!(sup.reconcile(&[id("cam")], &[]), vec![id("cam")]);
        sup.mark_finished(&id("cam"));
        assert_eq!(sup.reconcile(&[id("cam")], &[]), vec![id("cam")]);
    }

    #[cfg_attr(test, test)]
    fn finished_streams_without_live_do_not_spawn() {
        let mut sup = Supervisor::new("live");
        assert!(sup.reconcile(&[], &[id("gone")]).is_empty());
        assert!(!sup.is_running(&id("gone")));
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            (
                "key_uses_the_configured_app_and_discovered_id",
                key_uses_the_configured_app_and_discovered_id,
            ),
            ("one_packager_per_live_stream", one_packager_per_live_stream),
            (
                "independent_streams_each_get_one_packager",
                independent_streams_each_get_one_packager,
            ),
            (
                "restarts_after_publisher_reconnect",
                restarts_after_publisher_reconnect,
            ),
            (
                "same_tick_end_and_reappear_is_a_reconnect",
                same_tick_end_and_reappear_is_a_reconnect,
            ),
            ("mark_finished_allows_respawn", mark_finished_allows_respawn),
            (
                "finished_streams_without_live_do_not_spawn",
                finished_streams_without_live_do_not_spawn,
            ),
        ]
    }
}

#[cfg(feature = "test-support")]
pub(crate) use tests::cases;
