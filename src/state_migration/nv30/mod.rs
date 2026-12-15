// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

//! This module contains the migration logic for the `NV30` upgrade.
mod migration;

/// Run migration for `NV30`. This should be the only exported method in this
/// module.
pub use migration::run_migration;

use crate::{define_system_states, impl_system, impl_verifier};

// shortcut: v19 stands in for v20 (identical in go-state-types feat/nv30), switch once fil-actor-states v20 is released (#7929).
define_system_states!(
    fil_actor_system_state::v19::State,
    // TODO: v20 is not in the crate yet
    fil_actor_system_state::v19::State
);

impl_system!();
impl_verifier!();
