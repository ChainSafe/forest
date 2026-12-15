// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

//! This module contains the migration logic for the `NV30` upgrade.
mod fil_plus;
mod migration;
mod power;

/// Run migration for `NV30`. This should be the only exported method in this
/// module.
pub use migration::run_migration;

use crate::{define_system_states, impl_system, impl_verifier};

// Stand-in: `fil_actor_system_state::v20::State` has no `builtin_actors`, which the shared system
// migrator writes, so v19 fills both places until this migration writes the v20 state (#7923).
define_system_states!(
    fil_actor_system_state::v19::State,
    fil_actor_system_state::v19::State
);

impl_system!();
impl_verifier!();
