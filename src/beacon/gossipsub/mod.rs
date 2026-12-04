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
//! 1. A payload that cannot be decoded is ignored.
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
    gossipsub::{MessageAcceptance, MessageId, TopicHash},
};
use quick_protobuf::{BytesReader, MessageRead as _};
use tracing::debug;

use super::{Beacon as _, BeaconEntry, BeaconSchedule, PublicRandResponse};
use crate::libp2p::{GossipVerdict, NetworkMessage};

/// `gossipsub` topic prefix of a `drand` network, followed by its chain hash.
pub(crate) const PUBSUB_DRAND_STR: &str = "/drand/pubsub/v0.0.0";

/// Outcome of validating a gossiped round; it decides the verdict and labels the metric.
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
enum ValidationStatus {
    Verified,
    InvalidSignature,
    Malformed,
    OffEpoch,
    Stale,
    Duplicate,
}

impl ValidationStatus {
    /// The `gossipsub` verdict this status is reported with.
    fn acceptance(self) -> MessageAcceptance {
        match self {
            Self::Verified => MessageAcceptance::Accept,
            Self::InvalidSignature => MessageAcceptance::Reject,
            Self::Malformed | Self::OffEpoch | Self::Stale | Self::Duplicate => {
                MessageAcceptance::Ignore
            }
        }
    }
}

/// Returns the `gossipsub` topic of the schedule's unchained beacon, or `None` if it has none.
pub fn drand_topic(schedule: &BeaconSchedule) -> Option<TopicHash> {
    let beacon = schedule.unchained_beacon()?;
    Some(TopicHash::from_raw(format!(
        "{PUBSUB_DRAND_STR}/{}",
        beacon.chain_hash()
    )))
}

/// A message from the `drand` topic.
pub struct DrandGossipMessage {
    pub(crate) message_id: MessageId,
    pub(crate) source: PeerId,
    pub(crate) data: Vec<u8>,
}

/// Verifies the rounds gossiped on the unchained beacon's topic. Only rounds with a bad signature
/// are rejected; anything else unverified is ignored.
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
            let status = self.validate(source, &data);
            metrics::record(status);
            let verdict = NetworkMessage::GossipVerdict(GossipVerdict {
                message_id,
                source,
                acceptance: status.acceptance(),
            });
            if self.network_send.send_async(verdict).await.is_err() {
                break;
            }
        }
        Ok(())
    }

    fn validate(&mut self, source: PeerId, data: &[u8]) -> ValidationStatus {
        let beacon = self.schedule.unchained_beacon().expect("checked in `new`");

        let mut reader = BytesReader::from_bytes(data);
        let Ok(response) = PublicRandResponse::from_reader(&mut reader, data) else {
            debug!(%source, "drand entry could not be decoded");
            return ValidationStatus::Malformed;
        };

        let entry = BeaconEntry::new(response.round, response.signature);
        let round = entry.round();

        if !beacon.is_epoch_round(round) {
            return ValidationStatus::OffEpoch;
        }
        if beacon.has_round(round) {
            return ValidationStatus::Duplicate;
        }
        if round <= self.latest {
            return ValidationStatus::Stale;
        }

        let status =
            match beacon.verify_entries(std::slice::from_ref(&entry), &BeaconEntry::default()) {
                Ok(true) => {
                    self.latest = round;
                    ValidationStatus::Verified
                }
                Ok(false) => ValidationStatus::InvalidSignature,
                Err(e) => {
                    debug!(round, %source, "drand entry could not be verified: {e:#}");
                    ValidationStatus::InvalidSignature
                }
            };
        debug!(round, %source, ?status, "checked drand entry from gossipsub");
        status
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
    use crate::beacon::{
        BeaconPoint,
        tests::{drand::new_beacon_mainnet, fake_drand_signer::FakeDrandSigner},
    };
    use quickcheck_macros::quickcheck;

    fn gossip(schedule: &Arc<BeaconSchedule>) -> DrandGossip {
        let (_, rounds) = flume::unbounded();
        let (network_send, _) = flume::unbounded();
        DrandGossip::new(schedule.clone(), rounds, network_send).expect("unchained beacon")
    }

    #[test]
    fn valid_round_is_verified() {
        let (drand, schedule) = fake_drand_schedule();

        let status = gossip(&schedule).validate(PeerId::random(), &drand.encode(EPOCH_ROUND));

        assert_eq!(status, ValidationStatus::Verified);
        assert!(is_cached(&schedule, EPOCH_ROUND));
    }

    /// The shape of the mainnet schedule: a chained beacon, then `quicknet`. Gossip validates
    /// against `quicknet`.
    #[test]
    fn chained_then_unchained_schedule_uses_the_unchained_beacon() {
        let drand = FakeDrandSigner::new();
        let schedule = Arc::new(BeaconSchedule(vec![
            BeaconPoint::new(0, new_beacon_mainnet()),
            BeaconPoint::new(100, drand.beacon()),
        ]));

        let status = gossip(&schedule).validate(PeerId::random(), &drand.encode(EPOCH_ROUND));

        assert_eq!(status, ValidationStatus::Verified);
        assert!(is_cached(&schedule, EPOCH_ROUND));
    }

    #[test]
    fn chained_only_schedule_has_no_gossip() {
        let schedule = Arc::new(BeaconSchedule(vec![BeaconPoint::new(
            0,
            new_beacon_mainnet(),
        )]));
        let (_, rounds) = flume::unbounded();
        let (network_send, _) = flume::unbounded();

        assert!(DrandGossip::new(schedule, rounds, network_send).is_none());
    }

    #[test]
    fn off_epoch_round_is_not_verified() {
        let (drand, schedule) = fake_drand_schedule();

        let status = gossip(&schedule).validate(PeerId::random(), &drand.encode(EPOCH_ROUND + 1));

        assert_eq!(status, ValidationStatus::OffEpoch);
        assert!(!is_cached(&schedule, EPOCH_ROUND + 1));
    }

    /// Entries that fail validation are not cached.
    #[rstest::rstest]
    #[case::undecodable(|_: &FakeDrandSigner| vec![0xff, 0xff, 0xff], ValidationStatus::Malformed)]
    #[case::round_zero(|d: &FakeDrandSigner| FakeDrandSigner::encode_raw(0, d.entry(1).signature()), ValidationStatus::OffEpoch)]
    #[case::empty_signature(|_: &FakeDrandSigner| FakeDrandSigner::encode_raw(EPOCH_ROUND, &[]), ValidationStatus::InvalidSignature)]
    #[case::wrong_length_signature(|_: &FakeDrandSigner| FakeDrandSigner::encode_raw(EPOCH_ROUND, &[1, 2, 3]), ValidationStatus::InvalidSignature)]
    // An epoch round with the next round's signature.
    #[case::forged_signature(
        |d: &FakeDrandSigner| FakeDrandSigner::encode_raw(EPOCH_ROUND, d.entry(EPOCH_ROUND + 1).signature()),
        ValidationStatus::InvalidSignature
    )]
    fn invalid_entry_is_not_verified(
        #[case] payload: fn(&FakeDrandSigner) -> Vec<u8>,
        #[case] expected: ValidationStatus,
    ) {
        let (drand, schedule) = fake_drand_schedule();

        let status = gossip(&schedule).validate(PeerId::random(), &payload(&drand));

        assert_eq!(status, expected);
        assert!(!is_cached(&schedule, EPOCH_ROUND), "nothing cached");
    }

    /// Peer bytes never panic the handler, and only a valid signature is verified.
    #[quickcheck]
    fn arbitrary_payload_is_never_verified(raw: Vec<u8>, round: u64, signature: Vec<u8>) {
        let (_, schedule) = fake_drand_schedule();
        let mut l = gossip(&schedule);
        for payload in [raw, FakeDrandSigner::encode_raw(round, &signature)] {
            let status = l.validate(PeerId::random(), &payload);
            assert_ne!(status, ValidationStatus::Verified, "{payload:?}");
        }
        assert!(!is_cached(&schedule, round));
    }

    /// Another relay, or an HTTP fetch, may already have cached the round.
    #[tokio::test]
    async fn cached_round_is_a_duplicate() {
        let (drand, schedule) = fake_drand_schedule();
        let source = PeerId::random();
        let payload = drand.encode(EPOCH_ROUND);
        let forged =
            FakeDrandSigner::encode_raw(EPOCH_ROUND, drand.entry(EPOCH_ROUND + 1).signature());

        let status = gossip(&schedule).validate(source, &payload);
        assert_eq!(status, ValidationStatus::Verified);

        // A fresh instance, so only the shared cache can know the round.
        let mut l = gossip(&schedule);
        assert_eq!(l.validate(source, &payload), ValidationStatus::Duplicate);
        assert_eq!(l.validate(source, &forged), ValidationStatus::Duplicate);
        let beacon = schedule.unchained_beacon().expect("unchained beacon");
        assert_eq!(
            beacon.entry(EPOCH_ROUND).await.unwrap(),
            drand.entry(EPOCH_ROUND),
            "the cache keeps the valid entry"
        );
    }

    /// An older epoch round no other source cached is stale.
    #[test]
    fn older_round_is_stale() {
        let (drand, schedule) = fake_drand_schedule();
        let source = PeerId::random();
        let mut l = gossip(&schedule);

        let status = l.validate(source, &drand.encode(EPOCH_ROUND));
        assert_eq!(status, ValidationStatus::Verified);

        let status = l.validate(source, &drand.encode(EPOCH_ROUND - 10));
        assert_eq!(status, ValidationStatus::Stale);
        assert!(!is_cached(&schedule, EPOCH_ROUND - 10));
    }

    /// Only verified rounds move the progression mark.
    #[test]
    fn rejected_round_does_not_advance_progression() {
        let (drand, schedule) = fake_drand_schedule();
        let source = PeerId::random();
        let mut l = gossip(&schedule);
        let forged =
            FakeDrandSigner::encode_raw(EPOCH_ROUND + 10, drand.entry(EPOCH_ROUND).signature());

        let status = l.validate(source, &forged);
        assert_eq!(status, ValidationStatus::InvalidSignature);

        let status = l.validate(source, &drand.encode(EPOCH_ROUND));
        assert_eq!(status, ValidationStatus::Verified);
    }
}
