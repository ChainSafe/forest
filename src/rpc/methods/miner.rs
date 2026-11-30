// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

use crate::beacon::BeaconEntry;
use crate::blocks::{CachingBlockHeader, ElectionProof, RawBlockHeader, Ticket, TipsetKey};
use crate::chain::{ChainStore, compute_base_fee};
use crate::fil_cns::weight;
use crate::key_management::{Key, KeyStore};
use crate::lotus_json::LotusJson;
use crate::lotus_json::lotus_json_with_self;
use crate::message::SignedMessage;
use crate::networks::Height;
use crate::prelude::*;
use crate::rpc::reflect::Permission;
use crate::rpc::types::{ApiTipsetKey, MiningBaseInfo};
use crate::rpc::{ApiPaths, Ctx, RpcMethod, ServerError};
use crate::shim::address::Address;
use crate::shim::clock::ChainEpoch;
use crate::shim::crypto::BLS_SIG_LEN;
use crate::shim::crypto::{Signature, SignatureType};
use crate::shim::message::Message;
use crate::shim::sector::PoStProof;
use crate::state_manager::TipsetState;
use crate::utils::db::CborStoreExt;
use crate::utils::encoding::hex::parse_prefixed_int;
use anyhow::Result;
use bls_signatures::Serialize as _;
use enumflags2::BitFlags;
use fil_actors_shared::fvm_ipld_amt::Amtv0 as Amt;
use fvm_ipld_encoding::tuple::*;
use group::prime::PrimeCurveAffine as _;
use parking_lot::RwLock;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, LazyLock};

const FORK_SIGNALING_ENV: &str = "FOREST_BLOCK_FORK_SIGNALING";

/// Reads as "Forested", decimal 4029569005.
const DEFAULT_FORK_SIGNALING: u64 = 0xF02E57ED;

/// The `ForkSignaling` value written into headers built by [`MinerCreateBlock`].
fn fork_signaling() -> u64 {
    static VALUE: LazyLock<u64> = LazyLock::new(|| {
        let raw = std::env::var_os(FORK_SIGNALING_ENV).map(|v| v.to_string_lossy().into_owned());
        parse_fork_signaling(raw.as_deref())
    });
    *VALUE
}

/// Accepts a decimal or `0x`-prefixed hexadecimal `u64`. Unset yields [`DEFAULT_FORK_SIGNALING`]; an invalid value yields `0` (network "default" at the day of writing this).
fn parse_fork_signaling(raw: Option<&str>) -> u64 {
    let Some(raw) = raw else {
        return DEFAULT_FORK_SIGNALING;
    };
    let parsed = if raw.starts_with("0x") {
        parse_prefixed_int(raw)
    } else {
        raw.parse().map_err(anyhow::Error::from)
    };
    match parsed {
        Ok(value) => {
            tracing::info!("`{FORK_SIGNALING_ENV}` set to {value:#X}");
            value
        }
        Err(e) => {
            tracing::warn!(
                "`{FORK_SIGNALING_ENV}` is set to {raw:?}, which is not a valid u64 ({e}); using 0"
            );
            0
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, JsonSchema)]
#[serde(rename_all = "PascalCase")]
pub struct BlockTemplate {
    #[schemars(with = "LotusJson<Address>")]
    #[serde(with = "crate::lotus_json")]
    pub miner: Address,
    #[schemars(with = "LotusJson<TipsetKey>")]
    #[serde(with = "crate::lotus_json")]
    pub parents: TipsetKey,
    #[schemars(with = "LotusJson<Ticket>")]
    #[serde(with = "crate::lotus_json")]
    pub ticket: Ticket,
    #[schemars(with = "LotusJson<ElectionProof>")]
    #[serde(with = "crate::lotus_json")]
    pub eproof: ElectionProof,
    #[schemars(with = "LotusJson<Vec<BeaconEntry>>")]
    #[serde(with = "crate::lotus_json")]
    pub beacon_values: Vec<BeaconEntry>,
    #[schemars(with = "LotusJson<Vec<SignedMessage>>")]
    #[serde(with = "crate::lotus_json")]
    pub messages: Vec<SignedMessage>,
    #[schemars(with = "LotusJson<ChainEpoch>")]
    #[serde(with = "crate::lotus_json")]
    pub epoch: ChainEpoch,
    pub timestamp: u64,
    #[schemars(with = "LotusJson<Vec<PoStProof>>")]
    #[serde(rename = "WinningPoStProof", with = "crate::lotus_json")]
    pub winning_post_proof: Vec<PoStProof>,
}

lotus_json_with_self!(BlockTemplate);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(rename_all = "PascalCase")]
pub struct BlockMessage {
    #[schemars(with = "LotusJson<CachingBlockHeader>")]
    #[serde(with = "crate::lotus_json")]
    header: CachingBlockHeader,
    #[schemars(with = "LotusJson<Vec<Cid>>")]
    #[serde(with = "crate::lotus_json")]
    bls_messages: Vec<Cid>,
    #[schemars(with = "LotusJson<Vec<Cid>>")]
    #[serde(with = "crate::lotus_json")]
    secpk_messages: Vec<Cid>,
}

lotus_json_with_self!(BlockMessage);

#[derive(Serialize_tuple)]
struct MessageMeta {
    bls_messages: Cid,
    secpk_messages: Cid,
}

pub enum MinerCreateBlock {}
impl RpcMethod<1> for MinerCreateBlock {
    const NAME: &'static str = "Filecoin.MinerCreateBlock";
    const PARAM_NAMES: [&'static str; 1] = ["blockTemplate"];
    const API_PATHS: BitFlags<ApiPaths> = ApiPaths::all();
    const PERMISSION: Permission = Permission::Sign;
    const DESCRIPTION: &'static str = "Fills and signs a block template on behalf of the given miner, returning a suitable block header.";

    type Params = (BlockTemplate,);
    type Ok = BlockMessage;

    async fn handle(
        ctx: Ctx,
        (block_template,): Self::Params,
        _: &http::Extensions,
    ) -> Result<Self::Ok, ServerError> {
        for (i, msg) in block_template.messages.iter().enumerate() {
            Message::check_params_len(msg.message().params())
                .map_err(|e| ServerError::invalid_params(format!("message {i}: {e}"), None))?;
        }
        let store = ctx.db();
        let parent_tipset = ctx
            .chain_index()
            .load_required_tipset(&block_template.parents)?;

        let lookback_state = ChainStore::get_lookback_tipset_for_round(
            ctx.chain_index().shallow_clone(),
            ctx.chain_config().shallow_clone(),
            parent_tipset.shallow_clone(),
            block_template.epoch,
        )
        .await
        .map(|(_, s)| Arc::new(s))?;

        let worker = ctx
            .state_manager
            .get_miner_work_addr(*lookback_state, &block_template.miner)?;

        let parent_weight = weight(store, &parent_tipset)?;
        let heights = &ctx.chain_config().height_infos;
        let parent_base_fee = compute_base_fee(
            store,
            &parent_tipset,
            heights
                .get(&Height::Smoke)
                .context("Missing Smoke height")?
                .epoch,
            heights
                .get(&Height::FireHorse)
                .context("Missing FireHorse height")?
                .epoch,
        )?;
        let TipsetState {
            state_root,
            receipt_root,
        } = ctx.state_manager.load_tipset_state(&parent_tipset).await?;

        let network_version = ctx.state_manager.get_network_version(block_template.epoch);

        let mut bls_messages = Vec::new();
        let mut secpk_messages = Vec::new();
        let mut bls_msg_cids = Vec::new();
        let mut secpk_msg_cids = Vec::new();
        let mut bls_sigs = Vec::new();

        for msg in block_template.messages {
            match msg.signature().signature_type() {
                SignatureType::Bls => {
                    let (message, signature) = msg.into_parts();
                    bls_msg_cids.push(ctx.db().put_cbor_default(&message)?);
                    bls_sigs.push(signature);
                    bls_messages.push(message);
                }
                SignatureType::Secp256k1 | SignatureType::Delegated => {
                    if msg.signature().is_valid_secpk_sig_type(network_version) {
                        let cid = ctx.db().put_cbor_default(&msg)?;
                        secpk_msg_cids.push(cid);
                        secpk_messages.push(msg);
                    } else {
                        Err(anyhow::anyhow!(
                            "unknown sig type: {}",
                            msg.signature().signature_type()
                        ))?;
                    }
                }
            }
        }

        let store = ctx.db();
        let mut message_array = Amt::<Cid, _>::new(store);
        for (i, cid) in bls_msg_cids.iter().enumerate() {
            message_array.set(i as u64, *cid)?;
        }
        let bls_msgs_root = message_array.flush()?;
        let mut message_array = Amt::<Cid, _>::new(store);
        for (i, cid) in secpk_msg_cids.iter().enumerate() {
            message_array.set(i as u64, *cid)?;
        }
        let secpk_msgs_root = message_array.flush()?;

        let message_meta_cid = store.put_cbor_default(&MessageMeta {
            bls_messages: bls_msgs_root,
            secpk_messages: secpk_msgs_root,
        })?;

        let bls_aggregate = aggregate_from_bls_signatures(bls_sigs).await?;

        let block_header = Arc::new(RawBlockHeader {
            miner_address: block_template.miner,
            ticket: block_template.ticket.into(),
            election_proof: block_template.eproof.into(),
            beacon_entries: block_template.beacon_values,
            winning_post_proof: block_template.winning_post_proof,
            parents: block_template.parents,
            weight: parent_weight,
            epoch: block_template.epoch,
            state_root,
            message_receipts: receipt_root,
            messages: message_meta_cid,
            bls_aggregate: bls_aggregate.into(),
            timestamp: block_template.timestamp,
            signature: None,
            fork_signal: fork_signaling(),
            parent_base_fee,
        });

        let signature = sign_block_header(
            block_header.shallow_clone(),
            worker,
            ctx.keystore.shallow_clone(),
        )
        .await?
        .into();

        let mut block_header = Arc::unwrap_or_clone(block_header);
        block_header.signature = signature;

        Ok(BlockMessage {
            header: CachingBlockHeader::from(block_header),
            bls_messages: bls_msg_cids,
            secpk_messages: secpk_msg_cids,
        })
    }
}

async fn sign_block_header(
    block_header: Arc<RawBlockHeader>,
    worker: Address,
    keystore: Arc<RwLock<KeyStore>>,
) -> Result<Signature> {
    tokio::task::spawn_blocking(move || {
        sign_block_header_blocking(&block_header, &worker, &keystore)
    })
    .await?
}

// Use [`sign_block_header`] instead, CPU-intensive crypto should be wrapped with `spawn_blocking`
fn sign_block_header_blocking(
    block_header: &RawBlockHeader,
    worker: &Address,
    keystore: &RwLock<KeyStore>,
) -> Result<Signature> {
    let signing_bytes = block_header
        .signing_bytes()
        .map_err(|e| anyhow::anyhow!("failed to get signing bytes for block: {e}"))?;

    let key = {
        let keystore = keystore.read();
        let key_info = crate::key_management::try_find(worker, &keystore)?;
        Key::try_from(key_info)?
    };

    let sig = crate::key_management::sign(
        *key.key_info.key_type(),
        key.key_info.private_key(),
        &signing_bytes,
    )?;
    Ok(sig)
}

async fn aggregate_from_bls_signatures(bls_sigs: Vec<Signature>) -> anyhow::Result<Signature> {
    tokio::task::spawn_blocking(move || aggregate_from_bls_signatures_blocking(bls_sigs)).await?
}

// Use [`aggregate_from_bls_signatures`] instead, CPU-intensive crypto should be wrapped with `spawn_blocking`
fn aggregate_from_bls_signatures_blocking(bls_sigs: Vec<Signature>) -> anyhow::Result<Signature> {
    let signatures: Vec<_> = bls_sigs
        .iter()
        .map(|sig| anyhow::Ok(bls_signatures::Signature::from_bytes(sig.bytes())?))
        .try_collect()?;

    if signatures.is_empty() {
        let sig: bls_signatures::Signature = blstrs::G2Affine::identity().into();
        let mut raw_signature: [u8; BLS_SIG_LEN] = [0; BLS_SIG_LEN];
        sig.write_bytes(&mut raw_signature.as_mut())?;
        Ok(Signature::new_bls(raw_signature.to_vec()))
    } else {
        let bls_aggregate =
            bls_signatures::aggregate(&signatures).context("failed to aggregate signatures")?;
        Ok(Signature {
            sig_type: SignatureType::Bls,
            bytes: bls_aggregate.as_bytes().to_vec(),
        })
    }
}

pub enum MinerGetBaseInfo {}
impl RpcMethod<3> for MinerGetBaseInfo {
    const NAME: &'static str = "Filecoin.MinerGetBaseInfo";
    const PARAM_NAMES: [&'static str; 3] = ["minerAddress", "epoch", "tipsetKey"];
    const API_PATHS: BitFlags<ApiPaths> = ApiPaths::all();
    const PERMISSION: Permission = Permission::Read;
    const DESCRIPTION: &'static str = "Retrieves the Miner Actor at the given address and tipset, returning basic information such as power and mining eligibility.";

    type Params = (Address, i64, ApiTipsetKey);
    type Ok = Option<MiningBaseInfo>;

    async fn handle(
        ctx: Ctx,
        (miner_address, epoch, ApiTipsetKey(tipset_key)): Self::Params,
        _: &http::Extensions,
    ) -> Result<Self::Ok, ServerError> {
        // Lotus requires an explicit tipset key for this method and rejects an
        // empty one (`NewTipSet called with zero length array of blocks`), so we
        // reject `null`/`[]` here instead of silently falling back to the
        // heaviest tipset.
        let tipset_key = tipset_key.ok_or_else(|| {
            ServerError::invalid_params("MinerGetBaseInfo requires a non-empty tipset key", None)
        })?;
        let tipset = ctx
            .chain_store()
            .load_required_tipset_or_heaviest(&tipset_key)?;

        Ok(ctx
            .state_manager
            .miner_get_base_info(ctx.beacon(), tipset, miner_address, epoch)
            .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonrpsee::types::error::ErrorCode;
    use rstest::rstest;

    #[rstest]
    #[case::unset(None, DEFAULT_FORK_SIGNALING)]
    #[case::zero(Some("0"), 0)]
    #[case::decimal(Some("42"), 42)]
    #[case::hex_upper(Some("0xF02E57ED"), 0xF02E57ED)]
    #[case::negative(Some("-1"), 0)]
    #[case::garbage(Some("off"), 0)]
    #[case::empty(Some(""), 0)]
    #[case::bare_prefix(Some("0x"), 0)]
    fn parse_fork_signaling_cases(#[case] raw: Option<&str>, #[case] expected: u64) {
        assert_eq!(parse_fork_signaling(raw), expected);
    }

    fn template_with_params_len(len: usize) -> BlockTemplate {
        let message = Message::builder()
            .params(fvm_ipld_encoding::RawBytes::new(vec![0; len]))
            .build();
        BlockTemplate {
            miner: Address::new_id(1000),
            parents: TipsetKey::default(),
            ticket: Ticket::default(),
            eproof: ElectionProof::default(),
            beacon_values: vec![],
            messages: vec![SignedMessage::new_unchecked(
                message,
                Signature::new_bls(vec![0; BLS_SIG_LEN]),
            )],
            epoch: 1,
            timestamp: 0,
            winning_post_proof: vec![],
        }
    }

    async fn create_block_error_code(template: BlockTemplate) -> ErrorCode {
        let (ctx, _) =
            crate::rpc::RPCState::for_tests(crate::rpc::test_utils::chain_store()).unwrap();
        MinerCreateBlock::handle(ctx, (template,), &Default::default())
            .await
            .unwrap_err()
            .known_code()
    }

    #[tokio::test]
    async fn create_block_rejects_params_over_lotus_limit() {
        let code = create_block_error_code(template_with_params_len(2_097_153)).await;
        assert_eq!(code, ErrorCode::InvalidParams);
    }

    #[tokio::test]
    async fn create_block_accepts_params_at_lotus_limit() {
        // The template has no parent tipset, so the handler still fails, just not on params.
        let code = create_block_error_code(template_with_params_len(2_097_152)).await;
        assert_ne!(code, ErrorCode::InvalidParams);
    }
}
