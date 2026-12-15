// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

use cid::Cid;
use fvm_shared2::address::Address;
use serde::Serialize;
use spire_enum::prelude::delegated_enum;

/// System actor address.
pub const ADDRESS: Address = Address::new_id(0);

/// System actor method.
pub type Method = fil_actor_system_state::v8::Method;

/// System actor state.
#[delegated_enum(impl_conversions)]
#[derive(Serialize, Debug)]
#[serde(untagged)]
pub enum State {
    V8(fil_actor_system_state::v8::State),
    V9(fil_actor_system_state::v9::State),
    V10(fil_actor_system_state::v10::State),
    V11(fil_actor_system_state::v11::State),
    V12(fil_actor_system_state::v12::State),
    V13(fil_actor_system_state::v13::State),
    V14(fil_actor_system_state::v14::State),
    V15(fil_actor_system_state::v15::State),
    V16(fil_actor_system_state::v16::State),
    V17(fil_actor_system_state::v17::State),
    V18(fil_actor_system_state::v18::State),
    V19(fil_actor_system_state::v19::State),
    V20(fil_actor_system_state::v20::State),
}

impl State {
    pub fn default_latest_version() -> Self {
        State::V20(fil_actor_system_state::v20::State {})
    }

    /// Returns the CID of the builtin actors list, or `None` from actors v20, where
    /// [FIP-0123](https://github.com/filecoin-project/FIPs/blob/master/FIPS/fip-0123.md)
    /// moves it to the state root.
    pub fn builtin_actors_cid(&self) -> Option<&Cid> {
        match self {
            State::V8(st) => Some(&st.builtin_actors),
            State::V9(st) => Some(&st.builtin_actors),
            State::V10(st) => Some(&st.builtin_actors),
            State::V11(st) => Some(&st.builtin_actors),
            State::V12(st) => Some(&st.builtin_actors),
            State::V13(st) => Some(&st.builtin_actors),
            State::V14(st) => Some(&st.builtin_actors),
            State::V15(st) => Some(&st.builtin_actors),
            State::V16(st) => Some(&st.builtin_actors),
            State::V17(st) => Some(&st.builtin_actors),
            State::V18(st) => Some(&st.builtin_actors),
            State::V19(st) => Some(&st.builtin_actors),
            State::V20(_) => None,
        }
    }
}
