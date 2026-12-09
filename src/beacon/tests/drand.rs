// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

use itertools::Itertools;

use crate::beacon::drand::beacon_round_wait;
use crate::beacon::tests::fake_drand_server::{FakeDrandChain, FakeDrandServer};
use crate::utils::encoding::hex;
use crate::{
    beacon::mock_beacon::MockBeacon,
    beacon::{
        Beacon, BeaconEntry, BeaconEntryJson, BeaconPoint, BeaconSchedule, ChainInfo, DrandBeacon,
        DrandConfig, DrandNetwork,
    },
    networks::{QUICKNET_CHAIN_INFO, mainnet},
    shim::{
        clock::{ChainEpoch, EPOCH_DURATION_SECONDS},
        version::NetworkVersion,
    },
};
use quickcheck_macros::quickcheck;
use rstest::rstest;
use std::borrow::Cow;
use std::sync::LazyLock;
use std::time::Duration;
use url::Url;

/// Serves recorded `quicknet` responses, so no test below reaches a public relay.
static FAKE_DRAND: LazyLock<FakeDrandServer> =
    LazyLock::new(|| FakeDrandServer::start(vec![FakeDrandChain::quicknet()]));

pub fn new_beacon_mainnet() -> DrandBeacon {
    DrandBeacon::new(
        mainnet::GENESIS_TIMESTAMP,
        EPOCH_DURATION_SECONDS as u64,
        &DrandConfig {
            servers: vec![],
            // https://api.drand.sh/8990e7a9aaed2ffed73dbd7092123d6f289930540d7651336225dc172e51b2ce/info
            chain_info: ChainInfo {
                public_key: Cow::Borrowed(
                    "868f005eb8e6e4ca0a47c8a77ceaa5309a47978a7c71bc5cce96366b5d7a569937c529eeda66c7293784a9402801af31",
                ),
                period: 30,
                genesis_time: 1595431050,
                hash: Cow::Borrowed(
                    "8990e7a9aaed2ffed73dbd7092123d6f289930540d7651336225dc172e51b2ce",
                ),
                group_hash: Cow::Borrowed(
                    "176f93498eac9ca337150b46d21dd58673ea4e3581185f869672e59fa4cb390a",
                ),
            },
            network_type: DrandNetwork::Mainnet,
            relays: vec![],
            register_metrics: false,
        },
    )
}

pub fn new_beacon_quicknet() -> DrandBeacon {
    new_beacon_quicknet_with_servers(vec![FAKE_DRAND.url().clone()])
}

fn new_beacon_quicknet_with_servers(servers: Vec<Url>) -> DrandBeacon {
    DrandBeacon::new(
        mainnet::GENESIS_TIMESTAMP,
        EPOCH_DURATION_SECONDS as u64,
        &DrandConfig {
            servers,
            chain_info: QUICKNET_CHAIN_INFO,
            network_type: DrandNetwork::Quicknet,
            relays: vec![],
            register_metrics: false,
        },
    )
}

static MAINNET: LazyLock<DrandBeacon> = LazyLock::new(new_beacon_mainnet);
static QUICKNET: LazyLock<DrandBeacon> = LazyLock::new(new_beacon_quicknet);

#[test]
fn construct_drand_beacon_mainnet() {
    new_beacon_mainnet();
}

#[test]
fn construct_drand_beacon_quicknet() {
    new_beacon_quicknet();
}

#[test]
fn beacon_round_timestamp_quicknet() {
    // quicknet: genesis 1692803367, period 3s; round 1 is produced at genesis.
    let beacon = &*QUICKNET;
    assert_eq!(beacon.beacon_round_timestamp(1), Some(1_692_803_367));
    assert_eq!(beacon.beacon_round_timestamp(2), Some(1_692_803_370));
    assert_eq!(
        beacon.beacon_round_timestamp(100),
        Some(1_692_803_367 + 99 * 3)
    );
    // Round 0 saturates instead of underflowing.
    assert_eq!(beacon.beacon_round_timestamp(0), Some(1_692_803_367));
}

#[test]
fn beacon_round_timestamp_default_is_none() {
    // Non-drand beacons (e.g. the mock) fall back to the trait default, which signals
    // "no wait derivable" to callers.
    assert_eq!(MockBeacon::default().beacon_round_timestamp(42), None);
}

#[quickcheck]
fn beacon_round_timestamp_no_panic(round: u64) {
    // Must not overflow-panic for any round, including u64::MAX.
    let _ = QUICKNET.beacon_round_timestamp(round);
}

#[rstest]
// Round produced in the future: wait until then, plus the 1s publish buffer.
#[case(1_000, 900, Duration::from_secs(101))]
// `now` exactly at the round's production time: only the 1s buffer remains.
#[case(1_000, 1_000, Duration::from_secs(1))]
// Buffer already elapsed: no wait.
#[case(1_000, 1_001, Duration::ZERO)]
// Round long past: no wait.
#[case(1_000, 5_000, Duration::ZERO)]
fn beacon_round_wait_cases(#[case] round_ts: u64, #[case] now: u64, #[case] expected: Duration) {
    assert_eq!(beacon_round_wait(round_ts, now), expected);
}

#[quickcheck]
fn beacon_round_wait_no_panic(round_ts: u64, now: u64) {
    let _ = beacon_round_wait(round_ts, now);
}

// This is a regression test for cases when a block header contains
// duplicate beacon entries.
// For details, see <https://github.com/ChainSafe/forest/pull/4163>
#[test]
fn verify_mainnet_beacon_entry_success_issue_4163() {
    let beacon = new_beacon_mainnet();
    let entry = |round, signature| BeaconEntry::new(round, hex::decode(signature).unwrap());

    let e1 = entry(
        3907446,
        "934d1eb250fec0e5234c11a7e30a8c428a975b500df0deb91a6f6ca57dace8d90705812673e517ad163731f7a2861d1d18cfd60dcca4c93bf01f8ad38279e09cf991d7babe0bd81329daec2702bfb8c6b870fb381e35216528e2e2c0b742c2ba",
    );
    let e2 = entry(
        3907447,
        "ac7ad5153605b6a3ec082640989b49e34f554ada33a9d944268213fb2a030cbaf0262c916cfaad866bde80682edeb223129465ae9540cdffd7d85b0180eeba125b16fd1b938c2bbc9bf2597fe20be688b58a615a209f2c6701363228c0682755",
    );
    let e3 = e2.clone();
    assert!(beacon.verify_entries(&[e2, e3], &e1).unwrap());
}

#[tokio::test]
async fn ask_and_verify_quicknet_beacon_entry_success() {
    let beacon = new_beacon_quicknet();

    let e1 = beacon.entry(1).await.unwrap();
    let e2 = beacon.entry(2).await.unwrap();
    let e3 = beacon.entry(3).await.unwrap();
    assert!(beacon.verify_entries(&[e2, e3], &e1).unwrap());
}

#[tokio::test]
async fn ask_and_verify_quicknet_beacon_entry_success_2() {
    let beacon = new_beacon_quicknet();

    let e1 = beacon.entry(1).await.unwrap();
    let e2 = beacon.entry(2).await.unwrap();
    let e3 = beacon.entry(3).await.unwrap();
    assert!(beacon.verify_entries(&[e3, e2], &e1).unwrap());
}

#[rstest]
#[case::another_rounds_signature(recorded_round(3).signature)]
#[case::malformed_signature("deadbeef".into())]
#[tokio::test]
async fn entry_skips_a_relay_whose_signature_does_not_verify(#[case] signature: String) {
    let forged = BeaconEntryJson {
        signature,
        ..recorded_round(2)
    };
    let beacon = new_beacon_quicknet_with_servers(vec![
        relay_answering(2, forged),
        FAKE_DRAND.url().clone(),
    ]);

    let entry = beacon.entry(2).await.unwrap();

    assert_eq!(hex::encode(entry.signature()), recorded_round(2).signature);
}

#[tokio::test]
async fn entry_skips_a_relay_that_answers_another_round() {
    let beacon = new_beacon_quicknet_with_servers(vec![
        relay_answering(2, recorded_round(3)),
        FAKE_DRAND.url().clone(),
    ]);

    let entry = beacon.entry(2).await.unwrap();

    assert_eq!(entry.round(), 2);
}

#[quickcheck]
fn max_beacon_round_for_epoch_no_panic(fil_epoch: ChainEpoch) {
    for nv in [NetworkVersion::V15, NetworkVersion::V16] {
        let _ = QUICKNET.max_beacon_round_for_epoch(nv, fil_epoch);
    }
}

/// Expected rounds derived from FIP-0063 timings.
#[rstest]
#[case(0, 95844, 95845)]
#[case(1, 95845, 95846)]
#[case(100, 95944, 95945)]
fn max_beacon_round_for_epoch_mainnet(
    #[case] epoch: ChainEpoch,
    #[case] chained: u64,
    #[case] unchained: u64,
) {
    let round = |nv| MAINNET.max_beacon_round_for_epoch(nv, epoch).unwrap();
    assert_eq!(round(NetworkVersion::V15), chained);
    assert_eq!(round(NetworkVersion::V16), unchained);
}

#[test]
fn quicknet_epoch_rounds_are_the_rounds_of_epochs() {
    let beacon = new_beacon_quicknet();
    let rounds = (30_663_000..30_663_100)
        .filter(|round| beacon.is_epoch_round(*round))
        .collect_vec();
    // Epoch 6_216_200 draws round 30_663_002; the next nine epochs draw every tenth round after it.
    let expected = (6_216_200..6_216_210)
        .map(|epoch| {
            beacon
                .max_beacon_round_for_epoch(NetworkVersion::V16, epoch)
                .unwrap()
        })
        .collect_vec();
    assert_eq!(rounds, expected);
}

#[rstest]
// Quicknet genesis postdates these epochs, so the first round stands in.
#[case(0, 1)]
#[case(3149899, 1)]
// First epoch at or after quicknet genesis, then the next: 10 drand rounds per 30s epoch.
#[case(3149900, 2)]
#[case(3149901, 12)]
// Also exercised end-to-end by `beacon_entries_for_block_covers_null_rounds_quicknet`.
#[case(6216200, 30663002)]
// https://github.com/filecoin-project/FIPs/pull/914/files#diff-fa537e813e7b41bd21980a06cf452f13e1b40e8a74f47a9f4bc4dd47c1df43b0L76
#[case(3547000, 3971002)]
fn max_beacon_round_for_epoch_quicknet(#[case] epoch: ChainEpoch, #[case] expected: u64) {
    let round = QUICKNET
        .max_beacon_round_for_epoch(NetworkVersion::V22, epoch)
        .unwrap();
    assert_eq!(round, expected);
}

#[rstest]
#[case(i64::MIN)]
#[case(i64::MAX)]
fn max_beacon_round_for_epoch_rejects_out_of_range_epochs(#[case] epoch: ChainEpoch) {
    assert!(
        QUICKNET
            .max_beacon_round_for_epoch(NetworkVersion::V21, epoch)
            .is_err()
    );
}

/// `MockBeacon` is chained and serves entries locally, so the chained paths need no `drand` server.
#[tokio::test]
async fn beacon_entries_for_block_chained_walks_elapsed_rounds() {
    let schedule = BeaconSchedule(vec![BeaconPoint::new(0, MockBeacon::default())]);
    let prev = BeaconEntry::new(3, vec![]);

    let entries = schedule
        .beacon_entries_for_block(NetworkVersion::V15, 5, 3, &prev)
        .await
        .unwrap();

    assert_eq!(entries.iter().map(BeaconEntry::round).collect_vec(), [4, 5]);
}

#[tokio::test]
async fn beacon_entries_for_block_takes_two_entries_at_a_beacon_fork() {
    let schedule = BeaconSchedule(vec![
        BeaconPoint::new(0, MockBeacon::default()),
        BeaconPoint::new(10, MockBeacon::default()),
    ]);
    let prev = BeaconEntry::new(9, vec![]);

    let entries = schedule
        .beacon_entries_for_block(NetworkVersion::V15, 10, 9, &prev)
        .await
        .unwrap();

    assert_eq!(
        entries.iter().map(BeaconEntry::round).collect_vec(),
        [9, 10]
    );
}

#[tokio::test]
async fn beacon_entries_for_block_covers_null_rounds_quicknet() {
    // (parent epoch, its beacon round, block epoch, expected rounds)
    let cases = [
        // Null round at 6216199: entries for both 6216199 and 6216200.
        (6216198, 30662982, 6216200, vec![30662992, 30663002]),
        // No null round in between: only 6216200's entry.
        (6216199, 30662992, 6216200, vec![30663002]),
    ];

    let schedule = BeaconSchedule(vec![BeaconPoint::new(0, new_beacon_quicknet())]);

    for (prev_epoch, prev_epoch_round, epoch, expected_rounds) in cases {
        let (_, prev_beacon) = schedule.beacon_for_epoch(prev_epoch).unwrap();
        let prev_beacon_entry = prev_beacon.entry(prev_epoch_round).await.unwrap();

        let entries = schedule
            .beacon_entries_for_block(NetworkVersion::V22, epoch, prev_epoch, &prev_beacon_entry)
            .await
            .unwrap();

        let rounds = entries.iter().map(BeaconEntry::round).collect_vec();

        assert_eq!(
            rounds, expected_rounds,
            "epoch {epoch}, parent {prev_epoch}"
        );
    }
}

/// Starts a `quicknet` relay that answers a request for `round` with `answer`.
fn relay_answering(round: u64, answer: BeaconEntryJson) -> Url {
    FakeDrandServer::start(vec![FakeDrandChain {
        info: QUICKNET_CHAIN_INFO,
        rounds: [(round, answer)].into_iter().collect(),
    }])
    .url()
    .clone()
}

/// A `quicknet` round as a public relay served it.
fn recorded_round(round: u64) -> BeaconEntryJson {
    FakeDrandChain::quicknet()
        .rounds
        .remove(&round)
        .expect("round is recorded")
}
