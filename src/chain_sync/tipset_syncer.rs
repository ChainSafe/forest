// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

use crate::chain_sync::BadBlockCache;
use crate::db::DbImpl;
use crate::networks::Height;
use crate::prelude::*;
use crate::shim::clock::ALLOWABLE_CLOCK_DRIFT;
use crate::shim::crypto::SignatureType;
use crate::shim::version::NetworkVersion;
use crate::shim::{
    address::Address,
    crypto::verify_bls_aggregate,
    econ::BLOCK_GAS_LIMIT,
    gas::{PriceList, price_list_by_network_version},
    state_tree::StateTree,
};
use crate::state_manager::ExecutedTipset;
use crate::state_manager::{Error as StateManagerError, StateManager, utils::is_valid_for_sending};
use crate::utils::time;
use crate::{
    blocks::{Block, CachingBlockHeader, Error as ForestBlockError, FullTipset, Tipset},
    fil_cns::{self, FilecoinConsensus, FilecoinConsensusError},
};
use crate::{
    chain::{ChainStore, Error as ChainStoreError},
    metrics::HistogramTimerExt,
};
use crate::{
    eth::is_valid_eth_tx_for_sending,
    message::{MessageRead, valid_for_block_inclusion},
};
use ahash::HashMap;
use futures::TryFutureExt;
use nunny::Vec as NonEmpty;
use thiserror::Error;
use tokio::task::JoinSet;
use tracing::{trace, warn};

use crate::chain_sync::{consensus::collect_errs, metrics, validation::TipsetValidator};

#[derive(Debug, Error)]
pub enum TipsetSyncerError {
    #[error("Block must have a signature")]
    BlockWithoutSignature,
    #[error("Block without BLS aggregate signature")]
    BlockWithoutBlsAggregate,
    #[error("Block received from the future: now = {0}, block = {1}")]
    TimeTravellingBlock(u64, u64),
    #[error("Validation error: {0}")]
    Validation(String),
    /// Locally computed parent state or receipt root does not match the block header.
    /// Distinct from [`Self::Validation`] so the chain follower can repair locally
    /// corrupted inputs (e.g. a stale tipset lookup entry) before treating the block as bad.
    #[error("Parent chain state mismatch: {0}")]
    ParentChainStateMismatch(String),
    #[error("Processing error: {0}")]
    Calculation(String),
    #[error("Chain store error: {0}")]
    ChainStore(#[from] ChainStoreError),
    #[error("StateManager error: {0}")]
    StateManager(#[from] StateManagerError),
    #[error("Block error: {0}")]
    BlockError(#[from] ForestBlockError),
    #[error("Querying tipsets from the network failed: {0}")]
    NetworkTipsetQueryFailed(String),
    #[error("BLS aggregate signature {0} was invalid for msgs {1}")]
    BlsAggregateSignatureInvalid(String, String),
    #[error("Message signature invalid: {0}")]
    MessageSignatureInvalid(String),
    #[error("Block message root does not match: expected {0}, computed {1}")]
    BlockMessageRootInvalid(String, String),
    #[error("Computing message root failed: {0}")]
    ComputingMessageRoot(String),
    #[error("Resolving address from message failed: {0}")]
    ResolvingAddressFromMessage(String),
    #[error("Loading tipset parent from the store failed: {0}")]
    TipsetParentNotFound(ChainStoreError),
    #[error("Consensus error: {0}")]
    ConsensusError(FilecoinConsensusError),
    #[error(
        "Block had a signed message at index {0} whose signature type {1} is not allowed in the SECP message list"
    )]
    SecpSignatureTypeInvalid(usize, SignatureType),
}

impl From<tokio::task::JoinError> for TipsetSyncerError {
    fn from(err: tokio::task::JoinError) -> Self {
        TipsetSyncerError::NetworkTipsetQueryFailed(format!("{err}"))
    }
}

impl TipsetSyncerError {
    /// Concatenate all validation error messages into one comma separated
    /// version.
    fn concat(errs: NonEmpty<TipsetSyncerError>) -> Self {
        let msg = errs.iter().map(|e| e.to_string()).collect_vec().join(", ");

        if errs
            .iter()
            .any(|e| matches!(e, TipsetSyncerError::ParentChainStateMismatch(_)))
        {
            TipsetSyncerError::ParentChainStateMismatch(msg)
        } else {
            TipsetSyncerError::Validation(msg)
        }
    }
}

/// Validates full blocks in the tipset in parallel (since the messages are not
/// executed), adding the successful ones to the tipset tracker, and the failed
/// ones to the bad block cache, depending on strategy. Any bad block fails
/// validation.
pub async fn validate_tipset(
    state_manager: &StateManager,
    full_tipset: FullTipset,
    bad_block_cache: Option<BadBlockCache>,
) -> Result<(), TipsetSyncerError> {
    if full_tipset
        .key()
        .eq(state_manager.chain_store().genesis_tipset().key())
    {
        trace!("Skipping genesis tipset validation");
        return Ok(());
    }

    let timer = metrics::TIPSET_PROCESSING_TIME.start_timer();

    let epoch = full_tipset.epoch();
    let parent_state = *full_tipset.parent_state();
    let tipset_key = full_tipset.key();
    trace!("Tipset keys: {tipset_key}");
    let blocks = full_tipset.into_blocks();
    let mut validations = JoinSet::new();
    for b in blocks {
        validations.spawn(validate_block(state_manager.shallow_clone(), Arc::new(b)));
    }

    while let Some(result) = validations.join_next().await {
        match result? {
            Ok(block) => {
                state_manager
                    .chain_store()
                    .add_to_tipset_tracker(block.header());
            }
            Err(boxed) => {
                let (cid, why) = *boxed;
                warn!(
                    "Validating block [CID = {cid}, PARENT_STATE = {parent_state}] in EPOCH = {epoch} failed: {why}",
                );
                match &why {
                    TipsetSyncerError::TimeTravellingBlock(_, _) => {
                        // Do not mark a block as bad for temporary errors.
                        // See <https://github.com/filecoin-project/lotus/blob/v1.34.1/chain/sync.go#L602> in Lotus
                    }
                    _ => {
                        // Do not mark block as bad if the parent state tree does not exist
                        if StateTree::new_from_root(state_manager.db(), &parent_state).is_ok()
                            && let Some(bad_block_cache) = bad_block_cache
                        {
                            bad_block_cache.push(cid);
                        }
                    }
                };
                return Err(why);
            }
        }
    }
    drop(timer);
    Ok(())
}

/// Validate the block according to the rules specific to the consensus being
/// used, and the common rules that pertain to the assumptions of the
/// `ChainSync` protocol.
///
/// Returns the validated block if `Ok`.
/// Returns the block CID (for marking bad) and `Error` if invalid (`Err`).
///
/// Common validation includes:
/// * Sanity checks
/// * Clock drifts
/// * Signatures
/// * Message inclusion (fees, sequences)
/// * Parent related fields: base fee, weight, the state root
/// * NB: This is where the messages in the *parent* tipset are executed.
///
/// Consensus specific validation should include:
/// * Checking that the messages in the block correspond to the agreed upon
///   total ordering
/// * That the block is a deterministic derivative of the underlying consensus
async fn validate_block(
    state_manager: StateManager,
    block: Arc<Block>,
) -> Result<Arc<Block>, Box<(Cid, TipsetSyncerError)>> {
    let consensus = FilecoinConsensus::new(state_manager.beacon_schedule().clone());
    trace!(
        "Validating block: epoch = {}, weight = {}, key = {}",
        block.header().epoch,
        block.header().weight,
        block.header().cid(),
    );
    let chain_store = state_manager.chain_store().shallow_clone();
    let block_cid = block.cid();

    // Check block validation cache in store
    let is_validated = chain_store.is_block_validated(block_cid);
    if is_validated {
        return Ok(block);
    }

    let _timer = metrics::BLOCK_VALIDATION_TIME.start_timer();

    let header = block.header();

    // Check to ensure all optional values exist
    block_sanity_checks(header).map_err(|e| Box::new((*block_cid, e)))?;
    block_timestamp_checks(header).map_err(|e| Box::new((*block_cid, e)))?;

    let base_tipset = chain_store
        .chain_index()
        .load_required_tipset(&header.parents)
        // The parent tipset will always be there when calling validate_block
        // as part of the sync_tipset_range flow because all of the headers in the range
        // have been committed to the store. When validate_block is called from sync_tipset
        // this guarantee does not exist, so we create a specific error to inform the caller
        // not to add this block to the bad blocks cache.
        .map_err(|why| Box::new((*block_cid, TipsetSyncerError::TipsetParentNotFound(why))))?;

    // Retrieve lookback tipset for validation
    let lookback_state = ChainStore::get_lookback_tipset_for_round(
        state_manager.chain_store().chain_index().shallow_clone(),
        state_manager.chain_config().shallow_clone(),
        base_tipset.shallow_clone(),
        block.header().epoch,
    )
    .await
    .map_err(|e| Box::new((*block_cid, e.into())))
    .map(|(_, s)| Arc::new(s))?;

    // Work address needed for async validations, so necessary
    // to do sync to avoid duplication
    let work_addr = state_manager
        .get_miner_work_addr(*lookback_state, &header.miner_address)
        .map_err(|e| Box::new((*block_cid, e.into())))?;

    // Async validations
    let mut validations = JoinSet::new();

    // Check block messages
    validations.spawn(check_block_messages(
        state_manager.shallow_clone(),
        block.shallow_clone(),
        base_tipset.shallow_clone(),
    ));

    // Base fee check
    validations.spawn_blocking({
        let smoke_height = state_manager.chain_config().epoch(Height::Smoke);
        let firehorse_height = state_manager.chain_config().epoch(Height::FireHorse);
        let base_tipset = base_tipset.shallow_clone();
        let block_store = state_manager.db_owned();
        let block = block.shallow_clone();
        move || {
            let base_fee = crate::chain::compute_base_fee(
                &block_store,
                &base_tipset,
                smoke_height,
                firehorse_height,
            )
            .map_err(|e| {
                TipsetSyncerError::Validation(format!("Could not compute base fee: {e}"))
            })?;
            let parent_base_fee = &block.header.parent_base_fee;
            if &base_fee != parent_base_fee {
                return Err(TipsetSyncerError::Validation(format!(
                    "base fee doesn't match: {parent_base_fee} (header), {base_fee} (computed)"
                )));
            }
            Ok(())
        }
    });

    // Parent weight calculation check
    validations.spawn_blocking({
        let block_store = state_manager.db_owned();
        let base_tipset = base_tipset.shallow_clone();
        let weight = header.weight.clone();
        move || {
            let calc_weight = fil_cns::weight(&block_store, &base_tipset).map_err(|e| {
                TipsetSyncerError::Calculation(format!("Error calculating weight: {e:#}"))
            })?;
            if weight != calc_weight {
                return Err(TipsetSyncerError::Validation(format!(
                    "Parent weight doesn't match: {weight} (header), {calc_weight} (computed)"
                )));
            }
            Ok(())
        }
    });

    // State root and receipt root validations
    validations.spawn({
        let state_manager = state_manager.shallow_clone();
        let block = block.shallow_clone();
        async move {
            let header = block.header();
            let ExecutedTipset {
                state_root,
                receipt_root,
                ..
            } = state_manager
                .load_executed_tipset(&base_tipset)
                .await
                .map_err(|e| {
                    TipsetSyncerError::Calculation(format!("Failed to calculate state: {e:#}"))
                })?;

            if state_root != header.state_root {
                return Err(TipsetSyncerError::ParentChainStateMismatch(format!(
                    "Parent state root did not match computed state: {} (header), {} (computed)",
                    header.state_root, state_root,
                )));
            }

            if receipt_root != header.message_receipts {
                return Err(TipsetSyncerError::ParentChainStateMismatch(format!(
                    "Parent receipt root did not match computed root: {} (header), {} (computed)",
                    header.message_receipts, receipt_root
                )));
            }
            Ok(())
        }
    });

    // Block signature check
    validations.spawn_blocking({
        let block = block.shallow_clone();
        move || {
            block.header().verify_signature_against(&work_addr)?;
            Ok(())
        }
    });

    validations.spawn({
        let block = block.shallow_clone();
        async move {
            consensus
                .validate_block(state_manager, block)
                .map_err(|errs| {
                    // NOTE: Concatenating errors here means the wrapper type of error
                    // never surfaces, yet we always pay the cost of the generic argument.
                    // But there's no reason `validate_block` couldn't return a list of all
                    // errors instead of a single one that has all the error messages,
                    // removing the caller's ability to distinguish between them.

                    TipsetSyncerError::concat(
                        errs.into_iter_ne()
                            .map(TipsetSyncerError::ConsensusError)
                            .collect_vec(),
                    )
                })
                .await
        }
    });

    // Collect the errors from the async validations
    if let Err(errs) = collect_errs(validations).await {
        return Err(Box::new((*block_cid, TipsetSyncerError::concat(errs))));
    }

    chain_store.mark_block_as_validated(block_cid);

    Ok(block)
}

/// Runs the per-message checks of [`check_block_messages`], carrying the state they accumulate
/// across a block's messages.
struct MessageChecker {
    price_list: PriceList,
    network_version: NetworkVersion,
    tree: StateTree<DbImpl>,
    sum_gas_limit: u64,
    account_sequences: HashMap<Address, u64>,
}

impl MessageChecker {
    /// Generic over the message so that a block's BLS and `SECP` lists each get a copy specialized
    /// to what they carry: the gas floor is charged over the whole chain message, while the rest of
    /// validation applies to the message the VM executes.
    fn check(&mut self, msg: &impl MessageRead) -> anyhow::Result<()> {
        // Phase 1: Syntactic validation
        let min_gas = self.price_list.on_chain_message(msg.chain_length()?);
        let msg = msg.vm_message();
        valid_for_block_inclusion(msg, min_gas.total(), self.network_version)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        self.sum_gas_limit += msg.gas_limit();
        anyhow::ensure!(
            self.sum_gas_limit <= BLOCK_GAS_LIMIT,
            "block gas limit exceeded"
        );

        // Phase 2: (Partial) Semantic validation
        // Send exists and is an account actor, and sequence is correct.
        // From nv13 the sender is keyed by its resolved ID, as Lotus `checkBlockMessages`.
        // https://github.com/filecoin-project/lotus/blob/0065aa70bb20bf87801b6e96ecb7e7fe707566bd/chain/consensus/common.go#L234-L261
        let sender = if self.network_version >= NetworkVersion::V13 {
            self.tree.lookup_required_id_address(&msg.from())?
        } else {
            msg.from()
        };

        let sequence: u64 = match self.account_sequences.get(&sender) {
            Some(sequence) => *sequence,
            None => {
                let actor = self.tree.get_actor(&sender)?.ok_or_else(|| {
                    anyhow::anyhow!(
                        "Failed to retrieve nonce for addr: Actor does not exist in state"
                    )
                })?;
                anyhow::ensure!(
                    is_valid_for_sending(self.network_version, &actor),
                    "not valid for sending!"
                );
                actor.sequence
            }
        };

        // Sequence equality check
        anyhow::ensure!(
            sequence == msg.sequence(),
            "Message has incorrect sequence (exp: {} got: {})",
            sequence,
            msg.sequence()
        );
        self.account_sequences.insert(sender, sequence + 1);
        Ok(())
    }
}

/// Validate messages in a full block, relative to the parent tipset.
///
/// This includes:
/// * signature checks
/// * gas limits, and prices
/// * account nonce values
/// * the message root in the header
///
/// NB: This loads/computes the state resulting from the execution of the parent
/// tipset.
async fn check_block_messages(
    state_manager: StateManager,
    block: Arc<Block>,
    base_tipset: Tipset,
) -> Result<(), TipsetSyncerError> {
    let network_version = state_manager
        .chain_config()
        .network_version(block.header.epoch);
    let eth_chain_id = state_manager.chain_config().eth_chain_id;

    if let Some(sig) = &block.header().bls_aggregate {
        // Do the initial loop here
        // check block message and signatures in them
        let mut pub_keys = Vec::with_capacity(block.bls_msgs().len());
        let mut cids = Vec::with_capacity(block.bls_msgs().len());
        for m in block.bls_msgs() {
            let pk = state_manager
                .get_bls_public_key(m.from(), &base_tipset)
                .await
                .map_err(|e| TipsetSyncerError::ResolvingAddressFromMessage(format!("{e:#}")))?;
            pub_keys.push(pk);
            cids.push(m.cid().to_bytes());
        }

        if !verify_bls_aggregate(
            &cids.iter().map(|x| x.as_slice()).collect_vec(),
            &pub_keys,
            sig,
        ) {
            return Err(TipsetSyncerError::BlsAggregateSignatureInvalid(
                format!("{sig:?}"),
                format!("{cids:?}"),
            ));
        }
    } else {
        return Err(TipsetSyncerError::BlockWithoutBlsAggregate);
    }

    let ExecutedTipset { state_root, .. } = state_manager
        .load_executed_tipset(&base_tipset)
        .await
        .map_err(|e| TipsetSyncerError::Calculation(format!("Could not update state: {e:#}")))?;
    let tree = StateTree::new_from_root(state_manager.db(), &state_root).map_err(|e| {
        TipsetSyncerError::Calculation(format!(
            "Could not load from new state root in state manager: {e:#}"
        ))
    })?;

    let mut checker = MessageChecker {
        price_list: price_list_by_network_version(network_version),
        network_version,
        tree,
        sum_gas_limit: 0,
        account_sequences: HashMap::default(),
    };

    // Check validity for BLS messages
    for (i, msg) in block.bls_msgs().iter().enumerate() {
        checker.check(msg).map_err(|e| {
            TipsetSyncerError::Validation(format!(
                "Block had invalid BLS message at index {i}: {e:#}"
            ))
        })?;
    }

    // Check validity for SECP messages
    for (i, msg) in block.secp_msgs().iter().enumerate() {
        if network_version >= NetworkVersion::V14
            && !msg.signature().is_valid_secpk_sig_type(network_version)
        {
            return Err(TipsetSyncerError::SecpSignatureTypeInvalid(
                i,
                msg.signature().signature_type(),
            ));
        }
        if msg.signature().signature_type() == SignatureType::Delegated
            && !is_valid_eth_tx_for_sending(eth_chain_id, network_version, msg)
        {
            return Err(TipsetSyncerError::Validation(
                "Network version must be at least NV23 for legacy Ethereum transactions".to_owned(),
            ));
        }
        checker.check(msg).map_err(|e| {
            TipsetSyncerError::Validation(format!(
                "block had an invalid secp message at index {i}: {e:#}"
            ))
        })?;
        // Resolve key address for signature verification
        let key_addr = state_manager
            .resolve_to_deterministic_address_uncached(msg.from(), &base_tipset)
            .await
            .map_err(|e| TipsetSyncerError::ResolvingAddressFromMessage(format!("{e:#}")))?;
        // SecP256K1 Signature validation
        msg.signature()
            .authenticate_msg(eth_chain_id, msg, &key_addr)
            .map_err(|e| TipsetSyncerError::MessageSignatureInvalid(e.to_string()))?;
    }

    // Validate message root from header matches message root
    let msg_root = TipsetValidator::compute_msg_root(
        state_manager.db(),
        block.bls_msgs().iter().map(|m| m.cid()),
        block.secp_msgs().iter().map(|m| m.signed_cid()),
    )
    .map_err(|err| TipsetSyncerError::ComputingMessageRoot(err.to_string()))?;
    if block.header().messages != msg_root {
        return Err(TipsetSyncerError::BlockMessageRootInvalid(
            format!("{:?}", block.header().messages),
            format!("{msg_root:?}"),
        ));
    }

    Ok(())
}

/// Checks optional values in header.
///
/// It only looks for fields which are common to all consensus types.
fn block_sanity_checks(header: &CachingBlockHeader) -> Result<(), TipsetSyncerError> {
    if header.signature.is_none() {
        return Err(TipsetSyncerError::BlockWithoutSignature);
    }
    if header.bls_aggregate.is_none() {
        return Err(TipsetSyncerError::BlockWithoutBlsAggregate);
    }
    Ok(())
}

/// Check the clock drift.
fn block_timestamp_checks(header: &CachingBlockHeader) -> Result<(), TipsetSyncerError> {
    let time_now = time::now_unix_secs();
    if header.timestamp > time_now.saturating_add(ALLOWABLE_CLOCK_DRIFT) {
        return Err(TipsetSyncerError::TimeTravellingBlock(
            time_now,
            header.timestamp,
        ));
    } else if header.timestamp > time_now {
        warn!(
            "Got block from the future, but within clock drift threshold, {} > {}",
            header.timestamp, time_now
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concat_preserves_parent_chain_state_mismatch() {
        let concatenated = TipsetSyncerError::concat(nunny::vec![
            TipsetSyncerError::Validation("a".into()),
            TipsetSyncerError::ParentChainStateMismatch("b".into()),
        ]);
        assert!(matches!(
            concatenated,
            TipsetSyncerError::ParentChainStateMismatch(_)
        ));

        let concatenated =
            TipsetSyncerError::concat(nunny::vec![TipsetSyncerError::Validation("a".into())]);
        assert!(matches!(concatenated, TipsetSyncerError::Validation(_)));
    }

    mod nonce_keying {
        use super::*;
        use crate::db::{DbImpl, MemoryDB};
        use crate::shim::econ::TokenAmount;
        use crate::shim::message::Message;
        use crate::shim::state_tree::{ActorState, StateTree};
        use crate::test_utils::{account_actor_code, resolving_state_tree};
        use rstest::rstest;

        /// Builds a state tree where `f1` resolves (via the init actor's address map) to an account
        /// at an ID address with nonce `base`. Returns the tree and that ID address.
        fn tree_with_account(db: &DbImpl, f1: Address, base: u64) -> (StateTree<DbImpl>, Address) {
            let (mut tree, id) = resolving_state_tree(db, f1);
            tree.set_actor(
                &id,
                ActorState::new(
                    account_actor_code(),
                    Cid::default(),
                    TokenAmount::default(),
                    base,
                    None,
                ),
            )
            .unwrap();
            let root = tree.flush().unwrap();
            (StateTree::new_from_root(db, &root).unwrap(), id)
        }

        fn msg(from: Address, sequence: u64) -> Message {
            Message::builder()
                .to(Address::new_id(99))
                .from(from)
                .sequence(sequence)
                .gas_limit(BLOCK_GAS_LIMIT / 4)
                .build()
        }

        /// One account sends under its key address then its ID address at consecutive nonces. From
        /// nv13 the resolved ID keys both as one sender and the second is accepted; below the gate
        /// raw keying treats them as two senders and the second is rejected.
        #[rstest]
        #[case::nv17_resolves_id(NetworkVersion::V17, true)]
        #[case::nv12_keys_raw_sender(NetworkVersion::V12, false)]
        fn sender_keyed_by_resolved_id_from_nv13(
            #[case] nv: NetworkVersion,
            #[case] second_form_accepted: bool,
        ) {
            let db: DbImpl = Arc::new(MemoryDB::default()).into();
            let f1 = Address::new_secp256k1(&[0x04; 65]).unwrap();
            let (tree, f0) = tree_with_account(&db, f1, 7);
            // The fixture is only meaningful if `f1` actually resolves to the account's ID.
            assert_eq!(tree.lookup_required_id_address(&f1).unwrap(), f0);

            let mut checker = MessageChecker {
                price_list: price_list_by_network_version(nv),
                network_version: nv,
                tree,
                sum_gas_limit: 0,
                account_sequences: HashMap::default(),
            };
            checker.check(&msg(f1, 7)).unwrap();
            assert_eq!(checker.check(&msg(f0, 8)).is_ok(), second_form_accepted);
        }
    }

    mod block_messages {
        use super::*;
        use crate::blocks::RawBlockHeader;
        use crate::db::MemoryDB;
        use crate::message::SignedMessage;
        use crate::networks::ChainConfig;
        use crate::shim::crypto::{BLS_SIG_LEN, SECP_SIG_LEN, Signature};
        use crate::shim::message::Message;
        use crate::shim::state_tree::StateTreeVersion;

        /// Wide enough that the CBOR encoding of the field does not change when the placeholder is
        /// replaced by either of the gas floors under test.
        const GAS_LIMIT_PLACEHOLDER: u64 = 1_000_000;

        fn chain_config() -> Arc<ChainConfig> {
            Arc::new(ChainConfig::default())
        }

        /// An upgrade takes effect at the epoch after the one the schedule names, so the
        /// `Chocolate` epoch itself is still NV13.
        fn last_epoch_before_nv14(chain_config: &ChainConfig) -> ChainEpoch {
            chain_config.epoch(Height::Chocolate)
        }

        fn first_epoch_at_nv14(chain_config: &ChainConfig) -> ChainEpoch {
            last_epoch_before_nv14(chain_config) + 1
        }

        /// The first epoch at NV28, so the floors under test are computed with a price list the
        /// network has actually scheduled.
        fn first_epoch_at_nv28(chain_config: &ChainConfig) -> ChainEpoch {
            chain_config.epoch(Height::FireHorse) + 1
        }

        fn signed_message(gas_limit: u64, signature: Signature) -> SignedMessage {
            SignedMessage::new_unchecked(
                Message::builder()
                    .to(Address::new_id(1))
                    .from(Address::new_id(2))
                    .gas_limit(gas_limit)
                    .build(),
                signature,
            )
        }

        fn secp_message(gas_limit: u64) -> SignedMessage {
            signed_message(gas_limit, Signature::new_secp256k1(vec![0; SECP_SIG_LEN]))
        }

        /// A state manager whose base tipset resolves to an empty state tree, so validation gets
        /// past the state load and into the per-message checks.
        fn empty_state_manager(chain_config: Arc<ChainConfig>) -> (StateManager, Tipset) {
            let db = Arc::new(MemoryDB::default());
            let state_root = StateTree::new(&db, StateTreeVersion::V5)
                .unwrap()
                .flush()
                .unwrap();
            let genesis = CachingBlockHeader::new(RawBlockHeader {
                timestamp: 7777,
                state_root,
                ..Default::default()
            });
            let chain_store = ChainStore::new(db, chain_config, genesis).unwrap();
            let state_manager = StateManager::new(chain_store).unwrap();
            let base_tipset = state_manager.chain_store().heaviest_tipset();
            state_manager.insert_executed_tipset(
                base_tipset.key().clone(),
                ExecutedTipset {
                    state_root,
                    receipt_root: Cid::default(),
                    executed_messages: Arc::new(vec![]),
                },
            );
            (state_manager, base_tipset)
        }

        fn block_with(epoch: ChainEpoch, secp_message: SignedMessage) -> Arc<Block> {
            let messages = TipsetValidator::compute_msg_root(
                &MemoryDB::default(),
                [],
                [secp_message.signed_cid()],
            )
            .unwrap();
            Arc::new(Block {
                header: CachingBlockHeader::new(RawBlockHeader {
                    epoch,
                    bls_aggregate: Some(Signature::new_bls(vec![0; BLS_SIG_LEN])),
                    messages,
                    ..Default::default()
                }),
                bls_messages: vec![],
                secp_messages: vec![Arc::new(secp_message)],
            })
        }

        async fn validate(
            chain_config: Arc<ChainConfig>,
            epoch: ChainEpoch,
            signature: Signature,
        ) -> TipsetSyncerError {
            let (state_manager, base_tipset) = empty_state_manager(chain_config);
            let message = signed_message(u64::from(u32::MAX), signature);
            check_block_messages(state_manager, block_with(epoch, message), base_tipset)
                .await
                .unwrap_err()
        }

        /// Creates f0100 with `key_address` in the base tipset's computed state only, as if executing
        /// the base tipset created it, caches the wrong `cached_address` for f0100, which block
        /// validation must ignore, and returns a message f0100 sends.
        fn sender_created_in_parent_tipset(
            key_address: Address,
            cached_address: Address,
        ) -> (StateManager, Tipset, Message) {
            use crate::shim::econ::TokenAmount;
            use crate::shim::state_tree::ActorState;
            use crate::test_utils::account_actor_code;
            use crate::utils::db::CborStoreExt as _;

            let (state_manager, base_tipset) = empty_state_manager(chain_config());
            let db = state_manager.db();
            let sender = Address::new_id(100);
            let account_state = db
                .put_cbor_default(&fil_actor_account_state::v10::State {
                    address: key_address.into(),
                })
                .unwrap();
            let mut tree = StateTree::new_from_root(db, base_tipset.parent_state()).unwrap();
            assert!(tree.get_actor(&sender).unwrap().is_none());
            tree.set_actor(
                &sender,
                ActorState::new(
                    account_actor_code(),
                    account_state,
                    TokenAmount::default(),
                    0,
                    None,
                ),
            )
            .unwrap();
            state_manager.insert_executed_tipset(
                base_tipset.key().clone(),
                ExecutedTipset {
                    state_root: tree.flush().unwrap(),
                    receipt_root: Cid::default(),
                    executed_messages: Arc::new(vec![]),
                },
            );
            state_manager
                .id_to_deterministic_address_cache()
                .unwrap()
                .insert(sender.id().unwrap(), cached_address);
            let message = Message::builder()
                .from(sender)
                .to(Address::new_id(99))
                .gas_limit(1_000_000)
                .build();
            (state_manager, base_tipset, message)
        }

        /// The block's only BLS message is sent by f0100, which exists only in the base tipset's
        /// computed state. A block whose aggregate signs the message with the sender's key there passes,
        /// and one whose aggregate signs other data fails.
        #[tokio::test]
        async fn bls_sender_created_in_parent_tipset() {
            use bls_signatures::{PrivateKey, Serialize as _};

            let bls_address =
                |key: &PrivateKey| Address::new_bls(&key.public_key().as_bytes()).unwrap();
            let key = PrivateKey::new([42; 32]);
            let (state_manager, base_tipset, message) = sender_created_in_parent_tipset(
                bls_address(&key),
                bls_address(&PrivateKey::new([7; 32])),
            );
            let epoch = first_epoch_at_nv28(state_manager.chain_config());
            let message = Arc::new(message);
            let messages =
                TipsetValidator::compute_msg_root(state_manager.db(), [message.cid()], []).unwrap();
            let block_signed_over = |payload: &[u8]| {
                Arc::new(Block {
                    header: CachingBlockHeader::new(RawBlockHeader {
                        epoch,
                        bls_aggregate: Some(Signature::new_bls(key.sign(payload).as_bytes())),
                        messages,
                        ..Default::default()
                    }),
                    bls_messages: vec![message.clone()],
                    secp_messages: vec![],
                })
            };

            check_block_messages(
                state_manager.shallow_clone(),
                block_signed_over(&message.cid().to_bytes()),
                base_tipset.clone(),
            )
            .await
            .unwrap();
            assert!(matches!(
                check_block_messages(
                    state_manager,
                    block_signed_over(b"other message"),
                    base_tipset
                )
                .await,
                Err(TipsetSyncerError::BlsAggregateSignatureInvalid(..))
            ));
        }

        /// The SECP counterpart of `bls_sender_created_in_parent_tipset`: a message signed with
        /// the sender's key in the computed state passes, and one signed with the cached key fails.
        #[tokio::test]
        async fn secp_sender_created_in_parent_tipset() {
            use crate::key_management::{generate_key, sign};

            let key = generate_key(SignatureType::Secp256k1).unwrap();
            let cached_key = generate_key(SignatureType::Secp256k1).unwrap();
            let (state_manager, base_tipset, message) =
                sender_created_in_parent_tipset(key.address, cached_key.address);
            let epoch = first_epoch_at_nv28(state_manager.chain_config());
            let block_signed_with = |private_key: &[u8]| {
                let signature = sign(
                    SignatureType::Secp256k1,
                    private_key,
                    &message.cid().to_bytes(),
                )
                .unwrap();
                block_with(
                    epoch,
                    SignedMessage::new_unchecked(message.clone(), signature),
                )
            };

            check_block_messages(
                state_manager.shallow_clone(),
                block_signed_with(key.key_info.private_key()),
                base_tipset.clone(),
            )
            .await
            .unwrap();
            assert!(matches!(
                check_block_messages(
                    state_manager,
                    block_signed_with(cached_key.key_info.private_key()),
                    base_tipset
                )
                .await,
                Err(TipsetSyncerError::MessageSignatureInvalid(..))
            ));
        }

        #[tokio::test]
        async fn bls_signature_type_is_rejected_in_the_secp_message_list() {
            let chain_config = chain_config();
            let epoch = first_epoch_at_nv14(&chain_config);
            let err = validate(
                chain_config,
                epoch,
                Signature::new_bls(vec![0; BLS_SIG_LEN]),
            )
            .await;
            assert!(
                matches!(
                    err,
                    TipsetSyncerError::SecpSignatureTypeInvalid(0, SignatureType::Bls)
                ),
                "got: {err}"
            );
        }

        #[tokio::test]
        async fn secp256k1_signature_type_passes_the_guard() {
            let chain_config = chain_config();
            let epoch = first_epoch_at_nv14(&chain_config);
            let err = validate(
                chain_config,
                epoch,
                Signature::new_secp256k1(vec![0; SECP_SIG_LEN]),
            )
            .await;
            assert!(
                !matches!(err, TipsetSyncerError::SecpSignatureTypeInvalid(..)),
                "the guard must not fire, got: {err}"
            );
        }

        /// The guard only applies from NV14 onwards, so earlier blocks must keep validating.
        #[tokio::test]
        async fn signature_type_is_not_checked_before_nv14() {
            let chain_config = chain_config();
            let epoch = last_epoch_before_nv14(&chain_config);
            let err = validate(
                chain_config,
                epoch,
                Signature::new_bls(vec![0; BLS_SIG_LEN]),
            )
            .await;
            assert!(
                !matches!(err, TipsetSyncerError::SecpSignatureTypeInvalid(..)),
                "the guard must not fire, got: {err}"
            );
        }

        /// The floor a SECP message must clear is charged over its signed encoding, so a block
        /// carrying a message that only pays for the unsigned encoding must be rejected.
        #[tokio::test]
        async fn secp_gas_floor_is_charged_over_the_signed_encoding() {
            let (state_manager, base_tipset) = empty_state_manager(chain_config());
            let epoch = first_epoch_at_nv28(state_manager.chain_config());
            let price_list =
                price_list_by_network_version(state_manager.chain_config().network_version(epoch));
            let floor = |length| price_list.on_chain_message(length).total().round_up();

            let placeholder = secp_message(GAS_LIMIT_PLACEHOLDER);
            let signed_floor = floor(placeholder.chain_length().unwrap());
            let unsigned_floor = floor(placeholder.vm_message().chain_length().unwrap());
            assert!(signed_floor > unsigned_floor);

            let underpaying = secp_message(unsigned_floor);
            let paying = secp_message(signed_floor);
            for message in [&underpaying, &paying] {
                assert_eq!(
                    message.chain_length().unwrap(),
                    placeholder.chain_length().unwrap(),
                    "the gas floors must be exact for the messages they are applied to"
                );
            }

            let err = check_block_messages(
                state_manager.shallow_clone(),
                block_with(epoch, underpaying),
                base_tipset.shallow_clone(),
            )
            .await
            .unwrap_err();
            assert!(
                err.to_string().contains("less than cost"),
                "a gas limit covering only the unsigned encoding must be rejected, got: {err}"
            );

            let err = check_block_messages(state_manager, block_with(epoch, paying), base_tipset)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("Actor does not exist in state"),
                "a gas limit covering the signed encoding must clear the floor, got: {err}"
            );
        }
    }
}
