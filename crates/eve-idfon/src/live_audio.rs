//! Appended call audio: agent-produced PCM for the active call's return leg.
//!
//! A voice agent that terminates a live call in TypeScript produces speech in
//! the agent process; it posts the PCM to the bridge, which forwards it here.
//! The call's backend registers a sink per peer and publishes what arrives.
//! This is the *outbound* (agent → caller) half; caller audio reaches the agent
//! through the turn/blob path.

use std::{collections::HashMap, sync::Mutex, sync::OnceLock};

use tokio::sync::mpsc::UnboundedSender;

type Sink = UnboundedSender<Vec<i16>>;

/// The peer's current call: its id and its return-leg sink.
struct Registered {
    call_id: String,
    sink: Sink,
}

// carried-state: scope=call, ends=unregister when the call's backend loop ends (a newer call replaces it)
static SINKS: OnceLock<Mutex<HashMap<String, Registered>>> = OnceLock::new();

fn sinks() -> &'static Mutex<HashMap<String, Registered>> {
    SINKS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Register the return-leg sink for a peer's call `call_id` (one call per
/// peer; a newer call replaces it).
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

/// Drop a peer's sink when it is still `sink` (a replaced call must not remove
/// the newer call's sink).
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

/// The call id the peer's return leg is registered for, if any.
pub fn current_call(peer_id: &str) -> Option<String> {
    sinks().lock().ok()?.get(peer_id).map(|current| current.call_id.clone())
}

/// Push one chunk of agent PCM to the peer's return leg. Returns false when no
/// call is listening, or when `call_id` names a call that is no longer the
/// peer's current one: speech still in flight from a hung-up call must not
/// play into the next. A chunk without a call id (an older engine) goes to
/// the current call.
pub fn append(peer_id: &str, call_id: Option<&str>, samples: Vec<i16>) -> bool {
    let sink = sinks().lock().ok().and_then(|sinks| {
        sinks
            .get(peer_id)
            .filter(|current| call_id.is_none_or(|call_id| call_id == current.call_id))
            .map(|current| current.sink.clone())
    });
    sink.map(|sink| sink.send(samples).is_ok()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_only_for_registered_peers() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        register("peer-a", "call-a", tx.clone());
        assert!(append("peer-a", None, vec![1, 2, 3]));
        assert_eq!(rx.try_recv().unwrap(), vec![1, 2, 3]);
        assert!(!append("peer-b", None, vec![4]));
        unregister("peer-a", &tx);
        assert!(!append("peer-a", None, vec![5]));
    }

    #[test]
    fn a_replaced_call_leaves_the_newer_sink() {
        let (old, _old_rx) = tokio::sync::mpsc::unbounded_channel();
        let (new, mut new_rx) = tokio::sync::mpsc::unbounded_channel();
        register("peer-r", "call-1", old.clone());
        register("peer-r", "call-2", new.clone());
        unregister("peer-r", &old);
        assert!(append("peer-r", None, vec![7]));
        assert_eq!(new_rx.try_recv().unwrap(), vec![7]);
    }

    #[test]
    fn audio_for_an_ended_call_never_plays_into_the_next() {
        let (first, mut first_rx) = tokio::sync::mpsc::unbounded_channel();
        let (second, mut second_rx) = tokio::sync::mpsc::unbounded_channel();
        register("peer-c", "call-1", first.clone());
        assert!(append("peer-c", Some("call-1"), vec![1]));
        assert_eq!(first_rx.try_recv().unwrap(), vec![1]);
        // The caller hangs up and calls again: call 1's late speech is dropped.
        unregister("peer-c", &first);
        register("peer-c", "call-2", second.clone());
        assert!(!append("peer-c", Some("call-1"), vec![2]));
        assert!(second_rx.try_recv().is_err());
        assert!(append("peer-c", Some("call-2"), vec![3]));
        assert_eq!(second_rx.try_recv().unwrap(), vec![3]);
    }
}
