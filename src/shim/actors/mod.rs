// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

#![allow(unused)]
mod builtin;
pub mod convert;
mod macros;

pub mod common;
pub use common::*;
pub mod state_load;
pub use state_load::*;
mod version;
pub use version::*;

pub use self::builtin::*;
pub use fil_actors_shared::v9::builtin::singletons::{BURNT_FUNDS_ACTOR_ADDR, CHAOS_ACTOR_ADDR};

/// The `fil-actor-states` crates at the newest actors version.
pub mod latest {
    pub use fil_actor_cron_state::v20 as cron;
    pub use fil_actor_evm_state::v20 as evm;
    pub use fil_actor_miner_state::v20 as miner;
    pub use fil_actor_reward_state::v20 as reward;
    pub use fil_actors_shared::v20 as shared;
}
