// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

use super::MinerActorStateLoad as _;
use crate::prelude::*;
use crate::shim::actors::miner;
use crate::shim::{
    actors::{is_account_actor, is_ethaccount_actor, is_placeholder_actor},
    address::{Address, Payload},
    randomness::Randomness,
    sector::{ExtendedSectorInfo, RegisteredPoStProof, RegisteredSealProof},
    state_tree::ActorState,
    version::NetworkVersion,
};
use crate::state_manager::{StateManager, errors::*};
use crate::utils::encoding::prover_id_from_u64;
use fil_actors_shared::filecoin_proofs_api::post;
use fil_actors_shared::fvm_ipld_bitfield::BitField;
use fvm_ipld_encoding::bytes_32;

impl StateManager {
    /// Retrieves and generates a vector of sector info for the winning `PoSt`
    /// verification.
    pub fn get_sectors_for_winning_post(
        &self,
        st: &Cid,
        nv: NetworkVersion,
        miner_address: &Address,
        rand: Randomness,
    ) -> anyhow::Result<Vec<ExtendedSectorInfo>> {
        let store = self.db();

        let actor = self
            .get_actor(miner_address, *st)?
            .ok_or_else(|| Error::state("Miner actor address could not be resolved"))?;
        let mas = miner::State::load(self.db(), actor.code, actor.state)?;

        let proving_sectors = {
            let mut proving_sectors = BitField::new();

            if nv < NetworkVersion::V7 {
                mas.for_each_deadline(&self.chain_config().policy, store, |_, deadline| {
                    let mut fault_sectors = BitField::new();
                    deadline.for_each(store, |_, partition: miner::Partition| {
                        proving_sectors |= partition.all_sectors();
                        fault_sectors |= partition.faulty_sectors();
                        Ok(())
                    })?;

                    proving_sectors -= &fault_sectors;
                    Ok(())
                })?;
            } else {
                mas.for_each_deadline(&self.chain_config().policy, store, |_, deadline| {
                    deadline.for_each(store, |_, partition: miner::Partition| {
                        proving_sectors |= &partition.active_sectors();
                        Ok(())
                    })?;
                    Ok(())
                })?;
            }
            proving_sectors
        };

        let num_prov_sect = proving_sectors.len();

        if num_prov_sect == 0 {
            return Ok(Vec::new());
        }

        let info = mas.info(store)?;
        let spt = RegisteredSealProof::from_sector_size(info.sector_size(), nv);

        let wpt = spt.registered_winning_post_proof()?;

        let m_id = miner_address.id()?;

        let ids = generate_winning_post_sector_challenge(wpt.into(), m_id, rand, num_prov_sect)?;

        let mut iter = proving_sectors.iter();

        let mut selected_sectors = BitField::new();
        for n in ids {
            let sno = iter.nth(n as usize).ok_or_else(|| {
                anyhow::anyhow!("Error iterating over proving sectors, id {n} does not exist")
            })?;
            selected_sectors.set(sno);
        }

        let sectors = mas.load_sectors(store, Some(&selected_sectors))?;

        let out = sectors
            .into_iter()
            .map(|s_info| ExtendedSectorInfo {
                proof: s_info.seal_proof.into(),
                sector_number: s_info.sector_number,
                sector_key: s_info.sector_key_cid,
                sealed_cid: s_info.sealed_cid,
            })
            .collect();

        Ok(out)
    }
}

pub fn is_valid_for_sending(network_version: NetworkVersion, actor: &ActorState) -> bool {
    // Comments from Lotus:
    // Before nv18 (Hygge), we only supported built-in account actors as senders.
    //
    // Note: this gate is probably superfluous, since:
    // 1. Placeholder actors cannot be created before nv18.
    // 2. EthAccount actors cannot be created before nv18.
    // 3. Delegated addresses cannot be created before nv18.
    //
    // But it's a safeguard.
    //
    // Note 2: ad-hoc checks for network versions like this across the codebase
    // will be problematic with networks with diverging version lineages
    // (e.g. Hyperspace). We need to revisit this strategy entirely.
    if network_version < NetworkVersion::V18 {
        return is_account_actor(&actor.code);
    }

    // After nv18, we also support other kinds of senders.
    if is_account_actor(&actor.code) || is_ethaccount_actor(&actor.code) {
        return true;
    }

    // Allow placeholder actors with a delegated address and nonce 0 to send a
    // message. These will be converted to an EthAccount actor on first send.
    if !is_placeholder_actor(&actor.code)
        || actor.sequence != 0
        || actor.delegated_address.is_none()
    {
        return false;
    }

    // Only allow such actors to send if their delegated address is in the EAM's
    // namespace.
    if let Payload::Delegated(address) = actor
        .delegated_address
        .as_ref()
        .expect("unfallible")
        .payload()
    {
        address.namespace()
            == Address::ETHEREUM_ACCOUNT_MANAGER_ACTOR
                .id()
                .expect("EAM actor address is constructed with new_id, so id() is infallible")
    } else {
        false
    }
}

/// Generates sector challenge indexes for use in winning PoSt verification.
fn generate_winning_post_sector_challenge(
    proof: RegisteredPoStProof,
    prover_id: u64,
    mut rand: Randomness,
    eligible_sector_count: u64,
) -> anyhow::Result<Vec<u64>> {
    // Necessary to be valid bls12 381 element.
    if let Some(b31) = rand.0.get_mut(31) {
        *b31 &= 0x3f;
    } else {
        anyhow::bail!("rand should have at least 32 bytes");
    }

    post::generate_winning_post_sector_challenge(
        proof.try_into()?,
        &bytes_32(&rand.0),
        eligible_sector_count,
        prover_id_from_u64(prover_id),
    )
}

pub mod state_compute {
    #[cfg(test)]
    use crate::utils::encoding::hex;
    use crate::{
        blocks::{FullTipset, Tipset},
        chain::store::ChainStore,
        chain_sync::load_full_tipset,
        db::{
            MemoryDB,
            car::{AnyCar, ManyCar},
        },
        genesis::read_genesis_header,
        interpreter::VMTrace,
        networks::{ChainConfig, NetworkChain},
        prelude::*,
        state_manager::{ExecutedTipset, StateManager},
        utils::{
            self,
            net::{DownloadFileOption, download_file_with_cache},
        },
    };
    use directories::ProjectDirs;
    use sonic_rs::JsonValueTrait;
    use std::{
        path::{Path, PathBuf},
        sync::LazyLock,
        time::{Duration, Instant},
    };
    use tokio::io::AsyncReadExt;
    use url::Url;

    const DO_SPACE_ROOT: &str = "https://forest-snapshots.fra1.cdn.digitaloceanspaces.com/";

    /// Total budget across retries; keep below the 300 s RPC regression test timeout so the download error, naming the snapshot, fires first.
    pub const SNAPSHOT_DOWNLOAD_RETRY: utils::RetryArgs = utils::RetryArgs {
        timeout: Some(Duration::from_secs(240)),
        max_retries: Some(5),
        delay: Some(Duration::from_secs(1)),
    };

    #[allow(dead_code)]
    pub async fn get_state_compute_snapshot(
        chain: &NetworkChain,
        epoch: ChainEpoch,
    ) -> anyhow::Result<PathBuf> {
        get_state_snapshot(chain, "state_compute", epoch).await
    }

    #[allow(dead_code)]
    async fn get_state_validate_snapshot(
        chain: &NetworkChain,
        epoch: ChainEpoch,
    ) -> anyhow::Result<PathBuf> {
        get_state_snapshot(chain, "state_validate", epoch).await
    }

    #[allow(dead_code)]
    pub async fn get_state_snapshot(
        chain: &NetworkChain,
        bucket: &str,
        epoch: ChainEpoch,
    ) -> anyhow::Result<PathBuf> {
        let file = format!("{bucket}/{chain}_{epoch}.forest.car.zst");
        get_state_snapshot_file(&file).await
    }

    pub async fn get_state_snapshot_file(file: &str) -> anyhow::Result<PathBuf> {
        static SNAPSHOT_CACHE_DIR: LazyLock<PathBuf> = LazyLock::new(|| {
            let project_dir = ProjectDirs::from("com", "ChainSafe", "Forest");
            project_dir
                .map(|d| d.cache_dir().to_path_buf())
                .unwrap_or_else(std::env::temp_dir)
                .join("state_compute_snapshots")
        });

        let url = Url::parse(&format!("{DO_SPACE_ROOT}{file}"))?;
        let path = crate::utils::retry(SNAPSHOT_DOWNLOAD_RETRY, || {
            download_file_with_cache(&url, &SNAPSHOT_CACHE_DIR, DownloadFileOption::NonResumable)
        })
        .await
        .with_context(|| format!("failed to fetch state test snapshot {file}"))?
        .path;
        #[cfg(test)]
        {
            // To determine whether a test failure is caused by data corruption
            println!(
                "snapshot: {file}, sha256sum: {}",
                hex::encode(crate::utils::hash::digest_file::<sha2::Sha256>(&path)?)
            );
        }
        Ok(path)
    }

    pub async fn prepare_state_compute(
        chain: &NetworkChain,
        snapshot: &Path,
    ) -> anyhow::Result<(StateManager, Tipset, Tipset)> {
        // Without the verifying keys, proof checks fail and the computed state silently diverges.
        crate::utils::proofs_api::maybe_set_proofs_parameter_cache_dir_env(
            &crate::cli_shared::default_data_dir(),
        );
        crate::utils::proofs_api::ensure_proof_params_downloaded().await?;
        let snap_car = AnyCar::try_from(snapshot)?;
        let ts_next = snap_car.heaviest_tipset()?;
        let db = Arc::new(ManyCar::new(MemoryDB::default()).with_read_only(snap_car)?);
        let ts = Tipset::load_required(&db, ts_next.parents())?;
        let chain_config = Arc::new(ChainConfig::from_chain(chain));
        let genesis_header =
            read_genesis_header(None, chain_config.genesis_bytes(&db).await?.as_deref(), &db)
                .await?;
        let chain_store = ChainStore::new(db, chain_config, genesis_header)?;
        let state_manager = StateManager::new(chain_store)?;
        Ok((state_manager, ts, ts_next))
    }

    pub async fn prepare_state_validate(
        chain: &NetworkChain,
        snapshot: &Path,
    ) -> anyhow::Result<(StateManager, FullTipset)> {
        let (sm, _, ts) = prepare_state_compute(chain, snapshot).await?;
        let fts = load_full_tipset(sm.chain_store(), ts.key())?;
        Ok((sm, fts))
    }

    pub async fn state_compute(
        state_manager: &StateManager,
        ts: Tipset,
        ts_next: &Tipset,
    ) -> anyhow::Result<()> {
        let epoch = ts.epoch();
        let expected_state_root = *ts_next.parent_state();
        let expected_receipt_root = *ts_next.parent_message_receipts();
        let start = Instant::now();
        let ExecutedTipset {
            state_root,
            receipt_root,
            ..
        } = state_manager
            .compute_tipset_state(ts, crate::state_manager::NO_CALLBACK, VMTrace::NotTraced)
            .await?;
        tracing::info!(
            "epoch: {epoch}, state_root: {state_root}, receipt_root: {receipt_root}, took {}.",
            utils::format_duration(start.elapsed())
        );
        anyhow::ensure!(
            state_root == expected_state_root,
            "state root mismatch, state_root: {state_root}, expected_state_root: {expected_state_root}"
        );
        anyhow::ensure!(
            receipt_root == expected_receipt_root,
            "receipt root mismatch, receipt_root: {receipt_root}, expected_receipt_root: {expected_receipt_root}"
        );
        Ok(())
    }

    pub async fn list_state_snapshot_files() -> anyhow::Result<Vec<String>> {
        let url = Url::parse(&format!("{DO_SPACE_ROOT}?format=json&prefix=state_"))?;
        let mut json_str = String::new();
        crate::utils::net::reader(url.as_str(), DownloadFileOption::NonResumable, None)
            .await?
            .read_to_string(&mut json_str)
            .await?;
        let obj: sonic_rs::Object = sonic_rs::from_str(&json_str)?;
        let files = obj
            .iter()
            .filter_map(|(k, v)| {
                if k == "Contents"
                    && let sonic_rs::ValueRef::Array(arr) = v.as_ref()
                    && let Some(first) = arr.first()
                    && let Some(file) = first.as_str()
                    && file.ends_with(".car.zst")
                {
                    Some(file.to_string())
                } else {
                    None
                }
            })
            .collect();
        Ok(files)
    }

    #[cfg(test)]
    mod tests {
        //!
        //! Test snapshots are generate by `forest-dev state` tool
        //!

        use super::*;
        use crate::chain_sync::tipset_syncer::validate_tipset;
        use crate::rpc::eth::types::CallSource;

        #[tokio::test(flavor = "multi_thread")]
        async fn test_list_state_snapshot_files() {
            let files = list_state_snapshot_files().await.unwrap();
            println!("{files:?}");
            assert!(files.len() > 1);
            get_state_snapshot_file(&files[0]).await.unwrap();
        }

        include!(concat!(env!("OUT_DIR"), "/__state_compute_tests_gen.rs"));

        #[allow(dead_code)]
        async fn state_compute_test_run(chain: NetworkChain, epoch: ChainEpoch) {
            let snapshot = get_state_compute_snapshot(&chain, epoch).await.unwrap();
            let (sm, ts, ts_next) = prepare_state_compute(&chain, &snapshot).await.unwrap();
            state_compute(&sm, ts, &ts_next).await.unwrap();
        }

        #[tokio::test(flavor = "multi_thread")]
        #[fickle::fickle]
        async fn cargo_test_state_validate_mainnet_5688000() {
            let chain = NetworkChain::Mainnet;
            let snapshot = get_state_validate_snapshot(&chain, 5688000).await.unwrap();
            let (sm, fts) = prepare_state_validate(&chain, &snapshot).await.unwrap();
            validate_tipset(&sm, fts, None).await.unwrap();
        }

        #[tokio::test(flavor = "multi_thread")]
        #[fickle::fickle]
        async fn cargo_test_state_replay_uses_trace_cache_calibnet_3408952() {
            let chain = NetworkChain::Calibnet;
            let snapshot = get_state_compute_snapshot(&chain, 3408952).await.unwrap();
            let (sm, ts, _) = prepare_state_compute(&chain, &snapshot).await.unwrap();
            let msg_cid = sm
                .chain_store()
                .messages_for_tipset(&ts)
                .unwrap()
                .first()
                .expect("test tipset must contain messages")
                .cid();

            let replayed = sm
                .replay(ts.clone(), msg_cid, CallSource::External)
                .await
                .unwrap();
            assert_eq!(replayed.msg_cid, msg_cid);

            let (_, trace) = sm
                .trace_cache
                .get(ts.key())
                .expect("replay must populate the tipset trace cache");
            let from_cache = trace
                .iter()
                .find(|r| r.msg_cid == msg_cid)
                .expect("cached trace must contain the replayed message");
            assert_eq!(**from_cache, replayed);

            // A second replay of the same tipset must not re-execute it.
            let misses = sm.trace_cache.misses();
            let replayed_again = sm
                .replay(ts.clone(), msg_cid, CallSource::External)
                .await
                .unwrap();
            assert_eq!(replayed_again, replayed);
            assert_eq!(sm.trace_cache.misses(), misses);
        }

        /// The first tipset executed by the v19 reward actor. Its four blocks are awarded under
        /// the bootstrap schedule: 95% to the miner, 5% to a single recipient.
        #[tokio::test(flavor = "multi_thread")]
        #[fickle::fickle]
        async fn cargo_test_reward_distribution_calibnet_4109134() {
            use crate::rpc::state::{RewardAmounts, assert_award_conserved};
            use crate::shim::actors::reward;
            use crate::shim::econ::TokenAmount;
            use fil_actor_reward_state::v19::DENOM;

            let chain = NetworkChain::Calibnet;
            let snapshot = get_state_compute_snapshot(&chain, 4109134).await.unwrap();
            let (sm, ts, ts_next) = prepare_state_compute(&chain, &snapshot).await.unwrap();
            // The fixture lacks the state this tipset produces, so finding it afterwards shows
            // that the execution ended in the canonical state root.
            assert!(!sm.db().has(ts_next.parent_state()).unwrap());

            let distribution = sm.reward_distribution(&ts).await.unwrap();

            assert!(sm.db().has(ts_next.parent_state()).unwrap());
            assert_eq!(distribution.tipset_key, *ts.key());
            assert_eq!(distribution.height, 4109134);
            assert_eq!(distribution.denom, 1_000_000_000_000_000_000);

            // Every block is reported in header order, awarded under the bootstrap schedule.
            assert_eq!(distribution.blocks.len(), 4);
            for (block, header) in distribution.blocks.iter().zip(ts.block_headers().iter()) {
                assert_eq!(block.block, *header.cid());
                assert_eq!(block.miner, header.miner_address);
                assert_eq!(
                    block.win_count,
                    header.election_proof.as_ref().unwrap().win_count
                );

                assert_eq!(block.burn_weight, 0);
                let [consensus, service] = block.streams.as_slice() else {
                    panic!("expected two streams, got {:?}", block.streams);
                };
                assert_eq!(
                    (consensus.id, consensus.weight),
                    (1, 950_000_000_000_000_000)
                );
                assert!(consensus.distribution.is_none());
                assert_eq!((service.id, service.weight), (2, 50_000_000_000_000_000));
                let recipients = &service.distribution.as_ref().unwrap().recipients;
                assert_eq!(recipients.iter().map(|r| r.share).collect_vec(), [DENOM]);

                assert_award_conserved(&block.streams, block.burn_weight, &block.amounts);
            }

            // Known amounts per block: (win count, minted, explicit, miner paid). Flooring the
            // two portions leaves 1 attoFIL of every award to burn.
            let known: [(i64, u64, u64, u64); 4] = [
                (
                    1,
                    4618275832326857781,
                    230913791616342889,
                    4388134696423905688,
                ),
                (
                    3,
                    13854827496980573345,
                    692741374849028667,
                    13162086122131544677,
                ),
                (
                    1,
                    4618275832326857781,
                    230913791616342889,
                    4387362040710514891,
                ),
                (
                    1,
                    4618275832326857781,
                    230913791616342889,
                    4387362040710514891,
                ),
            ];
            for (block, (win_count, minted, explicit, miner_paid)) in
                distribution.blocks.iter().zip(known)
            {
                let amounts = &block.amounts;
                assert_eq!(block.win_count, win_count);
                assert_eq!(amounts.minted_reward, TokenAmount::from_atto(minted));
                assert_eq!(amounts.explicit_reward, TokenAmount::from_atto(explicit));
                assert_eq!(amounts.burn_allocation, TokenAmount::from_atto(1));
                assert_eq!(amounts.miner_paid, TokenAmount::from_atto(miner_paid));
                assert_eq!(
                    amounts.miner_paid,
                    &amounts.miner_reward + &amounts.message_reward
                );
                assert_eq!(amounts.burn_paid, TokenAmount::from_atto(1));
            }

            // The totals are the block sums.
            let sum_of = |field: fn(&RewardAmounts) -> &TokenAmount| {
                let mut total = TokenAmount::default();
                for block in &distribution.blocks {
                    total += field(&block.amounts).clone();
                }
                total
            };
            let totals = &distribution.totals;
            assert_eq!(totals.minted_reward, sum_of(|a| &a.minted_reward));
            assert_eq!(totals.miner_reward, sum_of(|a| &a.miner_reward));
            assert_eq!(totals.message_reward, sum_of(|a| &a.message_reward));
            assert_eq!(totals.explicit_reward, sum_of(|a| &a.explicit_reward));
            assert_eq!(totals.burn_allocation, sum_of(|a| &a.burn_allocation));
            assert_eq!(totals.miner_paid, sum_of(|a| &a.miner_paid));
            assert_eq!(totals.burn_paid, sum_of(|a| &a.burn_paid));

            // Oracle: the counters of the reward actor in the state this tipset produces. The
            // migration ran just before this tipset, carrying the minted total over and
            // starting the other two counters at zero.
            let minted_before = sm
                .get_actor_state::<reward::State>(&ts)
                .unwrap()
                .into_total_storage_power_reward();
            let reward::State::V19(after) = sm.get_actor_state::<reward::State>(&ts_next).unwrap()
            else {
                panic!("the reward actor is at v19 from the Solstice upgrade on");
            };
            assert_eq!(
                totals.minted_reward,
                TokenAmount::from(&after.total_minted_reward) - minted_before
            );
            assert_eq!(
                totals.explicit_reward,
                TokenAmount::from(&after.total_explicit_minted)
            );
            assert_eq!(
                totals.burn_allocation,
                TokenAmount::from(&after.total_burn_minted)
            );

            // A second call does not execute the tipset again.
            let cached = sm.reward_distribution(&ts).await.unwrap();
            assert!(Arc::ptr_eq(&distribution, &cached));
        }

        // Shark state migration
        #[tokio::test(flavor = "multi_thread")]
        #[fickle::fickle]
        async fn cargo_test_state_validate_calibnet_16802() {
            let chain = NetworkChain::Calibnet;
            let snapshot = get_state_validate_snapshot(&chain, 16802).await.unwrap();
            let (sm, fts) = prepare_state_validate(&chain, &snapshot).await.unwrap();
            validate_tipset(&sm, fts, None).await.unwrap();
        }

        // Hygge state migration
        #[tokio::test(flavor = "multi_thread")]
        #[fickle::fickle]
        async fn cargo_test_state_validate_calibnet_322356() {
            let chain = NetworkChain::Calibnet;
            let snapshot = get_state_validate_snapshot(&chain, 322356).await.unwrap();
            let (sm, fts) = prepare_state_validate(&chain, &snapshot).await.unwrap();
            validate_tipset(&sm, fts, None).await.unwrap();
        }
    }
}

#[cfg(test)]
mod test {
    use crate::shim::{address::Address, econ::TokenAmount, state_tree::ActorState};
    use cid::Cid;

    use super::*;

    #[test]
    fn is_valid_for_sending_test() {
        let create_actor = |code: &Cid, sequence: u64, delegated_address: Option<Address>| {
            ActorState::new(
                code.to_owned(),
                // changing this cid will unleash unthinkable horrors upon the world
                Cid::try_from("bafk2bzaceavfgpiw6whqigmskk74z4blm22nwjfnzxb4unlqz2e4wgcthulhu")
                    .unwrap(),
                TokenAmount::default(),
                sequence,
                delegated_address,
            )
        };

        // calibnet actor version 10
        let account_actor_cid =
            Cid::try_from("bafk2bzaceavfgpiw6whqigmskk74z4blm22nwjfnzxb4unlqz2e4wg3c5ujpw")
                .unwrap();
        let ethaccount_actor_cid =
            Cid::try_from("bafk2bzacebiyrhz32xwxi6xql67aaq5nrzeelzas472kuwjqmdmgwotpkj35e")
                .unwrap();
        let placeholder_actor_cid =
            Cid::try_from("bafk2bzacedfvut2myeleyq67fljcrw4kkmn5pb5dpyozovj7jpoez5irnc3ro")
                .unwrap();

        // happy path for account actor
        let actor = create_actor(&account_actor_cid, 0, None);
        assert!(is_valid_for_sending(NetworkVersion::V17, &actor));

        // eth account not allowed before v18, should fail
        let actor = create_actor(&ethaccount_actor_cid, 0, None);
        assert!(!is_valid_for_sending(NetworkVersion::V17, &actor));

        // happy path for eth account
        assert!(is_valid_for_sending(NetworkVersion::V18, &actor));

        // no delegated address for placeholder actor, should fail
        let actor = create_actor(&placeholder_actor_cid, 0, None);
        assert!(!is_valid_for_sending(NetworkVersion::V18, &actor));

        // happy path for the placeholder actor
        let delegated_address = Address::new_delegated(
            Address::ETHEREUM_ACCOUNT_MANAGER_ACTOR.id().unwrap(),
            &[0; 20],
        )
        .ok();
        let actor = create_actor(&placeholder_actor_cid, 0, delegated_address);
        assert!(is_valid_for_sending(NetworkVersion::V18, &actor));

        // sequence not 0, should fail
        let actor = create_actor(&placeholder_actor_cid, 1, delegated_address);
        assert!(!is_valid_for_sending(NetworkVersion::V18, &actor));

        // delegated address not in EAM namespace, should fail
        let delegated_address =
            Address::new_delegated(Address::CHAOS_ACTOR.id().unwrap(), &[0; 20]).ok();
        let actor = create_actor(&placeholder_actor_cid, 0, delegated_address);
        assert!(!is_valid_for_sending(NetworkVersion::V18, &actor));
    }
}

/// Parsed tree of [`ExecutionEvent`](crate::shim::trace::ExecutionEvent)s
pub mod structured {
    use crate::{
        rpc::state::{ActorTrace, ExecutionTrace, GasTrace, MessageTrace, ReturnTrace, TraceIpld},
        shim::kernel::ErrorNumber,
    };
    use std::collections::VecDeque;

    use crate::shim::{
        address::Address,
        error::ExitCode,
        gas::GasCharge,
        kernel::SyscallError,
        trace::{Call, CallReturn, ExecutionEvent},
    };
    use fvm_ipld_encoding::{RawBytes, ipld_block::IpldBlock};
    use itertools::Either;

    enum CallTreeReturn {
        Return(CallReturn),
        Abort(ExitCode),
        Error(SyscallError),
    }

    #[derive(Debug, thiserror::Error)]
    pub enum BuildExecutionTraceError {
        #[error(
            "every ExecutionEvent::Return | ExecutionEvent::CallError should be preceded by an ExecutionEvent::Call, but this one wasn't"
        )]
        UnexpectedReturn,
        #[error(
            "every ExecutionEvent::Call should have a corresponding ExecutionEvent::Return, but this one didn't"
        )]
        NoReturn,
        #[error("unrecognised ExecutionEvent variant: {0:?}")]
        UnrecognisedEvent(Box<dyn std::fmt::Debug + Send + Sync + 'static>),
    }

    /// Construct a single [`ExecutionTrace`]s from a linear array of [`ExecutionEvent`]s.
    ///
    /// This function is so-called because it similar to the parse step in a traditional compiler:
    /// ```text
    /// text --lex-->     tokens     --parse-->   AST
    ///               ExecutionEvent --parse--> ExecutionTrace
    /// ```
    ///
    /// This function is notable in that [`GasCharge`]s which precede a [`ExecutionTrace`] at the root level
    /// are attributed to that node.
    ///
    /// We call this "front loading", and is copied from [this (rather obscure) code in `filecoin-ffi`](https://github.com/filecoin-project/filecoin-ffi/blob/v1.23.0/rust/src/fvm/machine.rs#L209)
    ///
    /// ```text
    /// GasCharge GasCharge Call GasCharge Call CallError CallReturn
    /// ────┬──── ────┬──── ─┬── ────┬──── ─┬── ───┬───── ────┬─────
    ///     │         │      │       │      │      │          │
    ///     │         │      │       │      └─(T)──┘          │
    ///     │         │      └───────┴───(T)───┴──────────────┘
    ///     └─────────┴──────────────────►│
    ///     ("front loaded" GasCharges)   │
    ///                                  (T)
    ///
    /// (T): a ExecutionTrace node
    /// ```
    ///
    /// Multiple call trees and trailing gas will be warned and ignored.
    /// If no call tree is found, returns `Ok(None)`
    pub fn parse_events(
        events: Vec<ExecutionEvent>,
    ) -> anyhow::Result<Option<ExecutionTrace>, BuildExecutionTraceError> {
        let mut events = VecDeque::from(events);
        let mut front_load_me = vec![];
        let mut call_trees = vec![];

        // we don't use a `for` loop so we can pass events them to inner parsers
        while let Some(event) = events.pop_front() {
            match event {
                ExecutionEvent::GasCharge(gc) => front_load_me.push(gc),
                ExecutionEvent::Call(call) => call_trees.push(ExecutionTrace::parse(call, {
                    // if ExecutionTrace::parse took impl Iterator<Item = ExecutionEvent>
                    // the compiler would infinitely recurse trying to resolve
                    // &mut &mut &mut ..: Iterator
                    // so use a VecDeque instead
                    for gc in front_load_me.drain(..).rev() {
                        events.push_front(ExecutionEvent::GasCharge(gc))
                    }
                    &mut events
                })?),
                ExecutionEvent::CallReturn(_)
                | ExecutionEvent::CallAbort(_)
                | ExecutionEvent::CallError(_) => {
                    return Err(BuildExecutionTraceError::UnexpectedReturn);
                }
                ExecutionEvent::Log(_ignored) => {}
                ExecutionEvent::InvokeActor(_cid) => {}
                ExecutionEvent::Ipld { .. } => {}
                ExecutionEvent::Unknown(u) => {
                    return Err(BuildExecutionTraceError::UnrecognisedEvent(Box::new(u)));
                }
            }
        }

        if !front_load_me.is_empty() {
            tracing::warn!(
                "vm tracing: ignoring {} trailing gas charges",
                front_load_me.len()
            );
        }

        match call_trees.len() {
            0 => Ok(None),
            1 => Ok(Some(call_trees.remove(0))),
            many => {
                tracing::warn!(
                    "vm tracing: ignoring {} call trees at the root level",
                    many - 1
                );
                Ok(Some(call_trees.remove(0)))
            }
        }
    }

    impl ExecutionTrace {
        /// ```text
        ///    events: GasCharge Call CallError CallReturn ...
        ///            ────┬──── ─┬── ───┬───── ────┬─────
        ///                │      │      │          │
        /// ┌──────┐       │      └─(T)──┘          │
        /// │ Call ├───────┴───(T)───┴──────────────┘
        /// └──────┘            |                   ▲
        ///                     ▼                   │
        ///              Returned ExecutionTrace    │
        ///                                     parsing end
        /// ```
        fn parse(
            call: Call,
            events: &mut VecDeque<ExecutionEvent>,
        ) -> Result<ExecutionTrace, BuildExecutionTraceError> {
            let mut gas_charges = vec![];
            let mut subcalls = vec![];
            let mut actor_trace = None;
            let mut logs = vec![];
            let mut ipld_ops = vec![];

            // we don't use a for loop over `events` so we can pass them to recursive calls
            while let Some(event) = events.pop_front() {
                let found_return = match event {
                    ExecutionEvent::GasCharge(gc) => {
                        gas_charges.push(to_gas_trace(gc));
                        None
                    }
                    ExecutionEvent::Call(call) => {
                        subcalls.push(Self::parse(call, events)?);
                        None
                    }
                    ExecutionEvent::CallReturn(ret) => Some(CallTreeReturn::Return(ret)),
                    ExecutionEvent::CallAbort(ab) => Some(CallTreeReturn::Abort(ab)),
                    ExecutionEvent::CallError(e) => Some(CallTreeReturn::Error(e)),
                    ExecutionEvent::Log(log) => {
                        logs.push(log);
                        None
                    }
                    ExecutionEvent::InvokeActor(cid) => {
                        actor_trace = match cid {
                            Either::Left(_cid) => None,
                            Either::Right(actor) => Some(ActorTrace {
                                id: actor.id,
                                state: actor.state,
                            }),
                        };
                        None
                    }
                    ExecutionEvent::Ipld { op, cid, size } => {
                        ipld_ops.push(TraceIpld {
                            op: op.into(),
                            cid,
                            size: size as u64,
                        });
                        None
                    }
                    // RUST: This should be caught at compile time with #[deny(non_exhaustive_omitted_patterns)]
                    //       So that BuildExecutionTraceError::UnrecognisedEvent is never constructed
                    //       But that lint is not yet stabilised: https://github.com/rust-lang/rust/issues/89554
                    ExecutionEvent::Unknown(u) => {
                        return Err(BuildExecutionTraceError::UnrecognisedEvent(Box::new(u)));
                    }
                };

                // commonise the return branch
                if let Some(ret) = found_return {
                    return Ok(ExecutionTrace {
                        msg: to_message_trace(call),
                        msg_rct: to_return_trace(ret),
                        gas_charges,
                        subcalls,
                        invoked_actor: actor_trace,
                        logs,
                        ipld_ops,
                    });
                }
            }

            Err(BuildExecutionTraceError::NoReturn)
        }
    }

    fn to_message_trace(call: Call) -> MessageTrace {
        let (bytes, codec) = to_bytes_codec(call.params);
        MessageTrace {
            from: Address::new_id(call.from),
            to: call.to,
            value: call.value,
            method: call.method_num,
            params: bytes,
            params_codec: codec,
            gas_limit: call.gas_limit,
            read_only: call.read_only,
        }
    }

    fn to_return_trace(ret: CallTreeReturn) -> ReturnTrace {
        match ret {
            CallTreeReturn::Return(return_code) => {
                let exit_code = return_code.exit_code.unwrap_or_else(|| 0.into());
                let (bytes, codec) = to_bytes_codec(return_code.data);
                ReturnTrace {
                    exit_code,
                    r#return: bytes,
                    return_codec: codec,
                }
            }
            CallTreeReturn::Abort(exit_code) => ReturnTrace {
                exit_code,
                r#return: RawBytes::default(),
                return_codec: 0,
            },
            CallTreeReturn::Error(syscall_error) => match syscall_error.number {
                ErrorNumber::InsufficientFunds => ReturnTrace {
                    exit_code: ExitCode::from(6),
                    r#return: RawBytes::default(),
                    return_codec: 0,
                },
                _ => ReturnTrace {
                    exit_code: ExitCode::from(0),
                    r#return: RawBytes::default(),
                    return_codec: 0,
                },
            },
        }
    }

    fn to_bytes_codec(data: Either<RawBytes, Option<IpldBlock>>) -> (RawBytes, u64) {
        match data {
            Either::Left(l) => (l, 0),
            Either::Right(r) => match r {
                Some(b) => (RawBytes::from(b.data), b.codec),
                None => (RawBytes::default(), 0),
            },
        }
    }

    fn to_gas_trace(gc: GasCharge) -> GasTrace {
        GasTrace {
            name: gc.name().into(),
            total_gas: gc.total().round_up(),
            compute_gas: gc.compute_gas().round_up(),
            storage_gas: gc.other_gas().round_up(),
            time_taken: gc.elapsed().as_nanos(),
        }
    }
}
