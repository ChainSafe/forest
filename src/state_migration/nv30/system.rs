// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

//! FIP-0123 moves the manifest from the system actor to the state root, leaving the system actor
//! with an empty state.

use super::SystemStateNew;
use crate::state_migration::common::{ActorMigration, ActorMigrationInput, ActorMigrationOutput};
use crate::utils::db::CborStoreExt as _;
use cid::Cid;
use fvm_ipld_blockstore::Blockstore;

pub(super) struct SystemMigrator {
    pub new_code_cid: Cid,
}

impl<BS: Blockstore> ActorMigration<BS> for SystemMigrator {
    fn migrate_state(
        &self,
        store: &BS,
        _input: ActorMigrationInput,
    ) -> anyhow::Result<Option<ActorMigrationOutput>> {
        Ok(Some(ActorMigrationOutput {
            new_code_cid: self.new_code_cid,
            new_head: store.put_cbor_default(&SystemStateNew {})?,
        }))
    }
}
