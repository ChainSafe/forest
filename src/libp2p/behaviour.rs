// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

// Workaround for https://github.com/libp2p/rust-libp2p/issues/6600
#![allow(unreachable_code)]

use std::{
    num::NonZeroUsize,
    sync::{Arc, LazyLock},
};

use super::{
    PeerManager,
    connection_manager::HIGH_WATER_PER_TARGET_PEER,
    discovery::{DerivedDiscoveryBehaviourEvent, DiscoveryEvent, PeerInfo},
};
use crate::libp2p_bitswap::BitswapBehaviour;
use crate::utils::{encoding::blake2b_256, version::FOREST_VERSION_STRING};
use crate::{
    libp2p::{
        chain_exchange::ChainExchangeBehaviour,
        config::Libp2pConfig,
        discovery::{DiscoveryBehaviour, DiscoveryConfig},
        gossip_params::{build_peer_score_params, build_peer_score_threshold},
        hello::HelloBehaviour,
    },
    networks::GenesisNetworkName,
};
use ahash::{HashMap, HashSet};
use libp2p::{
    Multiaddr, allow_block_list, connection_limits,
    gossipsub::{
        self, IdentTopic as Topic, MaxCountSubscriptionFilter, MessageAcceptance,
        MessageAuthenticity, MessageId, PublishError, SubscriptionError, ValidationMode,
        WhitelistSubscriptionFilter,
    },
    identity::{Keypair, PeerId},
    kad::QueryId,
    metrics::{Metrics, Recorder},
    ping, request_response,
    swarm::NetworkBehaviour,
};
use tracing::info;

/// Libp2p behavior for the Forest node. This handles all sub protocols needed
/// for a Filecoin node.
#[derive(NetworkBehaviour)]
pub(in crate::libp2p) struct ForestBehaviour {
    // Behaviours that manage connections should come first, to get rid of some panics in debug build.
    // See <https://github.com/libp2p/rust-libp2p/issues/4773#issuecomment-2042676966>
    connection_limits: connection_limits::Behaviour,
    pub(super) blocked_peers: allow_block_list::Behaviour<allow_block_list::BlockedPeers>,
    pub(super) discovery: DiscoveryBehaviour,
    ping: ping::Behaviour,
    gossipsub: Gossipsub,
    pub(super) hello: HelloBehaviour,
    pub(super) chain_exchange: ChainExchangeBehaviour,
    pub(super) bitswap: BitswapBehaviour,
}

impl Recorder<ForestBehaviourEvent> for Metrics {
    fn record(&self, event: &ForestBehaviourEvent) {
        match event {
            ForestBehaviourEvent::Gossipsub(e) => self.record(e),
            ForestBehaviourEvent::Ping(ping_event) => self.record(ping_event),
            ForestBehaviourEvent::Discovery(DiscoveryEvent::Discovery(e)) => match e.as_ref() {
                DerivedDiscoveryBehaviourEvent::Identify(e) => self.record(e),
                DerivedDiscoveryBehaviourEvent::Kademlia(e) => self.record(e),
                _ => {}
            },
            _ => {}
        }
    }
}

pub(in crate::libp2p) type Gossipsub = gossipsub::Behaviour<
    gossipsub::IdentityTransform,
    MaxCountSubscriptionFilter<WhitelistSubscriptionFilter>,
>;

// Matches Lotus:
// <https://github.com/filecoin-project/lotus/blob/558e55b0276ca8a593f84c997f4fc12eee24579b/node/modules/lp2p/pubsub.go#L386-L389>
const MAX_SUBSCRIPTIONS_PER_REQUEST: usize = 100;

/// Filter accepting only Forest's topics, bounded in count and per request.
pub(in crate::libp2p) fn build_subscription_filter(
    network_name: &GenesisNetworkName,
    drand_topic: Option<&Topic>,
) -> MaxCountSubscriptionFilter<WhitelistSubscriptionFilter> {
    let allowed: Vec<_> = crate::libp2p::pubsub_topics(network_name)
        .map(|t| t.hash())
        .chain(drand_topic.map(Topic::hash))
        .collect();
    MaxCountSubscriptionFilter {
        // Whitelisted topics are the only ones counted, so their number is an
        // exact, self-maintaining bound.
        max_subscribed_topics: allowed.len(),
        max_subscriptions_per_request: MAX_SUBSCRIPTIONS_PER_REQUEST,
        filter: WhitelistSubscriptionFilter(allowed.into_iter().collect()),
    }
}

pub(in crate::libp2p) fn build_gossipsub(
    local_key: &Keypair,
    network_name: &GenesisNetworkName,
    drand_topic: Option<&Topic>,
) -> anyhow::Result<Gossipsub> {
    let mut gs_config_builder = gossipsub::ConfigBuilder::default();
    gs_config_builder.max_transmit_size(1 << 20);
    gs_config_builder.validation_mode(ValidationMode::Strict);
    // Forward messages only once validated
    gs_config_builder.validate_messages();
    // The decoder defaults (500 messages, 16 KiB of control per RPC) reject go-libp2p RPCs, which answer an IWANT of up to 5000 IDs in one RPC and batch control up to 512 KiB.
    gs_config_builder.max_publish_messages(5000);
    gs_config_builder.max_control_message_size(512 * 1024);
    gs_config_builder.message_id_fn(|msg: &gossipsub::Message| {
        let s = blake2b_256(&msg.data);
        MessageId::from(s)
    });

    let gossipsub_config = gs_config_builder.build()?;
    let mut gossipsub = Gossipsub::new_with_subscription_filter(
        MessageAuthenticity::Signed(local_key.clone()),
        gossipsub_config,
        build_subscription_filter(network_name, drand_topic),
    )
    .map_err(anyhow::Error::msg)?;

    gossipsub
        .with_peer_score(
            build_peer_score_params(network_name, drand_topic),
            build_peer_score_threshold(),
        )
        .map_err(anyhow::Error::msg)?;

    Ok(gossipsub)
}

impl ForestBehaviour {
    pub async fn new(
        local_key: &Keypair,
        config: &Libp2pConfig,
        network_name: &GenesisNetworkName,
        drand_topic: Option<&Topic>,
        peer_manager: Arc<PeerManager>,
    ) -> anyhow::Result<Self> {
        const MAX_ESTABLISHED_PER_PEER: u32 = 4;
        static MAX_CONCURRENT_REQUEST_RESPONSE_STREAMS_PER_PEER: LazyLock<usize> = LazyLock::new(
            || {
                std::env::var("FOREST_MAX_CONCURRENT_REQUEST_RESPONSE_STREAMS_PER_PEER")
                .ok()
                .map(|it|
                    it.parse::<NonZeroUsize>()
                        .expect("Failed to parse the `FOREST_MAX_CONCURRENT_REQUEST_RESPONSE_STREAMS_PER_PEER` environment variable value, a positive integer is expected.")
                        .get())
                .unwrap_or(10)
            },
        );

        let max_concurrent_request_response_streams = (config.target_peer_count as usize)
            .saturating_mul(*MAX_CONCURRENT_REQUEST_RESPONSE_STREAMS_PER_PEER);

        let gossipsub = build_gossipsub(local_key, network_name, drand_topic)?;

        let bitswap = BitswapBehaviour::new(
            &[
                "/chain/ipfs/bitswap/1.2.0",
                "/chain/ipfs/bitswap/1.1.0",
                "/chain/ipfs/bitswap/1.0.0",
                "/chain/ipfs/bitswap",
            ],
            request_response::Config::default()
                .with_max_concurrent_streams(max_concurrent_request_response_streams),
        );
        crate::libp2p_bitswap::register_metrics(&mut crate::metrics::collector_registry());

        let discovery = DiscoveryConfig::new(local_key.public(), network_name)
            .with_mdns(config.mdns)
            .with_kademlia(config.kademlia)
            .with_user_defined(config.bootstrap_peers.clone())
            .await?
            .target_peer_count(u64::from(config.target_peer_count))
            .finish()?;

        let connection_limits = connection_limits::Behaviour::new(
            connection_limits::ConnectionLimits::default()
                .with_max_pending_incoming(Some(
                    config
                        .target_peer_count
                        .saturating_mul(MAX_ESTABLISHED_PER_PEER),
                ))
                .with_max_pending_outgoing(Some(
                    config
                        .target_peer_count
                        .saturating_mul(MAX_ESTABLISHED_PER_PEER),
                ))
                // Twice the connection manager's high-water mark, which trims excess peers instead of refusing new ones.
                .with_max_established_incoming(Some(
                    config
                        .target_peer_count
                        .saturating_mul(HIGH_WATER_PER_TARGET_PEER)
                        .saturating_mul(2),
                ))
                .with_max_established_outgoing(Some(
                    config
                        .target_peer_count
                        .saturating_mul(MAX_ESTABLISHED_PER_PEER),
                ))
                .with_max_established_per_peer(Some(MAX_ESTABLISHED_PER_PEER)),
        );

        info!("libp2p Forest version: {}", FOREST_VERSION_STRING.as_str());
        Ok(ForestBehaviour {
            gossipsub,
            discovery,
            ping: Default::default(),
            connection_limits,
            blocked_peers: Default::default(),
            bitswap,
            hello: HelloBehaviour::new(
                request_response::Config::default()
                    .with_max_concurrent_streams(max_concurrent_request_response_streams),
                peer_manager,
            ),
            chain_exchange: ChainExchangeBehaviour::new(
                request_response::Config::default()
                    .with_max_concurrent_streams(max_concurrent_request_response_streams),
            ),
        })
    }

    /// Bootstrap Kademlia network
    pub fn bootstrap(&mut self) -> anyhow::Result<QueryId> {
        self.discovery.bootstrap()
    }

    /// Publish data over the gossip network.
    pub fn publish(
        &mut self,
        topic: Topic,
        data: impl Into<Vec<u8>>,
    ) -> Result<MessageId, PublishError> {
        self.gossipsub.publish(topic, data)
    }

    /// Subscribe to a gossip topic.
    pub fn subscribe(&mut self, topic: &Topic) -> Result<bool, SubscriptionError> {
        self.gossipsub.subscribe(topic)
    }

    /// Returns a set of peer ids
    pub fn peers(&self) -> &HashSet<PeerId> {
        self.discovery.peers()
    }

    /// Reports a `gossipsub` message's verdict, which decides forwarding and peer scoring.
    pub fn report_message_validation_result(
        &mut self,
        message_id: &MessageId,
        source: &PeerId,
        acceptance: MessageAcceptance,
    ) {
        self.gossipsub
            .report_message_validation_result(message_id, source, acceptance);
    }

    /// Returns a map of peer ids and their multi-addresses
    pub fn peer_addresses(&self) -> HashMap<PeerId, HashSet<Multiaddr>> {
        self.discovery.peer_addresses()
    }

    pub fn peer_info(&self, peer_id: &PeerId) -> Option<&PeerInfo> {
        self.discovery.peer_info(peer_id)
    }

    pub fn mesh_peers(&self) -> HashSet<PeerId> {
        self.gossipsub.all_mesh_peers().copied().collect()
    }
}
