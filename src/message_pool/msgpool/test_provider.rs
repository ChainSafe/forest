// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

//! Contains mock implementations for testing internal `MessagePool` APIs

use std::convert::TryFrom;
use std::sync::Arc;

use crate::blocks::{
    CachingBlockHeader, ElectionProof, RawBlockHeader, Ticket, Tipset, TipsetKey, VRFProof,
};
use crate::chain::HeadChanges;
use crate::cid_collections::CidHashMap;
use crate::message::{ChainMessage, MessageRead as _, SignedMessage};
use crate::message_pool::{Error, provider::Provider};
use crate::shim::{address::Address, econ::TokenAmount, message::Message, state_tree::ActorState};
use crate::utils::publisher::Publisher;
use ahash::HashMap;
use cid::Cid;
use num::BigInt;
use parking_lot::Mutex;

/// Structure used for creating a provider when writing tests involving message
/// pool
pub struct TestApi {
    pub inner: Mutex<TestApiInner>,
    pub head_changes: Publisher<HeadChanges>,
}

#[derive(Default)]
pub struct TestApiInner {
    bmsgs: CidHashMap<Vec<SignedMessage>>,
    state_sequence: HashMap<Address, u64>,
    balances: HashMap<Address, TokenAmount>,
    tipsets: Vec<Tipset>,
    max_actor_pending_messages: u64,
    /// Maps ID addresses to their key (deterministic) addresses, simulating
    /// the state tree's address resolution.
    key_address_mapping: HashMap<Address, Address>,
    /// The tipsets `state_after` executed, keyed by the state root it returned.
    executed: HashMap<Cid, Tipset>,
    /// Makes `state_after` fail, as when a tipset cannot be executed.
    fail_execution: bool,
}

impl Default for TestApi {
    /// Create a new `TestApi`
    fn default() -> Self {
        TestApi {
            inner: Mutex::new(TestApiInner {
                max_actor_pending_messages: 20000,
                ..TestApiInner::default()
            }),
            head_changes: Publisher::default(),
        }
    }
}

impl TestApi {
    /// Constructor for a `TestApi` with custom number of max pending messages
    pub fn with_max_actor_pending_messages(max_actor_pending_messages: u64) -> Self {
        TestApi {
            inner: Mutex::new(TestApiInner {
                max_actor_pending_messages,
                ..TestApiInner::default()
            }),
            head_changes: Publisher::default(),
        }
    }

    /// Set the state sequence for an Address for `TestApi`
    pub fn set_state_sequence(&self, addr: &Address, sequence: u64) {
        self.inner.lock().set_state_sequence(addr, sequence)
    }

    /// Set the state balance for an Address for `TestApi`
    pub fn set_state_balance_raw(&self, addr: &Address, bal: TokenAmount) {
        self.inner.lock().set_state_balance_raw(addr, bal)
    }

    /// Set the block messages for `TestApi`
    pub fn set_block_messages(&self, h: &CachingBlockHeader, msgs: Vec<SignedMessage>) {
        self.inner.lock().set_block_messages(h, msgs)
    }

    /// Set the heaviest tipset for `TestApi`
    pub fn set_heaviest_tipset(&self, ts: Tipset) {
        self.head_changes.publish(HeadChanges {
            applies: vec![ts],
            reverts: vec![],
        });
    }

    pub fn next_block(&self) -> CachingBlockHeader {
        self.inner.lock().next_block()
    }

    /// Register an ID address -> key address mapping so that `resolve_to_key`
    /// and `get_actor_at` behave as if the state tree contains this binding.
    pub fn set_key_address_mapping(&self, id_addr: &Address, key_addr: &Address) {
        self.inner
            .lock()
            .key_address_mapping
            .insert(*id_addr, *key_addr);
    }

    /// Makes every later `state_after` call fail.
    pub fn fail_execution(&self) {
        self.inner.lock().fail_execution = true;
    }

    /// Returns how many distinct tipsets `state_after` executed.
    pub fn executed_tipsets(&self) -> usize {
        self.inner.lock().executed.len()
    }
}

impl TestApiInner {
    /// Resolve an address through the key mapping, returning the address
    /// unchanged if no mapping exists.
    fn resolve_addr(&self, addr: &Address) -> Address {
        self.key_address_mapping.get(addr).copied().unwrap_or(*addr)
    }

    /// Set the state sequence for an Address for `TestApi`
    pub fn set_state_sequence(&mut self, addr: &Address, sequence: u64) {
        self.state_sequence.insert(*addr, sequence);
    }

    /// Set the state balance for an Address for `TestApi`
    pub fn set_state_balance_raw(&mut self, addr: &Address, bal: TokenAmount) {
        self.balances.insert(*addr, bal);
    }

    /// Set the block messages for `TestApi`
    pub fn set_block_messages(&mut self, h: &CachingBlockHeader, msgs: Vec<SignedMessage>) {
        self.bmsgs.insert(*h.cid(), msgs);
        self.tipsets.push(Tipset::from(h))
    }

    pub fn next_block(&mut self) -> CachingBlockHeader {
        match self.tipsets.last() {
            Some(ts) => mock_block_with_parents(ts, 1, 1),
            None => mock_block_with_parents(&Tipset::from(mock_block(1, 1)), 1, 1),
        }
    }
}

impl Provider for TestApi {
    fn subscribe_head_changes(&self) -> flume::Receiver<HeadChanges> {
        self.head_changes.subscribe()
    }

    fn get_heaviest_tipset(&self) -> Tipset {
        Tipset::from(create_header(1))
    }

    fn put_message(&self, _msg: &ChainMessage) -> Result<Cid, Error> {
        Ok(Cid::default())
    }

    /// Returns the configured actor; for a root returned by `state_after`, the sequence also counts
    /// the sender's messages in that tipset.
    fn get_actor_at(&self, addr: &Address, state_root: &Cid) -> Result<ActorState, Error> {
        let inner = self.inner.lock();
        let canonical = inner.resolve_addr(addr);
        let mut msgs: Vec<SignedMessage> = Vec::new();
        if let Some(ts) = inner.executed.get(state_root) {
            for b in ts.block_headers() {
                if let Some(ms) = inner.bmsgs.get(b.cid()) {
                    for m in ms {
                        if inner.resolve_addr(&m.from()) == canonical {
                            msgs.push(m.clone());
                        }
                    }
                }
            }
        }
        let balance = match inner.balances.get(&canonical) {
            Some(b) => b.clone(),
            None => TokenAmount::from_atto(10_000_000_000_u64),
        };

        msgs.sort_by_key(|m| m.sequence());
        let mut sequence: u64 = inner
            .state_sequence
            .get(&canonical)
            .copied()
            .unwrap_or_default();
        for m in msgs {
            if m.sequence() != sequence {
                break;
            }
            sequence += 1;
        }
        let actor = ActorState::new(
            // Account Actor code (v10, calibnet)
            Cid::try_from("bafk2bzacebhfuz3sv7duvk653544xsxhdn4lsmy7ol7k6gdgancyctvmd7lnq")
                .unwrap(),
            Cid::default(),
            balance,
            sequence,
            None,
        );

        Ok(actor)
    }

    async fn state_after(&self, ts: &Tipset) -> Result<Cid, Error> {
        let mut inner = self.inner.lock();
        if inner.fail_execution {
            return Err(Error::Other("tipset execution failed".into()));
        }
        let state_root = ts.key().cid()?;
        inner.executed.insert(state_root, ts.clone());
        Ok(state_root)
    }

    fn messages_for_block(
        &self,
        h: &CachingBlockHeader,
    ) -> Result<(Vec<Message>, Vec<SignedMessage>), Error> {
        // Like the chain store, a block carries its BLS messages unsigned.
        let (bls, signed): (Vec<_>, Vec<_>) = self
            .inner
            .lock()
            .bmsgs
            .get(h.cid())
            .into_iter()
            .flatten()
            .cloned()
            .partition(SignedMessage::is_bls);
        Ok((
            bls.into_iter().map(SignedMessage::into_message).collect(),
            signed,
        ))
    }

    fn load_tipset(&self, tsk: &TipsetKey) -> Result<Tipset, Error> {
        let inner = self.inner.lock();
        for ts in &inner.tipsets {
            if tsk == ts.key() {
                return Ok(ts.clone());
            }
        }
        Err(Error::InvalidToAddr)
    }

    fn chain_compute_base_fee(&self, _ts: &Tipset) -> Result<TokenAmount, Error> {
        Ok(TokenAmount::from_atto(100))
    }

    fn resolve_to_deterministic_address_at_finality(
        &self,
        addr: &Address,
        _ts: &Tipset,
    ) -> Result<Address, Error> {
        Ok(self.inner.lock().resolve_addr(addr))
    }

    fn messages_for_tipset(&self, ts: &Tipset) -> Result<Arc<Vec<ChainMessage>>, Error> {
        let inner = self.inner.lock();
        let mut msgs = Vec::new();
        for b in ts.block_headers() {
            if let Some(ms) = inner.bmsgs.get(b.cid()) {
                for m in ms {
                    msgs.push(ChainMessage::Signed(Arc::new(m.clone())));
                }
            }
        }
        Ok(Arc::new(msgs))
    }

    fn max_actor_pending_messages(&self) -> u64 {
        self.inner.lock().max_actor_pending_messages
    }
}

pub fn create_header(weight: u64) -> CachingBlockHeader {
    CachingBlockHeader::new(RawBlockHeader {
        miner_address: Address::new_id(0),
        weight: BigInt::from(weight),
        ..Default::default()
    })
}

pub fn mock_block(weight: u64, ticket_sequence: u64) -> CachingBlockHeader {
    let addr = Address::new_id(1234561);
    let c = Cid::try_from("bafyreicmaj5hhoy5mgqvamfhgexxyergw7hdeshizghodwkjg6qmpoco7i").unwrap();

    let fmt_str = format!("===={ticket_sequence}=====");
    let ticket = Ticket::new(VRFProof::new(fmt_str.clone().into_bytes()));
    let election_proof = ElectionProof {
        win_count: 0,
        vrfproof: VRFProof::new(fmt_str.into_bytes()),
    };
    let weight_inc = BigInt::from(weight);
    CachingBlockHeader::new(RawBlockHeader {
        miner_address: addr,
        election_proof: Some(election_proof),
        ticket: Some(ticket),
        message_receipts: c,
        messages: c,
        state_root: c,
        weight: weight_inc,
        ..Default::default()
    })
}

pub fn mock_block_with_parents(
    parents: &Tipset,
    weight: u64,
    ticket_sequence: u64,
) -> CachingBlockHeader {
    let addr = Address::new_id(1234561);
    let c = Cid::try_from("bafyreicmaj5hhoy5mgqvamfhgexxyergw7hdeshizghodwkjg6qmpoco7i").unwrap();

    let height = parents.epoch() + 1;

    let mut weight_inc = BigInt::from(weight);
    weight_inc = &parents.block_headers().first().weight + weight_inc;
    let fmt_str = format!("===={ticket_sequence}=====");
    let ticket = Ticket::new(VRFProof::new(fmt_str.clone().into_bytes()));
    let election_proof = ElectionProof {
        win_count: 0,
        vrfproof: VRFProof::new(fmt_str.into_bytes()),
    };
    CachingBlockHeader::new(RawBlockHeader {
        miner_address: addr,
        election_proof: Some(election_proof),
        ticket: Some(ticket),
        parents: parents.key().clone(),
        message_receipts: c,
        messages: c,
        state_root: parents.block_headers().first().state_root,
        weight: weight_inc,
        epoch: height,
        ..Default::default()
    })
}
