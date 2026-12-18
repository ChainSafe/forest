// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

use super::*;
use crate::shim::state_tree::ActorID;
use crate::{
    blocks::{Tipset, TipsetKey},
    lotus_json::{HasLotusJson, LotusJson, base64_standard, lotus_json_with_self},
    rpc::error::RpcErrorData,
    shim::{executor::Receipt, fvm_shared_latest::bigint::bigint_ser},
    utils::encoding::serde_byte_array,
};
use byteorder::ByteOrder as _;
use cid::Cid;
use fil_actors_shared::fvm_ipld_bitfield::BitField;
use flate2::read::DeflateDecoder;
use fvm_ipld_encoding::tuple::*;
use libp2p::PeerId;
use num::Zero as _;
use nunny::Vec as NonEmpty;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_with::{DisplayFromStr, serde_as};
use std::io::Read as _;
use std::{cmp::Ordering, time::Duration};

const MAX_LEASE_INSTANCES: u64 = 5;

/// TipSetKey is the canonically ordered concatenation of the block CIDs in a tipset.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct F3TipSetKey(
    #[schemars(with = "String")]
    #[serde(with = "base64_standard")]
    pub Vec<u8>,
);
lotus_json_with_self!(F3TipSetKey);

impl From<&TipsetKey> for F3TipSetKey {
    fn from(tsk: &TipsetKey) -> Self {
        Self(tsk.bytes().into())
    }
}

impl From<TipsetKey> for F3TipSetKey {
    fn from(tsk: TipsetKey) -> Self {
        (&tsk).into()
    }
}

impl TryFrom<F3TipSetKey> for TipsetKey {
    type Error = anyhow::Error;

    fn try_from(tsk: F3TipSetKey) -> Result<Self, Self::Error> {
        Self::from_bytes(tsk.0.into())
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct F3TipSet {
    pub key: F3TipSetKey,
    /// The verifiable oracle randomness used to elect this block's author leader
    #[schemars(with = "String")]
    #[serde(with = "base64_standard")]
    pub beacon: Vec<u8>,
    /// The period in which a new block is generated.
    /// There may be multiple rounds in an epoch.
    pub epoch: ChainEpoch,
    /// Block creation time, in seconds since the Unix epoch
    pub timestamp: u64,
}
lotus_json_with_self!(F3TipSet);

impl From<Tipset> for F3TipSet {
    fn from(ts: Tipset) -> Self {
        let key = ts.key().into();
        let beacon = {
            let entries = &ts.block_headers().first().beacon_entries;
            if let Some(last) = entries.last() {
                last.signature().to_vec()
            } else {
                vec![0; 32]
            }
        };
        let epoch = ts.epoch();
        let timestamp = ts.block_headers().first().timestamp;
        Self {
            key,
            beacon,
            epoch,
            timestamp,
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "PascalCase")]
pub struct ECTipSet {
    #[schemars(with = "String")]
    #[serde(with = "crate::lotus_json")]
    pub key: TipsetKey,
    pub epoch: ChainEpoch,
    #[schemars(with = "String")]
    #[serde(with = "crate::lotus_json")]
    pub power_table: Cid,
    #[schemars(with = "String")]
    #[serde(with = "base64_standard")]
    pub commitments: Vec<u8>,
}
lotus_json_with_self!(ECTipSet);

/// PowerEntry represents a single entry in the PowerTable, including ActorID and its StoragePower and PubKey.
#[derive(Debug, Clone, Serialize_tuple, Deserialize_tuple, Eq, PartialEq)]
pub struct F3PowerEntry {
    pub id: ActorID,
    #[serde(with = "bigint_ser")]
    pub power: num::BigInt,
    #[serde(with = "serde_byte_array")]
    pub pub_key: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Eq, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub struct F3PowerEntryLotusJson {
    #[serde(rename = "ID")]
    pub id: ActorID,
    #[schemars(with = "String")]
    #[serde(with = "crate::lotus_json")]
    pub power: num::BigInt,
    #[schemars(with = "String")]
    #[serde(with = "base64_standard")]
    pub pub_key: Vec<u8>,
}

impl HasLotusJson for F3PowerEntry {
    type LotusJson = F3PowerEntryLotusJson;

    #[cfg(test)]
    fn snapshots() -> Vec<(serde_json::Value, Self)> {
        use base64::Engine;
        use serde_json::json;
        vec![(
            json!({
              "ID": 143103,
              "Power": "1233789485318144",
              "PubKey": "jML8VZM8BBPnY7Y7ELExs+U/V4guDHkjHeCtoyJ+Ae2BfWieMVCHQXCkova1kM2T"
            }),
            Self {
                id: 143103,
                power: num::BigInt::from_str("1233789485318144").unwrap(),
                pub_key: base64::prelude::BASE64_STANDARD
                    .decode("jML8VZM8BBPnY7Y7ELExs+U/V4guDHkjHeCtoyJ+Ae2BfWieMVCHQXCkova1kM2T")
                    .unwrap(),
            },
        )]
    }

    fn into_lotus_json(self) -> Self::LotusJson {
        let Self { id, power, pub_key } = self;
        F3PowerEntryLotusJson { id, power, pub_key }
    }

    fn from_lotus_json(F3PowerEntryLotusJson { id, power, pub_key }: Self::LotusJson) -> Self {
        Self { id, power, pub_key }
    }
}

/// Entries are sorted descending order of their power, where entries with equal power are
/// sorted by ascending order of their ID.
/// This ordering is guaranteed to be stable, since a valid PowerTable cannot contain entries with duplicate IDs
impl Ord for F3PowerEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        match other.power.cmp(&self.power) {
            Ordering::Equal => self.id.cmp(&other.id),
            ord => ord,
        }
    }
}

impl PartialOrd for F3PowerEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(PartialEq, Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "PascalCase")]
pub struct F3InstanceProgress {
    #[serde(rename = "ID")]
    pub id: u64,
    pub round: u64,
    pub phase: u8,
    #[schemars(with = "LotusJson<Vec<ECTipSet>>")]
    #[serde(
        with = "crate::lotus_json",
        skip_serializing_if = "Vec::is_empty",
        default
    )]
    pub input: Vec<ECTipSet>,
}
lotus_json_with_self!(F3InstanceProgress);

impl F3InstanceProgress {
    pub fn phase_string(&self) -> &'static str {
        match self.phase {
            0 => "INITIAL",
            1 => "QUALITY",
            2 => "CONVERGE",
            3 => "PREPARE",
            4 => "COMMIT",
            5 => "DECIDE",
            6 => "TERMINATED",
            _ => "UNKNOWN",
        }
    }
}

#[derive(PartialEq, Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "PascalCase")]
pub struct GpbftConfig {
    #[schemars(with = "u64")]
    #[serde(with = "crate::lotus_json")]
    pub delta: Duration,
    pub delta_back_off_exponent: f64,
    pub quality_delta_multiplier: f64,
    pub max_lookahead_rounds: u64,

    pub chain_proposed_length: usize,

    #[schemars(with = "u64")]
    #[serde(with = "crate::lotus_json")]
    pub rebroadcast_backoff_base: Duration,
    pub rebroadcast_backoff_exponent: f64,
    pub rebroadcast_backoff_spread: f64,
    #[schemars(with = "u64")]
    #[serde(with = "crate::lotus_json")]
    pub rebroadcast_backoff_max: Duration,
}

#[derive(PartialEq, Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "PascalCase")]
pub struct EcConfig {
    #[schemars(with = "u64")]
    #[serde(with = "crate::lotus_json")]
    pub period: Duration,
    pub finality: i64,
    pub delay_multiplier: f64,
    pub base_decision_backoff_table: Vec<f64>,
    pub head_lookback: i64,
    pub finalize: bool,
}

#[derive(PartialEq, Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "PascalCase")]
pub struct CertificateExchangeConfig {
    #[schemars(with = "u64")]
    #[serde(with = "crate::lotus_json")]
    pub client_request_timeout: Duration,
    #[schemars(with = "u64")]
    #[serde(with = "crate::lotus_json")]
    pub server_request_timeout: Duration,
    #[schemars(with = "u64")]
    #[serde(with = "crate::lotus_json")]
    pub minimum_poll_interval: Duration,
    #[schemars(with = "u64")]
    #[serde(with = "crate::lotus_json")]
    pub maximum_poll_interval: Duration,
}

#[derive(PartialEq, Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "PascalCase")]
pub struct PubSubConfig {
    pub compression_enabled: bool,
    pub chain_compression_enabled: bool,
    pub g_message_subscription_buffer_size: i32,
    pub validated_message_buffer_size: i32,
}

#[derive(PartialEq, Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "PascalCase")]
pub struct ChainExchangeConfig {
    pub subscription_buffer_size: usize,
    pub max_chain_length: usize,
    pub max_instance_lookahead: usize,
    pub max_discovered_chains_per_instance: usize,
    pub max_wanted_chains_per_instance: usize,
    #[schemars(with = "u64")]
    #[serde(with = "crate::lotus_json")]
    pub rebroadcast_interval: Duration,
    #[schemars(with = "u64")]
    #[serde(with = "crate::lotus_json")]
    pub max_timestamp_age: Duration,
}

#[derive(PartialEq, Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "PascalCase")]
pub struct PartialMessageManagerConfig {
    pub pending_discovered_chains_buffer_size: i32,
    pub pending_partial_messages_buffer_size: i32,
    pub pending_chain_broadcasts_buffer_size: i32,
    pub pending_instance_removal_buffer_size: i32,
    pub completed_messages_buffer_size: i32,
    pub max_buffered_messages_per_instance: i32,
    pub max_cached_validated_messages_per_instance: i32,
}

#[serde_as]
#[derive(PartialEq, Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "PascalCase")]
pub struct F3Manifest {
    pub protocol_version: u64,
    pub initial_instance: u64,
    pub bootstrap_epoch: ChainEpoch,
    pub network_name: String, // Note: NetworkChain::Calibnet.to_string() != "calibrationnet"
    #[schemars(with = "String")]
    #[serde(with = "crate::lotus_json")]
    pub initial_power_table: Option<Cid>,
    pub committee_lookback: u64,
    #[schemars(with = "u64")]
    #[serde(with = "crate::lotus_json")]
    pub catch_up_alignment: Duration,
    pub gpbft: GpbftConfig,
    #[serde(rename = "EC")]
    pub ec: EcConfig,
    pub certificate_exchange: CertificateExchangeConfig,
    pub pub_sub: PubSubConfig,
    pub chain_exchange: ChainExchangeConfig,
    pub partial_message_manager: PartialMessageManagerConfig,
}
lotus_json_with_self!(F3Manifest);

impl F3Manifest {
    pub fn get_eth_return_from_message_receipt(receipt: &Receipt) -> anyhow::Result<Vec<u8>> {
        anyhow::ensure!(
            receipt.exit_code().is_success(),
            "unsuccessful exit code {}",
            receipt.exit_code()
        );
        let return_data = receipt.return_data();
        let eth_return =
            fvm_ipld_encoding::from_slice::<fvm_ipld_encoding::BytesDe>(&return_data)?.0;
        Ok(eth_return)
    }

    pub fn parse_contract_return(eth_return: &[u8]) -> anyhow::Result<Self> {
        const INDEXING_SLICING_ERROR: &str = "unexpected overflow in indexing slicling";
        const MAX_PAYLOAD_LEN: usize = 4 << 10;
        const SLOT_SIZE: usize = 32;
        const SLOT_COUNT: usize = 3;

        // 3*32 because there should be 3 slots minimum
        anyhow::ensure!(
            eth_return.len() >= SLOT_COUNT * SLOT_SIZE,
            "no activation information"
        );
        let (slot_activation_epoch, slot_offset, slot_payload_len, payload) = (
            eth_return
                .get(..SLOT_SIZE)
                .context(INDEXING_SLICING_ERROR)?,
            &eth_return
                .get(SLOT_SIZE..SLOT_SIZE * 2)
                .context(INDEXING_SLICING_ERROR)?,
            &eth_return
                .get(SLOT_SIZE * 2..SLOT_SIZE * 3)
                .context(INDEXING_SLICING_ERROR)?,
            &eth_return
                .get(SLOT_SIZE * 3..)
                .context(INDEXING_SLICING_ERROR)?,
        );
        // parse activation epoch from slot 1
        let activation_epoch = byteorder::BigEndian::read_u64(
            slot_activation_epoch.last_chunk::<8>().expect("infallible"),
        );
        // slot 2 is the offset to variable length bytes
        // it is always the same 0x00000...0040
        for (i, &v) in slot_offset
            .get(..SLOT_SIZE - 1)
            .context(INDEXING_SLICING_ERROR)?
            .iter()
            .enumerate()
        {
            anyhow::ensure!(
                v == 0,
                "wrong value for offset (padding): slot[{i}] = 0x{v:x} != 0x00"
            );
        }
        let slot_offset_last = *slot_offset.last().context("unexpected empty slot_offset")?;
        anyhow::ensure!(
            slot_offset_last == 0x40,
            "wrong value for offset : slot[31] = 0x{slot_offset_last:x} != 0x40",
        );
        // parse payload length from slot 3
        let payload_len =
            byteorder::BigEndian::read_u64(slot_payload_len.last_chunk::<8>().expect("infallible"))
                as usize;
        anyhow::ensure!(
            payload_len <= MAX_PAYLOAD_LEN,
            "too long declared payload: {payload_len} > {MAX_PAYLOAD_LEN}"
        );
        anyhow::ensure!(
            payload_len <= payload.len(),
            "not enough remaining bytes: {payload_len} > {}",
            payload.len()
        );
        anyhow::ensure!(
            activation_epoch < u64::MAX && payload_len > 0,
            "no active activation"
        );
        let compressed_manifest_bytes = payload
            .get(..payload_len)
            .context("not enough remaining bytes in payload")?;
        let mut deflater = DeflateDecoder::new(compressed_manifest_bytes);
        let mut manifest_bytes = vec![];
        deflater.read_to_end(&mut manifest_bytes)?;
        let manifest: F3Manifest = serde_json::from_slice(&manifest_bytes)?;
        anyhow::ensure!(
            manifest.bootstrap_epoch >= 0 && manifest.bootstrap_epoch as u64 == activation_epoch,
            "bootstrap epoch does not match: {} != {activation_epoch}",
            manifest.bootstrap_epoch
        );
        Ok(manifest)
    }
}

impl TryFrom<&Receipt> for F3Manifest {
    type Error = anyhow::Error;

    fn try_from(receipt: &Receipt) -> Result<Self, Self::Error> {
        let eth_return = Self::get_eth_return_from_message_receipt(receipt)?;
        Self::parse_contract_return(&eth_return)
    }
}

impl TryFrom<Receipt> for F3Manifest {
    type Error = anyhow::Error;

    fn try_from(receipt: Receipt) -> Result<Self, Self::Error> {
        Self::try_from(&receipt)
    }
}

#[derive(PartialEq, Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "PascalCase")]
pub struct SupplementalData {
    #[schemars(with = "String")]
    #[serde(with = "base64_standard")]
    pub commitments: Vec<u8>,
    #[schemars(with = "String")]
    #[serde(with = "crate::lotus_json")]
    pub power_table: Cid,
}
lotus_json_with_self!(SupplementalData);

#[derive(PartialEq, Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "PascalCase")]
pub struct PowerTableDelta {
    #[serde(rename = "ParticipantID")]
    pub participant_id: ActorID,
    #[schemars(with = "String")]
    #[serde(with = "crate::lotus_json")]
    pub power_delta: num::BigInt,
    #[schemars(with = "String")]
    #[serde(with = "crate::lotus_json")]
    pub signing_key: Vec<u8>,
}
lotus_json_with_self!(PowerTableDelta);

#[derive(PartialEq, Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "PascalCase")]
pub struct FinalityCertificate {
    #[serde(rename = "GPBFTInstance")]
    pub instance: u64,
    #[schemars(with = "LotusJson<NonEmpty<ECTipSet>>")]
    #[serde(rename = "ECChain", with = "crate::lotus_json")]
    pub ec_chain: NonEmpty<ECTipSet>,
    #[schemars(with = "LotusJson<SupplementalData>")]
    #[serde(with = "crate::lotus_json")]
    pub supplemental_data: SupplementalData,
    #[schemars(with = "Vec<u8>")]
    #[serde(with = "crate::lotus_json")]
    pub signers: BitField,
    #[schemars(with = "String")]
    #[serde(with = "crate::lotus_json")]
    pub signature: Vec<u8>,
    #[schemars(with = "LotusJson<Vec<PowerTableDelta>>")]
    #[serde(
        with = "crate::lotus_json",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub power_table_delta: Vec<PowerTableDelta>,
}
lotus_json_with_self!(FinalityCertificate);

impl FinalityCertificate {
    pub fn power_table_delta_string(&self) -> String {
        let total_diff = self
            .power_table_delta
            .iter()
            .fold(num::BigInt::zero(), |acc, i| acc + &i.power_delta);
        if total_diff.is_zero() {
            "None".into()
        } else {
            format!(
                "Total of {total_diff} storage power across {} miner(s).",
                self.power_table_delta.len()
            )
        }
    }

    pub fn chain_base(&self) -> &ECTipSet {
        self.ec_chain.first()
    }

    pub fn chain_head(&self) -> &ECTipSet {
        self.ec_chain.last()
    }
}

#[derive(PartialEq, Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "PascalCase")]
pub struct F3Participant {
    #[serde(rename = "MinerID")]
    pub miner_id: u64,
    pub from_instance: u64,
    pub validity_term: u64,
}
lotus_json_with_self!(F3Participant);

impl From<F3ParticipationLease> for F3Participant {
    fn from(value: F3ParticipationLease) -> Self {
        let F3ParticipationLease {
            miner_id,
            from_instance,
            validity_term,
            ..
        } = value;
        Self {
            miner_id,
            from_instance,
            validity_term,
        }
    }
}

impl From<&F3ParticipationLease> for F3Participant {
    fn from(value: &F3ParticipationLease) -> Self {
        let &F3ParticipationLease {
            miner_id,
            from_instance,
            validity_term,
            ..
        } = value;
        Self {
            miner_id,
            from_instance,
            validity_term,
        }
    }
}

/// Failures of the F3 participation calls, with the texts and codes of their Lotus counterparts
/// (<https://github.com/filecoin-project/lotus/blob/v1.39.2/api/api_errors.go#L22-L35>, where
/// go-jsonrpc's `FirstUserCode` is 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[repr(i32)]
pub enum F3ParticipationError {
    /// Lotus returns a plain error here, which `go-jsonrpc` sends with code 1.
    #[error("not enough instances")]
    NotEnoughInstances = 1,
    #[error("f3 is disabled")]
    Disabled = 4,
    #[error("ticket is not valid")]
    TicketInvalid = 5,
    #[error("ticket has expired")]
    TicketExpired = 6,
    #[error("issuer does not match current node")]
    IssuerMismatch = 7,
    #[error("requested instance count too high")]
    TooManyInstances = 8,
    #[error("ticket starts before existing lease")]
    TicketStartBeforeExisting = 9,
}

impl RpcErrorData for F3ParticipationError {
    fn error_code(&self) -> Option<i32> {
        Some(*self as i32)
    }
}

/// defines the lease granted to a storage provider for
/// participating in F3 consensus, detailing the session identifier, issuer,
/// subject, and the expiration instance.
#[derive(PartialEq, Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "PascalCase")]
pub struct ApiF3ParticipationLease {
    /// the name of the network this lease belongs to.
    pub network: String,
    /// the identity of the node that issued the lease.
    #[schemars(with = "String")]
    pub issuer: PeerId,
    /// the actor ID of the miner that holds the lease.
    #[serde(rename = "MinerID")]
    pub miner_id: u64,
    /// specifies the instance ID from which this lease is valid.
    pub from_instance: u64,
    /// specifies the number of instances for which the lease remains valid from the FromInstance.
    pub validity_term: u64,
}

#[serde_as]
#[derive(PartialEq, Debug, Clone, Serialize_tuple, Deserialize_tuple)]
#[serde(rename_all = "PascalCase")]
pub struct F3ParticipationLease {
    /// The F3 manifest's network name (`filecoin`, `calibrationnet2`), not Forest's chain name.
    pub network: String,
    #[serde_as(as = "DisplayFromStr")]
    pub issuer: PeerId,
    pub miner_id: u64,
    pub from_instance: u64,
    pub validity_term: u64,
}

impl HasLotusJson for F3ParticipationLease {
    type LotusJson = ApiF3ParticipationLease;

    #[cfg(test)]
    fn snapshots() -> Vec<(serde_json::Value, Self)> {
        vec![(
            serde_json::json!({
                "Network": "calibrationnet2",
                "Issuer": "12D3KooWJWEqg4KqzqABLyM21KAmaJc3jtPsXBk6bM6Yr7PKHg3K",
                "MinerID": 1000,
                "FromInstance": 10,
                "ValidityTerm": 5,
            }),
            Self {
                network: "calibrationnet2".into(),
                issuer: PeerId::from_str("12D3KooWJWEqg4KqzqABLyM21KAmaJc3jtPsXBk6bM6Yr7PKHg3K")
                    .unwrap(),
                miner_id: 1000,
                from_instance: 10,
                validity_term: 5,
            },
        )]
    }

    fn into_lotus_json(self) -> Self::LotusJson {
        let Self {
            network,
            issuer,
            miner_id,
            from_instance,
            validity_term,
        } = self;
        Self::LotusJson {
            network,
            issuer,
            miner_id,
            from_instance,
            validity_term,
        }
    }

    fn from_lotus_json(lotus_json: Self::LotusJson) -> Self {
        let Self::LotusJson {
            network,
            issuer,
            miner_id,
            from_instance,
            validity_term,
        } = lotus_json;
        Self {
            network,
            issuer,
            miner_id,
            from_instance,
            validity_term,
        }
    }
}

#[derive(Debug)]
pub struct F3LeaseManager {
    peer_id: PeerId,
    leases: RwLock<HashMap<u64, F3ParticipationLease>>,
}

impl F3LeaseManager {
    pub fn new(peer_id: PeerId) -> Self {
        Self {
            peer_id,
            leases: Default::default(),
        }
    }

    /// Returns the leases that run at `current_instance` and forgets, with a warning, the ones that
    /// ended before it, as Lotus does:
    pub fn get_active_participants(
        &self,
        current_instance: u64,
    ) -> HashMap<u64, F3ParticipationLease> {
        let mut leases = self.leases.write();
        leases.retain(|miner_id, lease| {
            // A stored lease passed `validate_ticket`, so the sum does not overflow.
            let active = lease.from_instance + lease.validity_term >= current_instance;
            if !active {
                tracing::warn!(
                    "lost F3 participation lease for miner {miner_id} at instance {current_instance}"
                );
            }
            active
        });
        leases.clone()
    }

    /// Returns a lease for miner `miner_id` that runs `instances` instances from
    /// `current_instance`.
    pub fn get_or_renew_participation_lease(
        &self,
        miner_id: u64,
        previous_ticket: &[u8],
        instances: u64,
        network: &str,
        current_instance: u64,
    ) -> Result<F3ParticipationLease, F3ParticipationError> {
        if instances == 0 {
            return Err(F3ParticipationError::NotEnoughInstances);
        }
        if instances > MAX_LEASE_INSTANCES {
            return Err(F3ParticipationError::TooManyInstances);
        }
        // A ticket that has ended, or one of this node, cannot make two nodes vote for the miner;
        // one that cannot be read may be a running ticket of another node
        if !previous_ticket.is_empty()
            && let Err(
                e @ (F3ParticipationError::TicketInvalid | F3ParticipationError::IssuerMismatch),
            ) = self.validate_ticket(previous_ticket, network, current_instance)
        {
            return Err(e);
        }
        Ok(F3ParticipationLease {
            network: network.to_owned(),
            issuer: self.peer_id,
            miner_id,
            from_instance: current_instance,
            validity_term: instances,
        })
    }

    /// Records the lease of `ticket` and returns it from `current_instance`, with `validity_term`
    /// set to the instances left, at most the ticket's term.
    pub fn participate(
        &self,
        ticket: &[u8],
        network: &str,
        current_instance: u64,
    ) -> Result<F3ParticipationLease, F3ParticipationError> {
        let lease = self.validate_ticket(ticket, network, current_instance)?;
        // One guard for the check and the insert, so concurrent calls cannot both pass it.
        let mut leases = self.leases.write();
        if let Some(old_lease) = leases.get(&lease.miner_id) {
            // For safety, the lease start never decreases on the same F3 network:
            // <https://github.com/filecoin-project/lotus/blob/v1.39.2/chain/lf3/participation_lease.go#L105-L108>
            if old_lease.network == lease.network && old_lease.from_instance > lease.from_instance {
                return Err(F3ParticipationError::TicketStartBeforeExisting);
            }
        } else {
            tracing::info!("started participating in F3 for miner {}", lease.miner_id);
        }
        let rebased = F3ParticipationLease {
            from_instance: current_instance,
            // Lotus does not cap the term:
            // <https://github.com/filecoin-project/lotus/blob/v1.39.2/chain/lf3/participation_lease.go#L117-L118>
            // lotus-miner sleeps in proportion to it before it asks again:
            // <https://github.com/filecoin-project/lotus/blob/v1.39.2/chain/lf3/participation.go#L235-L241>
            // So on a node behind the start of its own ticket (its F3 data deleted), an uncapped
            // term keeps the miner asleep while the node catches up past the end of the lease.
            // No underflow: `validate_ticket` refused tickets that have ended.
            validity_term: (lease.from_instance + lease.validity_term - current_instance)
                .min(lease.validity_term),
            ..lease.clone()
        };
        leases.insert(lease.miner_id, lease);
        Ok(rebased)
    }

    /// Decodes `ticket` and checks it against the F3 network name, the current instance and this
    /// node.
    fn validate_ticket(
        &self,
        ticket: &[u8],
        network: &str,
        current_instance: u64,
    ) -> Result<F3ParticipationLease, F3ParticipationError> {
        let lease: F3ParticipationLease = fvm_ipld_encoding::from_slice(ticket)
            .map_err(|_| F3ParticipationError::TicketInvalid)?;
        // The ticket is unsigned, so the sum can overflow; Lotus wraps it instead:
        // <https://github.com/filecoin-project/lotus/blob/v1.39.2/api/api_full.go#L1109-L1111>
        let expired = lease
            .from_instance
            .checked_add(lease.validity_term)
            .is_none_or(|to_instance| current_instance > to_instance);
        // Lotus answers every failed check at once, which go-jsonrpc sends as code 1:
        // <https://github.com/filecoin-project/lotus/blob/v1.39.2/chain/lf3/participation_lease.go#L187-L205>.
        if lease.network != network || expired {
            Err(F3ParticipationError::TicketExpired)
        } else if lease.issuer != self.peer_id {
            Err(F3ParticipationError::IssuerMismatch)
        } else if lease.validity_term > MAX_LEASE_INSTANCES {
            Err(F3ParticipationError::TooManyInstances)
        } else {
            Ok(lease)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::encoding::hex;
    use base64::prelude::*;
    use rstest::rstest;
    use std::collections::BTreeSet;

    /// `NetworkName` in `f3-sidecar/f3manifest_calibnet.json`.
    const NETWORK: &str = "calibrationnet2";

    #[test]
    fn snapshots_f3_power_entry() {
        crate::lotus_json::assert_all_snapshots::<F3PowerEntry>();
    }

    #[test]
    fn decode_f3_participation_lease_ticket_from_lotus() {
        // ticket is generated from a Lotus node by calling `Filecoin.F3GetOrRenewParticipationTicket`
        // params: ["t01000", "", 1]
        let ticket = "hW5jYWxpYnJhdGlvbm5ldHg0MTJEM0tvb1dKV0VxZzRLcXpxQUJMeU0yMUtBbWFKYzNqdFBzWEJrNmJNNllyN1BLSGczSxkD6AAB";
        let ticket_bytes = BASE64_STANDARD.decode(ticket).unwrap();
        let lease: F3ParticipationLease =
            fvm_ipld_encoding::from_slice(ticket_bytes.as_slice()).unwrap();
        assert_eq!(
            lease,
            F3ParticipationLease {
                network: "calibrationnet".into(),
                issuer: PeerId::from_str("12D3KooWJWEqg4KqzqABLyM21KAmaJc3jtPsXBk6bM6Yr7PKHg3K")
                    .unwrap(),
                miner_id: 1000,
                from_instance: 0,
                validity_term: 1,
            }
        );
    }

    #[test]
    fn f3_participation_lease_ticket_serde_roundtrip() {
        let lease = F3ParticipationLease {
            network: NETWORK.into(),
            issuer: PeerId::from_str("12D3KooWJWEqg4KqzqABLyM21KAmaJc3jtPsXBk6bM6Yr7PKHg3K")
                .unwrap(),
            miner_id: 1000,
            from_instance: 0,
            validity_term: 1,
        };
        let ticket = fvm_ipld_encoding::to_vec(&lease).unwrap();
        let decoded: F3ParticipationLease = fvm_ipld_encoding::from_slice(&ticket).unwrap();
        assert_eq!(lease, decoded);
    }

    #[test]
    fn f3_participation_lease_snapshots() {
        crate::lotus_json::assert_all_snapshots::<F3ParticipationLease>();
    }

    /// lotus-miner's loop: a ticket, the lease, the same ticket again until two instances are left,
    /// then a new ticket whose lease overlaps the old one.
    #[test]
    fn f3_lease_worked_example() {
        let manager = F3LeaseManager::new(this_node());
        let first = ticket(
            manager
                .get_or_renew_participation_lease(1000, &[], 5, NETWORK, 10)
                .unwrap(),
        );
        assert_eq!(
            manager.participate(&first, NETWORK, 10),
            Ok(lease(this_node(), 10, 5))
        );
        assert_eq!(
            manager.participate(&first, NETWORK, 13),
            Ok(lease(this_node(), 13, 2)) // 10 + 5 - 13: time to renew
        );
        let renewed = ticket(
            manager
                .get_or_renew_participation_lease(1000, &first, 5, NETWORK, 13)
                .unwrap(),
        );
        assert_eq!(
            manager.participate(&renewed, NETWORK, 13),
            Ok(lease(this_node(), 13, 5))
        );
        assert!(manager.get_active_participants(18).contains_key(&1000)); // 13 + 5
    }

    #[test]
    fn f3_lease_refuses_instance_counts() {
        let manager = F3LeaseManager::new(this_node());
        let renew = |previous: &[u8], instances| {
            manager.get_or_renew_participation_lease(1000, previous, instances, NETWORK, 20)
        };
        assert_eq!(renew(&[], 0), Err(F3ParticipationError::NotEnoughInstances));
        assert_eq!(renew(&[], 6), Err(F3ParticipationError::TooManyInstances));
        // Lotus checks the count before the previous ticket.
        assert_eq!(
            renew(b"garbage", 6),
            Err(F3ParticipationError::TooManyInstances)
        );
    }

    #[rstest]
    #[case::unreadable(b"garbage".to_vec(), Err(F3ParticipationError::TicketInvalid))]
    #[case::other_node_running(
        ticket(lease(other_node(), 18, 5)),
        Err(F3ParticipationError::IssuerMismatch)
    )]
    #[case::other_node_running_too_long(
        ticket(lease(other_node(), 18, 6)),
        Err(F3ParticipationError::IssuerMismatch)
    )]
    #[case::other_node_ended(ticket(lease(other_node(), 10, 5)), Ok(()))]
    #[case::other_network(ticket(on_network("calibnet", lease(other_node(), 18, 5))), Ok(()))]
    #[case::own_running(ticket(lease(this_node(), 18, 5)), Ok(()))]
    #[case::own_too_long(ticket(lease(this_node(), 18, 6)), Ok(()))]
    fn f3_renew_with_previous_ticket(
        #[case] previous: Vec<u8>,
        #[case] expected: Result<(), F3ParticipationError>,
    ) {
        let manager = F3LeaseManager::new(this_node());
        assert_eq!(
            manager
                .get_or_renew_participation_lease(1000, &previous, 5, NETWORK, 20)
                .map(|_| ()),
            expected
        );
    }

    /// Renewing a running ticket of this node without progress gives the same ticket.
    #[test]
    fn f3_renew_own_ticket_without_progress() {
        let manager = F3LeaseManager::new(this_node());
        let previous = ticket(lease(this_node(), 20, 5));
        let renewed = manager
            .get_or_renew_participation_lease(1000, &previous, 5, NETWORK, 20)
            .unwrap();
        assert_eq!(ticket(renewed), previous);
    }

    /// What `F3Participate` answers for each kind of bad ticket, at instance 20.
    #[rstest]
    #[case::unreadable(b"garbage".to_vec(), F3ParticipationError::TicketInvalid)]
    // 10 + 5 < 20
    #[case::ended(ticket(lease(this_node(), 10, 5)), F3ParticipationError::TicketExpired)]
    #[case::end_overflows(
        ticket(lease(this_node(), u64::MAX, 1)),
        F3ParticipationError::TicketExpired
    )]
    // A ticket issued by Forest before #7847 names the chain, not the F3 network.
    #[case::other_network(
        ticket(on_network("calibnet", lease(this_node(), 18, 5))),
        F3ParticipationError::TicketExpired
    )]
    // Expiry before issuer, so a miner that switched nodes asks for a new ticket.
    #[case::other_node_ended(
        ticket(lease(other_node(), 10, 5)),
        F3ParticipationError::TicketExpired
    )]
    #[case::other_node_running(
        ticket(lease(other_node(), 18, 5)),
        F3ParticipationError::IssuerMismatch
    )]
    #[case::too_long(
        ticket(lease(this_node(), 18, 6)),
        F3ParticipationError::TooManyInstances
    )]
    fn f3_participate_refuses(#[case] bytes: Vec<u8>, #[case] expected: F3ParticipationError) {
        let manager = F3LeaseManager::new(this_node());
        assert_eq!(manager.participate(&bytes, NETWORK, 20), Err(expected));
    }

    /// The answer counts down from the current instance, and never above the ticket's term.
    #[test]
    fn f3_participate_rebases_lease() {
        let manager = F3LeaseManager::new(this_node());
        let rebased = |from_instance, validity_term, current_instance| {
            let bytes = ticket(lease(this_node(), from_instance, validity_term));
            manager
                .participate(&bytes, NETWORK, current_instance)
                .map(|answer| (answer.from_instance, answer.validity_term))
        };
        assert_eq!(rebased(10, 5, 12), Ok((12, 3))); // 10 + 5 - 12
        assert_eq!(rebased(10, 5, 15), Ok((15, 0))); // its last instance
        // A node behind its own ticket, as after its F3 data was deleted.
        assert_eq!(rebased(10, 3, 0), Ok((0, 3))); // 10 + 3 - 0, capped at 3
    }

    #[test]
    fn f3_participate_never_moves_lease_start_back() {
        let manager = F3LeaseManager::new(this_node());
        manager
            .participate(&ticket(lease(this_node(), 12, 5)), NETWORK, 12)
            .unwrap();
        assert_eq!(
            manager.participate(&ticket(lease(this_node(), 11, 5)), NETWORK, 12),
            Err(F3ParticipationError::TicketStartBeforeExisting)
        );
        // A lease of another F3 network gives way.
        let other_network = on_network("othernet", lease(this_node(), 11, 5));
        assert!(
            manager
                .participate(&ticket(other_network), "othernet", 12)
                .is_ok()
        );
    }

    /// Lotus's "get participants" case: leases end one by one and are forgotten.
    #[test]
    fn f3_active_participants_drop_ended_leases() {
        let manager = F3LeaseManager::new(this_node());
        manager
            .participate(&ticket(lease(this_node(), 11, 4)), NETWORK, 11)
            .unwrap();
        let miner_456 = F3ParticipationLease {
            miner_id: 456,
            ..lease(this_node(), 11, 5)
        };
        manager
            .participate(&ticket(miner_456), NETWORK, 11)
            .unwrap();
        let participants = |current_instance| {
            manager
                .get_active_participants(current_instance)
                .into_keys()
                .collect::<BTreeSet<_>>()
        };
        assert_eq!(participants(11), BTreeSet::from([1000, 456]));
        assert_eq!(participants(16), BTreeSet::from([456])); // 11 + 4 < 16
        assert_eq!(participants(17), BTreeSet::new()); // 11 + 5 < 17
        assert!(manager.leases.read().is_empty());
    }

    #[rstest]
    #[case(F3ParticipationError::Disabled, 4)]
    #[case(F3ParticipationError::TicketInvalid, 5)]
    #[case(F3ParticipationError::TicketExpired, 6)]
    #[case(F3ParticipationError::IssuerMismatch, 7)]
    #[case(F3ParticipationError::TooManyInstances, 8)]
    #[case(F3ParticipationError::TicketStartBeforeExisting, 9)]
    #[case(F3ParticipationError::NotEnoughInstances, 1)]
    fn f3_participation_error_codes(#[case] error: F3ParticipationError, #[case] code: i32) {
        assert_eq!(crate::rpc::ServerError::from(error).code(), code);
    }

    fn this_node() -> PeerId {
        PeerId::from_str("12D3KooWJWEqg4KqzqABLyM21KAmaJc3jtPsXBk6bM6Yr7PKHg3K")
            .expect("a valid peer ID")
    }

    fn other_node() -> PeerId {
        PeerId::from_str("12D3KooWGzxzKZYveHXtpG6AsrUJBcWxHBFS2HsEoGTxrMLvKXtf")
            .expect("a valid peer ID")
    }

    /// Returns the lease of miner 1000 on [`NETWORK`].
    fn lease(issuer: PeerId, from_instance: u64, validity_term: u64) -> F3ParticipationLease {
        F3ParticipationLease {
            network: NETWORK.into(),
            issuer,
            miner_id: 1000,
            from_instance,
            validity_term,
        }
    }

    fn on_network(network: &str, lease: F3ParticipationLease) -> F3ParticipationLease {
        F3ParticipationLease {
            network: network.into(),
            ..lease
        }
    }

    fn ticket(lease: F3ParticipationLease) -> Vec<u8> {
        fvm_ipld_encoding::to_vec(&lease).expect("a lease encodes")
    }

    #[test]
    fn f3_manifest_serde_roundtrip() {
        // lotus f3 manifest --output json
        let lotus_json = serde_json::json!({
          "ProtocolVersion": 7,
          "InitialInstance": 0,
          "BootstrapEpoch": 2081674,
          "NetworkName": "calibrationnet",
          "InitialPowerTable": {
            "/": "bafy2bzaceab236vmmb3n4q4tkvua2n4dphcbzzxerxuey3mot4g3cov5j3r2c"
          },
          "CommitteeLookback": 10,
          "CatchUpAlignment": 15000000000_u64,
          "Gpbft": {
            "Delta": 6000000000_u64,
            "DeltaBackOffExponent": 2_f64,
            "QualityDeltaMultiplier": 1_f64,
            "MaxLookaheadRounds": 5,
            "ChainProposedLength": 100,
            "RebroadcastBackoffBase": 6000000000_u64,
            "RebroadcastBackoffExponent": 1.3,
            "RebroadcastBackoffSpread": 0.1,
            "RebroadcastBackoffMax": 60000000000_u64
          },
          "EC": {
            "Period": 30000000000_u64,
            "Finality": 900,
            "DelayMultiplier": 2_f64,
            "BaseDecisionBackoffTable": [
              1.3,
              1.69,
              2.2,
              2.86,
              3.71,
              4.83,
              6.27,
              7.5
            ],
            "HeadLookback": 4,
            "Finalize": true
          },
          "CertificateExchange": {
            "ClientRequestTimeout": 10000000000_u64,
            "ServerRequestTimeout": 60000000000_u64,
            "MinimumPollInterval": 30000000000_u64,
            "MaximumPollInterval": 120000000000_u64
          },
          "PubSub": {
            "CompressionEnabled": false,
            "ChainCompressionEnabled": true,
            "GMessageSubscriptionBufferSize": 128,
            "ValidatedMessageBufferSize": 128
          },
          "ChainExchange": {
            "SubscriptionBufferSize": 32,
            "MaxChainLength": 100,
            "MaxInstanceLookahead": 10,
            "MaxDiscoveredChainsPerInstance": 1000,
            "MaxWantedChainsPerInstance": 1000,
            "RebroadcastInterval": 2000000000_u64,
            "MaxTimestampAge": 8000000000_u64
          },
          "PartialMessageManager": {
            "PendingDiscoveredChainsBufferSize": 100,
            "PendingPartialMessagesBufferSize": 100,
            "PendingChainBroadcastsBufferSize": 100,
            "PendingInstanceRemovalBufferSize": 10,
            "CompletedMessagesBufferSize": 100,
            "MaxBufferedMessagesPerInstance": 25000,
            "MaxCachedValidatedMessagesPerInstance": 25000
          }
        });
        let manifest: F3Manifest = serde_json::from_value(lotus_json.clone()).unwrap();
        let serialized = serde_json::to_value(manifest).unwrap();
        assert_eq!(lotus_json, serialized);
    }

    #[test]
    fn f3_certificate_serde_roundtrip() {
        // lotus f3 c get --output json 6204
        let lotus_json = serde_json::json!({
          "GPBFTInstance": 6204,
          "ECChain": [
            {
              "Key": [
                {
                  "/": "bafy2bzacedknayz2ofrjwbjopek5aqz3z5whmtxk6xn35i2a2ydsrgsvnovzg"
                },
                {
                  "/": "bafy2bzacecndvxxvr7hgjdr2w5ezc5bvbk2n5vvocfw6fqwhbcxyimgtbhnpu"
                }
              ],
              "Commitments": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
              "Epoch": 2088927,
              "PowerTable": {
                "/": "bafy2bzaceazjn2promafvtkaquebfgc3xvhoavdbxwns4i54ilgnzch7pkgua"
              }
            },
            {
              "Key": [
                {
                  "/": "bafy2bzacealh6yg6v7ae5oawrfwniyms5o2n7tz2xegvqu7gkeugh7ga5jtze"
                },
                {
                  "/": "bafy2bzaceabmfeiw4d55ichcfrsrngeel2lprpk3qbtxmtkbjm5eaezxdpxbu"
                },
                {
                  "/": "bafy2bzacec4uupurmazrlwavzk3b5slsy4ye35mwpkepvt2ici3lwbhywvac6"
                },
                {
                  "/": "bafy2bzacedaybwo3l3dvdhvhdj43u7ttlxtfqxvhmc2nuzeysjemspp6ne5cq"
                }
              ],
          "Commitments": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
              "Epoch": 2088928,
              "PowerTable": {
                "/": "bafy2bzaceazjn2promafvtkaquebfgc3xvhoavdbxwns4i54ilgnzch7pkgua"
              }
            }
          ],
          "SupplementalData": {
            "Commitments": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            "PowerTable": {
              "/": "bafy2bzaceazjn2promafvtkaquebfgc3xvhoavdbxwns4i54ilgnzch7pkgua"
            }
          },
          "Signers": [
            0,
            3
          ],
          "Signature": "uYtvw/NWm2jKQj+d99UAG4aiPnpAMSrwAWIusv0XkjsOYYR0fyU4nUM++cAQGO47E2/J8WSDjstLgL+yMVAFC+Tgao4o9ILXIlhqhxObnNZ/Ehanajthif9SaRe1AO69",
          "PowerTableDelta": [
            {
              "ParticipantID": 3782,
              "PowerDelta": "76347338653696",
              "SigningKey": "lXSMTNEVmIdVxJV4clmW35jrlsBEfytNUGTWVih2dFlQ1k/7QQttsUGzpD5JoNaQ"
            }
          ]
        });
        let cert: FinalityCertificate = serde_json::from_value(lotus_json.clone()).unwrap();
        let serialized = serde_json::to_value(cert).unwrap();
        assert_eq!(lotus_json, serialized);
    }

    #[test]
    fn test_f3_manifest_parse_contract_return() {
        // The solidity contract: https://github.com/filecoin-project/f3-activation-contract/blob/063cd51a46f61b717375fe5675a6ddc73f4d8626/contracts/F3Parameters.sol
        let eth_return_hex = include_str!("contract_return.hex").trim();
        let eth_return = hex::decode(eth_return_hex).unwrap();
        let manifest = F3Manifest::parse_contract_return(&eth_return).unwrap();
        assert_eq!(
            manifest,
            serde_json::from_str::<F3Manifest>(include_str!("contract_manifest_golden.json"))
                .unwrap(),
        );
    }
}
