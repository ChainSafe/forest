// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT
//
//! This module contains the migration logic for the `NV30` upgrade.

use super::fil_plus::{RetiredActorMigrator, remove_fil_plus_actors};
use super::power::PowerMigrator;
use super::{SystemStateOld, system, verifier::Verifier};
use crate::networks::{ChainConfig, Height};
use crate::prelude::*;
use crate::shim::{
    address::Address,
    clock::ChainEpoch,
    machine::{BuiltinActor, BuiltinActorManifest},
    state_tree::{StateTree, StateTreeVersion},
};
use crate::state_migration::common::{Migrator, StateMigration, migrators::nil_migrator};
use crate::utils::db::CborStoreExt as _;

fn load_current_manifest<BS: Blockstore>(
    store: &BS,
    actors_in: &StateTree<BS>,
) -> anyhow::Result<BuiltinActorManifest> {
    let system_actor = actors_in.get_required_actor(&Address::SYSTEM_ACTOR)?;
    let system_actor_state = store.get_cbor_required::<SystemStateOld>(&system_actor.state)?;
    let manifest =
        BuiltinActorManifest::load_v1_actor_list(store, &system_actor_state.builtin_actors)?;
    anyhow::ensure!(
        system_actor.code == manifest.get_system(),
        "system actor code {} does not identify system in the input manifest",
        system_actor.code
    );
    Ok(manifest)
}

impl<BS: Blockstore> StateMigration<BS> {
    pub fn add_nv30_migrations(
        &mut self,
        current_manifest: &BuiltinActorManifest,
        new_manifest: &BuiltinActorManifest,
    ) -> anyhow::Result<()> {
        for retired in [BuiltinActor::VerifiedRegistry, BuiltinActor::DataCap] {
            anyhow::ensure!(
                new_manifest.get(retired).is_err(),
                "retired actor {} found in the new manifest",
                retired.name()
            );
        }

        for (name, code) in current_manifest.builtin_actors() {
            let migrator: Migrator<BS> = match name {
                BuiltinActor::VerifiedRegistry | BuiltinActor::DataCap => {
                    Arc::new(RetiredActorMigrator)
                }
                _ => nil_migrator(new_manifest.get(name)?),
            };
            self.add_migrator(code, migrator);
        }

        self.add_migrator(
            current_manifest.get_system(),
            system::system_migrator(new_manifest),
        );
        self.add_migrator(
            current_manifest.get(BuiltinActor::Power)?,
            Arc::new(PowerMigrator {
                new_code_cid: new_manifest.get(BuiltinActor::Power)?,
            }),
        );

        Ok(())
    }
}

/// Runs the migration for `NV30`. Returns the new state root.
pub fn run_migration<DB>(
    chain_config: &ChainConfig,
    blockstore: &DB,
    state: &Cid,
    epoch: ChainEpoch,
) -> anyhow::Result<Cid>
where
    DB: Blockstore + ShallowClone + Send + Sync,
{
    let new_manifest_cid = chain_config
        .height_infos
        .get(&Height::Ponderosa)
        .context("no height info for network version NV30")?
        .bundle
        .as_ref()
        .context("no bundle for network version NV30")?;

    blockstore.get(new_manifest_cid)?.context(format!(
        "manifest for network version NV30 not found in blockstore: {new_manifest_cid}"
    ))?;

    // Add migration specification verification
    let verifier = Arc::new(Verifier::default());

    let new_manifest = BuiltinActorManifest::load_manifest(blockstore, new_manifest_cid)?;
    let mut actors_in = StateTree::new_from_root(blockstore, state)?;
    let current_manifest = load_current_manifest(blockstore, &actors_in)?;
    let mut migration = StateMigration::<DB>::new(Some(verifier));
    migration.add_nv30_migrations(&current_manifest, &new_manifest)?;

    // The migration runner walks the flushed tree, so the removal must be flushed first.
    remove_fil_plus_actors(&mut actors_in, &current_manifest)?;
    let actors_in = StateTree::new_from_root(blockstore, &actors_in.flush()?)?;

    // TODO: should we change to V6 given FIP-0123?
    let actors_out = StateTree::new(blockstore, StateTreeVersion::V5)?;
    migration.migrate_state_tree(blockstore, epoch, actors_in, actors_out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::MemoryDB;
    use crate::networks::ACTOR_BUNDLES_METADATA;

    #[test]
    fn rejects_new_manifest_with_retired_actor() {
        let manifest = &ACTOR_BUNDLES_METADATA
            .values()
            .find(|bundle| bundle.manifest.get(BuiltinActor::DataCap).is_ok())
            .unwrap()
            .manifest;
        let mut migration = StateMigration::<MemoryDB>::new(None);
        assert!(migration.add_nv30_migrations(manifest, manifest).is_err());
    }
}
