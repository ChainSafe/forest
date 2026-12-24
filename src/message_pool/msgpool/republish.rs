// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

//! Tracks which CIDs were already broadcast in the current republish cycle
//! and exposes a trigger to wake the republish task early.

use crate::message::{MessageRead as _, SignedMessage};
use crate::message_pool::{
    Error,
    msg_chain::{Chains, MsgChainNode, create_message_chains},
    msgpool::{MIN_GAS, msg_pool::MessagePool},
    provider::Provider,
    utils::get_base_fee_lower_bound,
};
use crate::prelude::*;
use crate::shim::address::Address;
use ahash::{HashMap, HashSet};
use parking_lot::RwLock as SyncRwLock;

const REPUB_TRIGGER_CAPACITY: usize = 1;
const BASE_FEE_LOWER_BOUND_FACTOR: i64 = 10;
const REPUB_MSG_LIMIT: usize = 30;

pub(in crate::message_pool) struct RepublishState {
    republished: SyncRwLock<HashSet<Cid>>,
    trigger: flume::Sender<()>,
}

impl RepublishState {
    pub(in crate::message_pool) fn new() -> (Self, flume::Receiver<()>) {
        let (trigger, rx) = flume::bounded(REPUB_TRIGGER_CAPACITY);
        (
            Self {
                republished: SyncRwLock::default(),
                trigger,
            },
            rx,
        )
    }

    /// Returns `true` if `cid` was seen by the republished state.
    pub(in crate::message_pool) fn was_republished(&self, cid: &Cid) -> bool {
        self.republished.read().contains(cid)
    }

    /// Wake the republish task early.
    pub(in crate::message_pool) fn trigger(&self) -> Result<(), Error> {
        match self.trigger.try_send(()) {
            Ok(()) | Err(flume::TrySendError::Full(_)) => Ok(()),
            Err(flume::TrySendError::Disconnected(_)) => {
                Err(Error::Other("republish receiver dropped".into()))
            }
        }
    }

    pub(in crate::message_pool) fn replace_with<I: IntoIterator<Item = Cid>>(&self, cids: I) {
        let mut set = self.republished.write();
        set.clear();
        set.extend(cids);
    }
}

impl<T: Provider> MessagePool<T> {
    pub(in crate::message_pool) async fn run_republish_cycle(&self) -> Result<(), Error> {
        let ts = self.cur_tipset.read().shallow_clone();

        // The last cycle's messages must not trigger an early republish, even if this one fails.
        self.republish.replace_with([]);

        // Only republish messages from local addresses, i.e., transactions which
        // were sent to this node directly.
        let local: Vec<Address> = self.local_addrs.read().iter().copied().collect();
        let mut pending_map: HashMap<Address, HashMap<u64, SignedMessage>> =
            HashMap::with_capacity(local.len());
        for actor in &local {
            if let Some(mset) = self.pending.snapshot_for(actor)
                && !mset.msgs.is_empty()
            {
                pending_map.insert(*actor, mset.msgs);
            }
        }

        let msgs = if pending_map.is_empty() {
            Vec::new()
        } else {
            let state_root = self.api.state_after(&ts).await?;
            select_messages_to_republish(
                self.api.as_ref(),
                &self.chain_config,
                &ts,
                &state_root,
                pending_map,
            )?
        };

        for m in msgs.iter() {
            self.publish_pubsub(m).await?;
        }

        self.republish.replace_with(msgs.iter().map(|m| m.cid()));

        Ok(())
    }
}

/// Score local senders' pending message chains for the republish broadcast.
///
/// Distinct from the block-producer selection path (`selection.rs`): uses
/// the aggressive [`BASE_FEE_LOWER_BOUND_FACTOR`] of 10 (vs. 100 in the add
/// path) and caps the result at [`REPUB_MSG_LIMIT`] messages. Reads senders
/// from `state_root`, the state after executing `base`.
fn select_messages_to_republish<T>(
    api: &T,
    chain_config: &crate::networks::ChainConfig,
    base: &crate::blocks::Tipset,
    state_root: &Cid,
    pending: HashMap<Address, HashMap<u64, SignedMessage>>,
) -> Result<Vec<SignedMessage>, Error>
where
    T: Provider,
{
    let mut msgs: Vec<SignedMessage> = vec![];

    let base_fee = api.chain_compute_base_fee(base)?;
    let base_fee_lower_bound = get_base_fee_lower_bound(&base_fee, BASE_FEE_LOWER_BOUND_FACTOR);

    let mut chains = Chains::new();
    for (actor, mset) in pending.iter() {
        create_message_chains(
            |a| api.get_actor_at(a, state_root),
            actor,
            mset,
            &base_fee_lower_bound,
            base,
            &mut chains,
            chain_config,
        )?;
    }

    if chains.is_empty() {
        return Ok(msgs);
    }

    chains.sort();

    let mut gas_limit = crate::shim::econ::BLOCK_GAS_LIMIT;
    let mut i = 0;
    'l: while let Some(chain) = chains.get_mut_at(i) {
        // we can exceed this if we have picked (some) longer chain already
        if msgs.len() > REPUB_MSG_LIMIT {
            break;
        }

        if gas_limit <= MIN_GAS {
            break;
        }

        // check if chain has been invalidated
        if !chain.valid {
            i += 1;
            continue;
        }

        // check if fits in block
        if chain.gas_limit <= gas_limit {
            // check the baseFee lower bound -- only republish messages that can be included
            // in the chain within the next 20 blocks.
            for m in chain.msgs.iter() {
                if *m.gas_fee_cap() < base_fee_lower_bound {
                    let key = chains.get_key_at(i);
                    chains.invalidate(key);
                    continue 'l;
                }
                gas_limit = gas_limit.saturating_sub(m.gas_limit());
                msgs.push(m.clone());
            }

            i += 1;
            continue;
        }

        // we can't fit the current chain but there is gas to spare
        // trim it and push it down
        chains.trim_msgs_at(i, gas_limit, REPUB_MSG_LIMIT, &base_fee);
        chains.push_down(i, MsgChainNode::before);
    }

    if msgs.len() > REPUB_MSG_LIMIT {
        msgs.truncate(REPUB_MSG_LIMIT);
    }

    Ok(msgs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key_management::{KeyStore, KeyStoreConfig, Wallet};
    use crate::message_pool::msgpool::test_provider::{TestApi, mock_block};
    use crate::shim::{crypto::SignatureType, econ::TokenAmount, message::Message};

    fn chains_from_perfs(perfs: &[f64]) -> Chains {
        let mut chains = Chains::new();
        let mut key_vec = Vec::with_capacity(perfs.len());
        for (i, &p) in perfs.iter().enumerate() {
            let node = MsgChainNode {
                gas_perf: p,
                gas_reward: TokenAmount::from_atto(i as u64 + 1),
                ..Default::default()
            };
            chains.push_with(node, &mut key_vec);
        }
        chains.key_vec = key_vec;
        chains
    }

    #[test]
    fn push_down_restores_compare_order() {
        let mut chains = chains_from_perfs(&[5.0, 1.0, 4.0, 3.0]);
        chains.push_down(1, MsgChainNode::before);
        let perfs: Vec<f64> = (0..chains.len()).map(|i| chains[i].gas_perf).collect();
        assert_eq!(perfs, vec![5.0, 4.0, 3.0, 1.0]);
    }

    #[test]
    fn republish_prefers_best_chains() {
        let api = TestApi::default();
        let mut pending = HashMap::default();
        let mut addrs = vec![];
        for premium in [100_000u64, 300_000, 200_000] {
            let mut wallet = Wallet::new(KeyStore::new(KeyStoreConfig::Memory).unwrap());
            let addr = wallet.generate_addr(SignatureType::Secp256k1).unwrap();
            api.set_state_balance_raw(&addr, TokenAmount::from_whole(1));
            let msgs = (0..20)
                .map(|sequence| {
                    let m = Message::builder()
                        .from(addr)
                        .sequence(sequence)
                        .gas_limit(7_000_000)
                        .gas_fee_cap(TokenAmount::from_atto(premium + 100))
                        .gas_premium(TokenAmount::from_atto(premium))
                        .build();
                    (sequence, SignedMessage::mock_bls_signed_message(m))
                })
                .collect();
            pending.insert(addr, msgs);
            addrs.push(addr);
        }
        let ts = crate::blocks::Tipset::from(mock_block(1, 1));

        let msgs = select_messages_to_republish(&api, &Default::default(), &ts, pending).unwrap();

        // Output of Lotus v1.36.2 `republishPendingMessages` for the same pool, see <https://github.com/filecoin-project/lotus/blob/v1.36.2/chain/messagepool/repub.go#L23>
        let senders = msgs
            .iter()
            .map(|m| addrs.iter().position(|a| *a == m.from()).unwrap())
            .collect_vec();
        assert_eq!(
            senders,
            [vec![1; 20], vec![2; REPUB_MSG_LIMIT - 20]].concat()
        );
    }

    #[test]
    fn was_republished_reflects_replace_with() {
        let (state, _rx) = RepublishState::new();
        let cid = Cid::default();

        assert!(
            !state.was_republished(&cid),
            "fresh state should not contain any CIDs",
        );

        state.replace_with([cid]);
        assert!(
            state.was_republished(&cid),
            "replace_with should populate the set",
        );

        state.replace_with(std::iter::empty());
        assert!(
            !state.was_republished(&cid),
            "replace_with with empty iter should clear the set",
        );
    }

    #[test]
    fn trigger_succeeds_when_receiver_is_alive() {
        let (state, rx) = RepublishState::new();
        state.trigger().expect("send should succeed");
        rx.try_recv()
            .expect("trigger should be observable on the receiver");
    }

    #[test]
    fn trigger_drops_silently_when_buffer_full() {
        let (state, _rx) = RepublishState::new();
        state.trigger().expect("first trigger should send");
        // Buffer (capacity 1) is now full; a second trigger must coalesce
        // silently instead of failing head_change.
        state
            .trigger()
            .expect("overflow trigger should be dropped silently");
    }

    #[test]
    fn trigger_errors_when_receiver_disconnected() {
        let (state, rx) = RepublishState::new();
        drop(rx);
        let err = state
            .trigger()
            .expect_err("disconnected receiver should surface as an error");
        assert!(matches!(err, Error::Other(_)));
    }
}
