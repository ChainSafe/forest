// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

//! Validation of `drand` beacon entries received over `gossipsub`.
//!
//! [`DrandGossip`] listens for the [`DrandGossipRound`] messages arriving on its channel, a
//! `flume::Receiver<DrandGossipRound>`. Each message is passed to
//! [`DrandGossip::handle_incoming_round`], which decodes the round and then:
//!
//! 1. checks whether the beacon already contains the round, in which case it is ignored;
//! 2. checks continuity: the round must be newer than the latest accepted one, or it is ignored;
//! 3. validates the round's signature, rejecting the round if it does not verify.
//!
//! The verdict is sent back to the `libp2p` service. Every round that verifies is accepted, but
//! the beacon only caches the ones a block can carry.

mod metrics;

use std::sync::Arc;

use libp2p::{
    PeerId,
    gossipsub::{MessageAcceptance, MessageId},
};
use quick_protobuf::{BytesReader, MessageRead as _};
use tracing::debug;

use super::{Beacon as _, BeaconEntry, BeaconSchedule, PublicRandResponse};
use crate::libp2p::{NetworkMessage, Verdict};
use metrics::Reason;

/// `gossipsub` topic prefix of a `drand` network, followed by its chain hash.
pub(crate) const PUBSUB_DRAND_STR: &str = "/drand/pubsub/v0.0.0";

/// A message from the `drand` topic.
pub struct DrandGossipRound {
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
    rounds: flume::Receiver<DrandGossipRound>,
    network_send: flume::Sender<NetworkMessage>,
}

impl DrandGossip {
    pub fn new(
        schedule: Arc<BeaconSchedule>,
        rounds: flume::Receiver<DrandGossipRound>,
        network_send: flume::Sender<NetworkMessage>,
    ) -> Option<Self> {
        schedule.unchained_beacon()?;
        Some(Self {
            schedule,
            latest: 0,
            rounds,
            network_send,
        })
    }

    /// Sends one verdict per round received, until either channel closes.
    pub async fn run(mut self) -> anyhow::Result<()> {
        while let Ok(DrandGossipRound {
            message_id,
            source,
            data,
        }) = self.rounds.recv_async().await
        {
            let acceptance = self.handle_incoming_round(source, &data);
            let verdict = NetworkMessage::GossipVerdict(Verdict {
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
        let verdict = |acceptance, reason| {
            metrics::record(reason);
            acceptance
        };

        let beacon = self.schedule.unchained_beacon().expect("checked in `new`");

        let mut reader = BytesReader::from_bytes(data);
        let Ok(response) = PublicRandResponse::from_reader(&mut reader, data) else {
            debug!(%source, "drand entry could not be decoded");
            return verdict(MessageAcceptance::Reject, Reason::Malformed);
        };

        let entry = BeaconEntry::new(response.round, response.signature);
        let round = entry.round();

        if beacon.has_round(round) {
            return verdict(MessageAcceptance::Ignore, Reason::Duplicate);
        }
        if round <= self.latest {
            return verdict(MessageAcceptance::Ignore, Reason::Stale);
        }

        let (acceptance, reason) =
            match beacon.verify_entries(std::slice::from_ref(&entry), &BeaconEntry::default()) {
                Ok(true) => {
                    self.latest = round;
                    (MessageAcceptance::Accept, Reason::Verified)
                }
                Ok(false) => (MessageAcceptance::Reject, Reason::InvalidSignature),
                Err(e) => {
                    debug!(round, %source, "drand entry could not be verified: {e:#}");
                    (MessageAcceptance::Reject, Reason::Malformed)
                }
            };
        debug!(round, %source, ?reason, "checked drand entry from gossipsub");
        verdict(acceptance, reason)
    }
}

#[cfg(test)]
pub(crate) mod test_utils {
    use std::sync::Arc;

    use libp2p::gossipsub::MessageAcceptance;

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

    // `MessageAcceptance` doesn't implement `PartialEq`.
    pub(crate) fn assert_verdict(actual: &MessageAcceptance, expected: MessageAcceptance) {
        assert_eq!(
            std::mem::discriminant(actual),
            std::mem::discriminant(&expected),
            "verdict {actual:?}, expected {expected:?}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{
        test_utils::{EPOCH_ROUND, assert_verdict, fake_drand_schedule, is_cached},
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

        assert_verdict(&verdict, MessageAcceptance::Accept);
        assert!(is_cached(&schedule, EPOCH_ROUND));
    }

    #[test]
    fn off_epoch_round_is_accepted_but_not_cached() {
        let (drand, schedule) = fake_drand_schedule();

        let verdict = gossip(&schedule)
            .handle_incoming_round(PeerId::random(), &drand.encode(EPOCH_ROUND + 1));

        assert_verdict(&verdict, MessageAcceptance::Accept);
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

        assert_verdict(&verdict, expected);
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
        assert_verdict(&verdict, MessageAcceptance::Accept);

        // A fresh instance, so only the shared cache can know the round.
        let mut l = gossip(&schedule);
        assert_verdict(
            &l.handle_incoming_round(source, &payload),
            MessageAcceptance::Ignore,
        );
        assert_verdict(
            &l.handle_incoming_round(source, &forged),
            MessageAcceptance::Ignore,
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
        assert_verdict(&verdict, MessageAcceptance::Accept);

        let verdict = l.handle_incoming_round(source, &drand.encode(EPOCH_ROUND - 10));
        assert_verdict(&verdict, MessageAcceptance::Ignore);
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
        assert_verdict(&verdict, MessageAcceptance::Reject);

        let verdict = l.handle_incoming_round(source, &drand.encode(EPOCH_ROUND));
        assert_verdict(&verdict, MessageAcceptance::Accept);
    }
}
