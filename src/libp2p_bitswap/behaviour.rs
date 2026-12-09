// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

use std::{collections::hash_map::Entry, sync::Arc};

use ahash::HashMap;
use libp2p::{
    PeerId,
    request_response::{self, OutboundRequestId, ProtocolSupport},
    swarm::{NetworkBehaviour, THandlerOutEvent, derive_prelude::*},
};
use smallvec::smallvec;

use crate::libp2p_bitswap::{codec::*, request_manager::*, *};
#[cfg(test)]
use crate::prelude::ShallowClone;

/// `libp2p` swarm network behavior event of `bitswap`
pub type BitswapBehaviourEvent = request_response::Event<BitswapMessages, ()>;

/// Per-peer cap on served bytes awaiting send, like `boxo`'s soft `MaxOutstandingBytesPerPeer`: a response is admitted while
/// the peer has nothing outstanding, so any block can be served, and excess responses are dropped rather than deferred.
pub(in crate::libp2p_bitswap) const MAX_OUTSTANDING_SERVED_BYTES_PER_PEER: usize = MAX_BUF_SIZE;

/// Charged on top of each response's payload for the libp2p state it holds while pending, so tiny responses cannot pile up unbounded.
const SERVED_RESPONSE_OVERHEAD: usize = 1024;

/// A `go-bitswap` compatible protocol that is built on top of
/// [`request_response::Behaviour`].
pub struct BitswapBehaviour {
    inner: request_response::Behaviour<BitswapRequestResponseCodec>,
    request_manager: Arc<BitswapRequestManager>,
    outstanding_served_bytes: HashMap<PeerId, usize>,
    served_sizes: HashMap<OutboundRequestId, usize>,
}

impl BitswapBehaviour {
    /// Creates a [`BitswapBehaviour`] instance
    pub fn new(protocols: &[&'static str], cfg: request_response::Config) -> Self {
        assert!(!protocols.is_empty(), "protocols cannot be empty");

        let protocols: Vec<_> = protocols
            .iter()
            .map(|&n| (n, ProtocolSupport::Full))
            .collect();
        BitswapBehaviour {
            inner: request_response::Behaviour::new(protocols, cfg),
            request_manager: Default::default(),
            outstanding_served_bytes: Default::default(),
            served_sizes: Default::default(),
        }
    }

    /// Gets mutable borrow of the inner [`request_response::Behaviour`]
    pub fn inner_mut(&mut self) -> &mut request_response::Behaviour<BitswapRequestResponseCodec> {
        &mut self.inner
    }

    /// Sends a [`BitswapRequest`] to a peer
    pub fn send_request(&mut self, peer: &PeerId, request: BitswapRequest) -> OutboundRequestId {
        if request.cancel {
            metrics::message_counter_outbound_request_cancel().inc();
        } else {
            match request.ty {
                RequestType::Have => metrics::message_counter_outbound_request_have().inc(),
                RequestType::Block => metrics::message_counter_outbound_request_block().inc(),
            };
        }
        self.inner
            .send_request(peer, smallvec![BitswapMessage::Request(request)])
    }

    /// Sends a [`BitswapResponse`] to a peer; returns `None` if the peer already has served bytes outstanding and this response
    /// would take it past [`MAX_OUTSTANDING_SERVED_BYTES_PER_PEER`].
    pub fn send_response(
        &mut self,
        peer: &PeerId,
        (cid, response): (Cid, BitswapResponse),
    ) -> Option<OutboundRequestId> {
        let size = SERVED_RESPONSE_OVERHEAD
            + cid.encoded_len()
            + match &response {
                BitswapResponse::Have(..) => 0,
                BitswapResponse::Block(data) => data.len(),
            };
        let outstanding = self
            .outstanding_served_bytes
            .get(peer)
            .copied()
            .unwrap_or_default();
        if outstanding > 0 && outstanding + size > MAX_OUTSTANDING_SERVED_BYTES_PER_PEER {
            debug!(%peer, %cid, "dropping bitswap response: peer's outstanding served bytes over budget");
            return None;
        }
        match response {
            BitswapResponse::Have(..) => metrics::message_counter_outbound_response_have().inc(),
            BitswapResponse::Block(..) => metrics::message_counter_outbound_response_block().inc(),
        };
        *self.outstanding_served_bytes.entry(*peer).or_default() += size;
        let request_id = self
            .inner
            .send_request(peer, smallvec![BitswapMessage::Response(cid, response)]);
        self.served_sizes.insert(request_id, size);
        Some(request_id)
    }

    fn on_outbound_done(&mut self, peer: &PeerId, request_id: &OutboundRequestId) {
        if let Some(size) = self.served_sizes.remove(request_id)
            && let Entry::Occupied(mut outstanding) = self.outstanding_served_bytes.entry(*peer)
        {
            *outstanding.get_mut() -= size;
            if *outstanding.get() == 0 {
                outstanding.remove();
            }
        }
    }
}

// Request Manager related API(s)
impl BitswapBehaviour {
    /// Gets the associated [`BitswapRequestManager`]
    pub fn request_manager(&self) -> Arc<BitswapRequestManager> {
        self.request_manager.clone()
    }

    /// Hook the `bitswap` network event into its [`BitswapRequestManager`]
    #[cfg(test)]
    pub fn handle_event<S: BitswapStoreRead + ShallowClone + Send + Sync + 'static>(
        &mut self,
        store: &S,
        event: BitswapBehaviourEvent,
    ) -> anyhow::Result<()> {
        self.request_manager
            .clone()
            .handle_event(self, store, event)
    }
}

impl Default for BitswapBehaviour {
    fn default() -> Self {
        // This matches default values in `go-bitswap`
        BitswapBehaviour::new(
            &[
                "/ipfs/bitswap/1.2.0",
                "/ipfs/bitswap/1.1.0",
                "/ipfs/bitswap/1.0.0",
                "/ipfs/bitswap",
            ],
            Default::default(),
        )
    }
}

impl NetworkBehaviour for BitswapBehaviour {
    type ConnectionHandler =
        <request_response::Behaviour<BitswapRequestResponseCodec> as NetworkBehaviour>::ConnectionHandler;

    type ToSwarm =
        <request_response::Behaviour<BitswapRequestResponseCodec> as NetworkBehaviour>::ToSwarm;

    fn handle_established_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        local_addr: &libp2p::Multiaddr,
        remote_addr: &libp2p::Multiaddr,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        self.inner_mut().handle_established_inbound_connection(
            connection_id,
            peer,
            local_addr,
            remote_addr,
        )
    }

    fn handle_established_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        addr: &libp2p::Multiaddr,
        role_override: libp2p::core::Endpoint,
        port_use: PortUse,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        self.inner_mut().handle_established_outbound_connection(
            connection_id,
            peer,
            addr,
            role_override,
            port_use,
        )
    }

    fn handle_pending_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        local_addr: &libp2p::Multiaddr,
        remote_addr: &libp2p::Multiaddr,
    ) -> Result<(), ConnectionDenied> {
        self.inner_mut()
            .handle_pending_inbound_connection(connection_id, local_addr, remote_addr)
    }

    fn handle_pending_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        maybe_peer: Option<PeerId>,
        addresses: &[libp2p::Multiaddr],
        effective_role: libp2p::core::Endpoint,
    ) -> Result<Vec<libp2p::Multiaddr>, ConnectionDenied> {
        self.inner_mut().handle_pending_outbound_connection(
            connection_id,
            maybe_peer,
            addresses,
            effective_role,
        )
    }

    fn on_connection_handler_event(
        &mut self,
        peer_id: PeerId,
        connection_id: ConnectionId,
        event: THandlerOutEvent<Self>,
    ) {
        self.inner_mut()
            .on_connection_handler_event(peer_id, connection_id, event)
    }

    fn on_swarm_event(&mut self, event: FromSwarm) {
        match &event {
            FromSwarm::ConnectionEstablished(e) => {
                self.request_manager.on_peer_connected(e.peer_id);
            }
            FromSwarm::ConnectionClosed(e) => {
                self.request_manager.on_peer_disconnected(&e.peer_id);
            }
            _ => {}
        };

        self.inner_mut().on_swarm_event(event)
    }

    fn poll(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<ToSwarm<Self::ToSwarm, THandlerInEvent<Self>>> {
        let poll = self.inner_mut().poll(cx);
        if let std::task::Poll::Ready(ToSwarm::GenerateEvent(
            request_response::Event::Message {
                peer,
                message: request_response::Message::Response { request_id, .. },
                ..
            }
            | request_response::Event::OutboundFailure {
                peer, request_id, ..
            },
        )) = &poll
        {
            self.on_outbound_done(peer, request_id);
        }
        poll
    }
}
