// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

//! The miner the trials drive: a `lotus-miner` whose full node is Forest, reached through the
//! Lotus Miner JSON-RPC API, which Forest's RPC does not define, and through its CLI.

use crate::dev::subcommands::tests_cmd::helpers::{docker, harness_env, poll};
use crate::rpc::{ApiPaths, Client, Request};
use crate::shim::address::Address;
use crate::utils::UrlFromMultiAddr;
use anyhow::{Context as _, bail};
use itertools::Itertools as _;
use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::json;
use std::str::FromStr as _;
use std::sync::atomic::{AtomicU8, Ordering};

/// The miner's on-chain actor and its API.
pub(super) struct TestMiner {
    pub actor: Address,
    pub api: MinerApi,
}

impl TestMiner {
    /// Returns the genesis miner the compose devnet runs.
    pub fn genesis() -> anyhow::Result<Self> {
        let raw = harness_env("MINER_ACTOR_ADDRESS")?;
        let actor = Address::from_str(&raw)
            .with_context(|| format!("invalid MINER_ACTOR_ADDRESS `{raw}`"))?;
        Ok(Self {
            actor,
            api: MinerApi::connect()?,
        })
    }
}

/// The full node of one `lotus-miner` command and the permissions the command has on it.
#[derive(Debug)]
pub(super) enum Node {
    Forest(Permissions),
    Lotus(Permissions),
}

/// What a `lotus-miner` command may call on its full node.
#[derive(Debug)]
pub(super) enum Permissions {
    /// The read methods only: the command gets no token.
    Read,
    /// Every method: the command gets the node's admin token.
    Admin,
}

/// Runs `lotus-miner <args>` in the miner's container with `node` as the command's full node and
/// returns its trimmed stdout.
///
/// # Errors
/// `node` is [`Node::Lotus`] with [`Permissions::Admin`], a harness variable is not set, or the
/// command exits non-zero; the error then carries its stderr.
pub(super) fn lotus_miner_exec(node: Node, args: &[&str]) -> anyhow::Result<String> {
    let api_info = match node {
        Node::Forest(Permissions::Read) => {
            let port = harness_env("FOREST_RPC_PORT")?;
            format!("/dns/forest/tcp/{port}/http")
        }
        Node::Forest(Permissions::Admin) => {
            let port = harness_env("FOREST_RPC_PORT")?;
            let data_dir = harness_env("FOREST_DATA_DIR")?;
            // The shell in the container reads the token, so it stays out of the `docker`
            // arguments that a failure prints.
            format!("$(cat '{data_dir}/token.jwt'):/dns/forest/tcp/{port}/http")
        }
        Node::Lotus(Permissions::Read) => {
            let port = harness_env("LOTUS_RPC_PORT")?;
            format!("/dns/lotus/tcp/{port}/http")
        }
        Node::Lotus(Permissions::Admin) => {
            bail!("`lotus-miner` with Lotus's admin token is not supported: no trial needs it")
        }
    };
    // A `docker exec` gets nothing the container's entrypoint shell exports, hence the export.
    let script = format!("export FULLNODE_API_INFO=\"{api_info}\" && exec lotus-miner \"$@\"");
    let mut full = vec!["exec", "lotus-miner", "sh", "-c", &script, "lotus-miner"];
    full.extend_from_slice(args);
    docker(&full).with_context(|| {
        format!(
            "`lotus-miner {}` with {node:?} as its full node",
            args.join(" ")
        )
    })
}

/// The Lotus Miner API; its token must be admin, since the batch flushes are admin methods.
pub(super) struct MinerApi(Client);

impl MinerApi {
    /// Connects to `MINER_API_INFO`.
    pub fn connect() -> anyhow::Result<Self> {
        let raw = harness_env("MINER_API_INFO")?;
        let UrlFromMultiAddr(url) = raw.parse().context("parsing MINER_API_INFO")?;
        Ok(Self(Client::from_url(url)))
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: &'static str,
        params: serde_json::Value,
    ) -> anyhow::Result<T> {
        let result: serde_json::Value = super::call(
            &self.0,
            "Lotus Miner",
            Request::new(method, params, ApiPaths::V0),
        )
        .await?;
        serde_json::from_value(result)
            .with_context(|| format!("decoding the Lotus Miner {method} result"))
    }

    /// Starts sealing a new CC sector and returns its number.
    pub async fn pledge_sector(&self) -> anyhow::Result<u64> {
        let id: SectorId = self.call("Filecoin.PledgeSector", json!([])).await?;
        Ok(id.number)
    }

    async fn sectors_status(&self, sector: u64) -> anyhow::Result<SectorStatus> {
        self.call("Filecoin.SectorsStatus", json!([sector, false]))
            .await
    }

    /// Flushes the pre-commit and commit batches, which Lotus may otherwise hold for up to a day
    /// (<https://github.com/filecoin-project/lotus/blob/v1.38.3/node/config/def.go#L129-L137>).
    async fn flush_sealing_batches(&self) -> anyhow::Result<()> {
        for method in [
            "Filecoin.SectorPreCommitFlush",
            "Filecoin.SectorCommitFlush",
        ] {
            self.call::<IgnoredAny>(method, json!([])).await?;
        }
        Ok(())
    }

    /// Waits until `sector` is `Proving` or `Available`, flushing the sealing batches on every
    /// poll; a state that never leads to `Proving` fails at once.
    pub async fn wait_until_proving(&self, sector: u64) -> anyhow::Result<()> {
        // `poll` logs every attempt, so the state is printed only when it changes.
        let last_state = AtomicU8::new(u8::MAX);
        let waited = poll(&format!("sector {sector} to reach Proving"), || async {
            self.flush_sealing_batches().await?;
            let status = self.sectors_status(sector).await?;
            if last_state.swap(status.state as u8, Ordering::Relaxed) != status.state as u8 {
                eprintln!("sector {sector} state: {:?}", status.state);
            }
            match status.state {
                SectorState::Proving | SectorState::Available => Ok(Some(())),
                SectorState::FailedUnrecoverable
                | SectorState::PackingFailed
                | SectorState::DealsExpired
                | SectorState::Faulty
                | SectorState::FaultReported
                | SectorState::FaultedFinal
                | SectorState::Terminating
                | SectorState::TerminateWait
                | SectorState::TerminateFinality
                | SectorState::TerminateFailed
                | SectorState::Removing
                | SectorState::RemoveFailed
                | SectorState::Removed => bail!(
                    "sector {sector} reached {:?}, which never leads to Proving",
                    status.state
                ),
                _ => Ok(None),
            }
        })
        .await;
        let Err(e) = waited else {
            return Ok(());
        };
        let Ok(status) = self.sectors_status(sector).await else {
            return Err(e);
        };
        let log = status
            .log
            .iter()
            .map(|l| {
                if l.trace.is_empty() {
                    format!("{} {}", l.kind, l.message)
                } else {
                    format!("{} {}\n{}", l.kind, l.message, l.trace)
                }
            })
            .join("\n");
        Err(e.context(format!(
            "sector {sector} is in {:?}\nsector log:\n{log}",
            status.state
        )))
    }
}

/// Lotus `abi.SectorID`
/// (<https://github.com/filecoin-project/go-state-types/blob/v0.19.0/abi/sector.go>).
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SectorId {
    number: u64,
}

/// The fields of Lotus `api.SectorInfo` these tests read
/// (<https://github.com/filecoin-project/lotus/blob/v1.38.3/api/api_storage.go#L272-L305>).
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SectorStatus {
    state: SectorState,
    log: Vec<SectorLog>,
}

/// Lotus `api.SectorLog` (<https://github.com/filecoin-project/lotus/blob/v1.38.3/api/api_storage.go#L243-L250>);
/// `trace` is the error text when the event carried one.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SectorLog {
    kind: String,
    message: String,
    trace: String,
}

/// Lotus `api.SectorState`
/// (<https://github.com/filecoin-project/lotus/blob/v1.38.3/storage/pipeline/sector_state.go#L74-L157>).
#[derive(Debug, Clone, Copy, Deserialize)]
enum SectorState {
    /// A new sector, before Lotus processes its first event.
    #[serde(rename = "")]
    Undefined,
    Empty,
    WaitDeals,
    AddPiece,
    Packing,
    GetTicket,
    PreCommit1,
    PreCommit2,
    PreCommitting,
    PreCommitWait,
    SubmitPreCommitBatch,
    PreCommitBatchWait,
    WaitSeed,
    Committing,
    CommitFinalize,
    CommitFinalizeFailed,
    SubmitCommit,
    CommitWait,
    SubmitCommitAggregate,
    CommitAggregateWait,
    FinalizeSector,
    Proving,
    Available,

    SnapDealsWaitDeals,
    SnapDealsAddPiece,
    SnapDealsPacking,
    UpdateReplica,
    ProveReplicaUpdate,
    SubmitReplicaUpdate,
    WaitMutable,
    ReplicaUpdateWait,
    FinalizeReplicaUpdate,
    UpdateActivating,
    ReleaseSectorKey,

    ReceiveSector,

    FailedUnrecoverable,
    AddPieceFailed,
    SealPreCommit1Failed,
    SealPreCommit2Failed,
    PreCommitFailed,
    ComputeProofFailed,
    RemoteCommitFailed,
    CommitFailed,
    PackingFailed,
    FinalizeFailed,
    DealsExpired,
    RecoverDealIDs,

    SnapDealsAddPieceFailed,
    SnapDealsDealsExpired,
    SnapDealsRecoverDealIDs,
    AbortUpgrade,
    ReplicaUpdateFailed,
    ReleaseSectorKeyFailed,
    FinalizeReplicaUpdateFailed,

    Faulty,
    FaultReported,
    FaultedFinal,

    Terminating,
    TerminateWait,
    TerminateFinality,
    TerminateFailed,

    Removing,
    RemoveFailed,
    Removed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sector_status_decodes_the_lotus_shape() {
        let status: SectorStatus = serde_json::from_value(json!({
            "State": "",
            "LastErr": "",
            "Log": [{"Kind": "event;sealing.SectorCommitFailed", "Timestamp": 1, "Trace": "boom", "Message": "{\"User\":{}}"}],
        }))
        .unwrap();
        assert!(matches!(status.state, SectorState::Undefined));
        assert_eq!(status.log[0].trace, "boom");
    }
}
