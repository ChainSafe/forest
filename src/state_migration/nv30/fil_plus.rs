// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

//! [FIP-0121](https://github.com/filecoin-project/FIPs/blob/master/FIPS/fip-0121.md) removes
//! the Filecoin Plus actors (f06, f07, f080 and f081) and burns their balances. Ported from
//! [go-state-types](https://github.com/filecoin-project/go-state-types/blob/v0.20.0-rc1/builtin/v20/migration/filplus_deletion.go).

use crate::shim::{
    address::Address,
    machine::{BuiltinActor, BuiltinActorManifest},
    state_tree::StateTree,
};
use crate::state_migration::common::{ActorMigration, ActorMigrationInput, ActorMigrationOutput};
use anyhow::{Context as _, bail, ensure};
use fvm_ipld_blockstore::Blockstore;

pub(super) const VERIFIED_REGISTRY_ROOT_KEY: Address = Address::new_id(80);
pub(super) const GENESIS_VERIFIER: Address = Address::new_id(81);

/// Deletes the Filecoin Plus actors from the input tree and adds their balances to the burnt funds
/// actor, before any actor is migrated. f06, f07 and f099 must exist, and f06 must not hold the
/// `datacap` code nor f07 the `verifiedregistry` code. f080 (the verified registry root key) and
/// f081 (the genesis verifier) may be missing and of any type.
pub(super) fn remove_fil_plus_actors<BS: Blockstore>(
    actors_in: &mut StateTree<BS>,
    manifest: &BuiltinActorManifest,
) -> anyhow::Result<()> {
    let verifreg_code = manifest.get(BuiltinActor::VerifiedRegistry)?;
    let datacap_code = manifest.get(BuiltinActor::DataCap)?;
    let mut burnt_funds = actors_in.get_required_actor(&Address::BURNT_FUNDS_ACTOR)?;
    let mut retired = Vec::with_capacity(4);
    for (address, forbidden_code) in [
        (Address::VERIFIED_REGISTRY_ACTOR, datacap_code),
        (Address::DATACAP_TOKEN_ACTOR, verifreg_code),
    ] {
        let actor = actors_in.get_required_actor(&address)?;
        ensure!(
            actor.code != forbidden_code,
            "unexpected actor code {} at {address}",
            actor.code
        );
        retired.push((address, actor));
    }
    for address in [VERIFIED_REGISTRY_ROOT_KEY, GENESIS_VERIFIER] {
        if let Some(actor) = actors_in.get_actor(&address)? {
            retired.push((address, actor));
        }
    }
    for (address, actor) in retired {
        burnt_funds
            .deposit_funds(&actor.balance)
            .with_context(|| format!("failed to burn the balance of {address}"))?;
        actors_in.delete_actor(&address)?;
    }
    actors_in.set_actor(&Address::BURNT_FUNDS_ACTOR, burnt_funds)
}

/// Rejects a verified registry or `DataCap` actor anywhere but f06 and f07, which
/// [`remove_fil_plus_actors`] deletes before migration.
pub(super) struct RetiredActorMigrator;

impl<BS: Blockstore> ActorMigration<BS> for RetiredActorMigrator {
    fn migrate_state(
        &self,
        _store: &BS,
        input: ActorMigrationInput,
    ) -> anyhow::Result<Option<ActorMigrationOutput>> {
        bail!("unexpected Fil+ actor at {}", input.address)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::MemoryDB;
    use crate::networks::ACTOR_BUNDLES_METADATA;
    use crate::shim::econ::TokenAmount;
    use crate::shim::state_tree::{ActorState, StateTreeVersion};
    use cid::Cid;
    use std::sync::Arc;

    type Store = Arc<MemoryDB>;

    fn manifest() -> &'static BuiltinActorManifest {
        &ACTOR_BUNDLES_METADATA
            .values()
            .find(|bundle| bundle.manifest.get(BuiltinActor::DataCap).is_ok())
            .unwrap()
            .manifest
    }

    const RETIRED: [Address; 4] = [
        Address::VERIFIED_REGISTRY_ACTOR,
        Address::DATACAP_TOKEN_ACTOR,
        VERIFIED_REGISTRY_ROOT_KEY,
        GENESIS_VERIFIER,
    ];

    /// Each actor's balance in attoFIL is its ID, so a burnt balance shows which actors went into it.
    fn balance_of(addresses: &[Address]) -> TokenAmount {
        TokenAmount::from_atto(addresses.iter().map(|a| a.id().unwrap()).sum::<u64>())
    }

    fn fil_plus_tree(store: &Store) -> StateTree<Store> {
        let mut tree = StateTree::new(store, StateTreeVersion::V5).unwrap();
        for address in RETIRED.into_iter().chain([Address::BURNT_FUNDS_ACTOR]) {
            let actor = ActorState::new(
                Cid::default(),
                Cid::default(),
                balance_of(&[address]),
                0,
                None,
            );
            tree.set_actor(&address, actor).unwrap();
        }
        tree
    }

    #[test]
    fn removal_burns_balances_and_deletes_actors() {
        let store = Store::default();
        let mut tree = fil_plus_tree(&store);

        remove_fil_plus_actors(&mut tree, manifest()).unwrap();

        let burnt_funds = tree
            .get_required_actor(&Address::BURNT_FUNDS_ACTOR)
            .unwrap();
        assert_eq!(
            TokenAmount::from(&burnt_funds.balance),
            balance_of(&[
                Address::BURNT_FUNDS_ACTOR,
                Address::VERIFIED_REGISTRY_ACTOR,
                Address::DATACAP_TOKEN_ACTOR,
                VERIFIED_REGISTRY_ROOT_KEY,
                GENESIS_VERIFIER
            ])
        );
        for address in RETIRED {
            assert!(tree.get_actor(&address).unwrap().is_none());
        }
    }

    #[test]
    fn removal_tolerates_missing_root_key() {
        let store = Store::default();
        let mut tree = fil_plus_tree(&store);
        tree.delete_actor(&VERIFIED_REGISTRY_ROOT_KEY).unwrap();

        remove_fil_plus_actors(&mut tree, manifest()).unwrap();

        assert!(tree.get_actor(&GENESIS_VERIFIER).unwrap().is_none());
        let burnt_funds = tree
            .get_required_actor(&Address::BURNT_FUNDS_ACTOR)
            .unwrap();
        assert_eq!(
            TokenAmount::from(&burnt_funds.balance),
            balance_of(&[
                Address::BURNT_FUNDS_ACTOR,
                Address::VERIFIED_REGISTRY_ACTOR,
                Address::DATACAP_TOKEN_ACTOR,
                GENESIS_VERIFIER
            ])
        );
    }

    #[test]
    fn removal_requires_verified_registry() {
        let store = Store::default();
        let mut tree = fil_plus_tree(&store);
        tree.delete_actor(&Address::VERIFIED_REGISTRY_ACTOR)
            .unwrap();

        assert!(remove_fil_plus_actors(&mut tree, manifest()).is_err());
    }

    #[test]
    fn removal_rejects_datacap_code_at_verified_registry() {
        let store = Store::default();
        let datacap_code = manifest().get(BuiltinActor::DataCap).unwrap();
        let mut tree = fil_plus_tree(&store);
        tree.set_actor(
            &Address::VERIFIED_REGISTRY_ACTOR,
            ActorState::new_empty(datacap_code, None),
        )
        .unwrap();

        assert!(remove_fil_plus_actors(&mut tree, manifest()).is_err());
    }
}
