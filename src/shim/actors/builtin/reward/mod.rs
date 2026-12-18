// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

use crate::prelude::*;
use crate::shim::{
    address::Address, econ::TokenAmount, piece::PaddedPieceSize, runtime::Policy,
    sector::StoragePower,
};
use fil_actor_market_state::v11::policy::deal_provider_collateral_bounds as deal_provider_collateral_bounds_v11;
use fil_actor_market_state::v12::policy::deal_provider_collateral_bounds as deal_provider_collateral_bounds_v12;
use fil_actor_market_state::v13::policy::deal_provider_collateral_bounds as deal_provider_collateral_bounds_v13;
use fil_actor_market_state::v14::policy::deal_provider_collateral_bounds as deal_provider_collateral_bounds_v14;
use fil_actor_market_state::v15::policy::deal_provider_collateral_bounds as deal_provider_collateral_bounds_v15;
use fil_actor_market_state::v16::policy::deal_provider_collateral_bounds as deal_provider_collateral_bounds_v16;
use fil_actor_market_state::v17::policy::deal_provider_collateral_bounds as deal_provider_collateral_bounds_v17;
use fil_actor_market_state::v18::policy::deal_provider_collateral_bounds as deal_provider_collateral_bounds_v18;
use fil_actor_market_state::v19::policy::deal_provider_collateral_bounds as deal_provider_collateral_bounds_v19;
use fil_actor_market_state::v20::policy::deal_provider_collateral_bounds as deal_provider_collateral_bounds_v20;
use fil_actor_miner_state::v11::initial_pledge_for_power as initial_pledge_for_power_v11;
use fil_actor_miner_state::v12::initial_pledge_for_power as initial_pledge_for_power_v12;
use fil_actor_miner_state::v13::initial_pledge_for_power as initial_pledge_for_power_v13;
use fil_actor_miner_state::v14::initial_pledge_for_power as initial_pledge_for_power_v14;
use fil_actor_miner_state::v15::initial_pledge_for_power as initial_pledge_for_power_v15;
use fil_actor_miner_state::v16::initial_pledge_for_power as initial_pledge_for_power_v16;
use fil_actor_miner_state::v17::initial_pledge_for_power as initial_pledge_for_power_v17;
use fil_actor_miner_state::v18::initial_pledge_for_power as initial_pledge_for_power_v18;
use fil_actor_miner_state::v19::initial_pledge_for_power as initial_pledge_for_power_v19;
use fil_actor_miner_state::v20::initial_pledge_for_power as initial_pledge_for_power_v20;

mod award_distribution;
pub use award_distribution::{RewardDistributionError, award_distribution};
use fvm_shared2::TOTAL_FILECOIN;
use fvm_shared2::bigint::Integer;
use fvm_shared2::smooth::FilterEstimate;
use num::BigInt;
use serde::Serialize;
use spire_enum::prelude::delegated_enum;
use std::borrow::Borrow as _;
use std::cmp::max;

/// Reward actor address
pub const ADDRESS: Address = Address::new_id(2);

/// Reward actor method.
pub type Method = fil_actor_reward_state::v8::Method;

/// Current-period accrual of one explicit reward stream (actors v19+).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamAccrual {
    pub id: u64,
    pub amount: TokenAmount,
}

macro_rules! from_stream_accrual {
    ($($type:ty),+ $(,)?) => { $(
        impl From<$type> for StreamAccrual {
            fn from(accrual: $type) -> Self {
                Self {
                    id: accrual.id,
                    amount: accrual.amount.into(),
                }
            }
        }

        impl From<StreamAccrual> for $type {
            fn from(accrual: StreamAccrual) -> Self {
                Self {
                    id: accrual.id,
                    amount: accrual.amount.into(),
                }
            }
        }
    )+ };
}
from_stream_accrual!(
    fil_actor_reward_state::v19::StreamAccrual,
    fil_actor_reward_state::v20::StreamAccrual,
);

/// Reward actor state.
#[delegated_enum(impl_conversions)]
#[derive(Serialize, Debug)]
#[serde(untagged)]
pub enum State {
    V8(fil_actor_reward_state::v8::State),
    V9(fil_actor_reward_state::v9::State),
    V10(fil_actor_reward_state::v10::State),
    V11(fil_actor_reward_state::v11::State),
    V12(fil_actor_reward_state::v12::State),
    V13(fil_actor_reward_state::v13::State),
    V14(fil_actor_reward_state::v14::State),
    V15(fil_actor_reward_state::v15::State),
    V16(fil_actor_reward_state::v16::State),
    V17(fil_actor_reward_state::v17::State),
    V18(fil_actor_reward_state::v18::State),
    V19(fil_actor_reward_state::v19::State),
    V20(fil_actor_reward_state::v20::State),
}

impl State {
    #[allow(clippy::too_many_arguments)]
    pub fn default_latest_version(
        cumsum_baseline: StoragePower,
        cumsum_realized: StoragePower,
        effective_network_time: i64,
        effective_baseline_power: StoragePower,
        this_epoch_reward: fvm_shared4::econ::TokenAmount,
        this_epoch_reward_smoothed: fil_actors_shared::v20::builtin::reward::smooth::FilterEstimate,
        this_epoch_baseline_power: StoragePower,
        epoch: ChainEpoch,
        total_minted_reward: fvm_shared4::econ::TokenAmount,
        total_burn_minted: fvm_shared4::econ::TokenAmount,
        total_explicit_minted: fvm_shared4::econ::TokenAmount,
        accrued: Vec<fil_actor_reward_state::v20::StreamAccrual>,
        swa_timelock_epochs: ChainEpoch,
        swa_actor: fvm_shared4::address::Address,
        streams_root: Cid,
    ) -> Self {
        State::V20(fil_actor_reward_state::v20::State {
            cumsum_baseline,
            cumsum_realized,
            effective_network_time,
            effective_baseline_power,
            this_epoch_reward,
            this_epoch_reward_smoothed,
            this_epoch_baseline_power,
            epoch,
            total_minted_reward,
            total_burn_minted,
            total_explicit_minted,
            accrued,
            swa_timelock_epochs,
            swa_actor,
            streams_root,
        })
    }

    /// Consumes the state and returns the total FIL minted as block rewards.
    /// Actors v19 renamed the field from `total_storage_power_reward` to `total_minted_reward`.
    pub fn into_total_storage_power_reward(self) -> TokenAmount {
        match self {
            State::V8(st) => st.into_total_storage_power_reward().into(),
            State::V9(st) => st.into_total_storage_power_reward().into(),
            State::V10(st) => st.into_total_storage_power_reward().into(),
            State::V11(st) => st.into_total_storage_power_reward().into(),
            State::V12(st) => st.into_total_storage_power_reward().into(),
            State::V13(st) => st.into_total_storage_power_reward().into(),
            State::V14(st) => st.into_total_storage_power_reward().into(),
            State::V15(st) => st.into_total_storage_power_reward().into(),
            State::V16(st) => st.into_total_storage_power_reward().into(),
            State::V17(st) => st.into_total_storage_power_reward().into(),
            State::V18(st) => st.into_total_storage_power_reward().into(),
            State::V19(st) => st.total_minted_reward.into(),
            State::V20(st) => st.total_minted_reward.into(),
        }
    }

    /// The baseline power the network is targeting at this state's epoch.
    pub fn this_epoch_baseline_power(&self) -> &StoragePower {
        delegate_state!(self.this_epoch_baseline_power.borrow())
    }

    pub fn pre_commit_deposit_for_power(
        &self,
        network_qa_power: FilterEstimate,
        sector_weight: StoragePower,
    ) -> anyhow::Result<TokenAmount> {
        match self {
            State::V8(_st) => anyhow::bail!("unimplemented"),
            State::V9(_st) => anyhow::bail!("unimplemented"),
            State::V10(_st) => anyhow::bail!("unimplemented"),
            State::V11(st) => Ok(fil_actor_miner_state::v11::pre_commit_deposit_for_power(
                &st.this_epoch_reward_smoothed,
                &fvm_shared3::smooth::FilterEstimate {
                    position: network_qa_power.position,
                    velocity: network_qa_power.velocity,
                },
                &sector_weight,
            )
            .into()),
            State::V12(st) => Ok(fil_actor_miner_state::v12::pre_commit_deposit_for_power(
                &st.this_epoch_reward_smoothed,
                &fvm_shared3::smooth::FilterEstimate {
                    position: network_qa_power.position,
                    velocity: network_qa_power.velocity,
                },
                &sector_weight,
            )
            .into()),
            State::V13(st) => Ok(fil_actor_miner_state::v13::pre_commit_deposit_for_power(
                &st.this_epoch_reward_smoothed,
                &fvm_shared3::smooth::FilterEstimate {
                    position: network_qa_power.position,
                    velocity: network_qa_power.velocity,
                },
                &sector_weight,
            )
            .into()),
            State::V14(st) => Ok(fil_actor_miner_state::v14::pre_commit_deposit_for_power(
                &st.this_epoch_reward_smoothed,
                &fil_actors_shared::v14::reward::FilterEstimate {
                    position: network_qa_power.position,
                    velocity: network_qa_power.velocity,
                },
                &sector_weight,
            )
            .into()),
            State::V15(st) => Ok(fil_actor_miner_state::v15::pre_commit_deposit_for_power(
                &st.this_epoch_reward_smoothed,
                &fil_actors_shared::v15::reward::FilterEstimate {
                    position: network_qa_power.position,
                    velocity: network_qa_power.velocity,
                },
                &sector_weight,
            )
            .into()),
            State::V16(st) => Ok(fil_actor_miner_state::v16::pre_commit_deposit_for_power(
                &st.this_epoch_reward_smoothed,
                &fil_actors_shared::v16::reward::FilterEstimate {
                    position: network_qa_power.position,
                    velocity: network_qa_power.velocity,
                },
                &sector_weight,
            )
            .into()),
            State::V17(st) => Ok(fil_actor_miner_state::v17::pre_commit_deposit_for_power(
                &st.this_epoch_reward_smoothed,
                &fil_actors_shared::v17::reward::FilterEstimate {
                    position: network_qa_power.position,
                    velocity: network_qa_power.velocity,
                },
                &sector_weight,
            )
            .into()),
            State::V18(st) => Ok(fil_actor_miner_state::v18::pre_commit_deposit_for_power(
                &st.this_epoch_reward_smoothed,
                &fil_actors_shared::v18::reward::FilterEstimate {
                    position: network_qa_power.position,
                    velocity: network_qa_power.velocity,
                },
                &sector_weight,
            )
            .into()),
            State::V19(st) => Ok(fil_actor_miner_state::v19::pre_commit_deposit_for_power(
                &st.this_epoch_reward_smoothed,
                &fil_actors_shared::v19::reward::FilterEstimate {
                    position: network_qa_power.position,
                    velocity: network_qa_power.velocity,
                },
                &sector_weight,
            )
            .into()),
            State::V20(st) => Ok(fil_actor_miner_state::v20::pre_commit_deposit_for_power(
                &st.this_epoch_reward_smoothed,
                &fil_actors_shared::v20::reward::FilterEstimate {
                    position: network_qa_power.position,
                    velocity: network_qa_power.velocity,
                },
                &sector_weight,
            )
            .into()),
        }
    }

    // The code for versions lower than `v11` does not exist in the original Rust repo, but it does
    // exist for Lotus. The logic is exactly the same for all the versions, therefore it has been
    // decided to introduce a shared helper for all of these versions to match Lotus behaviour.
    fn deal_provider_collateral_bounds_pre_v11(
        &self,
        policy: &Policy,
        size: PaddedPieceSize,
        network_raw_power: &StoragePower,
        baseline_power: &StoragePower,
        network_circulating_supply: &TokenAmount,
    ) -> (TokenAmount, TokenAmount) {
        // minimumProviderCollateral = ProviderCollateralSupplyTarget * normalizedCirculatingSupply
        // normalizedCirculatingSupply = networkCirculatingSupply * dealPowerShare
        // dealPowerShare = dealRawPower / max(BaselinePower(t), NetworkRawPower(t), dealRawPower)

        let lock_target_num =
            network_circulating_supply * policy.prov_collateral_percent_supply_num;
        let power_share_num: BigInt = size.into();
        let power_share_denom =
            max(max(network_raw_power, baseline_power), &power_share_num).clone();

        let num: BigInt = power_share_num * lock_target_num.atto();
        let denom: BigInt = power_share_denom * policy.prov_collateral_percent_supply_denom;
        (
            TokenAmount::from_atto(num.div_floor(&denom)),
            TOTAL_FILECOIN.clone().into(),
        )
    }

    pub fn deal_provider_collateral_bounds(
        &self,
        policy: &Policy,
        size: PaddedPieceSize,
        raw_byte_power: &StoragePower,
        baseline_power: &StoragePower,
        network_circulating_supply: &TokenAmount,
    ) -> (TokenAmount, TokenAmount) {
        match self {
            State::V8(_) => self.deal_provider_collateral_bounds_pre_v11(
                policy,
                size,
                raw_byte_power,
                baseline_power,
                network_circulating_supply,
            ),
            State::V9(_) => self.deal_provider_collateral_bounds_pre_v11(
                policy,
                size,
                raw_byte_power,
                baseline_power,
                network_circulating_supply,
            ),
            State::V10(_) => self.deal_provider_collateral_bounds_pre_v11(
                policy,
                size,
                raw_byte_power,
                baseline_power,
                network_circulating_supply,
            ),
            State::V11(_) => {
                let (min, max) = deal_provider_collateral_bounds_v11(
                    &policy.into(),
                    size.into(),
                    raw_byte_power,
                    baseline_power,
                    &network_circulating_supply.into(),
                );
                (min.into(), max.into())
            }
            State::V12(_) => {
                let (min, max) = deal_provider_collateral_bounds_v12(
                    &policy.into(),
                    size.into(),
                    raw_byte_power,
                    baseline_power,
                    &network_circulating_supply.into(),
                );
                (min.into(), max.into())
            }
            State::V13(_) => {
                let (min, max) = deal_provider_collateral_bounds_v13(
                    &policy.0,
                    size.into(),
                    raw_byte_power,
                    baseline_power,
                    &network_circulating_supply.into(),
                );
                (min.into(), max.into())
            }
            State::V14(_) => {
                let (min, max) = deal_provider_collateral_bounds_v14(
                    &policy.into(),
                    size.into(),
                    raw_byte_power,
                    baseline_power,
                    &network_circulating_supply.into(),
                );
                (min.into(), max.into())
            }
            State::V15(_) => {
                let (min, max) = deal_provider_collateral_bounds_v15(
                    &policy.into(),
                    size.into(),
                    raw_byte_power,
                    baseline_power,
                    &network_circulating_supply.into(),
                );
                (min.into(), max.into())
            }
            State::V16(_) => {
                let (min, max) = deal_provider_collateral_bounds_v16(
                    &policy.into(),
                    size.into(),
                    raw_byte_power,
                    baseline_power,
                    &network_circulating_supply.into(),
                );
                (min.into(), max.into())
            }
            State::V17(_) => {
                let (min, max) = deal_provider_collateral_bounds_v17(
                    &policy.into(),
                    size.into(),
                    raw_byte_power,
                    baseline_power,
                    &network_circulating_supply.into(),
                );
                (min.into(), max.into())
            }
            State::V18(_) => {
                let (min, max) = deal_provider_collateral_bounds_v18(
                    &policy.into(),
                    size.into(),
                    raw_byte_power,
                    baseline_power,
                    &network_circulating_supply.into(),
                );
                (min.into(), max.into())
            }
            State::V19(_) => {
                let (min, max) = deal_provider_collateral_bounds_v19(
                    &policy.into(),
                    size.into(),
                    raw_byte_power,
                    baseline_power,
                    &network_circulating_supply.into(),
                );
                (min.into(), max.into())
            }
            State::V20(_) => {
                let (min, max) = deal_provider_collateral_bounds_v20(
                    &policy.into(),
                    size.into(),
                    raw_byte_power,
                    baseline_power,
                    &network_circulating_supply.into(),
                );
                (min.into(), max.into())
            }
        }
    }

    pub fn initial_pledge_for_power(
        &self,
        qa_power: &StoragePower,
        _network_total_pledge: TokenAmount,
        network_qa_power: FilterEstimate,
        circ_supply: &TokenAmount,
        epochs_since_ramp_start: i64,
        ramp_duration_epochs: u64,
    ) -> anyhow::Result<TokenAmount> {
        match self {
            State::V8(_st) => anyhow::bail!("unimplemented"),
            State::V9(_st) => anyhow::bail!("unimplemented"),
            State::V10(_st) => anyhow::bail!("unimplemented"),
            State::V11(st) => {
                let pledge = initial_pledge_for_power_v11(
                    qa_power,
                    &st.this_epoch_baseline_power,
                    &st.this_epoch_reward_smoothed,
                    &fvm_shared3::smooth::FilterEstimate {
                        position: network_qa_power.position,
                        velocity: network_qa_power.velocity,
                    },
                    &circ_supply.into(),
                );
                Ok(pledge.into())
            }
            State::V12(st) => {
                let pledge = initial_pledge_for_power_v12(
                    qa_power,
                    &st.this_epoch_baseline_power,
                    &st.this_epoch_reward_smoothed,
                    &fvm_shared3::smooth::FilterEstimate {
                        position: network_qa_power.position,
                        velocity: network_qa_power.velocity,
                    },
                    &circ_supply.into(),
                );
                Ok(pledge.into())
            }
            State::V13(st) => {
                let pledge = initial_pledge_for_power_v13(
                    qa_power,
                    &st.this_epoch_baseline_power,
                    &st.this_epoch_reward_smoothed,
                    &fvm_shared3::smooth::FilterEstimate {
                        position: network_qa_power.position,
                        velocity: network_qa_power.velocity,
                    },
                    &circ_supply.into(),
                );
                Ok(pledge.into())
            }
            State::V14(st) => {
                let pledge = initial_pledge_for_power_v14(
                    qa_power,
                    &st.this_epoch_baseline_power,
                    &fil_actors_shared::v14::reward::FilterEstimate {
                        position: st.this_epoch_reward_smoothed.position.clone(),
                        velocity: st.this_epoch_reward_smoothed.velocity.clone(),
                    },
                    &fil_actors_shared::v14::reward::FilterEstimate {
                        position: network_qa_power.position,
                        velocity: network_qa_power.velocity,
                    },
                    &circ_supply.into(),
                );
                Ok(pledge.into())
            }
            State::V15(st) => {
                let pledge = initial_pledge_for_power_v15(
                    qa_power,
                    &st.this_epoch_baseline_power,
                    &fil_actors_shared::v15::reward::FilterEstimate {
                        position: st.this_epoch_reward_smoothed.position.clone(),
                        velocity: st.this_epoch_reward_smoothed.velocity.clone(),
                    },
                    &fil_actors_shared::v15::reward::FilterEstimate {
                        position: network_qa_power.position,
                        velocity: network_qa_power.velocity,
                    },
                    &circ_supply.into(),
                    epochs_since_ramp_start,
                    ramp_duration_epochs,
                );
                Ok(pledge.into())
            }
            State::V16(st) => {
                let pledge = initial_pledge_for_power_v16(
                    qa_power,
                    &st.this_epoch_baseline_power,
                    &fil_actors_shared::v16::reward::FilterEstimate {
                        position: st.this_epoch_reward_smoothed.position.clone(),
                        velocity: st.this_epoch_reward_smoothed.velocity.clone(),
                    },
                    &fil_actors_shared::v16::reward::FilterEstimate {
                        position: network_qa_power.position,
                        velocity: network_qa_power.velocity,
                    },
                    &circ_supply.into(),
                    epochs_since_ramp_start,
                    ramp_duration_epochs,
                );
                Ok(pledge.into())
            }
            State::V17(st) => {
                let pledge = initial_pledge_for_power_v17(
                    qa_power,
                    &st.this_epoch_baseline_power,
                    &fil_actors_shared::v17::reward::FilterEstimate {
                        position: st.this_epoch_reward_smoothed.position.clone(),
                        velocity: st.this_epoch_reward_smoothed.velocity.clone(),
                    },
                    &fil_actors_shared::v17::reward::FilterEstimate {
                        position: network_qa_power.position,
                        velocity: network_qa_power.velocity,
                    },
                    &circ_supply.into(),
                    epochs_since_ramp_start,
                    ramp_duration_epochs,
                );
                Ok(pledge.into())
            }
            State::V18(st) => {
                let pledge = initial_pledge_for_power_v18(
                    qa_power,
                    &st.this_epoch_baseline_power,
                    &fil_actors_shared::v18::reward::FilterEstimate {
                        position: st.this_epoch_reward_smoothed.position.clone(),
                        velocity: st.this_epoch_reward_smoothed.velocity.clone(),
                    },
                    &fil_actors_shared::v18::reward::FilterEstimate {
                        position: network_qa_power.position,
                        velocity: network_qa_power.velocity,
                    },
                    &circ_supply.into(),
                    epochs_since_ramp_start,
                    ramp_duration_epochs,
                );
                Ok(pledge.into())
            }
            State::V19(st) => {
                let pledge = initial_pledge_for_power_v19(
                    qa_power,
                    &st.this_epoch_baseline_power,
                    &fil_actors_shared::v19::reward::FilterEstimate {
                        position: st.this_epoch_reward_smoothed.position.clone(),
                        velocity: st.this_epoch_reward_smoothed.velocity.clone(),
                    },
                    &fil_actors_shared::v19::reward::FilterEstimate {
                        position: network_qa_power.position,
                        velocity: network_qa_power.velocity,
                    },
                    &circ_supply.into(),
                    epochs_since_ramp_start,
                    ramp_duration_epochs,
                );
                Ok(pledge.into())
            }
            State::V20(st) => {
                let pledge = initial_pledge_for_power_v20(
                    qa_power,
                    &st.this_epoch_baseline_power,
                    &fil_actors_shared::v20::reward::FilterEstimate {
                        position: st.this_epoch_reward_smoothed.position.clone(),
                        velocity: st.this_epoch_reward_smoothed.velocity.clone(),
                    },
                    &fil_actors_shared::v20::reward::FilterEstimate {
                        position: network_qa_power.position,
                        velocity: network_qa_power.velocity,
                    },
                    &circ_supply.into(),
                );
                Ok(pledge.into())
            }
        }
    }
}
