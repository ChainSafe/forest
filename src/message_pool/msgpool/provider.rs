// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

use crate::blocks::{CachingBlockHeader, Tipset, TipsetKey};
use crate::chain::{AtFinalityResolution, ChainStore, HeadChanges};
use crate::message::{ChainMessage, SignedMessage};
use crate::message_pool::errors::Error;
use crate::message_pool::msg_pool::{
    MAX_ACTOR_PENDING_MESSAGES, MAX_UNTRUSTED_ACTOR_PENDING_MESSAGES,
};
use crate::networks::Height;
use crate::prelude::*;
use crate::shim::{
    address::Address,
    econ::TokenAmount,
    message::Message,
    state_tree::{ActorState, StateTree},
};
use crate::state_manager::StateManager;
use crate::utils::db::CborStoreExt;
use auto_impl::auto_impl;

/// Provider Trait. This trait will be used by the message pool to interact with
/// some medium in order to do the operations that are listed below that are
/// required for the message pool.
#[auto_impl(Arc)]
pub trait Provider {
    /// Update `Mpool`'s `cur_tipset` whenever there is a change to the provider
    fn subscribe_head_changes(&self) -> flume::Receiver<HeadChanges>;
    /// Get the heaviest Tipset in the provider
    fn get_heaviest_tipset(&self) -> Tipset;
    /// Add a message to the `MpoolProvider`, return either Cid or Error
    /// depending on successful put
    fn put_message(&self, msg: &ChainMessage) -> Result<Cid, Error>;
    /// Returns the actor at `addr` in the state rooted at `state_root`, or an error if either is
    /// missing.
    fn get_actor_at(&self, addr: &Address, state_root: &Cid) -> Result<ActorState, Error>;
    /// Returns the root of the state after executing `ts`, executing `ts` when no result is stored.
    fn state_after(&self, ts: &Tipset) -> impl Future<Output = Result<Cid, Error>> + Send;
    /// Return the signed messages for given block header
    fn messages_for_block(
        &self,
        h: &CachingBlockHeader,
    ) -> Result<(Vec<Message>, Vec<SignedMessage>), Error>;
    /// Return a tipset given the tipset keys from the `ChainStore`
    fn load_tipset(&self, tsk: &TipsetKey) -> Result<Tipset, Error>;
    /// Computes the base fee
    fn chain_compute_base_fee(&self, ts: &Tipset) -> Result<TokenAmount, Error>;
    /// Similar to [`crate::state_manager::StateManager::resolve_to_deterministic_address`] but fails if the ID address being resolved isn't reorg-stable yet.
    /// It should not be used for consensus-critical subsystems.
    fn resolve_to_deterministic_address_at_finality(
        &self,
        addr: &Address,
        ts: &Tipset,
    ) -> Result<Address, Error>;
    /// Return all messages included in the given tipset.
    fn messages_for_tipset(&self, ts: &Tipset) -> Result<Arc<Vec<ChainMessage>>, Error>;
    // Get max number of messages per actor in the pool
    fn max_actor_pending_messages(&self) -> u64 {
        MAX_ACTOR_PENDING_MESSAGES
    }
    // Get max number of messages per actor in the pool for untrusted sources
    fn max_untrusted_actor_pending_messages(&self) -> u64 {
        MAX_UNTRUSTED_ACTOR_PENDING_MESSAGES
    }
}

/// Supplies the message pool with chain data from the chain store and with the state from the
/// state manager.
pub struct MpoolProvider {
    state_manager: StateManager,
}

impl MpoolProvider {
    /// Returns a provider that reads through `state_manager` and its chain store.
    pub fn new(state_manager: StateManager) -> Self {
        Self { state_manager }
    }

    fn chain_store(&self) -> &ChainStore {
        self.state_manager.chain_store()
    }
}

impl Provider for MpoolProvider {
    fn subscribe_head_changes(&self) -> flume::Receiver<HeadChanges> {
        self.chain_store().subscribe_head_changes()
    }

    fn get_heaviest_tipset(&self) -> Tipset {
        self.chain_store().heaviest_tipset()
    }

    fn put_message(&self, msg: &ChainMessage) -> Result<Cid, Error> {
        let cid = self
            .chain_store()
            .db()
            .put_cbor_default(msg)
            .map_err(|err| Error::Other(err.to_string()))?;
        Ok(cid)
    }

    fn get_actor_at(&self, addr: &Address, state_root: &Cid) -> Result<ActorState, Error> {
        let state = StateTree::new_from_root(self.chain_store().db(), state_root)
            .map_err(|e| Error::Other(e.to_string()))?;
        Ok(state.get_required_actor(addr)?)
    }

    async fn state_after(&self, ts: &Tipset) -> Result<Cid, Error> {
        Ok(self.state_manager.load_tipset_state(ts).await?.state_root)
    }

    fn messages_for_block(
        &self,
        h: &CachingBlockHeader,
    ) -> Result<(Vec<Message>, Vec<SignedMessage>), Error> {
        crate::chain::block_messages(self.chain_store().db(), h).map_err(|err| err.into())
    }

    fn load_tipset(&self, tsk: &TipsetKey) -> Result<Tipset, Error> {
        Ok(self.chain_store().chain_index().load_required_tipset(tsk)?)
    }

    fn chain_compute_base_fee(&self, ts: &Tipset) -> Result<TokenAmount, Error> {
        let smoke_height = self.chain_store().chain_config().epoch(Height::Smoke);
        let firehorse_height = self.chain_store().chain_config().epoch(Height::FireHorse);
        crate::chain::compute_base_fee(self.chain_store().db(), ts, smoke_height, firehorse_height)
            .map_err(|err| err.into())
    }

    fn resolve_to_deterministic_address_at_finality(
        &self,
        addr: &Address,
        ts: &Tipset,
    ) -> Result<Address, Error> {
        self.chain_store()
            .resolve_to_deterministic_address_at_finality(addr, ts)
            .map(AtFinalityResolution::into_address)
            .map_err(|e| Error::Other(e.to_string()))
    }

    fn messages_for_tipset(&self, ts: &Tipset) -> Result<Arc<Vec<ChainMessage>>, Error> {
        self.chain_store()
            .messages_for_tipset(ts)
            .map_err(Into::into)
    }
}

pub trait ProviderExt {
    /// Non-blocking version of [`Provider::resolve_to_deterministic_address_at_finality`]
    async fn resolve_to_deterministic_address_at_finality_async(
        &self,
        addr: Address,
        ts: Tipset,
    ) -> Result<Address, Error>;
}

impl<T> ProviderExt for T
where
    T: Provider + ShallowClone + Send + Sync + 'static,
{
    async fn resolve_to_deterministic_address_at_finality_async(
        &self,
        addr: Address,
        ts: Tipset,
    ) -> Result<Address, Error> {
        let this = self.shallow_clone();
        tokio::task::spawn_blocking(move || {
            this.resolve_to_deterministic_address_at_finality(&addr, &ts)
        })
        .await
        .context("tokio join error")?
    }
}
