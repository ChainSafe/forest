// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

use std::time::{Duration, Instant, UNIX_EPOCH};

use crate::prelude::*;
use crate::{blocks::GossipBlock, rpc::net::NetInfoResult};
use crate::{chain::ChainStore, utils::encoding::from_slice_with_fallback};
use crate::{
    libp2p_bitswap::{BitswapStoreReadWrite, request_manager::BitswapRequestManager},
    utils::flume::FlumeSenderExt as _,
};
use crate::{message::SignedMessage, networks::GenesisNetworkName};
use ahash::{HashMap, HashSet};
use anyhow::Context as _;
use flume::Sender;
use futures::{select, stream::StreamExt as _};
pub use libp2p::gossipsub::{IdentTopic, Topic};
use libp2p::gossipsub::{MessageAcceptance, MessageId};
use libp2p::{
    PeerId, Swarm, SwarmBuilder,
    autonat::NatStatus,
    connection_limits::Exceeded,
    core::Multiaddr,
    gossipsub, identify,
    identity::Keypair,
    metrics::{Metrics, Recorder},
    multiaddr::Protocol,
    noise, ping, request_response,
    swarm::{DialError, SwarmEvent},
    tcp, yamux,
};
use nonzero_ext::nonzero;
use tokio_stream::wrappers::IntervalStream;
use tracing::{debug, error, info, trace, warn};

use super::{
    ForestBehaviour, ForestBehaviourEvent, Libp2pConfig,
    chain_exchange::{ChainExchangeRequest, ChainExchangeResponse, make_chain_exchange_response},
    connection_manager::{ConnectionManager, PeerValue},
    discovery::{DerivedDiscoveryBehaviourEvent, PeerInfo, resolve_relays},
};
use crate::beacon::{
    BeaconSchedule,
    gossipsub::{DrandGossipMessage, drand_topic},
};
use crate::libp2p::{
    PeerManager, PeerOperation,
    chain_exchange::ChainExchangeBehaviour,
    discovery::DiscoveryEvent,
    hello::{HelloBehaviour, HelloRequest, HelloResponse},
    rpc::RequestResponseError,
};

pub(in crate::libp2p) mod metrics {
    use prometheus_client::metrics::{family::Family, gauge::Gauge};
    use std::sync::LazyLock;

    use crate::metrics::KindLabel;

    pub static NETWORK_CONTAINER_CAPACITIES: LazyLock<Family<KindLabel, Gauge>> = {
        LazyLock::new(|| {
            let metric = Family::default();
            crate::metrics::default_registry().register(
                "network_container_capacities",
                "Capacity for each container",
                metric.clone(),
            );
            metric
        })
    };

    pub mod values {
        use crate::metrics::KindLabel;

        pub const HELLO_REQUEST_TABLE: KindLabel = KindLabel::new("hello_request_table");
        pub const CHAIN_EXCHANGE_REQUEST_TABLE: KindLabel = KindLabel::new("cx_request_table");
    }
}

crate::def_is_env_truthy!(libp2p_metrics_enabled, "FOREST_LIBP2P_METRICS_ENABLED");

/// `Gossipsub` Filecoin blocks topic identifier.
pub const PUBSUB_BLOCK_STR: &str = "/fil/blocks";
/// `Gossipsub` Filecoin messages topic identifier.
pub const PUBSUB_MSG_STR: &str = "/fil/msgs";

/// Gossipsub topics Forest uses. Subscription, the subscription-filter
/// whitelist, and peer-score params all iterate the variants, so adding one is
/// handled everywhere.
#[derive(Copy, Clone, Debug, strum::EnumIter, derive_more::Display)]
pub enum PubsubTopic {
    #[display("{PUBSUB_BLOCK_STR}")]
    Blocks,
    #[display("{PUBSUB_MSG_STR}")]
    Messages,
}

impl PubsubTopic {
    /// Full topic on `network_name`, e.g. `/fil/blocks/<net>`.
    pub fn ident(self, network_name: impl std::fmt::Display) -> IdentTopic {
        IdentTopic::new(format!("{self}/{network_name}"))
    }
}

/// All gossipsub topics on `network_name`.
pub fn pubsub_topics(
    network_name: impl std::fmt::Display + Copy,
) -> impl Iterator<Item = IdentTopic> {
    use strum::IntoEnumIterator as _;
    PubsubTopic::iter().map(move |t| t.ident(network_name))
}

pub const BITSWAP_TIMEOUT: Duration = Duration::from_secs(30);

/// Events emitted by this Service.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum NetworkEvent {
    PubsubMessage {
        message: PubsubMessage,
    },
    HelloRequestInbound,
    HelloResponseOutbound {
        source: PeerId,
        request: HelloRequest,
    },
    HelloRequestOutbound,
    HelloResponseInbound,
    ChainExchangeRequestOutbound,
    ChainExchangeResponseInbound,
    ChainExchangeRequestInbound,
    ChainExchangeResponseOutbound,
    PeerConnected(PeerId),
    PeerDisconnected(PeerId),
}

/// Message types that can come over `GossipSub`
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum PubsubMessage {
    /// Messages that come over the block topic
    Block(GossipBlock),
    /// Messages that come over the message topic
    Message(SignedMessage),
}

/// Messages into the service to handle.
#[derive(Debug)]
pub enum NetworkMessage {
    PubsubMessage {
        topic: IdentTopic,
        message: Vec<u8>,
    },
    ChainExchangeRequest {
        peer_id: PeerId,
        request: ChainExchangeRequest,
        response_channel: flume::Sender<Result<ChainExchangeResponse, RequestResponseError>>,
    },
    HelloRequest {
        peer_id: PeerId,
        request: HelloRequest,
        response_channel: flume::Sender<HelloResponse>,
    },
    BitswapRequest {
        cid: Cid,
        response_channel: flume::Sender<bool>,
    },
    JSONRPCRequest {
        method: NetRPCMethods,
    },
    GossipVerdict(GossipVerdict),
}

/// Network RPC API methods used to gather data from libp2p node.
#[derive(Debug)]
pub enum NetRPCMethods {
    AddrsListen(flume::Sender<(PeerId, HashSet<Multiaddr>)>),
    Peer(flume::Sender<Option<HashSet<Multiaddr>>>, PeerId),
    Peers(flume::Sender<HashMap<PeerId, HashSet<Multiaddr>>>),
    ProtectPeer(flume::Sender<()>, HashSet<PeerId>),
    UnprotectPeer(flume::Sender<()>, HashSet<PeerId>),
    ListProtectedPeers(flume::Sender<HashSet<PeerId>>),
    Info(flume::Sender<NetInfoResult>),
    Connect(flume::Sender<bool>, PeerId, HashSet<Multiaddr>),
    Disconnect(flume::Sender<()>, PeerId),
    AgentVersion(flume::Sender<Option<String>>, PeerId),
    AutoNATStatus(flume::Sender<NatStatus>),
}

/// The `drand` topic the service subscribed to, the queue its rounds are handed over on, and
/// the relays publishing them.
pub(in crate::libp2p) struct DrandGossipQueue {
    pub(in crate::libp2p) topic: String,
    pub(in crate::libp2p) sender: Sender<DrandGossipMessage>,
    pub(in crate::libp2p) receiver: flume::Receiver<DrandGossipMessage>,
    pub(in crate::libp2p) relays: HashMap<PeerId, Multiaddr>,
}

/// The `Libp2pService` listens to events from the libp2p swarm.
pub struct Libp2pService {
    swarm: Swarm<ForestBehaviour>,
    bootstrap_peers: HashMap<PeerId, Multiaddr>,
    connection_manager: ConnectionManager,
    cs: ChainStore,
    peer_manager: Arc<PeerManager>,
    network_receiver_in: flume::Receiver<NetworkMessage>,
    network_sender_in: Sender<NetworkMessage>,
    network_receiver_out: flume::Receiver<NetworkEvent>,
    network_sender_out: Sender<NetworkEvent>,
    drand_gossip: Option<DrandGossipQueue>,
    network_name: String,
    genesis_cid: Cid,
}

impl Libp2pService {
    pub async fn new(
        config: Libp2pConfig,
        cs: ChainStore,
        peer_manager: Arc<PeerManager>,
        net_keypair: Keypair,
        network_name: GenesisNetworkName,
        genesis_cid: Cid,
        beacon_schedule: &BeaconSchedule,
    ) -> anyhow::Result<Self> {
        let drand_beacon = beacon_schedule.unchained_beacon();
        let drand_topic =
            drand_beacon.map(|beacon| IdentTopic::new(drand_topic(beacon).into_string()));
        let drand_relays = drand_beacon
            .map(|beacon| beacon.relays())
            .unwrap_or_default();
        let behaviour = ForestBehaviour::new(
            &net_keypair,
            &config,
            &network_name,
            drand_topic.as_ref(),
            peer_manager.clone(),
        )
        .await?;
        let mut swarm = SwarmBuilder::with_existing_identity(net_keypair)
            .with_tokio()
            .with_tcp(
                tcp::Config::default().nodelay(true),
                noise::Config::new,
                yamux::Config::default,
            )?
            .with_quic()
            .with_dns()?
            .with_bandwidth_metrics(&mut crate::metrics::collector_registry())
            .with_behaviour(|_| behaviour)?
            .with_swarm_config(|config| {
                config
                    .with_notify_handler_buffer_size(nonzero!(20usize))
                    .with_per_connection_event_buffer_size(64)
                    .with_idle_connection_timeout(Duration::from_secs(60 * 10))
            })
            .build();

        // Subscribe to gossipsub topics with the network name suffix, and the drand one
        for topic in pubsub_topics(&network_name).chain(drand_topic.clone()) {
            swarm
                .behaviour_mut()
                .subscribe(&topic)
                .with_context(|| format!("Failed to subscribe gossipsub topic {topic}"))?;
        }

        let (network_sender_in, network_receiver_in) = flume::unbounded();
        let (network_sender_out, network_receiver_out) = flume::unbounded();
        let drand_gossip = match drand_topic {
            Some(topic) => {
                let (sender, receiver) = flume::bounded(16);
                Some(DrandGossipQueue {
                    topic: topic.to_string(),
                    sender,
                    receiver,
                    relays: resolve_relays(drand_relays).await,
                })
            }
            None => None,
        };

        // Hint at the multihash which has to go in the `/p2p/<multihash>` part of the
        // peer's multiaddress. Useful if others want to use this node to bootstrap
        // from.
        info!("p2p network peer id: {}", swarm.local_peer_id());

        // Listen on network endpoints before being detached and connecting to any peers.
        for addr in &config.listening_multiaddrs {
            match swarm.listen_on(addr.clone()) {
                Ok(id) => loop {
                    if let SwarmEvent::NewListenAddr {
                        address,
                        listener_id,
                    } = swarm.select_next_some().await
                        && id == listener_id
                    {
                        info!("p2p peer is now listening on: {address}");
                        break;
                    }
                },
                Err(err) => error!("Fail to listen on {addr}: {err}"),
            }
        }

        if swarm.listeners().count() == 0 {
            anyhow::bail!("p2p peer failed to listen on any network endpoints");
        }

        let bootstrap_peers = config
            .bootstrap_peers
            .iter()
            .filter_map(|ma| match ma.iter().last() {
                Some(Protocol::P2p(peer)) => Some((peer, ma.clone())),
                _ => None,
            })
            .collect();

        Ok(Libp2pService {
            swarm,
            bootstrap_peers,
            connection_manager: ConnectionManager::new(config.target_peer_count),
            cs,
            peer_manager,
            network_receiver_in,
            network_sender_in,
            network_receiver_out,
            network_sender_out,
            drand_gossip,
            network_name: network_name.into(),
            genesis_cid,
        })
    }

    /// Starts the libp2p service networking stack. This Future resolves when
    /// shutdown occurs.
    pub async fn run(mut self) -> anyhow::Result<()> {
        info!("Running libp2p service");

        // Bootstrap with Kademlia
        if let Err(e) = self.swarm.behaviour_mut().bootstrap() {
            warn!("Failed to bootstrap with Kademlia: {e:#}");
        }

        // Drand relays never send hello, so the hello timeout would close each connection after 30s,
        // protecting them prevents that, and also keeps them out of pruning and bans
        if let Some(drand) = &self.drand_gossip {
            for peer in drand.relays.keys() {
                self.peer_manager.protect_peer_internally(*peer);
            }
            dial_peers_if_needed(&mut self.swarm, &drand.relays, "drand relay");
        }

        let bitswap_request_manager = self.swarm.behaviour().bitswap.request_manager();
        let mut swarm_stream = self.swarm.fuse();
        let mut network_stream = self.network_receiver_in.stream().fuse();
        let mut interval =
            IntervalStream::new(tokio::time::interval(Duration::from_secs(15))).fuse();
        let pubsub_block_str = PubsubTopic::Blocks.ident(&self.network_name).to_string();
        let pubsub_msg_str = PubsubTopic::Messages.ident(&self.network_name).to_string();

        let (cx_response_tx, cx_response_rx) = flume::unbounded();

        let mut cx_response_rx_stream = cx_response_rx.stream().fuse();
        let mut bitswap_outbound_request_stream =
            bitswap_request_manager.outbound_request_stream().fuse();
        let mut bitswap_serve_response_stream = bitswap_request_manager
            .outbound_serve_response_stream()
            .fuse();
        let mut peer_ops_rx_stream = self.peer_manager.peer_ops_rx().stream().fuse();
        let metrics = if libp2p_metrics_enabled() {
            Some(Metrics::new(&mut crate::metrics::collector_registry()))
        } else {
            None
        };

        const BOOTSTRAP_PEER_DIALER_INTERVAL: tokio::time::Duration =
            tokio::time::Duration::from_secs(60);
        let mut bootstrap_peer_dialer_interval_stream =
            IntervalStream::new(tokio::time::interval_at(
                tokio::time::Instant::now() + BOOTSTRAP_PEER_DIALER_INTERVAL,
                BOOTSTRAP_PEER_DIALER_INTERVAL,
            ))
            .fuse();
        loop {
            select! {
                swarm_event = swarm_stream.next() => match swarm_event {
                    // outbound events
                    Some(SwarmEvent::Behaviour(event)) => {
                        if let Some(m) = &metrics {
                            m.record(&event);
                        }
                        handle_forest_behaviour_event(
                            swarm_stream.get_mut(),
                            &bitswap_request_manager,
                            &self.peer_manager,
                            event,
                            &self.cs,
                            &self.genesis_cid,
                            &self.network_sender_out,
                            cx_response_tx.clone(),
                            &pubsub_block_str,
                            &pubsub_msg_str,
                            self.drand_gossip.as_ref()).await;
                    },
                    Some(SwarmEvent::ConnectionEstablished { peer_id, endpoint, .. }) => {
                        self.connection_manager.on_connection_established(peer_id, endpoint.is_dialer(), Instant::now());
                    },
                    Some(SwarmEvent::ConnectionClosed { peer_id, num_established, .. }) => {
                        self.connection_manager.on_connection_closed(&peer_id, num_established as usize);
                    },
                    None => { break; },
                    _ => { },
                },
                rpc_message = network_stream.next() => match rpc_message {
                    // Inbound messages
                    Some(message) => {
                        handle_network_message(
                            swarm_stream.get_mut(),
                            self.cs.db_owned(),
                            bitswap_request_manager.shallow_clone(),
                            message,
                            &self.network_sender_out,
                            &self.peer_manager).await;
                    }
                    None => { break; }
                },
                interval_event = interval.next() => if interval_event.is_some() {
                    // Print peer count on an interval.
                    trace!("Peers connected: {}", swarm_stream.get_mut().behaviour_mut().peers().len());
                    prune_excess_peers(swarm_stream.get_mut(), &self.connection_manager, &self.peer_manager, &self.bootstrap_peers);
                },
                cs_pair_opt = cx_response_rx_stream.next() => {
                    if let Some((_request_id, channel, cx_response)) = cs_pair_opt {
                        let behaviour = swarm_stream.get_mut().behaviour_mut();
                        if let Err(e) = behaviour.chain_exchange.send_response(channel, cx_response) {
                            debug!("Error sending chain exchange response: {e:?}");
                        }
                    }
                },
                bitswap_outbound_request_opt = bitswap_outbound_request_stream.next() => {
                    if let Some((peer, request)) = bitswap_outbound_request_opt {
                        let bitswap = &mut swarm_stream.get_mut().behaviour_mut().bitswap;
                        bitswap.send_request(&peer, request);
                    }
                }
                bitswap_serve_response_opt = bitswap_serve_response_stream.next() => {
                    if let Some((peer, cid, response)) = bitswap_serve_response_opt {
                        let bitswap = &mut swarm_stream.get_mut().behaviour_mut().bitswap;
                        bitswap.send_response(&peer, (cid, response));
                    }
                }
                peer_ops_opt = peer_ops_rx_stream.next() => {
                    if let Some(peer_ops) = peer_ops_opt {
                        handle_peer_ops(swarm_stream.get_mut(), peer_ops, &self.bootstrap_peers);
                    }
                },
                _ = bootstrap_peer_dialer_interval_stream.next() => {
                    dial_peers_if_needed(swarm_stream.get_mut(), &self.bootstrap_peers, "bootstrap");
                    if let Some(drand) = &self.drand_gossip {
                        dial_peers_if_needed(swarm_stream.get_mut(), &drand.relays, "drand relay");
                    }
                }
            };
        }
        Ok(())
    }

    /// Returns a sender which allows sending messages to the libp2p service.
    pub fn network_sender(&self) -> Sender<NetworkMessage> {
        self.network_sender_in.clone()
    }

    /// Returns a receiver to listen to network events emitted from the service.
    pub fn network_receiver(&self) -> flume::Receiver<NetworkEvent> {
        self.network_receiver_out.clone()
    }

    /// Returns a receiver to listen to the `drand` rounds gossiped to the service, or `None` if
    /// it did not subscribe to a `drand` topic.
    pub fn drand_gossip_receiver(&self) -> Option<flume::Receiver<DrandGossipMessage>> {
        self.drand_gossip
            .as_ref()
            .map(|drand| drand.receiver.clone())
    }

    pub fn peer_manager(&self) -> &Arc<PeerManager> {
        &self.peer_manager
    }
}

fn dial_peers_if_needed(
    swarm: &mut Swarm<ForestBehaviour>,
    peers: &HashMap<PeerId, Multiaddr>,
    kind: &str,
) {
    for (peer, ma) in peers {
        if !swarm.behaviour().peers().contains(peer) {
            info!("Dialing {kind} peer at {ma}");
            if let Err(e) = swarm.dial(ma.clone()) {
                warn!("{e}");
            }
        }
    }
}

fn prune_excess_peers(
    swarm: &mut Swarm<ForestBehaviour>,
    connection_manager: &ConnectionManager,
    peer_manager: &PeerManager,
    bootstrap_peers: &HashMap<PeerId, Multiaddr>,
) {
    let mesh_peers = swarm.behaviour().mesh_peers();
    let peers = connection_manager.peers_to_prune(Instant::now(), |peer| {
        if bootstrap_peers.contains_key(peer)
            || peer_manager.is_peer_protected(peer)
            || mesh_peers.contains(peer)
        {
            PeerValue::Protected
        } else if peer_manager.has_responded(peer) {
            PeerValue::High
        } else {
            PeerValue::Low
        }
    });
    if !peers.is_empty() {
        debug!("Pruning {} excess peers", peers.len());
    }
    for peer in peers {
        let _ = swarm.disconnect_peer_id(peer);
    }
}

fn handle_peer_ops(
    swarm: &mut Swarm<ForestBehaviour>,
    peer_ops: PeerOperation,
    bootstrap_peers: &HashMap<PeerId, Multiaddr>,
) {
    use PeerOperation::*;
    match peer_ops {
        Ban {
            peer,
            user_agent,
            reason,
        } => {
            // Do not ban bootstrap nodes
            if !bootstrap_peers.contains_key(&peer) {
                let user_agent = user_agent.unwrap_or_default();
                debug!(%peer, %user_agent, %reason, "Banning peer");
                swarm.behaviour_mut().blocked_peers.block_peer(peer);
            }
        }
        Unban(peer) => {
            debug!(%peer, "Unbanning peer");
            swarm.behaviour_mut().blocked_peers.unblock_peer(peer);
        }
    }
}

pub(in crate::libp2p) async fn handle_network_message(
    swarm: &mut Swarm<ForestBehaviour>,
    store: impl BitswapStoreReadWrite + ShallowClone,
    bitswap_request_manager: Arc<BitswapRequestManager>,
    message: NetworkMessage,
    network_sender_out: &Sender<NetworkEvent>,
    peer_manager: &PeerManager,
) {
    match message {
        NetworkMessage::PubsubMessage { topic, message } => {
            match swarm.behaviour_mut().publish(topic, message) {
                Ok(_) => (),
                Err(gossipsub::PublishError::Duplicate) => {
                    // Safe to ignore, the message has already been published and deduped by gossipsub, so no need to log this as a warning.
                    // This matches `go-libp2p-pubsub` behavior https://github.com/libp2p/go-libp2p-pubsub/blob/v0.15.0/topic.go#L240-L242
                    debug!("Failed to send gossipsub message: duplicate");
                }
                Err(e) => {
                    warn!("Failed to send gossipsub message: {e:#}");
                }
            }
        }
        NetworkMessage::HelloRequest {
            peer_id,
            request,
            response_channel,
        } => {
            let _request_id =
                swarm
                    .behaviour_mut()
                    .hello
                    .send_request(&peer_id, request, response_channel);
            emit_event(network_sender_out, NetworkEvent::HelloRequestOutbound).await;
        }
        NetworkMessage::ChainExchangeRequest {
            peer_id,
            request,
            response_channel,
        } => {
            let _request_id = swarm.behaviour_mut().chain_exchange.send_request(
                &peer_id,
                request,
                response_channel,
            );
            emit_event(
                network_sender_out,
                NetworkEvent::ChainExchangeRequestOutbound,
            )
            .await;
        }
        NetworkMessage::BitswapRequest {
            cid,
            response_channel,
        } => {
            bitswap_request_manager.get_block(
                store,
                cid,
                BITSWAP_TIMEOUT,
                Some(response_channel),
                None,
            );
        }
        NetworkMessage::GossipVerdict(GossipVerdict {
            message_id,
            source,
            acceptance,
        }) => {
            swarm.behaviour_mut().report_message_validation_result(
                &message_id,
                &source,
                acceptance,
            );
        }
        NetworkMessage::JSONRPCRequest { method } => {
            match method {
                NetRPCMethods::AddrsListen(response_channel) => {
                    let listeners = Swarm::listeners(swarm).cloned().collect();
                    let peer_id = Swarm::local_peer_id(swarm);
                    response_channel.send_or_warn((*peer_id, listeners));
                }
                NetRPCMethods::Peer(response_channel, peer) => {
                    let addresses = swarm.behaviour().peer_addresses().get(&peer).cloned();
                    response_channel.send_or_warn(addresses);
                }
                NetRPCMethods::Peers(response_channel) => {
                    let peer_addresses = swarm.behaviour().peer_addresses();
                    response_channel.send_or_warn(peer_addresses);
                }
                NetRPCMethods::ProtectPeer(tx, peer_ids) => {
                    peer_ids.into_iter().for_each(|peer_id| {
                        peer_manager.protect_peer(peer_id);
                    });
                    tx.send_or_warn(());
                }
                NetRPCMethods::ListProtectedPeers(tx) => {
                    tx.send_or_warn(peer_manager.list_protected_peers());
                }
                NetRPCMethods::UnprotectPeer(tx, peer_ids) => {
                    peer_ids.iter().for_each(|peer_id| {
                        peer_manager.unprotect_peer(peer_id);
                    });
                    tx.send_or_warn(());
                }
                NetRPCMethods::Info(response_channel) => {
                    response_channel.send_or_warn(swarm.network_info().into());
                }
                NetRPCMethods::Connect(response_channel, peer_id, addresses) => {
                    let mut success = false;
                    for mut multiaddr in addresses {
                        multiaddr.push(Protocol::P2p(peer_id));

                        match Swarm::dial(swarm, multiaddr.clone()) {
                            Ok(_) => {
                                info!("Dialed {multiaddr}");
                                success = true;
                                break;
                            }
                            Err(e) => {
                                match e {
                                    DialError::Denied { cause } => {
                                        // try to get a more specific error cause
                                        if let Some(cause) = cause.downcast_ref::<Exceeded>() {
                                            error!(
                                                "Denied dialing (limits exceeded) {multiaddr}: {cause}"
                                            );
                                        } else {
                                            error!("Denied dialing {multiaddr}: {cause}")
                                        }
                                    }
                                    e => {
                                        error!("Failed to dial {multiaddr}: {e}");
                                    }
                                };
                            }
                        };
                    }

                    response_channel.send_or_warn(success);
                }
                NetRPCMethods::Disconnect(response_channel, peer_id) => {
                    let _ = Swarm::disconnect_peer_id(swarm, peer_id);
                    response_channel.send_or_warn(());
                }
                NetRPCMethods::AgentVersion(response_channel, peer_id) => {
                    let agent_version = swarm.behaviour().peer_info(&peer_id).and_then(|info| {
                        info.identify_info
                            .as_ref()
                            .map(|id| id.agent_version.clone())
                    });
                    response_channel.send_or_warn(agent_version);
                }
                NetRPCMethods::AutoNATStatus(response_channel) => {
                    let nat_status = swarm.behaviour().discovery.nat_status();
                    response_channel.send_or_warn(nat_status);
                }
            }
        }
    }
}

async fn handle_discovery_event(
    peer_info_map: &HashMap<PeerId, PeerInfo>,
    discovery_out: DiscoveryEvent,
    network_sender_out: &Sender<NetworkEvent>,
    peer_manager: &PeerManager,
    drand_gossip: Option<&DrandGossipQueue>,
) {
    // `drand` relays are not Filecoin peers: no hello, no chain sync, no protocol bans.
    let is_drand_relay =
        |peer: &PeerId| drand_gossip.is_some_and(|drand| drand.relays.contains_key(peer));
    match discovery_out {
        DiscoveryEvent::PeerConnected(peer_id) => {
            trace!("Peer connected, {peer_id}");
            if !is_drand_relay(&peer_id) {
                emit_event(network_sender_out, NetworkEvent::PeerConnected(peer_id)).await;
            }
        }
        DiscoveryEvent::PeerDisconnected(peer_id) => {
            trace!("Peer disconnected, {peer_id}");
            if !is_drand_relay(&peer_id) {
                emit_event(network_sender_out, NetworkEvent::PeerDisconnected(peer_id)).await;
            }
        }
        DiscoveryEvent::Discovery(discovery_event) => match &*discovery_event {
            DerivedDiscoveryBehaviourEvent::Identify(identify::Event::Received {
                peer_id,
                info,
                ..
            }) => {
                // Relays only speak gossipsub, so the Filecoin protocol checks don't apply.
                if is_drand_relay(peer_id) {
                    return;
                }
                let protocols = HashSet::from_iter(info.protocols.iter().map(|p| p.to_string()));
                if !protocols.contains(super::hello::HELLO_PROTOCOL_NAME) {
                    peer_manager
                        .ban_peer_with_default_duration(
                            *peer_id,
                            "hello protocol unsupported",
                            |p| get_user_agent(peer_info_map, p),
                        )
                        .await;
                } else if !protocols.contains(super::chain_exchange::CHAIN_EXCHANGE_PROTOCOL_NAME) {
                    peer_manager
                        .ban_peer_with_default_duration(
                            *peer_id,
                            "chain exchange protocol unsupported",
                            |p| get_user_agent(peer_info_map, p),
                        )
                        .await;
                }
            }
            DerivedDiscoveryBehaviourEvent::Identify(_) => {}
            _ => {}
        },
    }
}

/// Verdict for a gossiped message.
#[derive(Debug)]
pub struct GossipVerdict {
    pub(crate) message_id: MessageId,
    pub(crate) source: PeerId,
    pub(crate) acceptance: MessageAcceptance,
}

/// Decodes a `gossipsub` message and emits it. Returns its verdict, or `None` for a `drand` round,
/// whose verdict comes later as a [`NetworkMessage::GossipVerdict`].
pub(in crate::libp2p) async fn handle_gossip_event(
    e: gossipsub::Event,
    network_sender_out: &Sender<NetworkEvent>,
    pubsub_block_str: &str,
    pubsub_msg_str: &str,
    drand_gossip: Option<&DrandGossipQueue>,
) -> Option<GossipVerdict> {
    let gossipsub::Event::Message {
        propagation_source: source,
        message_id,
        message,
    } = e
    else {
        return None;
    };
    trace!("Got a Gossip Message from {:?}", source);
    let topic = message.topic.as_str();
    let message = message.data;

    if let Some(drand) = drand_gossip.filter(|drand| drand.topic == topic) {
        let message = DrandGossipMessage {
            message_id,
            source,
            data: message,
        };
        return match drand.sender.try_send(message) {
            Ok(()) => None,
            Err(dropped) => {
                debug!(%source, "drand round dropped, the queue is full");
                Some(GossipVerdict {
                    message_id: dropped.into_inner().message_id,
                    source,
                    acceptance: MessageAcceptance::Ignore,
                })
            }
        };
    }

    let acceptance = if topic == pubsub_block_str {
        match from_slice_with_fallback::<GossipBlock>(&message) {
            Ok(b) => {
                emit_event(
                    network_sender_out,
                    NetworkEvent::PubsubMessage {
                        message: PubsubMessage::Block(b),
                    },
                )
                .await;
                MessageAcceptance::Accept
            }
            Err(e) => {
                warn!("Gossip Block from peer {source:?} could not be deserialized: {e:#}",);
                MessageAcceptance::Ignore
            }
        }
    } else if topic == pubsub_msg_str {
        match from_slice_with_fallback::<SignedMessage>(&message) {
            Ok(m) => {
                emit_event(
                    network_sender_out,
                    NetworkEvent::PubsubMessage {
                        message: PubsubMessage::Message(m),
                    },
                )
                .await;
                MessageAcceptance::Accept
            }
            Err(e) => {
                warn!("Gossip Message from peer {source:?} could not be deserialized: {e:#}");
                MessageAcceptance::Ignore
            }
        }
    } else {
        warn!("Getting gossip messages from unknown topic: {topic}");
        MessageAcceptance::Ignore
    };

    Some(GossipVerdict {
        message_id,
        source,
        acceptance,
    })
}

/// Saturating: these timestamps only feed peer latency estimates, so a skewed clock should degrade
/// those rather than take the node down.
fn nanos_since_unix_epoch() -> u64 {
    u64::try_from(UNIX_EPOCH.elapsed().unwrap_or_default().as_nanos()).unwrap_or(u64::MAX)
}

async fn handle_hello_event(
    peer_info_map: &HashMap<PeerId, PeerInfo>,
    hello: &mut HelloBehaviour,
    event: request_response::Event<HelloRequest, HelloResponse, HelloResponse>,
    peer_manager: &PeerManager,
    genesis_cid: &Cid,
    network_sender_out: &Sender<NetworkEvent>,
) {
    match event {
        request_response::Event::Message { peer, message, .. } => match message {
            request_response::Message::Request {
                request, channel, ..
            } => {
                emit_event(network_sender_out, NetworkEvent::HelloRequestInbound).await;

                let arrival = nanos_since_unix_epoch();

                trace!("Received hello request: {:?}", request);
                if &request.genesis_cid != genesis_cid {
                    peer_manager
                        .ban_peer_with_default_duration(
                            peer,
                            format!(
                                "Genesis hash mismatch: {} received, {genesis_cid} expected",
                                request.genesis_cid
                            ),
                            |p| get_user_agent(peer_info_map, p),
                        )
                        .await;
                } else {
                    let sent = nanos_since_unix_epoch();

                    // Send hello response immediately, no need to have the overhead of emitting
                    // channel and polling future here.
                    if let Err(e) = hello.send_response(channel, HelloResponse { arrival, sent }) {
                        warn!("Failed to send HelloResponse: {e:?}");
                    } else {
                        emit_event(
                            network_sender_out,
                            NetworkEvent::HelloResponseOutbound {
                                source: peer,
                                request,
                            },
                        )
                        .await;
                    }
                }
            }
            request_response::Message::Response {
                request_id,
                response,
            } => {
                emit_event(network_sender_out, NetworkEvent::HelloResponseInbound).await;
                hello.handle_response(&request_id, response).await;
            }
        },
        request_response::Event::OutboundFailure {
            request_id,
            peer,
            error,
            ..
        } => {
            hello.on_outbound_failure(&request_id);
            // Not banned here: this can fail before identify arrives, and only identify can tell crawlers apart.
            peer_manager.mark_peer_bad(peer, format!("Hello outbound failure {error}"));
        }
        request_response::Event::InboundFailure { .. } => {}
        request_response::Event::ResponseSent { .. } => (),
    }
}

async fn handle_ping_event(swarm: &mut Swarm<ForestBehaviour>, ping_event: ping::Event) {
    match ping_event.result {
        Ok(rtt) => {
            trace!(
                "PingSuccess::Ping rtt to {} is {} ms",
                ping_event.peer,
                rtt.as_millis()
            );
        }
        Err(ping::Failure::Unsupported) => {
            debug!(peer=%ping_event.peer, "Ping protocol unsupported");
        }
        Err(ping::Failure::Timeout) => {
            debug!("Ping timeout: {}", ping_event.peer);
            swarm.close_connection(ping_event.connection);
        }
        Err(ping::Failure::Other { error }) => {
            debug!("Ping failure: {error}");
            swarm.close_connection(ping_event.connection);
        }
    }
}

async fn handle_chain_exchange_event(
    chain_exchange: &mut ChainExchangeBehaviour,
    ce_event: request_response::Event<ChainExchangeRequest, ChainExchangeResponse>,
    db: &ChainStore,
    network_sender_out: &Sender<NetworkEvent>,
    cx_response_tx: Sender<(
        request_response::InboundRequestId,
        request_response::ResponseChannel<ChainExchangeResponse>,
        ChainExchangeResponse,
    )>,
) {
    const CHAIN_EXCHANGE_RESPONSE_TIMEOUT: Duration = Duration::from_mins(5);
    match ce_event {
        request_response::Event::Message { peer, message, .. } => match message {
            request_response::Message::Request {
                request,
                channel,
                request_id,
            } => {
                let Some(per_peer_permit) = chain_exchange.try_acquire_peer_permit(peer) else {
                    debug!("Rejecting chain_exchange request from {peer}: per-peer cap reached");
                    let _ = chain_exchange.send_response(
                        channel,
                        ChainExchangeResponse::go_away("per-peer concurrent request cap reached"),
                    );
                    return;
                };
                let Some(global_permit) = chain_exchange.try_acquire_request_permit() else {
                    debug!("Rejecting chain_exchange request from {peer}: global cap reached");
                    let _ = chain_exchange.send_response(
                        channel,
                        ChainExchangeResponse::go_away("global concurrent request cap reached"),
                    );
                    return;
                };

                trace!(
                    "Received chain_exchange request (request_id:{request_id}, peer_id: {peer:?})",
                );
                emit_event(
                    network_sender_out,
                    NetworkEvent::ChainExchangeRequestInbound,
                )
                .await;

                let db = db.shallow_clone();
                tokio::task::spawn(tokio::time::timeout(
                    CHAIN_EXCHANGE_RESPONSE_TIMEOUT,
                    async move {
                        let _per_peer_permit = per_peer_permit;
                        let _global_permit = global_permit;
                        if let Err(e) = cx_response_tx
                            .send_async((
                                request_id,
                                channel,
                                make_chain_exchange_response(&db, &request),
                            ))
                            .await
                        {
                            debug!("Failed to send ChainExchangeResponse: {e}");
                        }
                    },
                ));
            }
            request_response::Message::Response {
                request_id,
                response,
            } => {
                emit_event(
                    network_sender_out,
                    NetworkEvent::ChainExchangeResponseInbound,
                )
                .await;
                chain_exchange
                    .handle_inbound_response(&request_id, response)
                    .await;
            }
        },
        request_response::Event::OutboundFailure {
            request_id, error, ..
        } => {
            chain_exchange.on_outbound_error(&request_id, error);
        }
        request_response::Event::InboundFailure { peer, error, .. } => {
            debug!("ChainExchange inbound error (peer: {peer:?}): {error}");
        }
        request_response::Event::ResponseSent { .. } => {
            emit_event(
                network_sender_out,
                NetworkEvent::ChainExchangeResponseOutbound,
            )
            .await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_forest_behaviour_event(
    swarm: &mut Swarm<ForestBehaviour>,
    bitswap_request_manager: &Arc<BitswapRequestManager>,
    peer_manager: &PeerManager,
    event: ForestBehaviourEvent,
    db: &ChainStore,
    genesis_cid: &Cid,
    network_sender_out: &Sender<NetworkEvent>,
    cx_response_tx: Sender<(
        request_response::InboundRequestId,
        request_response::ResponseChannel<ChainExchangeResponse>,
        ChainExchangeResponse,
    )>,
    pubsub_block_str: &str,
    pubsub_msg_str: &str,
    drand_gossip: Option<&DrandGossipQueue>,
) {
    match event {
        ForestBehaviourEvent::Discovery(discovery_out) => {
            handle_discovery_event(
                &swarm.behaviour().discovery.peer_info,
                discovery_out,
                network_sender_out,
                peer_manager,
                drand_gossip,
            )
            .await
        }
        ForestBehaviourEvent::Gossipsub(e) => {
            if let Some(GossipVerdict {
                message_id,
                source,
                acceptance,
            }) = handle_gossip_event(
                e,
                network_sender_out,
                pubsub_block_str,
                pubsub_msg_str,
                drand_gossip,
            )
            .await
            {
                swarm.behaviour_mut().report_message_validation_result(
                    &message_id,
                    &source,
                    acceptance,
                );
            }
        }
        ForestBehaviourEvent::Hello(rr_event) => {
            let behaviour_mut = swarm.behaviour_mut();
            handle_hello_event(
                &behaviour_mut.discovery.peer_info,
                &mut behaviour_mut.hello,
                rr_event,
                peer_manager,
                genesis_cid,
                network_sender_out,
            )
            .await
        }
        ForestBehaviourEvent::Bitswap(event) => {
            if let Err(e) = bitswap_request_manager.handle_event(
                &mut swarm.behaviour_mut().bitswap,
                db.db(),
                event,
            ) {
                warn!("bitswap: {e:#}");
            }
        }
        ForestBehaviourEvent::Ping(ping_event) => handle_ping_event(swarm, ping_event).await,
        ForestBehaviourEvent::ConnectionLimits(_) => {}
        ForestBehaviourEvent::BlockedPeers(_) => {}
        ForestBehaviourEvent::ChainExchange(ce_event) => {
            handle_chain_exchange_event(
                &mut swarm.behaviour_mut().chain_exchange,
                ce_event,
                db,
                network_sender_out,
                cx_response_tx,
            )
            .await
        }
    }
}

async fn emit_event(sender: &Sender<NetworkEvent>, event: NetworkEvent) {
    if sender.send_async(event).await.is_err() {
        error!("Failed to emit event: Network channel receiver has been dropped");
    }
}

fn get_user_agent(peer_info_map: &HashMap<PeerId, PeerInfo>, peer: &PeerId) -> Option<String> {
    peer_info_map
        .get(peer)
        .and_then(|i| i.identify_info.as_ref())
        .map(|i| i.agent_version.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use libp2p::swarm::{ConnectionId, NetworkBehaviour, dial_opts::DialOpts, dummy};

    #[tokio::test]
    async fn hello_unsupported_protocol_does_not_ban() {
        let peer_manager = Arc::new(PeerManager::default());
        let mut hello =
            HelloBehaviour::new(request_response::Config::default(), peer_manager.clone());
        let peer = PeerId::random();
        let (response_channel, _) = flume::bounded(1);
        let request_id = hello.send_request(&peer, HelloRequest::default(), response_channel);
        let (network_sender_out, _) = flume::unbounded();

        handle_hello_event(
            &HashMap::default(),
            &mut hello,
            request_response::Event::OutboundFailure {
                peer,
                connection_id: ConnectionId::new_unchecked(0),
                request_id,
                error: request_response::OutboundFailure::UnsupportedProtocols,
            },
            &peer_manager,
            &Cid::default(),
            &network_sender_out,
        )
        .await;

        assert!(peer_manager.peer_ops_rx().is_empty());
        assert!(!peer_manager.is_peer_new(&peer));
    }

    fn build_test_swarm<B: NetworkBehaviour>(keypair: Keypair, behaviour: B) -> Swarm<B> {
        SwarmBuilder::with_existing_identity(keypair)
            .with_tokio()
            .with_tcp(
                tcp::Config::default(),
                noise::Config::new,
                yamux::Config::default,
            )
            .unwrap()
            .with_behaviour(|_| behaviour)
            .unwrap()
            .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(60)))
            .build()
    }

    async fn connected_swarm() -> (Swarm<ForestBehaviour>, PeerId, ConnectionId) {
        let keypair = Keypair::generate_ed25519();
        let behaviour = ForestBehaviour::new(
            &keypair,
            &Libp2pConfig::default(),
            &GenesisNetworkName::from("calibnet"),
            None,
            Arc::new(PeerManager::default()),
        )
        .await
        .unwrap();
        let mut swarm = build_test_swarm(keypair, behaviour);
        let mut remote = build_test_swarm(Keypair::generate_ed25519(), dummy::Behaviour);
        let peer = *remote.local_peer_id();
        remote
            .listen_on("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .unwrap();
        let addr = loop {
            if let SwarmEvent::NewListenAddr { address, .. } = remote.select_next_some().await {
                break address;
            }
        };
        tokio::spawn(async move {
            loop {
                remote.select_next_some().await;
            }
        });
        let opts = DialOpts::peer_id(peer).addresses(vec![addr]).build();
        let connection = opts.connection_id();
        swarm.dial(opts).unwrap();
        loop {
            if let SwarmEvent::ConnectionEstablished { connection_id, .. } =
                swarm.select_next_some().await
                && connection_id == connection
            {
                break;
            }
        }
        (swarm, peer, connection)
    }

    async fn closed_within_2s(
        swarm: &mut Swarm<ForestBehaviour>,
        connection: ConnectionId,
    ) -> bool {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let SwarmEvent::ConnectionClosed { connection_id, .. } =
                    swarm.select_next_some().await
                    && connection_id == connection
                {
                    break;
                }
            }
        })
        .await
        .is_ok()
    }

    async fn ping_result_closes_connection(result: Result<Duration, ping::Failure>) -> bool {
        let (mut swarm, peer, connection) = connected_swarm().await;
        handle_ping_event(
            &mut swarm,
            ping::Event {
                peer,
                connection,
                result,
            },
        )
        .await;
        let closed = closed_within_2s(&mut swarm, connection).await;
        assert_eq!(closed, !swarm.is_connected(&peer));
        closed
    }

    #[tokio::test]
    async fn ping_timeout_closes_connection() {
        assert!(ping_result_closes_connection(Err(ping::Failure::Timeout)).await);
    }

    #[tokio::test]
    async fn ping_other_failure_closes_connection() {
        let error = ping::Failure::Other {
            error: "boom".into(),
        };
        assert!(ping_result_closes_connection(Err(error)).await);
    }

    #[tokio::test]
    async fn ping_unsupported_leaves_connection_open() {
        assert!(!ping_result_closes_connection(Err(ping::Failure::Unsupported)).await);
    }

    #[tokio::test]
    async fn ping_success_leaves_connection_open() {
        assert!(!ping_result_closes_connection(Ok(Duration::from_millis(10))).await);
    }
}
