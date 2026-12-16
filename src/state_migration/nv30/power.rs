// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

//! The FIP-0121 addendum drops the FIP-0081 ramp fields from the power actor state. Ported from
//! [go-state-types](https://github.com/filecoin-project/go-state-types/blob/v0.20.0-rc1/builtin/v20/migration/power.go).

use crate::state_migration::common::{ActorMigration, ActorMigrationInput, ActorMigrationOutput};
use crate::utils::db::CborStoreExt as _;
use cid::Cid;
use fil_actor_power_state::{v19::State as StateV19, v20::State as StateV20};
use fil_actors_shared::v20::builtin::reward::smooth::FilterEstimate as FilterEstimateV20;
use fvm_ipld_blockstore::Blockstore;

pub(super) struct PowerMigrator {
    pub new_code_cid: Cid,
}

impl<BS: Blockstore> ActorMigration<BS> for PowerMigrator {
    fn migrate_state(
        &self,
        store: &BS,
        input: ActorMigrationInput,
    ) -> anyhow::Result<Option<ActorMigrationOutput>> {
        let in_state: StateV19 = store.get_cbor_required(&input.head)?;
        let out_state = StateV20 {
            total_raw_byte_power: in_state.total_raw_byte_power,
            total_bytes_committed: in_state.total_bytes_committed,
            total_quality_adj_power: in_state.total_quality_adj_power,
            total_qa_bytes_committed: in_state.total_qa_bytes_committed,
            total_pledge_collateral: in_state.total_pledge_collateral,
            this_epoch_raw_byte_power: in_state.this_epoch_raw_byte_power,
            this_epoch_quality_adj_power: in_state.this_epoch_quality_adj_power,
            this_epoch_pledge_collateral: in_state.this_epoch_pledge_collateral,
            this_epoch_qa_power_smoothed: FilterEstimateV20 {
                position: in_state.this_epoch_qa_power_smoothed.position,
                velocity: in_state.this_epoch_qa_power_smoothed.velocity,
            },
            miner_count: in_state.miner_count,
            miner_above_min_power_count: in_state.miner_above_min_power_count,
            cron_event_queue: in_state.cron_event_queue,
            first_cron_epoch: in_state.first_cron_epoch,
            claims: in_state.claims,
            proof_validation_batch: in_state.proof_validation_batch,
        };
        Ok(Some(ActorMigrationOutput {
            new_code_cid: self.new_code_cid,
            new_head: store.put_cbor_default(&out_state)?,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::MemoryDB;
    use crate::utils::cid::CidCborExt as _;
    use fil_actors_shared::v19::builtin::reward::smooth::FilterEstimate as FilterEstimateV19;
    use fvm_shared4::econ::TokenAmount;

    #[test]
    fn drops_ramp_fields_and_keeps_the_rest() {
        let store = MemoryDB::default();
        let cid = |n: u64| Cid::from_cbor_blake2b256(&n).unwrap();
        // Distinct values in every field, so a swapped field changes the output.
        let in_state = StateV19 {
            total_raw_byte_power: 1.into(),
            total_bytes_committed: 2.into(),
            total_quality_adj_power: 3.into(),
            total_qa_bytes_committed: 4.into(),
            total_pledge_collateral: TokenAmount::from_atto(5),
            this_epoch_raw_byte_power: 6.into(),
            this_epoch_quality_adj_power: 7.into(),
            this_epoch_pledge_collateral: TokenAmount::from_atto(8),
            this_epoch_qa_power_smoothed: FilterEstimateV19 {
                position: 9.into(),
                velocity: 10.into(),
            },
            miner_count: 11,
            miner_above_min_power_count: 12,
            ramp_start_epoch: 13,
            ramp_duration_epochs: 14,
            cron_event_queue: cid(15),
            first_cron_epoch: 16,
            claims: cid(17),
            proof_validation_batch: Some(cid(18)),
        };
        let expected = StateV20 {
            total_raw_byte_power: 1.into(),
            total_bytes_committed: 2.into(),
            total_quality_adj_power: 3.into(),
            total_qa_bytes_committed: 4.into(),
            total_pledge_collateral: TokenAmount::from_atto(5),
            this_epoch_raw_byte_power: 6.into(),
            this_epoch_quality_adj_power: 7.into(),
            this_epoch_pledge_collateral: TokenAmount::from_atto(8),
            this_epoch_qa_power_smoothed: FilterEstimateV20 {
                position: 9.into(),
                velocity: 10.into(),
            },
            miner_count: 11,
            miner_above_min_power_count: 12,
            cron_event_queue: cid(15),
            first_cron_epoch: 16,
            claims: cid(17),
            proof_validation_batch: Some(cid(18)),
        };
        let head = store.put_cbor_default(&in_state).unwrap();

        let output = PowerMigrator {
            new_code_cid: cid(0),
        }
        .migrate_state(&store, ActorMigrationInput::for_head(head))
        .unwrap()
        .unwrap();

        assert_eq!(output.new_code_cid, cid(0));
        assert_eq!(output.new_head, store.put_cbor_default(&expected).unwrap());
    }
}
