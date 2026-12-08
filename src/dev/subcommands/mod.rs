// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

mod archive_missing_cmd;
mod devnet_cmd;
mod export_state_tree_cmd;
mod export_tipset_lookup_cmd;
mod state_cmd;
mod tests_cmd;
mod update_checkpoints_cmd;

use crate::cli_shared::cli::HELP_MESSAGE;
use crate::networks::generate_actor_bundle;
use crate::rpc::Client;
use crate::state_manager::utils::state_compute::{
    SNAPSHOT_DOWNLOAD_RETRY, get_state_snapshot_file, list_state_snapshot_files,
};
use crate::utils::net::{DownloadFileOption, download_file_with_cache};
use crate::utils::proofs_api::ensure_proof_params_downloaded;
use crate::utils::version::FOREST_VERSION_STRING;
use anyhow::Context as _;
use clap::Parser;
use directories::ProjectDirs;
use futures::StreamExt as _;
use itertools::Itertools as _;
use std::borrow::Cow;
use std::path::PathBuf;
use url::Url;

/// Command-line options for the `forest-dev` binary
#[derive(Parser)]
#[command(name = env!("CARGO_PKG_NAME"), bin_name = "forest-dev", author = env!("CARGO_PKG_AUTHORS"), version = FOREST_VERSION_STRING.as_str(), about = env!("CARGO_PKG_DESCRIPTION")
)]
#[command(help_template(HELP_MESSAGE))]
pub struct Cli {
    #[command(subcommand)]
    pub cmd: Subcommand,
}

/// forest-dev sub-commands
#[derive(clap::Subcommand)]
pub enum Subcommand {
    /// Fetch test snapshots to the local cache
    FetchTestSnapshots {
        // Save actor bundle to
        #[arg(long)]
        actor_bundle: Option<PathBuf>,
    },
    #[command(subcommand)]
    State(state_cmd::StateCommand),
    /// Update known blocks (checkpoints), normally in `build/known_blocks.json`, by querying RPC
    /// endpoints
    UpdateCheckpoints(update_checkpoints_cmd::UpdateCheckpointsCommand),
    /// Find missing archival snapshots on the Forest Archive for a given epoch range
    ArchiveMissing(archive_missing_cmd::ArchiveMissingCommand),
    ExportTipsetLookup(export_tipset_lookup_cmd::ExportTipsetLookupCommand),
    ExportStateTree(export_state_tree_cmd::ExportStateTreeCommand),
    #[command(subcommand)]
    Tests(tests_cmd::TestsCommand),
    /// Integration tests that require the local docker devnet
    #[command(subcommand)]
    Devnet(devnet_cmd::DevnetCommand),
}

impl Subcommand {
    pub async fn run(self, _client: Client) -> anyhow::Result<()> {
        match self {
            Self::FetchTestSnapshots { actor_bundle } => fetch_test_snapshots(actor_bundle).await,
            Self::State(cmd) => cmd.run().await,
            Self::UpdateCheckpoints(cmd) => cmd.run().await,
            Self::ArchiveMissing(cmd) => cmd.run().await,
            Self::ExportTipsetLookup(cmd) => cmd.run().await,
            Self::ExportStateTree(cmd) => cmd.run().await,
            Self::Tests(cmd) => cmd.run().await,
            Self::Devnet(cmd) => cmd.run().await,
        }
    }
}

async fn fetch_test_snapshots(actor_bundle: Option<PathBuf>) -> anyhow::Result<()> {
    // Prepare proof parameter files
    crate::utils::proofs_api::maybe_set_proofs_parameter_cache_dir_env(
        &crate::cli_shared::default_data_dir(),
    );
    ensure_proof_params_downloaded().await?;

    // Prepare actor bundles
    if let Some(actor_bundle) = actor_bundle {
        generate_actor_bundle(&actor_bundle).await?;
        println!("Wrote the actors bundle to {}", actor_bundle.display());
    }

    match (fetch_state_tests().await, fetch_rpc_tests().await) {
        (Err(state), Err(rpc)) => Err(anyhow::anyhow!("{state:#}\n{rpc:#}")),
        (state, rpc) => state.and(rpc),
    }
}

pub async fn fetch_state_tests() -> anyhow::Result<()> {
    let files = list_state_snapshot_files().await?;
    download_all(
        files
            .into_iter()
            .map(|file| async move { get_state_snapshot_file(&file).await }),
    )
    .await
}

async fn fetch_rpc_tests() -> anyhow::Result<()> {
    let tests = include_str!("../../tool/subcommands/api_cmd/test_snapshots.txt")
        .lines()
        .map(|i| {
            // Remove comment
            i.split("#")
                .next()
                .expect("split always yields at least one element")
                .trim()
                .to_string()
        })
        .filter(|l| !l.is_empty() && !l.starts_with('#'));
    download_all(tests.map(|test| fetch_rpc_test_snapshot(test.into()))).await
}

async fn download_all(
    downloads: impl IntoIterator<Item = impl Future<Output = anyhow::Result<PathBuf>>>,
) -> anyhow::Result<()> {
    // Unbounded parallelism splits the bandwidth so thinly that large files never finish.
    const MAX_CONCURRENT_DOWNLOADS: usize = 8;
    let errors: Vec<_> = futures::stream::iter(downloads)
        .buffer_unordered(MAX_CONCURRENT_DOWNLOADS)
        .filter_map(|result| async move { result.err() })
        .collect()
        .await;
    anyhow::ensure!(
        errors.is_empty(),
        "{} snapshot(s) failed to download:\n{}",
        errors.len(),
        errors.iter().map(|e| format!("{e:#}")).join("\n")
    );
    Ok(())
}

pub async fn fetch_rpc_test_snapshot<'a>(name: Cow<'a, str>) -> anyhow::Result<PathBuf> {
    let url: Url =
        format!("https://forest-snapshots.fra1.cdn.digitaloceanspaces.com/rpc_test/{name}")
            .parse()
            .with_context(|| format!("Failed to parse URL for test: {name}"))?;
    let project_dir =
        ProjectDirs::from("com", "ChainSafe", "Forest").context("failed to get project dir")?;
    let cache_dir = project_dir.cache_dir().join("test").join("rpc-snapshots");
    let path = crate::utils::retry(SNAPSHOT_DOWNLOAD_RETRY, || {
        download_file_with_cache(&url, &cache_dir, DownloadFileOption::NonResumable)
    })
    .await
    .with_context(|| format!("failed to fetch rpc test snapshot {name}"))?
    .path;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn download_all_runs_every_download_after_a_failure() {
        let completed = AtomicUsize::new(0);
        let downloads = (0..20).map(|i| {
            let completed = &completed;
            async move {
                anyhow::ensure!(i != 0, "download failed");
                completed.fetch_add(1, Ordering::Relaxed);
                Ok(PathBuf::new())
            }
        });
        assert!(download_all(downloads).await.is_err());
        assert_eq!(completed.load(Ordering::Relaxed), 19);
    }
}
