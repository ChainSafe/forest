// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

//! Validation of `drand` beacon entries received over `gossipsub`.
//!
//! The `drand` relays publish every round on a `gossipsub` topic as soon as it is produced.
//! Listening to that topic gives Forest the rounds without polling the `drand` HTTP API: a
//! verified round goes into the beacon's cache, where block production and block validation
//! find it.
//!
//! Any peer on the topic can send anything, so nothing is cached or forwarded before it is
//! checked. `gossipsub` holds each message until it is told a verdict, and this module decides
//! that verdict:
//!
//! - **Accept**: the round is forwarded to the other peers.
//! - **Ignore**: the round is dropped. An honest peer may send it, so the sender is not penalized.
//! - **Reject**: the round is dropped and the sender is penalized.
//!
//! ## Validation
//!
//! [`DrandGossip`] checks each round in this order:
//!
//! 1. A payload that cannot be decoded is rejected.
//! 2. A round that no block can carry is ignored. Filecoin draws one round per epoch. With 30
//!    second epochs and a `quicknet` round every 3 seconds, only one round in ten is needed.
//! 3. A round the beacon already holds is ignored: another peer or an HTTP fetch brought it first.
//! 4. A round that is not newer than the latest accepted one is ignored.
//! 5. The signature is verified against the public key of the `drand` network. A valid round is
//!    accepted and cached; any other is rejected.
//!
//! Forest only listens to its unchained network, such as `quicknet`: its rounds verify on their
//! own, while a chained round needs the previous signature.

mod metrics;

use std::sync::Arc;

use libp2p::{
    PeerId,
    gossipsub::{MessageAcceptance, MessageId},
};
use quick_protobuf::{BytesReader, MessageRead as _};
use tracing::debug;

use super::{Beacon as _, BeaconEntry, BeaconSchedule, PublicRandResponse};
use crate::libp2p::{GossipVerdict, NetworkMessage};
use metrics::Reason;

/// `gossipsub` topic prefix of a `drand` network, followed by its chain hash.
pub(crate) const PUBSUB_DRAND_STR: &str = "/drand/pubsub/v0.0.0";

/// A message from the `drand` topic.
pub struct DrandGossipMessage {
    pub(crate) message_id: MessageId,
    pub(crate) source: PeerId,
    pub(crate) data: Vec<u8>,
}

/// Verifies the rounds gossiped on the unchained beacon's topic. Only malformed payloads and bad
/// signatures are rejected; anything else unverified is ignored.
pub struct DrandGossip {
    schedule: Arc<BeaconSchedule>,
    /// Highest accepted round; older ones are dropped
    latest: u64,
    messages: flume::Receiver<DrandGossipMessage>,
    network_send: flume::Sender<NetworkMessage>,
}

impl DrandGossip {
    pub fn new(
        schedule: Arc<BeaconSchedule>,
        messages: flume::Receiver<DrandGossipMessage>,
        network_send: flume::Sender<NetworkMessage>,
    ) -> Option<Self> {
        schedule.unchained_beacon()?;
        Some(Self {
            schedule,
            latest: 0,
            messages,
            network_send,
        })
    }

    /// Sends one verdict per round received, until either channel closes.
    pub async fn run(mut self) -> anyhow::Result<()> {
        while let Ok(DrandGossipMessage {
            message_id,
            source,
            data,
        }) = self.messages.recv_async().await
        {
            let acceptance = self.handle_incoming_round(source, &data);
            let verdict = NetworkMessage::GossipVerdict(GossipVerdict {
                message_id,
                source,
                acceptance,
            });
            if self.network_send.send_async(verdict).await.is_err() {
                break;
            }
        }
        Ok(())
    }

    fn handle_incoming_round(&mut self, source: PeerId, data: &[u8]) -> MessageAcceptance {
        let verdict = |reason: Reason| {
            metrics::record(reason);
            reason.into()
        };

        let beacon = self.schedule.unchained_beacon().expect("checked in `new`");

        let mut reader = BytesReader::from_bytes(data);
        let Ok(response) = PublicRandResponse::from_reader(&mut reader, data) else {
            debug!(%source, "drand entry could not be decoded");
            return verdict(Reason::Malformed);
        };

        let entry = BeaconEntry::new(response.round, response.signature);
        let round = entry.round();

        if !beacon.is_epoch_round(round) {
            return verdict(Reason::OffEpoch);
        }
        if beacon.has_round(round) {
            return verdict(Reason::Duplicate);
        }
        if round <= self.latest {
            return verdict(Reason::Stale);
        }

        let reason =
            match beacon.verify_entries(std::slice::from_ref(&entry), &BeaconEntry::default()) {
                Ok(true) => {
                    self.latest = round;
                    Reason::Verified
                }
                Ok(false) => Reason::InvalidSignature,
                Err(e) => {
                    debug!(round, %source, "drand entry could not be verified: {e:#}");
                    Reason::Malformed
                }
            };
        debug!(round, %source, ?reason, "checked drand entry from gossipsub");
        verdict(reason)
    }
}

#[cfg(test)]
pub(crate) mod test_utils {
    use std::sync::Arc;

    use crate::beacon::{BeaconPoint, BeaconSchedule, tests::fake_drand_signer::FakeDrandSigner};

    /// On the test chain, every epoch draws from a round ending in 2.
    pub(crate) const EPOCH_ROUND: u64 = 12;

    pub(crate) fn fake_drand_schedule() -> (FakeDrandSigner, Arc<BeaconSchedule>) {
        let drand = FakeDrandSigner::new();
        let beacon = drand.beacon();
        (
            drand,
            Arc::new(BeaconSchedule(vec![BeaconPoint::new(0, beacon)])),
        )
    }

    pub(crate) fn is_cached(schedule: &BeaconSchedule, round: u64) -> bool {
        schedule
            .unchained_beacon()
            .is_some_and(|beacon| beacon.has_round(round))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        test_utils::{EPOCH_ROUND, fake_drand_schedule, is_cached},
        *,
    };
    use crate::beacon::tests::fake_drand_signer::FakeDrandSigner;
    use quickcheck_macros::quickcheck;

    fn gossip(schedule: &Arc<BeaconSchedule>) -> DrandGossip {
        let (_, rounds) = flume::unbounded();
        let (network_send, _) = flume::unbounded();
        DrandGossip::new(schedule.clone(), rounds, network_send).expect("unchained beacon")
    }

    #[test]
    fn valid_round_is_accepted() {
        let (drand, schedule) = fake_drand_schedule();

        let verdict =
            gossip(&schedule).handle_incoming_round(PeerId::random(), &drand.encode(EPOCH_ROUND));

        assert_eq!(verdict, MessageAcceptance::Accept);
        assert!(is_cached(&schedule, EPOCH_ROUND));
    }

    #[test]
    fn off_epoch_round_is_ignored() {
        let (drand, schedule) = fake_drand_schedule();

        let verdict = gossip(&schedule)
            .handle_incoming_round(PeerId::random(), &drand.encode(EPOCH_ROUND + 1));

        assert_eq!(verdict, MessageAcceptance::Ignore);
        assert!(!is_cached(&schedule, EPOCH_ROUND + 1));
    }

    /// Entries rejected or ignored without being cached.
    #[rstest::rstest]
    #[case::undecodable(|_: &FakeDrandSigner| vec![0xff, 0xff, 0xff], MessageAcceptance::Reject)]
    #[case::round_zero(|d: &FakeDrandSigner| FakeDrandSigner::encode_raw(0, d.entry(1).signature()), MessageAcceptance::Ignore)]
    #[case::empty_signature(|_: &FakeDrandSigner| FakeDrandSigner::encode_raw(EPOCH_ROUND, &[]), MessageAcceptance::Reject)]
    #[case::wrong_length_signature(|_: &FakeDrandSigner| FakeDrandSigner::encode_raw(EPOCH_ROUND, &[1, 2, 3]), MessageAcceptance::Reject)]
    // An epoch round with the next round's signature.
    #[case::forged_signature(
        |d: &FakeDrandSigner| FakeDrandSigner::encode_raw(EPOCH_ROUND, d.entry(EPOCH_ROUND + 1).signature()),
        MessageAcceptance::Reject
    )]
    fn invalid_entry_is_not_accepted(
        #[case] payload: fn(&FakeDrandSigner) -> Vec<u8>,
        #[case] expected: MessageAcceptance,
    ) {
        let (drand, schedule) = fake_drand_schedule();

        let verdict = gossip(&schedule).handle_incoming_round(PeerId::random(), &payload(&drand));

        assert_eq!(verdict, expected);
        assert!(!is_cached(&schedule, EPOCH_ROUND), "nothing cached");
    }

    /// Peer bytes never panic the handler, and only a valid signature is accepted.
    #[quickcheck]
    fn arbitrary_payload_is_never_accepted(raw: Vec<u8>, round: u64, signature: Vec<u8>) {
        let (_, schedule) = fake_drand_schedule();
        let mut l = gossip(&schedule);
        for payload in [raw, FakeDrandSigner::encode_raw(round, &signature)] {
            let verdict = l.handle_incoming_round(PeerId::random(), &payload);
            assert!(!matches!(verdict, MessageAcceptance::Accept), "{payload:?}");
        }
        assert!(!is_cached(&schedule, round));
    }

    /// Another relay, or an HTTP fetch, may already have cached the round.
    #[tokio::test]
    async fn cached_round_is_ignored() {
        let (drand, schedule) = fake_drand_schedule();
        let source = PeerId::random();
        let payload = drand.encode(EPOCH_ROUND);
        let forged =
            FakeDrandSigner::encode_raw(EPOCH_ROUND, drand.entry(EPOCH_ROUND + 1).signature());

        let verdict = gossip(&schedule).handle_incoming_round(source, &payload);
        assert_eq!(verdict, MessageAcceptance::Accept);

        // A fresh instance, so only the shared cache can know the round.
        let mut l = gossip(&schedule);
        assert_eq!(
            l.handle_incoming_round(source, &payload),
            MessageAcceptance::Ignore
        );
        assert_eq!(
            l.handle_incoming_round(source, &forged),
            MessageAcceptance::Ignore
        );
        let beacon = schedule.unchained_beacon().expect("unchained beacon");
        assert_eq!(
            beacon.entry(EPOCH_ROUND).await.unwrap(),
            drand.entry(EPOCH_ROUND),
            "the cache keeps the valid entry"
        );
    }

    #[test]
    fn older_round_is_ignored() {
        let (drand, schedule) = fake_drand_schedule();
        let source = PeerId::random();
        let mut l = gossip(&schedule);

        let verdict = l.handle_incoming_round(source, &drand.encode(EPOCH_ROUND));
        assert_eq!(verdict, MessageAcceptance::Accept);

        let verdict = l.handle_incoming_round(source, &drand.encode(EPOCH_ROUND - 10));
        assert_eq!(verdict, MessageAcceptance::Ignore);
        assert!(!is_cached(&schedule, EPOCH_ROUND - 10));
    }

    /// Only accepted rounds move the progression mark.
    #[test]
    fn rejected_round_does_not_advance_progression() {
        let (drand, schedule) = fake_drand_schedule();
        let source = PeerId::random();
        let mut l = gossip(&schedule);
        let forged =
            FakeDrandSigner::encode_raw(EPOCH_ROUND + 10, drand.entry(EPOCH_ROUND).signature());

        let verdict = l.handle_incoming_round(source, &forged);
        assert_eq!(verdict, MessageAcceptance::Reject);

        let verdict = l.handle_incoming_round(source, &drand.encode(EPOCH_ROUND));
        assert_eq!(verdict, MessageAcceptance::Accept);
    }
}
