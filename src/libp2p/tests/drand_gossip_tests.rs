// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

use std::time::Duration;

use futures::StreamExt as _;
use libp2p::{
    Swarm,
    gossipsub::{self, IdentTopic, MessageAcceptance, TopicHash},
    swarm::SwarmEvent,
};
use libp2p_swarm_test::SwarmExt as _;

use super::gossip_validation_test::gossip_message_event;
use crate::{
    beacon::{
        gossipsub::{
            DrandGossip, DrandGossipMessage, PUBSUB_DRAND_STR,
            test_utils::{EPOCH_ROUND, fake_drand_schedule},
        },
        tests::fake_drand_signer::FakeDrandSigner,
    },
    libp2p::{
        Gossipsub, NetworkMessage, build_gossipsub, pubsub_topics,
        service::{DrandGossipQueue, GossipVerdict, handle_gossip_event},
    },
};

const NETWORK: &str = "testdrandgossipsub";

fn forest_node(drand_topic: &IdentTopic) -> Swarm<Gossipsub> {
    let mut node = Swarm::new_ephemeral_tokio(|id| {
        build_gossipsub(&id, &NETWORK.into(), Some(drand_topic)).expect("failed to build gossipsub")
    });
    for topic in pubsub_topics(NETWORK) {
        node.behaviour_mut().subscribe(&topic).unwrap();
    }
    node.behaviour_mut().subscribe(drand_topic).unwrap();
    node
}

fn plain_peer(topic: &IdentTopic) -> Swarm<gossipsub::Behaviour> {
    let mut peer = Swarm::new_ephemeral_tokio(|id| {
        gossipsub::Behaviour::new(
            gossipsub::MessageAuthenticity::Signed(id),
            gossipsub::ConfigBuilder::default().build().unwrap(),
        )
        .unwrap()
    });
    peer.behaviour_mut().subscribe(topic).unwrap();
    peer
}

fn drand_topic() -> TopicHash {
    TopicHash::from_raw(format!("{PUBSUB_DRAND_STR}/chain-hash"))
}

fn drand_queue(capacity: usize) -> DrandGossipQueue {
    let (sender, receiver) = flume::bounded(capacity);
    DrandGossipQueue {
        topic: drand_topic().into_string(),
        sender,
        receiver,
    }
}

#[tokio::test]
async fn drand_round_is_handed_to_drand_gossip() {
    let (drand, schedule) = fake_drand_schedule();
    let queue = drand_queue(1);
    let (network_tx, network_rx) = flume::unbounded();
    tokio::spawn(
        DrandGossip::new(schedule, queue.receiver.clone(), network_tx)
            .unwrap()
            .run(),
    );
    let (tx, rx) = flume::unbounded();

    let verdict = handle_gossip_event(
        gossip_message_event(drand.encode(EPOCH_ROUND), drand_topic()),
        &tx,
        "",
        "",
        Some(&queue),
    )
    .await;

    assert!(verdict.is_none(), "reported later");
    assert!(rx.try_recv().is_err(), "nothing is emitted to the node");
    let message = tokio::time::timeout(Duration::from_secs(5), network_rx.recv_async())
        .await
        .expect("no verdict reported")
        .unwrap();
    let NetworkMessage::GossipVerdict(verdict) = message else {
        panic!("unexpected message: {message:?}");
    };
    assert_eq!(verdict.acceptance, MessageAcceptance::Accept);
}

/// Relay, Forest node, observer: the node forwards only verified rounds.
#[tokio::test]
async fn only_verified_rounds_are_forwarded() {
    let (drand, schedule) = fake_drand_schedule();
    let (rounds_tx, rounds_rx) = flume::bounded(16);
    let (network_tx, network_rx) = flume::unbounded();
    tokio::spawn(
        DrandGossip::new(schedule.clone(), rounds_rx, network_tx)
            .unwrap()
            .run(),
    );

    let topic = IdentTopic::new(format!("{PUBSUB_DRAND_STR}/{}", drand.chain_info_hash()));
    let hash = topic.hash();
    assert_eq!(
        crate::beacon::gossipsub::drand_topic(&schedule),
        Some(hash.clone())
    );

    let mut node = forest_node(&topic);
    let mut relay = plain_peer(&topic);
    let mut observer = plain_peer(&topic);
    node.listen().with_memory_addr_external().await;
    relay.connect(&mut node).await;
    observer.connect(&mut node).await;

    // Wait for the mesh on both links.
    tokio::time::timeout(Duration::from_secs(10), async {
        while relay.behaviour().mesh_peers(&hash).next().is_none()
            || observer.behaviour().mesh_peers(&hash).next().is_none()
            || node.behaviour().mesh_peers(&hash).count() < 2
        {
            tokio::select! {
                _ = node.select_next_some() => {}
                _ = relay.select_next_some() => {}
                _ = observer.select_next_some() => {}
            }
        }
    })
    .await
    .expect("drand topic mesh never formed");

    // Forged first, so if forwarded it would arrive before the valid one.
    let forged = FakeDrandSigner::encode_raw(EPOCH_ROUND, drand.entry(EPOCH_ROUND + 1).signature());
    let valid = drand.encode(EPOCH_ROUND);
    relay
        .behaviour_mut()
        .publish(topic.clone(), forged)
        .unwrap();
    relay
        .behaviour_mut()
        .publish(topic.clone(), valid.clone())
        .unwrap();

    let mut verdicts = vec![];
    let mut delivered = vec![];
    tokio::time::timeout(Duration::from_secs(10), async {
        while verdicts.len() < 2 || delivered.is_empty() {
            tokio::select! {
                _ = relay.select_next_some() => {}
                ev = node.select_next_some() => {
                    if let SwarmEvent::Behaviour(gossipsub::Event::Message {
                        propagation_source: source, message_id, message,
                    }) = ev {
                        let round = DrandGossipMessage { message_id, source, data: message.data };
                        rounds_tx.try_send(round).unwrap();
                    }
                }
                ev = observer.select_next_some() => {
                    if let SwarmEvent::Behaviour(gossipsub::Event::Message { message, .. }) = ev {
                        delivered.push(message.data);
                    }
                }
                Ok(NetworkMessage::GossipVerdict(GossipVerdict { message_id, source, acceptance })) = network_rx.recv_async() => {
                    verdicts.push(acceptance);
                    node.behaviour_mut()
                        .report_message_validation_result(&message_id, &source, acceptance);
                }
            }
        }
    })
    .await
    .expect("rounds never verified and forwarded");

    assert_eq!(delivered, vec![valid], "only the valid round is forwarded");

    let expected = [
        (MessageAcceptance::Reject, 1),
        (MessageAcceptance::Accept, 1),
        (MessageAcceptance::Ignore, 0),
    ];
    for (acc, exp_count) in &expected {
        let actual_count = verdicts.iter().filter(|v| *v == acc).count();
        assert_eq!(actual_count, *exp_count, "{acc:?} verdicts");
    }

    assert!(schedule.unchained_beacon().unwrap().has_round(EPOCH_ROUND));
}

/// A full queue drops the round instead of blocking the service.
#[tokio::test]
async fn full_queue_ignores_the_round() {
    let queue = drand_queue(1);
    let (tx, _rx) = flume::unbounded();
    let send = || {
        handle_gossip_event(
            gossip_message_event(vec![], drand_topic()),
            &tx,
            "",
            "",
            Some(&queue),
        )
    };

    assert!(send().await.is_none(), "queued");
    let verdict = tokio::time::timeout(Duration::from_secs(5), send())
        .await
        .expect("the service must not wait for the queue")
        .expect("a verdict");
    assert_eq!(verdict.acceptance, MessageAcceptance::Ignore);
}
