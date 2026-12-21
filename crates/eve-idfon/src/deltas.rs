//! Agent-output delta routing (F11).
//!
//! The Eve channel forwards `message.appended` deltas over the bridge to
//! `IpcFrame::StreamAppend`. A live voice backend (the cascade) wants those
//! deltas so TTS starts at the first clause instead of waiting for the whole
//! reply. This registry lets a backend subscribe per call: the generic holder
//! routes a delta to the sink registered for its peer's call, when the turn
//! it answers belongs to that call, or drops it as before.

use std::{collections::HashMap, sync::Mutex, sync::OnceLock};

use tokio::sync::mpsc::UnboundedSender;

/// One agent-output delta: `(turn_id, step_index, sequence, text)`.
pub type Delta = (String, u64, u64, String);

type Sink = UnboundedSender<Delta>;

/// The peer's current call: its id and its delta sink.
struct Registered {
    call_id: String,
    sink: Sink,
}

// carried-state: scope=call, ends=handle_call (idfon-voice-agent) calls unregister when the call's backend loop ends; a newer call from the same peer replaces its entry, and route checks the call id
static SINKS: OnceLock<Mutex<HashMap<String, Registered>>> = OnceLock::new();

fn sinks() -> &'static Mutex<HashMap<String, Registered>> {
    SINKS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Register the sink for a peer's call `call_id` (one call per peer; a newer
/// call from the same peer replaces it).
pub fn register(peer_id: &str, call_id: &str, sink: Sink) {
    if let Ok(mut sinks) = sinks().lock() {
        sinks.insert(
            peer_id.to_string(),
            Registered {
                call_id: call_id.to_string(),
                sink,
            },
        );
    }
}

/// Drop a peer's sink when it is still `sink`: a call that a newer call from
/// the same peer replaced must not remove the newer call's sink on its way
/// out. The receiver going away is also enough for `route` to fail; this is
/// just cleanup.
pub fn unregister(peer_id: &str, sink: &Sink) {
    if let Ok(mut sinks) = sinks().lock() {
        if sinks
            .get(peer_id)
            .is_some_and(|current| current.sink.same_channel(sink))
        {
            sinks.remove(peer_id);
        }
    }
}

/// Route one delta to the peer's call `call_id`. Returns false when nobody is
/// listening (no active call, the call's receiver dropped), or when `call_id`
/// names a call that is no longer the peer's current one: a reply still
/// streaming from a hung-up call must not reach the next call's TTS. A delta
/// without a call id (an extension that sends no reply key) goes to the
/// current call.
pub fn route(peer_id: &str, call_id: Option<&str>, delta: Delta) -> bool {
    let sink = sinks().lock().ok().and_then(|sinks| {
        sinks
            .get(peer_id)
            .filter(|current| call_id.is_none_or(|call_id| call_id == current.call_id))
            .map(|current| current.sink.clone())
    });
    sink.map(|sink| sink.send(delta).is_ok()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_only_for_registered_peers() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        register("peer-a", "call-a", tx);
        assert!(route("peer-a", Some("call-a"), ("t".into(), 0, 0, "hi".into())));
        assert_eq!(rx.try_recv().unwrap().3, "hi");
        assert!(!route("peer-b", Some("call-a"), ("t".into(), 0, 1, "yo".into())));
        unregister("peer-a", &tokio::sync::mpsc::unbounded_channel().0);
        assert!(
            route("peer-a", Some("call-a"), ("t".into(), 0, 2, "kept".into())),
            "another sink's unregister keeps it"
        );
        assert_eq!(rx.try_recv().unwrap().3, "kept");
    }

    #[test]
    fn a_replaced_call_leaves_the_newer_sink() {
        let (old, _old_rx) = tokio::sync::mpsc::unbounded_channel();
        let (new, mut new_rx) = tokio::sync::mpsc::unbounded_channel();
        register("peer-r", "call-1", old.clone());
        register("peer-r", "call-2", new.clone());
        unregister("peer-r", &old);
        assert!(route("peer-r", Some("call-2"), ("t".into(), 0, 0, "hi".into())));
        assert_eq!(new_rx.try_recv().unwrap().3, "hi");
        unregister("peer-r", &new);
        assert!(!route("peer-r", Some("call-2"), ("t".into(), 0, 1, "gone".into())));
    }

    #[test]
    fn a_hung_up_calls_reply_never_streams_into_the_next_call() {
        let (first, mut first_rx) = tokio::sync::mpsc::unbounded_channel();
        let (second, mut second_rx) = tokio::sync::mpsc::unbounded_channel();
        register("peer-n", "call-1", first.clone());
        // The caller hangs up and calls again while call 1's reply still streams.
        unregister("peer-n", &first);
        register("peer-n", "call-2", second.clone());
        assert!(!route("peer-n", Some("call-1"), ("t1".into(), 0, 5, "late".into())));
        assert!(first_rx.try_recv().is_err() && second_rx.try_recv().is_err());
        // Call 2's own turns, and a delta with no call id, reach call 2.
        assert!(route("peer-n", Some("call-2"), ("t2".into(), 0, 0, "mine".into())));
        assert!(route("peer-n", None, ("t2".into(), 0, 1, "legacy".into())));
        assert_eq!(second_rx.try_recv().unwrap().3, "mine");
        assert_eq!(second_rx.try_recv().unwrap().3, "legacy");
        // A re-published call keeps its id: the newer loop takes its deltas.
        let (again, mut again_rx) = tokio::sync::mpsc::unbounded_channel();
        register("peer-n", "call-2", again.clone());
        assert!(route("peer-n", Some("call-2"), ("t2".into(), 0, 2, "goes on".into())));
        assert_eq!(again_rx.try_recv().unwrap().3, "goes on");
        unregister("peer-n", &again);
    }
}
