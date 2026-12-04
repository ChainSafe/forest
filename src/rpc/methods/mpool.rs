// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

use super::gas::estimate_message_gas;
use crate::lotus_json::{LotusJson, NotNullVec, lotus_json_with_self};
use crate::message::{MessageRead as _, SignedMessage};
use crate::prelude::*;
use crate::rpc::error::ServerError;
use crate::rpc::eth::types::EthAddress;
use crate::rpc::types::{ApiTipsetKey, MessageSendSpec};
use crate::rpc::{ApiPaths, Ctx, Permission, RpcMethod};
use crate::shim::{
    address::{Address, Protocol},
    message::Message,
    percent::Percent,
};
use ahash::HashSet;
use enumflags2::BitFlags;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "PascalCase")]
pub struct ApiMpoolConfig {
    #[schemars(with = "LotusJson<Vec<Address>>")]
    #[serde(with = "crate::lotus_json")]
    pub priority_addrs: Vec<Address>,
    pub size_limit_high: i64,
    pub size_limit_low: i64,
    #[serde(with = "crate::lotus_json")]
    #[schemars(with = "LotusJson<Percent>")]
    pub replace_by_fee_ratio: Percent,
    #[schemars(with = "LotusJson<Duration>")]
    #[serde(with = "crate::lotus_json")]
    pub prune_cooldown: Duration,
    pub gas_limit_overestimation: f64,
}

lotus_json_with_self!(ApiMpoolConfig);

/// Returns a copy of the current mpool config.
pub enum MpoolGetConfig {}
impl RpcMethod<0> for MpoolGetConfig {
    const NAME: &'static str = "Filecoin.MpoolGetConfig";
    const PARAM_NAMES: [&'static str; 0] = [];
    const API_PATHS: BitFlags<ApiPaths> = ApiPaths::all();
    const PERMISSION: Permission = Permission::Read;
    const DESCRIPTION: &'static str = "Returns a copy of the current mpool config.";

    type Params = ();
    type Ok = ApiMpoolConfig;

    async fn handle(
        ctx: Ctx,
        (): Self::Params,
        _: &http::Extensions,
    ) -> Result<Self::Ok, ServerError> {
        let cfg = ctx.mpool.config();
        Ok(ApiMpoolConfig {
            priority_addrs: cfg.priority_addrs,
            size_limit_high: cfg.size_limit_high,
            size_limit_low: cfg.size_limit_low,
            replace_by_fee_ratio: cfg.replace_by_fee_ratio,
            prune_cooldown: cfg.prune_cooldown,
            gas_limit_overestimation: cfg.gas_limit_overestimation,
        })
    }
}

/// Gets next nonce for the specified sender.
pub enum MpoolGetNonce {}
impl RpcMethod<1> for MpoolGetNonce {
    const NAME: &'static str = "Filecoin.MpoolGetNonce";
    const PARAM_NAMES: [&'static str; 1] = ["address"];
    const API_PATHS: BitFlags<ApiPaths> = ApiPaths::all();
    const PERMISSION: Permission = Permission::Read;
    const DESCRIPTION: &'static str = "Returns the current nonce for the specified address.";

    type Params = (Address,);
    type Ok = u64;

    async fn handle(
        ctx: Ctx,
        (address,): Self::Params,
        _: &http::Extensions,
    ) -> Result<Self::Ok, ServerError> {
        Ok(ctx.mpool.get_sequence(&address).await?)
    }
}

/// Return `Vec` of pending messages in `mpool`
pub enum MpoolPending {}
impl RpcMethod<1> for MpoolPending {
    const NAME: &'static str = "Filecoin.MpoolPending";
    const PARAM_NAMES: [&'static str; 1] = ["tipsetKey"];
    const API_PATHS: BitFlags<ApiPaths> = ApiPaths::all();
    const PERMISSION: Permission = Permission::Read;
    const DESCRIPTION: &'static str = "Returns the pending messages for a given tipset.";

    type Params = (ApiTipsetKey,);
    type Ok = NotNullVec<SignedMessage>;

    async fn handle(
        ctx: Ctx,
        (ApiTipsetKey(tipset_key),): Self::Params,
        _: &http::Extensions,
    ) -> Result<Self::Ok, ServerError> {
        let mut ts = ctx
            .chain_store()
            .load_required_tipset_or_heaviest(&tipset_key)?;

        let (mut pending, mpts) = ctx.mpool.pending();

        // The mpool is already at or past `ts`, so its pending set needs no on-chain merge.
        if mpts.epoch() > ts.epoch() || mpts == ts {
            return Ok(pending.into());
        }

        let mut have_cids: HashSet<_> = pending.iter().map(|m| m.cid()).collect();

        loop {
            // A null round can make `ts.parents()` skip past `mpts.epoch()`, so this may never
            // match, in which case nothing is excluded and `ts` is merged as-is.
            if mpts.epoch() == ts.epoch() {
                if mpts == ts {
                    break;
                }

                // Exclude what the mpool tipset's blocks already include, so only `ts`-specific
                // messages get merged below.
                // <https://github.com/filecoin-project/lotus/blob/27abf0f16a7f2a83305910f3c2a1844764d20b75/node/impl/full/mpool.go#L94>
                let have = ctx.mpool.messages_for_blocks(mpts.block_headers().iter())?;
                have_cids.extend(have.iter().map(|m| m.cid()));
            }

            let msgs = ctx.mpool.messages_for_blocks(ts.block_headers().iter())?;

            for m in msgs {
                if have_cids.insert(m.cid()) {
                    pending.push(m);
                }
            }

            if mpts.epoch() >= ts.epoch() {
                break;
            }

            ts = ctx.chain_index().load_required_tipset(ts.parents())?;
        }
        Ok(pending.into())
    }
}

/// Return `Vec` of pending messages for inclusion in the next block
pub enum MpoolSelect {}
impl RpcMethod<2> for MpoolSelect {
    const NAME: &'static str = "Filecoin.MpoolSelect";
    const PARAM_NAMES: [&'static str; 2] = ["tipsetKey", "ticketQuality"];
    const API_PATHS: BitFlags<ApiPaths> = ApiPaths::all();
    const PERMISSION: Permission = Permission::Read;
    const DESCRIPTION: &'static str =
        "Returns a list of pending messages for inclusion in the next block.";

    type Params = (ApiTipsetKey, f64);
    type Ok = Vec<SignedMessage>;

    async fn handle(
        ctx: Ctx,
        (ApiTipsetKey(tipset_key), ticket_quality): Self::Params,
        _: &http::Extensions,
    ) -> Result<Self::Ok, ServerError> {
        let ts = ctx
            .chain_store()
            .load_required_tipset_or_heaviest(&tipset_key)?;
        let state_root = ctx.state_manager.load_tipset_state(&ts).await?.state_root;
        let state = ctx.state_manager.get_state_tree(&state_root)?;
        Ok(ctx
            .mpool
            .select_messages(&ts, ticket_quality, &|a| Ok(state.get_required_actor(a)?))?)
    }
}

/// Add `SignedMessage` to `mpool`, return message CID
pub enum MpoolPush {}
impl RpcMethod<1> for MpoolPush {
    const NAME: &'static str = "Filecoin.MpoolPush";
    const PARAM_NAMES: [&'static str; 1] = ["message"];
    const API_PATHS: BitFlags<ApiPaths> = ApiPaths::all();
    const PERMISSION: Permission = Permission::Write;
    const DESCRIPTION: &'static str = "Adds a signed message to the message pool.";

    type Params = (SignedMessage,);
    type Ok = Cid;

    async fn handle(
        ctx: Ctx,
        (message,): Self::Params,
        _: &http::Extensions,
    ) -> Result<Self::Ok, ServerError> {
        let cid = ctx.mpool.push(message).await?;
        Ok(cid)
    }
}

/// Add a batch of `SignedMessage`s to `mpool`, return message CIDs
pub enum MpoolBatchPush {}
impl RpcMethod<1> for MpoolBatchPush {
    const NAME: &'static str = "Filecoin.MpoolBatchPush";
    const PARAM_NAMES: [&'static str; 1] = ["messages"];
    const API_PATHS: BitFlags<ApiPaths> = ApiPaths::all();
    const PERMISSION: Permission = Permission::Write;
    const DESCRIPTION: &'static str = "Adds a set of signed messages to the message pool.";

    type Params = (Vec<SignedMessage>,);
    type Ok = Vec<Cid>;

    async fn handle(
        ctx: Ctx,
        (messages,): Self::Params,
        _: &http::Extensions,
    ) -> Result<Self::Ok, ServerError> {
        let mut cids = vec![];
        for msg in messages {
            cids.push(ctx.mpool.push(msg).await?);
        }
        Ok(cids)
    }
}

/// Add `SignedMessage` from untrusted source to `mpool`, return message CID
pub enum MpoolPushUntrusted {}
impl RpcMethod<1> for MpoolPushUntrusted {
    const NAME: &'static str = "Filecoin.MpoolPushUntrusted";
    const PARAM_NAMES: [&'static str; 1] = ["message"];
    const API_PATHS: BitFlags<ApiPaths> = ApiPaths::all();
    const PERMISSION: Permission = Permission::Write;
    const DESCRIPTION: &'static str =
        "Adds a message to the message pool with verification checks.";

    type Params = (SignedMessage,);
    type Ok = Cid;

    async fn handle(
        ctx: Ctx,
        (message,): Self::Params,
        _: &http::Extensions,
    ) -> Result<Self::Ok, ServerError> {
        // Lotus implements a few extra sanity checks that we skip. We skip them
        // because those checks aren't used for messages received from peers and
        // therefore aren't safety critical.
        let cid = ctx.mpool.push_untrusted(message).await?;
        Ok(cid)
    }
}

/// Add a batch of `SignedMessage`s to `mpool`, return message CIDs
pub enum MpoolBatchPushUntrusted {}
impl RpcMethod<1> for MpoolBatchPushUntrusted {
    const NAME: &'static str = "Filecoin.MpoolBatchPushUntrusted";
    const PARAM_NAMES: [&'static str; 1] = ["messages"];
    const API_PATHS: BitFlags<ApiPaths> = ApiPaths::all();
    const PERMISSION: Permission = Permission::Write;
    const DESCRIPTION: &'static str =
        "Adds a set of messages to the message pool with additional verification checks.";

    type Params = (Vec<SignedMessage>,);
    type Ok = Vec<Cid>;

    async fn handle(
        ctx: Ctx,
        (messages,): Self::Params,
        ext: &http::Extensions,
    ) -> Result<Self::Ok, ServerError> {
        // Alias of MpoolBatchPush.
        MpoolBatchPush::handle(ctx, (messages,), ext).await
    }
}

/// Sign given `UnsignedMessage` and add it to `mpool`, return `SignedMessage`
pub enum MpoolPushMessage {}
impl RpcMethod<2> for MpoolPushMessage {
    const NAME: &'static str = "Filecoin.MpoolPushMessage";
    const PARAM_NAMES: [&'static str; 2] = ["message", "sendSpec"];
    const API_PATHS: BitFlags<ApiPaths> = ApiPaths::all();
    const PERMISSION: Permission = Permission::Sign;
    const DESCRIPTION: &'static str =
        "Assigns a nonce, signs, and pushes a message to the mempool.";

    type Params = (Message, Option<MessageSendSpec>);
    type Ok = SignedMessage;

    async fn handle(
        ctx: Ctx,
        (message, send_spec): Self::Params,
        extensions: &http::Extensions,
    ) -> Result<Self::Ok, ServerError> {
        let from = message.from();
        let to = message.to();
        // Sanity before MsgUuid lookup.
        // https://github.com/filecoin-project/lotus/blob/v1.39.1/node/impl/full/mpool.go
        if to.protocol() == Protocol::Delegated && EthAddress::from_filecoin_address(&to).is_err() {
            return Err(anyhow::anyhow!(
                "message from {from} failed sanity check: message recipient {to} is a delegated address but not a valid Eth Address"
            )
            .into());
        }

        // Lock order: UUID → sender → nonce. Nil/missing UUID skips dedup (no mint).
        let uuid_guard = match send_spec
            .as_ref()
            .map(|spec| spec.msg_uuid)
            .filter(|uuid| !uuid.is_nil())
        {
            Some(uuid) => {
                let guard = ctx.mpool_push_guards.msg_uuid_records.take_lock(uuid).await;
                if let Some(rec) = ctx.mpool_push_guards.msg_uuid_records.get(&guard) {
                    tracing::warn!("Message already processed. cid={}", rec.message.cid());
                    return Ok(rec.message);
                }
                Some(guard)
            }
            None => None,
        };

        let heaviest_tipset = ctx.chain_store().heaviest_tipset();
        let key_addr = ctx
            .state_manager
            .resolve_to_deterministic_address(from, &heaviest_tipset)
            .await?;

        let _sender_guard = ctx.mpool_push_guards.mpool_locker.take_lock(key_addr).await;

        if message.sequence() != 0 {
            return Err(anyhow::anyhow!(
                "MpoolPushMessage expects message nonce to be 0, was {}",
                message.sequence()
            )
            .into());
        }

        let message = estimate_message_gas(&ctx, message, send_spec, Default::default()).await?;
        if message.gas_premium() > message.gas_fee_cap() {
            return Err(anyhow::anyhow!(
                "After estimation, gas premium is greater than gas fee cap"
            )
            .into());
        }

        let message = if from.protocol() == Protocol::ID {
            message.into_builder().from(key_addr).build()
        } else {
            message
        };

        let balance =
            super::wallet::WalletBalance::handle(ctx.clone(), (message.from(),), extensions)
                .await?;
        let required_funds = message.value() + message.required_funds();
        if balance < required_funds {
            return Err(anyhow::anyhow!(
                "mpool push: not enough funds: {balance} < {required_funds}",
            )
            .into());
        }

        let key = crate::key_management::Key::try_from(crate::key_management::try_find(
            &key_addr,
            &ctx.keystore.as_ref().read(),
        )?)?;
        let eth_chain_id = ctx.chain_config().eth_chain_id;

        let smsg = ctx
            .mpool_push_guards
            .nonce_tracker
            .sign_and_push(&ctx.mpool, message, &key, eth_chain_id)
            .await?;
        if let Some(guard) = uuid_guard.as_ref() {
            ctx.mpool_push_guards.msg_uuid_records.record(guard, &smsg);
        }
        Ok(smsg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::{
        Block, CachingBlockHeader, Chain4U, FullTipset, HeaderBuilder, RawBlockHeader, Tipset,
        chain4u,
    };
    use crate::chain::{ChainStore, persist_objects};
    use crate::chain_sync::TipsetValidator;
    use crate::db::{DbImpl, MemoryDB};
    use crate::key_management::{generate_key, sign, sign_message};
    use crate::networks::ChainConfig;
    use crate::rpc::RPCState;
    use crate::rpc::test_utils::chain_store;
    use crate::shim::crypto::{SECP_SIG_LEN, Signature, SignatureType};
    use crate::shim::econ::TokenAmount;
    use crate::shim::state_tree::ActorState;
    use crate::test_utils::{account_actor_code, dummy_ticket, resolving_state_tree};
    use fvm_ipld_blockstore::Blockstore;
    use uuid::Uuid;

    fn secp_signed(unsigned: Message) -> SignedMessage {
        SignedMessage::new_unchecked(unsigned, Signature::new_secp256k1(vec![0; SECP_SIG_LEN]))
    }

    /// A secp message, unique per `sequence`.
    fn secp_message(sequence: u64) -> SignedMessage {
        secp_signed(
            Message::builder()
                .from(Address::new_id(100))
                .to(Address::new_id(101))
                .sequence(sequence)
                .build(),
        )
    }

    /// Unknown ID sender so the hit path must return before resolution.
    fn recorded_for_unknown_id() -> (Message, SignedMessage) {
        let unsigned = Message::builder()
            .from(Address::new_id(999_999))
            .to(Address::new_id(101))
            .sequence(1)
            .build();
        let recorded = secp_signed(unsigned.clone());
        (unsigned, recorded)
    }

    fn genesis_ctx() -> Arc<RPCState> {
        let cs = chain_store();
        let genesis = cs.genesis_tipset();
        ctx_on(cs, &genesis)
    }

    async fn push_with_uuid(
        ctx: Arc<RPCState>,
        unsigned: Message,
        uuid: Uuid,
    ) -> Result<SignedMessage, ServerError> {
        let extensions = http::Extensions::default();
        MpoolPushMessage::handle(
            ctx,
            (unsigned, Some(MessageSendSpec::with_uuid(uuid))),
            &extensions,
        )
        .await
    }

    async fn seed_uuid(ctx: &RPCState, uuid: Uuid, recorded: &SignedMessage) {
        let lock = ctx.mpool_push_guards.msg_uuid_records.take_lock(uuid).await;
        ctx.mpool_push_guards
            .msg_uuid_records
            .record(&lock, recorded);
    }

    /// Delegated `To` that fails the Eth-address sanity check (non-EAM namespace).
    fn bad_delegated_to() -> Address {
        // EAM is actor id 10; any other namespace is not a valid Eth address.
        Address::new_delegated(42, &[7u8; 20]).unwrap()
    }

    /// Resolves without state lookup (`Protocol::Secp256k1`).
    fn resolvable_secp_from() -> Address {
        Address::new_secp256k1(&[0x04; 65]).unwrap()
    }

    /// A persisted single-block child of `parent` at an explicit `epoch`. A gap over
    /// `parent.epoch() + 1` models a null round. `ticket` distinguishes siblings.
    fn tipset_at(
        db: &impl Blockstore,
        parent: &Tipset,
        epoch: i64,
        ticket: u8,
        bls: &[Message],
        secp: &[SignedMessage],
    ) -> Tipset {
        let fts = FullTipset::new([Block {
            header: CachingBlockHeader::new(RawBlockHeader {
                parents: parent.key().clone(),
                epoch,
                messages: TipsetValidator::compute_msg_root(
                    db,
                    bls.iter().map(Message::cid),
                    secp.iter().map(SignedMessage::signed_cid),
                )
                .unwrap(),
                ticket: dummy_ticket(ticket),
                ..Default::default()
            }),
            bls_messages: bls.iter().cloned().map(Arc::new).collect(),
            secp_messages: secp.iter().cloned().map(Arc::new).collect(),
        }])
        .unwrap();
        fts.persist(db).unwrap();
        fts.into_tipset()
    }

    /// A persisted single-block child of `parent`. `ticket` distinguishes siblings.
    fn tipset_on(
        db: &impl Blockstore,
        parent: &Tipset,
        ticket: u8,
        bls: &[Message],
        secp: &[SignedMessage],
    ) -> Tipset {
        tipset_at(db, parent, parent.epoch() + 1, ticket, bls, secp)
    }

    /// An `RPCState` whose message pool sits on `mpool_ts`.
    fn ctx_on(cs: ChainStore, mpool_ts: &Tipset) -> Arc<RPCState> {
        cs.set_heaviest_tipset(mpool_ts.clone()).unwrap();
        let (ctx, _) = RPCState::for_tests(cs).unwrap();
        assert_eq!(
            &ctx.mpool.pending().1,
            mpool_ts,
            "the pool must adopt the heaviest tipset"
        );
        ctx
    }

    async fn pending_at(ctx: Arc<RPCState>, ts: &Tipset) -> Vec<SignedMessage> {
        let NotNullVec(pending) = MpoolPending::handle(
            ctx,
            (ApiTipsetKey(Some(ts.key().clone())),),
            &Default::default(),
        )
        .await
        .unwrap();
        pending
    }

    /// A tipset that forks away from the pool's own tipset must contribute the messages that are
    /// neither pending nor already in the pool's tipset.
    /// <https://github.com/filecoin-project/lotus/blob/27abf0f16a7f2a83305910f3c2a1844764d20b75/node/impl/full/mpool.go#L70>
    #[tokio::test]
    async fn merges_messages_of_a_same_height_fork() {
        let cs = chain_store();
        let genesis = cs.genesis_tipset();
        let shared = secp_message(0);
        let only_in_fork = secp_message(1);

        let mpool_ts = tipset_on(cs.db(), &genesis, 1, &[], std::slice::from_ref(&shared));
        let fork_ts = tipset_on(cs.db(), &genesis, 2, &[], &[shared, only_in_fork.clone()]);

        let ctx = ctx_on(cs, &mpool_ts);
        assert_eq!(pending_at(ctx, &fork_ts).await, vec![only_in_fork]);
    }

    /// Walking back to the pool's own tipset merges the tipsets in between and stops there.
    #[tokio::test]
    async fn walks_back_to_the_mpool_tipset() {
        let cs = chain_store();
        let genesis = cs.genesis_tipset();
        let in_mpool_ts = secp_message(0);
        let in_child = secp_message(1);

        let mpool_ts = tipset_on(
            cs.db(),
            &genesis,
            1,
            &[],
            std::slice::from_ref(&in_mpool_ts),
        );
        let child_ts = tipset_on(cs.db(), &mpool_ts, 2, &[], std::slice::from_ref(&in_child));

        let ctx = ctx_on(cs, &mpool_ts);
        assert_eq!(pending_at(ctx, &child_ts).await, vec![in_child]);
    }

    /// A null round at the pool's height on the requested branch See the null-round note in
    /// `MpoolPending::handle`.
    #[tokio::test]
    async fn merges_across_a_null_round_past_the_mpool_tipset() {
        let cs = chain_store();
        let genesis = cs.genesis_tipset();
        let only_in_ts = secp_message(1);

        // A common ancestor below the pool's height that the walk can descend to and merge.
        let base = tipset_on(cs.db(), &genesis, 5, &[], &[]);
        // Pool sits on a fork at epoch 2.
        let mpool_ts = tipset_on(cs.db(), &base, 1, &[], &[secp_message(0)]);
        // Requested tipset is at epoch 3 but descends straight from `base` (epoch 1): epoch 2 is a
        // null round on its branch, so its parent sits below the pool's height.
        let ts = tipset_at(cs.db(), &base, 3, 3, &[], std::slice::from_ref(&only_in_ts));

        let ctx = ctx_on(cs, &mpool_ts);
        assert_eq!(pending_at(ctx, &ts).await, vec![only_in_ts]);
    }

    /// A tipset at or behind the pool's own needs no merge at all.
    #[tokio::test]
    async fn does_not_merge_at_or_behind_the_mpool_tipset() {
        let cs = chain_store();
        let genesis = cs.genesis_tipset();
        let mpool_ts = tipset_on(cs.db(), &genesis, 1, &[], &[secp_message(0)]);

        let ctx = ctx_on(cs, &mpool_ts);
        // The pool's own tipset, then one behind it: both take the early return.
        assert!(pending_at(ctx.clone(), &mpool_ts).await.is_empty());
        assert!(pending_at(ctx, &genesis).await.is_empty());
    }

    /// A BLS message whose signature the pool never cached is skipped, rather than failing the
    /// whole call.
    /// <https://github.com/filecoin-project/lotus/blob/27abf0f16a7f2a83305910f3c2a1844764d20b75/chain/messagepool/messagepool.go#L1541>
    #[tokio::test]
    async fn skips_bls_messages_with_an_uncached_signature() {
        let cs = chain_store();
        let genesis = cs.genesis_tipset();
        let only_in_fork = secp_message(1);

        let mpool_ts = tipset_on(cs.db(), &genesis, 1, &[], &[]);
        // The fork carries an unrecoverable BLS message alongside a recoverable secp one.
        let fork_ts = tipset_on(
            cs.db(),
            &genesis,
            2,
            // A BLS message whose signature the pool never cached.
            &[Message::builder()
                .from(Address::new_id(200))
                .to(Address::new_id(201))
                .build()],
            std::slice::from_ref(&only_in_fork),
        );

        let ctx = ctx_on(cs, &mpool_ts);
        assert_eq!(pending_at(ctx, &fork_ts).await, vec![only_in_fork]);
    }

    /// Selection continues each sender from the state after executing the base tipset, as Lotus's
    /// `GetActorAfter` does, not from the base tipset's parent state. Tipsets 1-2 hold the
    /// sender's nonce 0-1 messages, the base holds nonce 2, and the base's child records the state
    /// after executing it.
    #[tokio::test]
    async fn selects_against_the_executed_state_of_the_base_tipset() {
        let db = DbImpl::from(Arc::new(MemoryDB::default()));
        let sender = generate_key(SignatureType::Secp256k1).unwrap();
        let signed = |sequence| {
            let message = Message::builder()
                .from(sender.address)
                .to(Address::new_id(101))
                .sequence(sequence)
                .gas_limit(1_000_000)
                .gas_fee_cap(TokenAmount::from_atto(1_000))
                .build();
            sign_message(&sender, &message, 0).unwrap()
        };
        let state_at_nonce = |sequence| {
            let (mut tree, id) = resolving_state_tree(&db, sender.address);
            let actor = ActorState::new(
                account_actor_code(),
                Cid::default(),
                TokenAmount::from_whole(1),
                sequence,
                None,
            );
            tree.set_actor(&id, actor).unwrap();
            tree.flush().unwrap()
        };
        // A block on the state where the sender's nonce is `nonce`, holding its message at that
        // nonce.
        let block_at = |nonce| {
            let mut header = HeaderBuilder::new();
            header
                .with_state_root(state_at_nonce(nonce))
                .with_messages(secp_messages_root(&db, &[signed(nonce)]));
            header
        };

        // The child's header records the state after executing the base, where the nonce is 3.
        let c4u = Chain4U::with_blockstore(db.shallow_clone());
        chain4u! {
            in c4u;
            [genesis = HeaderBuilder::new().with_timestamp(7777)]
            -> [_t1 = block_at(0)]
            -> [_t2 = block_at(1)]
            -> base @ [_base_header = block_at(2)]
            -> child @ [_child_header = HeaderBuilder::new().with_state_root(state_at_nonce(3))]
        };
        let cs = ChainStore::new(
            db,
            Arc::new(ChainConfig::default()),
            CachingBlockHeader::new(genesis.clone()),
        )
        .unwrap();
        let ctx = ctx_on(cs, base);
        let pending = signed(3);
        ctx.mpool.add(pending.clone()).await.unwrap();
        // The base's state is read from its child only while the child is on the head's chain;
        // the pool's task applies this head change only once the test yields.
        ctx.chain_store()
            .set_heaviest_tipset(child.clone())
            .unwrap();

        let selected = MpoolSelect::handle(
            ctx.clone(),
            (ApiTipsetKey(Some(base.key().clone())), 1.0),
            &Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            &ctx.mpool.current_tipset(),
            base,
            "the pool must still be on the base"
        );
        assert_eq!(selected, vec![pending]);
    }

    /// The base tipset includes a nonce-5 message from the sender's ID address, and the pool, still
    /// on the base's parent, holds the sender's own nonce-5 message under its key address.
    /// Selection continues the sender from the state after executing the base, as Lotus's
    /// `GetActorAfter` does, so it skips the pool's nonce-5 message and selects the nonce-6 one.
    #[tokio::test]
    async fn select_skips_a_nonce_the_base_tipset_used() {
        let db = DbImpl::from(Arc::new(MemoryDB::default()));
        let sender = generate_key(SignatureType::Secp256k1).unwrap();
        let (_, sender_id) = resolving_state_tree(&db, sender.address);
        let state_at_nonce = |sequence| {
            let (mut tree, id) = resolving_state_tree(&db, sender.address);
            let actor = ActorState::new(
                account_actor_code(),
                Cid::default(),
                TokenAmount::from_whole(1),
                sequence,
                None,
            );
            tree.set_actor(&id, actor).unwrap();
            tree.flush().unwrap()
        };
        let signed = |from, sequence| {
            let message = Message::builder()
                .from(from)
                .to(Address::new_id(101))
                .sequence(sequence)
                .gas_limit(1_000_000)
                .gas_fee_cap(TokenAmount::from_atto(1_000))
                .build();
            let digest = message.cid().to_bytes();
            let signature = sign(
                SignatureType::Secp256k1,
                sender.key_info.private_key(),
                &digest,
            )
            .unwrap();
            SignedMessage::new_unchecked(message, signature)
        };
        let in_base = signed(sender_id, 5);
        let stale = signed(sender.address, 5);
        let next = signed(sender.address, 6);

        // The sender's nonce is 4 before the pool's tipset, 5 before the base, and 6 in the state
        // the base's child records.
        let c4u = Chain4U::with_blockstore(db.shallow_clone());
        chain4u! {
            in c4u;
            [genesis = HeaderBuilder::new().with_timestamp(7777)]
            -> mpool_ts @ [_mpool_header = HeaderBuilder::new()
                .with_state_root(state_at_nonce(4))
                .with_messages(secp_messages_root(&db, &[signed(sender.address, 4)]))]
            -> base @ [_base_header = HeaderBuilder::new()
                .with_state_root(state_at_nonce(5))
                .with_messages(secp_messages_root(&db, &[in_base]))]
            -> child @ [_child_header = HeaderBuilder::new().with_state_root(state_at_nonce(6))]
        };
        let cs = ChainStore::new(
            db,
            Arc::new(ChainConfig::default()),
            CachingBlockHeader::new(genesis.clone()),
        )
        .unwrap();
        let ctx = ctx_on(cs, mpool_ts);
        ctx.mpool.add(stale).await.unwrap();
        ctx.mpool.add(next.clone()).await.unwrap();
        // The base's state is read from its child only while the child is on the head's chain;
        // the pool's task applies this head change only once the test yields.
        ctx.chain_store()
            .set_heaviest_tipset(child.clone())
            .unwrap();

        let selected = MpoolSelect::handle(
            ctx.clone(),
            (ApiTipsetKey(Some(base.key().clone())), 1.0),
            &Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            &ctx.mpool.current_tipset(),
            mpool_ts,
            "the pool must still lag the base"
        );
        // From nonce 4 a gap leaves nothing, from 5 `stale` and `next`, from 6 only `next`.
        assert_eq!(selected, vec![next]);
    }

    /// Persists `secp` and returns the messages root of a block that holds them.
    fn secp_messages_root(db: &impl Blockstore, secp: &[SignedMessage]) -> Cid {
        persist_objects(db, secp.iter()).unwrap();
        TipsetValidator::compute_msg_root(db, [], secp.iter().map(SignedMessage::signed_cid))
            .unwrap()
    }

    #[tokio::test]
    async fn retry_waiting_on_uuid_lock_returns_recorded_message() {
        let ctx = genesis_ctx();
        let (unsigned, recorded) = recorded_for_unknown_id();
        let uuid = crate::utils::rand::new_uuid_v4();

        let in_flight = ctx.mpool_push_guards.msg_uuid_records.take_lock(uuid).await;
        let mut retry = std::pin::pin!(push_with_uuid(ctx.clone(), unsigned, uuid));
        assert!(futures::poll!(retry.as_mut()).is_pending());

        ctx.mpool_push_guards
            .msg_uuid_records
            .record(&in_flight, &recorded);
        drop(in_flight);

        assert_eq!(retry.await.unwrap(), recorded);
    }

    #[tokio::test]
    async fn reused_uuid_returns_recorded_not_new_body() {
        let ctx = genesis_ctx();
        let (_, recorded) = recorded_for_unknown_id();
        let different = Message::builder()
            .from(Address::new_id(999_999))
            .to(Address::new_id(202))
            .sequence(99)
            .value(crate::shim::econ::TokenAmount::from_atto(7))
            .build();
        let uuid = crate::utils::rand::new_uuid_v4();
        seed_uuid(&ctx, uuid, &recorded).await;

        assert_eq!(
            push_with_uuid(ctx, different, uuid).await.unwrap(),
            recorded
        );
    }

    /// Nil UUID skips record lookup.
    #[tokio::test]
    async fn nil_uuid_skips_dedup_hit() {
        let ctx = genesis_ctx();
        let (_, recorded) = recorded_for_unknown_id();
        let different = Message::builder()
            .from(Address::new_id(999_999))
            .to(Address::new_id(202))
            .sequence(0)
            .build();
        seed_uuid(&ctx, Uuid::nil(), &recorded).await;

        let result = push_with_uuid(ctx, different, Uuid::nil()).await;
        assert_ne!(
            result.ok(),
            Some(recorded),
            "nil MsgUuid must not hit UUID records"
        );
    }

    #[tokio::test]
    async fn failed_attempt_records_nothing() {
        let ctx = genesis_ctx();
        let uuid = crate::utils::rand::new_uuid_v4();
        // Resolvable From so failure is past resolve (nonzero nonce), before sign_and_push.
        let unsigned = Message::builder()
            .from(resolvable_secp_from())
            .to(Address::new_id(101))
            .sequence(7)
            .build();

        let _ = push_with_uuid(ctx.clone(), unsigned, uuid)
            .await
            .unwrap_err();

        let lock = ctx.mpool_push_guards.msg_uuid_records.take_lock(uuid).await;
        assert!(
            ctx.mpool_push_guards.msg_uuid_records.get(&lock).is_none(),
            "a failed attempt must not record a MsgUuid"
        );
    }

    #[tokio::test]
    async fn nonzero_nonce_returns_lotus_error() {
        let ctx = genesis_ctx();
        let unsigned = Message::builder()
            .from(resolvable_secp_from())
            .to(Address::new_id(101))
            .sequence(7)
            .build();
        let err = MpoolPushMessage::handle(ctx, (unsigned, None), &http::Extensions::default())
            .await
            .unwrap_err();
        assert_eq!(
            err.message(),
            "MpoolPushMessage expects message nonce to be 0, was 7"
        );
    }

    /// Sanity runs before MsgUuid lookup: a bad `To` on a retry must not return the stored message.
    #[tokio::test]
    async fn bad_delegated_to_on_retry_errors_before_uuid_hit() {
        let ctx = genesis_ctx();
        let (_, recorded) = recorded_for_unknown_id();
        let uuid = crate::utils::rand::new_uuid_v4();
        seed_uuid(&ctx, uuid, &recorded).await;

        let bad_to = bad_delegated_to();
        let retry = Message::builder()
            .from(Address::new_id(999_999))
            .to(bad_to)
            .sequence(0)
            .build();
        let err = push_with_uuid(ctx, retry, uuid).await.unwrap_err();
        let expected = format!(
            "message from {} failed sanity check: message recipient {bad_to} is a delegated address but not a valid Eth Address",
            Address::new_id(999_999)
        );
        assert_eq!(err.message(), expected);
    }
}
