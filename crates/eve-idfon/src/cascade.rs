//! Client-cascade speech units (the reply-delta half of the streaming pair).
//!
//! The Eve channel forwards `message.appended` deltas over the bridge to
//! `IpcFrame::StreamAppend`; a live voice backend consumes them (`deltas::route`).
//! In the client cascade the CALLING APP owns the mouth, so the deltas must
//! reach it as `IDFON-CALL/1` transcript snapshots — the cumulative `partial`
//! of `docs/voice-agent-loop-contract.md` §2, `final: false`, upserted by the
//! app under `turn_id` (its `HybridVoice.streamPartial` seam speaks chunks as
//! they close). The final reply message keeps display + correlation + the
//! barge trim; `played_s` is the app's own accounting here (it owns TTS).
//!
//! Snapshots are throttled (text-so-far, not append-only), so a turn produces
//! a handful of messages rather than one per delta.
//!
//! A snapshot goes where its turn's reply goes: the holder passes the route
//! of the turn's own reply target (its endpoint and conversation). It used to
//! be the peer's latest inbound route, remembered per peer, so a 1:1 reply
//! streamed into a group the peer had written to since.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use idfon_core::transport::MessageTransport;
use idfon_core::IdentityKey;
use idfon_core::{sign_message_with_ticket, CapabilityTicket};
use idfon_protocol::{encode_call_transcript, CallTranscript, MessageContent};
use idfon_voice::stream::EnvelopeStripper;
use iroh::EndpointAddr;

use crate::{next_message_id, ticket_for_target};

/// Where a turn's units go: its reply target's endpoint + conversation.
#[derive(Debug, Clone, PartialEq)]
pub struct PeerRoute {
    pub endpoint_id: String,
    pub conversation: Option<String>,
}

/// Minimum spacing between snapshots for one peer.
const MIN_INTERVAL: Duration = Duration::from_millis(250);
/// A peer's emitter is dropped this long after its last delta, once another
/// peer needs one: a public agent hears from people who never come back.
const IDLE: Duration = Duration::from_secs(60 * 60);

#[derive(Default)]
struct Emitter {
    seen: HashSet<(String, u64, u64)>,
    stripper: EnvelopeStripper,
    text: String,
    emitted_len: usize,
    turn: String,
    last_emit: Option<Instant>,
    /// When its last delta came.
    fed: Option<Instant>,
    /// The turn's last snapshot did not arrive: no more of them. Each takes
    /// half a minute to give up on, and the agent waits for each, so a long
    /// answer to a phone that fell asleep held its turn for an hour.
    unreachable: bool,
}

// carried-state: scope=session, ends=the next turn id for the peer resets its emitter; another peer's first drops it after IDLE
static EMITTERS: OnceLock<Mutex<HashMap<String, Emitter>>> = OnceLock::new();

/// Feed one delta; returns the cumulative snapshot to send with the delta
/// coordinate that closes it (its idempotency key), or `None` when throttled,
/// duplicated, or empty. A provider retry of the same `(turn, step, sequence)`
/// never snapshots twice.
fn push_at(
    peer_id: &str,
    turn_id: &str,
    step_index: u64,
    sequence: u64,
    text: &str,
    now: Instant,
) -> Option<(String, (String, u64, u64))> {
    let emitters = EMITTERS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = emitters.lock().ok()?;
    if !guard.contains_key(peer_id) {
        guard.retain(|_, emitter| emitter.fed.is_some_and(|at| now.saturating_duration_since(at) < IDLE));
    }
    let emitter = guard.entry(peer_id.to_string()).or_default();
    emitter.fed = Some(now);
    if emitter.turn != turn_id {
        emitter.turn = turn_id.to_string();
        emitter.seen.clear();
        emitter.stripper = EnvelopeStripper::default();
        emitter.text.clear();
        emitter.emitted_len = 0;
        emitter.last_emit = None;
        emitter.unreachable = false;
    }
    if !emitter.seen.insert((turn_id.to_string(), step_index, sequence)) {
        return None;
    }
    emitter.text.push_str(&emitter.stripper.push(text));
    let due = emitter
        .last_emit
        .is_none_or(|at| now.duration_since(at) >= MIN_INTERVAL);
    if !due || emitter.unreachable || emitter.text.len() == emitter.emitted_len {
        return None;
    }
    emitter.last_emit = Some(now);
    emitter.emitted_len = emitter.text.len();
    Some((emitter.text.clone(), (turn_id.to_string(), step_index, sequence)))
}

/// No more snapshots of `turn_id` to `peer_id` (see [`Emitter::unreachable`]).
fn stop(peer_id: &str, turn_id: &str) {
    let mut emitters = EMITTERS.get().and_then(|emitters| emitters.lock().ok());
    if let Some(emitter) = emitters.as_mut().and_then(|emitters| emitters.get_mut(peer_id)) {
        emitter.unreachable |= emitter.turn == turn_id;
    }
}

/// Feed one delta and send the snapshot, when due, to `route` (the turn's own
/// reply target). Fail-open: a send failure costs the turn's later snapshots,
/// never the turn (the final reply message is still sent).
#[allow(
    clippy::too_many_arguments,
    reason = "the IpcFrame::StreamAppend fields plus the holder context"
)]
pub async fn push_and_send(
    key: &IdentityKey,
    transport: &dyn MessageTransport,
    reply_ticket: Option<&CapabilityTicket>,
    peer: &str,
    route: &PeerRoute,
    turn_id: &str,
    step_index: u64,
    sequence: u64,
    text: &str,
) {
    let Some((snapshot, (turn, step, seq))) = push_at(peer, turn_id, step_index, sequence, text, Instant::now()) else {
        return;
    };
    if let Err(error) = send_snapshot(key, transport, reply_ticket, peer, route, &turn, step, seq, &snapshot).await {
        tracing::warn!(
            target: "idfon.holder",
            peer_id = %peer,
            turn_id = %turn,
            error = %error,
            "cascade unit send failed"
        );
        stop(peer, &turn);
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_snapshot(
    key: &IdentityKey,
    transport: &dyn MessageTransport,
    reply_ticket: Option<&CapabilityTicket>,
    peer: &str,
    route: &PeerRoute,
    turn_id: &str,
    step_index: u64,
    sequence: u64,
    snapshot: &str,
) -> Result<()> {
    let unit = CallTranscript::agent(turn_id, turn_id, snapshot, false);
    let text = encode_call_transcript(&unit)?;
    let endpoint_id = route
        .endpoint_id
        .parse()
        .map_err(|error| anyhow::anyhow!("invalid target endpoint ID: {error}"))?;
    let target_addr = EndpointAddr::new(endpoint_id);
    let ticket = ticket_for_target(peer, reply_ticket.cloned());
    let envelope = sign_message_with_ticket(
        key,
        key.peer_id(),
        next_message_id("eve_unit_"),
        MessageContent::Text { text },
        format!("eve-unit-{turn_id}-{step_index}-{sequence}"),
        route.conversation.clone(),
        ticket,
    )?;
    transport.send(&target_addr, &envelope).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(peer: &str, turn: &str, step: u64, seq: u64, text: &str, at: Instant) -> Option<String> {
        push_at(peer, turn, step, seq, text, at).map(|(snapshot, _)| snapshot)
    }

    #[test]
    fn a_retry_never_snapshots_twice() {
        let t = Instant::now();
        assert_eq!(push("p-retry", "t", 0, 0, "Hello", t), Some("Hello".into()));
        assert_eq!(push("p-retry", "t", 0, 0, "Hello", t), None);
    }

    #[test]
    fn snapshots_are_cumulative_and_throttled() {
        let t = Instant::now();
        assert_eq!(push("p-throttle", "t", 0, 0, "One ", t), Some("One ".into()));
        // Inside the throttle window: no snapshot.
        assert_eq!(push("p-throttle", "t", 0, 1, "two.", t), None);
        // After it: the cumulative text so far.
        let late = t + MIN_INTERVAL;
        assert_eq!(
            push("p-throttle", "t", 0, 2, " Three.", late),
            Some("One two. Three.".into())
        );
    }

    #[test]
    fn envelope_markers_never_snapshot_even_when_split() {
        let t = Instant::now();
        assert!(push("p-envelope", "t", 0, 0, "Chart below.\n", t).is_some());
        let late = t + MIN_INTERVAL;
        assert_eq!(push("p-envelope", "t", 0, 1, "IDFON-ART", late), None);
        assert_eq!(push("p-envelope", "t", 0, 2, "IFACT/1\nid=x", late), None);
    }

    #[tokio::test]
    async fn a_phone_that_fell_asleep_is_tried_once_a_turn() {
        use idfon_core::transport::{FakeMode, FakeTransport};
        let (key, phone) = (IdentityKey::generate(), IdentityKey::generate().peer_id());
        let transport = FakeTransport::default();
        let route = PeerRoute {
            endpoint_id: phone.clone(),
            conversation: None,
        };
        let say = |turn: &'static str, sequence: u64| {
            let (key, transport, phone, route) = (&key, &transport, &phone, &route);
            async move {
                push_and_send(key, transport, None, phone, route, turn, 0, sequence, "More. ").await;
                tokio::time::sleep(MIN_INTERVAL).await;
            }
        };
        transport.set_mode(FakeMode::Fail);
        for sequence in 0..3 {
            say("t1", sequence).await;
        }
        assert_eq!(transport.attempts(), 1);
        // Back for the next turn.
        transport.set_mode(FakeMode::Deliver);
        say("t2", 0).await;
        assert_eq!(transport.messages().len(), 1);
    }

    #[test]
    fn a_peer_gone_quiet_is_forgotten() {
        // In the past: the other tests' peers are in the same map.
        let Some(long_ago) = Instant::now().checked_sub(IDLE) else {
            return;
        };
        push("p-gone", "t", 0, 0, "Hello", long_ago);
        push("p-new", "t", 0, 0, "Hello", Instant::now());
        let emitters = EMITTERS.get().unwrap().lock().unwrap();
        assert!(!emitters.contains_key("p-gone") && emitters.contains_key("p-new"));
    }

    #[test]
    fn a_new_turn_resets_the_stream() {
        let t = Instant::now();
        assert!(push("p-newturn", "t1", 0, 0, "First.", t).is_some());
        let late = t + MIN_INTERVAL;
        assert_eq!(push("p-newturn", "t2", 0, 0, "Second.", late), Some("Second.".into()));
    }
}
