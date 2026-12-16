// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT
//
//! This module contains the migration logic for the `NV30` upgrade.

use super::fil_plus::{RetiredActorMigrator, remove_fil_plus_actors};
use super::power::PowerMigrator;
use super::system::SystemMigrator;
use super::{SystemStateOld, verifier::Verifier};
use crate::networks::{ChainConfig, Height};
use crate::prelude::*;
use crate::shim::{
    address::Address,
    clock::ChainEpoch,
    machine::{BuiltinActor, BuiltinActorManifest},
    state_tree::{ActorTypes, StateTree},
};
use crate::state_migration::common::{Migrator, StateMigration, migrators::nil_migrator};
use crate::utils::db::CborStoreExt as _;

const ACTORS_VERSION: u64 = 20;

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
            Arc::new(SystemMigrator {
                new_code_cid: new_manifest.get_system(),
            }),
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

    let actors_out = StateTree::new_v6(
        blockstore,
        &ActorTypes {
            actors_version: ACTORS_VERSION,
            manifest: *new_manifest_cid,
        },
    )?;
    migration.migrate_state_tree(blockstore, epoch, actors_in, actors_out)
}

#[cfg(test)]
mod tests {
    use super::super::SystemStateNew;
    use super::super::fil_plus::{GENESIS_VERIFIER, VERIFIED_REGISTRY_ROOT_KEY};
    use super::*;
    use crate::db::MemoryDB;
    use crate::networks::devnet_bundle;
    use crate::shim::econ::TokenAmount;
    use crate::shim::state_tree::{ActorState, StateRoot, StateTreeVersion};

    fn actor(code: Cid, state: Cid, balance: u64) -> ActorState {
        ActorState::new(code, state, TokenAmount::from_atto(balance), 0, None)
    }

    #[test]
    fn migrates_v5_tree_to_v6() {
        let store = Arc::new(MemoryDB::default());
        let v19 = devnet_bundle("v19.0.1");
        let v20 = devnet_bundle("v20.0.0-rc1");
        v19.put_manifest(&store);
        v20.put_manifest(&store);
        let code = |actor: BuiltinActor| v19.manifest.get(actor).unwrap();
        let unread = store.put_cbor_default(&()).unwrap();
        let system = store
            .put_cbor_default(&SystemStateOld {
                builtin_actors: v19.manifest.source_cid(),
            })
            .unwrap();
        let power = store
            .put_cbor_default(&fil_actor_power_state::v19::State::new(&store).unwrap())
            .unwrap();
        let account = Address::new_id(1000);
        let mut tree = StateTree::new(&store, StateTreeVersion::V5).unwrap();
        for (address, actor) in [
            (
                Address::SYSTEM_ACTOR,
                actor(code(BuiltinActor::System), system, 0),
            ),
            (
                Address::POWER_ACTOR,
                actor(code(BuiltinActor::Power), power, 0),
            ),
            (
                Address::VERIFIED_REGISTRY_ACTOR,
                actor(code(BuiltinActor::VerifiedRegistry), unread, 1),
            ),
            (
                Address::DATACAP_TOKEN_ACTOR,
                actor(code(BuiltinActor::DataCap), unread, 2),
            ),
            (
                VERIFIED_REGISTRY_ROOT_KEY,
                actor(code(BuiltinActor::Multisig), unread, 3),
            ),
            (
                GENESIS_VERIFIER,
                actor(code(BuiltinActor::Account), unread, 4),
            ),
            (
                Address::BURNT_FUNDS_ACTOR,
                actor(code(BuiltinActor::Account), unread, 10),
            ),
            (account, actor(code(BuiltinActor::Account), unread, 5)),
        ] {
            tree.set_actor(&address, actor).unwrap();
        }
        let state = tree.flush().unwrap();

        let new_state = run_migration(&ChainConfig::devnet(), &store, &state, 0).unwrap();

        let root: StateRoot = store.get_cbor_required(&new_state).unwrap();
        assert_eq!(StateTreeVersion::from(root.version), StateTreeVersion::V6);
        let actor_types: ActorTypes = store.get_cbor_required(&root.info).unwrap();
        assert_eq!(
            actor_types,
            ActorTypes {
                actors_version: 20,
                manifest: v20.bundle_cid,
            }
        );
        let tree = StateTree::new_from_root(&store, &new_state).unwrap();
        let system = tree.get_required_actor(&Address::SYSTEM_ACTOR).unwrap();
        assert_eq!(system.code, v20.manifest.get_system());
        assert_eq!(
            system.state,
            store.put_cbor_default(&SystemStateNew {}).unwrap()
        );
        let new_code = |actor: BuiltinActor| v20.manifest.get(actor).unwrap();
        let power = tree.get_required_actor(&Address::POWER_ACTOR).unwrap();
        assert_eq!(power.code, new_code(BuiltinActor::Power));
        // Decoding as v20 would fail on an unmigrated v19 state, which still has the two ramp fields.
        store
            .get_cbor_required::<fil_actor_power_state::v20::State>(&power.state)
            .unwrap();
        assert_eq!(
            tree.get_required_actor(&account).unwrap().code,
            new_code(BuiltinActor::Account)
        );
        for id in [6, 7, 80, 81] {
            assert!(tree.get_actor(&Address::new_id(id)).unwrap().is_none());
        }
        let burnt_funds = tree
            .get_required_actor(&Address::BURNT_FUNDS_ACTOR)
            .unwrap();
        assert_eq!(
            TokenAmount::from(&burnt_funds.balance),
            TokenAmount::from_atto(20)
        );
    }

    #[test]
    fn rejects_new_manifest_with_retired_actor() {
        let v19 = &devnet_bundle("v19.0.1").manifest;
        let mut migration = StateMigration::<MemoryDB>::new(None);
        assert!(migration.add_nv30_migrations(v19, v19).is_err());
    }
}
