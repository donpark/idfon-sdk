//! Sends to peers, off the holder's frame loop.
//!
//! That loop carries every peer's replies, call audio and turn acks. A phone
//! that is asleep or out of reach takes some 35 s to give up on, and the loop
//! used to wait it out: everyone else's answers and calls stood still.

use std::{collections::HashMap, future::Future, time::Duration};

use idfon_core::transport::{MessageTransport, TransportError};
use idfon_protocol::{MessageAck, MessageEnvelope};
use iroh::EndpointAddr;
use tokio::sync::oneshot::{self, error::TryRecvError};

/// One queue per peer: a peer's sends go in order, and wait for nobody else's.
#[derive(Default)]
pub struct Lanes {
    /// Ends when the newest job of a peer does.
    // carried-state: scope=job, ends=run drops the peers whose last job is over
    last: HashMap<String, oneshot::Receiver<()>>,
}

impl Lanes {
    /// Runs `job` once `peer`'s earlier jobs are over.
    pub fn run(&mut self, peer: &str, job: impl Future<Output = ()> + Send + 'static) {
        self.last
            .retain(|_, over| matches!(over.try_recv(), Err(TryRecvError::Empty)));
        let (running, over) = oneshot::channel::<()>();
        let earlier = self.last.insert(peer.to_owned(), over);
        tokio::spawn(async move {
            // Dropped at the end, however the job ends.
            let _running = running;
            if let Some(earlier) = earlier {
                let _ = earlier.await;
            }
            job.await;
        });
    }
}

/// How long to wait before each new try of a message its receiver can't take
/// yet: a member's device that has not had the group's state, which is on its
/// way from another member, refuses the group's messages until then.
const NOT_YET_PAUSES: [Duration; 4] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(20),
];

/// Sends `message`, again if its receiver says to try later. In a group it
/// carries the digest of the holder's copy, for the receiver to heal either
/// (rooms.rs).
pub async fn send(
    transport: &dyn MessageTransport,
    target: &EndpointAddr,
    message: &MessageEnvelope,
) -> Result<MessageAck, TransportError> {
    let mut message = message.clone();
    let mut pauses = NOT_YET_PAUSES.into_iter();
    loop {
        message.group_digest = crate::rooms::registry().digest(message.conversation.as_deref());
        match transport.send(target, &message).await {
            Err(TransportError::Rejected(error)) if error.retryable => {
                let Some(pause) = pauses.next() else {
                    return Err(TransportError::Rejected(error));
                };
                tracing::info!(target: "idfon.holder", message_id = %message.message_id, error = %error.message, "refused for now; will try again");
                tokio::time::sleep(pause).await;
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use idfon_core::{sign_message, transport::FakeTransport, IdentityKey};
    use idfon_protocol::MessageContent;

    use super::*;

    #[tokio::test]
    async fn a_peer_out_of_reach_holds_up_only_their_own_sends() {
        let mut lanes = Lanes::default();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let (reachable, wait) = oneshot::channel::<()>();
        let note = |what: &'static str| {
            let sent = Arc::clone(&sent);
            async move { sent.lock().unwrap().push(what) }
        };
        let first = note("asleep 1");
        lanes.run("asleep", async move {
            let _ = wait.await;
            first.await;
        });
        lanes.run("asleep", note("asleep 2"));
        let (done, awake) = oneshot::channel::<()>();
        let reply = note("awake");
        lanes.run("awake", async move {
            reply.await;
            let _ = done.send(());
        });
        awake.await.unwrap();
        assert_eq!(*sent.lock().unwrap(), ["awake"]);

        reachable.send(()).unwrap();
        let (done, over) = oneshot::channel::<()>();
        lanes.run("asleep", async move {
            let _ = done.send(());
        });
        over.await.unwrap();
        assert_eq!(*sent.lock().unwrap(), ["awake", "asleep 1", "asleep 2"]);
        // Nothing is kept for a peer with nothing left to send.
        assert_eq!(lanes.last.len(), 1, "{:?}", lanes.last.keys());
    }

    #[tokio::test(start_paused = true)]
    async fn a_group_member_without_the_group_yet_still_gets_the_reply() {
        let transport = FakeTransport::default();
        let key = IdentityKey::generate();
        let room = "r_0000000000000000000000000000001a";
        let target = EndpointAddr::new(iroh::SecretKey::from_bytes(&[7; 32]).public());
        let message = sign_message(
            &key,
            key.peer_id(),
            "m1",
            MessageContent::Text { text: "hi".into() },
            "k1",
            Some(room.into()),
        )
        .unwrap();
        transport.set_not_yet(room, true);
        let added = async {
            tokio::time::sleep(Duration::from_secs(6)).await;
            transport.set_not_yet(room, false);
        };
        let (sent, ()) = tokio::join!(send(&transport, &target, &message), added);
        sent.unwrap();
        let sent = transport.messages();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].group_digest.is_some(), "with the digest of the holder's copy");

        // A state that never comes ends it.
        transport.set_not_yet(room, true);
        assert!(send(&transport, &target, &message).await.is_err());
    }
}
