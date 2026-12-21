//! Relay backend: hand caller audio to a standalone TypeScript voice agent and
//! play back what it returns. No STT/TTS here — the agent owns them.
//!
//! Outbound: each caller frame goes to the bridge (SSE subscribers). Inbound:
//! PCM the agent posts to `/live/audio` arrives on `eve_idfon::live_audio` and
//! is published on the return leg.

use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::{BackendFuture, VoiceBackend, VoiceBackendFactory, VoiceMedia};

pub struct RelayBackend;

impl VoiceBackend for RelayBackend {
    fn name(&self) -> &str {
        "relay"
    }

    fn run(&mut self, media: VoiceMedia) -> BackendFuture<'_> {
        Box::pin(self.run_loop(media))
    }
}

impl RelayBackend {
    async fn run_loop(&mut self, mut media: VoiceMedia) -> Result<()> {
        let peer = media.bridge.peer_id().to_string();
        let (tx, mut rx) = mpsc::unbounded_channel();
        // Audio the engine posts for this call only: speech still in flight
        // from the caller's previous call is dropped.
        eve_idfon::live_audio::register(&peer, media.bridge.call_id(), tx.clone());
        let mut tick = tokio::time::interval(Duration::from_millis(200));
        loop {
            tokio::select! {
                item = media.caller.recv() => {
                    let Some(pcm) = item else { break };
                    media.bridge.send_frame(&pcm).await;
                }
                Some(samples) = rx.recv() => {
                    media.audio.push_samples(&samples);
                }
                _ = tick.tick() => {
                    if media.stop.load(Ordering::Relaxed) { break; }
                }
            }
        }
        eve_idfon::live_audio::unregister(&peer, &tx);
        // However the call ended (hang-up, a newer call, a failure), the
        // engine hears it and starts the next call clean; but a re-publish
        // of the same call (same id) goes on in the newer loop, and an end
        // would leave the engine deaf and mute for the rest of the call.
        if call_goes_on(&media.bridge) {
            tracing::info!(target: "idfon.voice", peer_id = %peer, "call re-published under the same id: no end sent");
        } else {
            media.bridge.send_call_end().await;
        }
        Ok(())
    }
}

/// Whether the call this loop served goes on without it: a newer start of
/// the same call took over (the call table marked it), or the caller's
/// return leg is already registered again under the same id.
fn call_goes_on(bridge: &crate::TurnBridge) -> bool {
    bridge.continued() || eve_idfon::live_audio::current_call(bridge.peer_id()).as_deref() == Some(bridge.call_id())
}

/// Builds the relay backend (the standalone TS agent owns STT/TTS).
pub struct RelayFactory;

impl VoiceBackendFactory for RelayFactory {
    fn kind(&self) -> &str {
        "relay"
    }

    fn create(&self, _params: &Value) -> Result<Box<dyn VoiceBackend>> {
        Ok(Box::new(RelayBackend))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{atomic::AtomicBool, Arc};

    use super::*;
    use crate::{Targets, TurnBridge};

    fn bridge(peer: &str, call: &str) -> TurnBridge {
        let (out_tx, _out_rx) = mpsc::channel(1);
        TurnBridge::new(
            call.into(),
            peer.into(),
            "endpoint".into(),
            "voice-agent".into(),
            None,
            Targets::default(),
            out_tx,
        )
    }

    #[test]
    fn a_loop_ends_the_call_unless_the_same_call_goes_on() {
        // Hung up: nothing took over, so the engine hears the end.
        assert!(!call_goes_on(&bridge("relay-peer-a", "c1")));
        // Re-published under the same id: the call table marked it.
        let continued = Arc::new(AtomicBool::new(true));
        assert!(call_goes_on(&bridge("relay-peer-b", "c1").with_continued(continued)));
        // The newer loop already registered the same call's return leg.
        let (tx, _rx) = mpsc::unbounded_channel();
        eve_idfon::live_audio::register("relay-peer-c", "c1", tx.clone());
        assert!(call_goes_on(&bridge("relay-peer-c", "c1")));
        // A newer call (another id) does not keep this one going.
        assert!(!call_goes_on(&bridge("relay-peer-c", "c0")));
        eve_idfon::live_audio::unregister("relay-peer-c", &tx);
    }
}
