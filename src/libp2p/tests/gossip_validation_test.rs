// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

use std::{sync::Arc, time::Duration};

use futures::{FutureExt as _, StreamExt as _};
use libp2p::{
    PeerId, Swarm,
    gossipsub::{self, MessageAcceptance, MessageId, TopicHash},
    swarm::SwarmEvent,
};
use libp2p_swarm_test::SwarmExt as _;

use super::gossipsub_filter_test::unfiltered_swarm;
use crate::{
    beacon::gossipsub::PUBSUB_DRAND_STR,
    blocks::{CachingBlockHeader, GossipBlock, RawBlockHeader},
    db::MemoryDB,
    libp2p::{
        ForestBehaviour, ForestBehaviourEvent, Libp2pConfig, NetworkEvent, NetworkMessage,
        PeerManager, PubsubMessage, PubsubTopic,
        service::{DrandGossipQueue, GossipVerdict, handle_gossip_event, handle_network_message},
    },
    message::SignedMessage,
    shim::{
        address::Address,
        crypto::Signature,
        message::{Message, Message_v3},
    },
    test_utils::dummy_ticket,
};

const NETWORK: &str = "testgossipvalidation";

pub(super) fn gossip_message_event(data: Vec<u8>, topic: TopicHash) -> gossipsub::Event {
    gossipsub::Event::Message {
        propagation_source: PeerId::random(),
        message_id: MessageId::new(b"test"),
        message: gossipsub::Message {
            source: None,
            data,
            sequence_number: None,
            topic,
        },
    }
}

fn gossip_block() -> Vec<u8> {
    fvm_ipld_encoding::to_vec(&GossipBlock {
        header: CachingBlockHeader::new(RawBlockHeader {
            miner_address: Address::new_id(0),
            ticket: dummy_ticket(0),
            ..Default::default()
        }),
        bls_messages: vec![],
        secpk_messages: vec![],
    })
    .unwrap()
}

fn gossip_message() -> Vec<u8> {
    let message: Message = Message_v3 {
        to: Address::new_id(0).into(),
        from: Address::new_id(0).into(),
        ..Message_v3::default()
    }
    .into();
    fvm_ipld_encoding::to_vec(&SignedMessage::new_unchecked(
        message,
        Signature::new_secp256k1(vec![0]),
    ))
    .unwrap()
}

/// Blocks and messages are accepted once decoded; anything else is ignored. None of them is
/// queued as a `drand` round.
#[rstest::rstest]
#[case::block(
    Some(PubsubTopic::Blocks),
    gossip_block(),
    MessageAcceptance::Accept,
    true
)]
#[case::message(
    Some(PubsubTopic::Messages),
    gossip_message(),
    MessageAcceptance::Accept,
    true
)]
#[case::undecodable_block(Some(PubsubTopic::Blocks), vec![0xff], MessageAcceptance::Ignore, false)]
#[case::undecodable_message(Some(PubsubTopic::Messages), vec![0xff], MessageAcceptance::Ignore, false)]
#[case::unknown_topic(None, gossip_block(), MessageAcceptance::Ignore, false)]
#[tokio::test]
async fn filecoin_gossip_verdicts(
    #[case] kind: Option<PubsubTopic>,
    #[case] data: Vec<u8>,
    #[case] expected: MessageAcceptance,
    #[case] emitted: bool,
) {
    let block_topic = PubsubTopic::Blocks.ident(NETWORK).to_string();
    let msg_topic = PubsubTopic::Messages.ident(NETWORK).to_string();
    let topic = TopicHash::from_raw(match kind {
        Some(kind) => kind.ident(NETWORK).to_string(),
        // Another `drand` network: only the subscribed topic is queued.
        None => format!("{PUBSUB_DRAND_STR}/other-chain"),
    });
    let (tx, rx) = flume::unbounded();
    let (sender, receiver) = flume::bounded(1);
    let drand_gossip = DrandGossipQueue {
        topic: format!("{PUBSUB_DRAND_STR}/subscribed-chain"),
        sender,
        receiver,
        relays: Default::default(),
    };

    let GossipVerdict {
        acceptance: verdict,
        ..
    } = handle_gossip_event(
        gossip_message_event(data, topic),
        &tx,
        &block_topic,
        &msg_topic,
        Some(&drand_gossip),
    )
    .await
    .expect("an immediate verdict");

    assert_eq!(verdict, expected);
    assert!(
        drand_gossip.receiver.is_empty(),
        "nothing is queued for drand"
    );
    match rx.try_recv() {
        Ok(NetworkEvent::PubsubMessage {
            message: PubsubMessage::Block(_) | PubsubMessage::Message(_),
        }) => assert!(emitted, "nothing should be emitted"),
        Ok(other) => panic!("unexpected event: {other:?}"),
        Err(_) => assert!(!emitted, "a decoded message should be emitted"),
    }
}

/// The node holds a gossiped message until a [`NetworkMessage::GossipVerdict`] accepts it, and
/// only then forwards it to its mesh.
#[tokio::test]
async fn accepted_verdict_forwards_the_held_message() {
    let topic = PubsubTopic::Blocks.ident(NETWORK);
    let hash = topic.hash();
    let peer_manager = Arc::new(PeerManager::default());
    let config = Libp2pConfig {
        kademlia: false,
        ..Default::default()
    };
    let mut node = Swarm::new_ephemeral_tokio(|id| {
        // Without bootstrap peers to resolve, the constructor never waits.
        ForestBehaviour::new(&id, &config, &NETWORK.into(), None, peer_manager.clone())
            .now_or_never()
            .expect("nothing to wait for")
            .expect("failed to build the behaviour")
    });
    let mut publisher = unfiltered_swarm();
    let mut observer = unfiltered_swarm();
    node.behaviour_mut().subscribe(&topic).unwrap();
    publisher.behaviour_mut().subscribe(&topic).unwrap();
    observer.behaviour_mut().subscribe(&topic).unwrap();
    node.listen().with_memory_addr_external().await;
    publisher.connect(&mut node).await;
    observer.connect(&mut node).await;

    // Wait for the mesh on both links.
    tokio::time::timeout(Duration::from_secs(10), async {
        while publisher.behaviour().mesh_peers(&hash).next().is_none()
            || node.behaviour().mesh_peers().len() < 2
        {
            tokio::select! {
                _ = node.select_next_some() => {}
                _ = publisher.select_next_some() => {}
                _ = observer.select_next_some() => {}
            }
        }
    })
    .await
    .expect("the mesh never formed");

    let payload = b"held until a verdict".to_vec();
    publisher
        .behaviour_mut()
        .publish(topic, payload.clone())
        .unwrap();

    let (tx, _rx) = flume::unbounded();
    let forwarded = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            tokio::select! {
                _ = publisher.select_next_some() => {}
                event = node.select_next_some() => {
                    if let SwarmEvent::Behaviour(ForestBehaviourEvent::Gossipsub(
                        gossipsub::Event::Message { propagation_source: source, message_id, .. },
                    )) = event {
                        let verdict = NetworkMessage::GossipVerdict(GossipVerdict {
                            message_id,
                            source,
                            acceptance: MessageAcceptance::Accept,
                        });
                        let bitswap = node.behaviour().bitswap.request_manager();
                        let store = Arc::new(MemoryDB::default());
                        handle_network_message(&mut node, store, bitswap, verdict, &tx, &peer_manager)
                            .await;
                    }
                }
                event = observer.select_next_some() => {
                    if let SwarmEvent::Behaviour(gossipsub::Event::Message { message, .. }) = event {
                        break message.data;
                    }
                }
            }
        }
    })
    .await
    .expect("the accepted message was never forwarded");

    assert_eq!(forwarded, payload);
}
