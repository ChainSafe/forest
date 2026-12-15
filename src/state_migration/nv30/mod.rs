// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

//! This module contains the migration logic for the `NV30` upgrade.
mod fil_plus;
mod migration;
mod power;
mod system;

/// Run migration for `NV30`. This should be the only exported method in this
/// module.
pub use migration::run_migration;

use crate::{define_system_states, impl_verifier};

define_system_states!(
    fil_actor_system_state::v19::State,
    fil_actor_system_state::v20::State
);

impl_verifier!();
