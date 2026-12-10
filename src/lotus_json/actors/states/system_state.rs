// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

use super::*;
use crate::shim::actors::system::State;
use ::cid::Cid;

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "PascalCase")]
#[schemars(rename = "SystemState")]
pub struct SystemStateLotusJson {
    /// Absent from actors v20, where the system actor state is empty.
    #[schemars(with = "LotusJson<Option<Cid>>")]
    #[serde(
        with = "crate::lotus_json",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub builtin_actors: Option<Cid>,
}

impl HasLotusJson for State {
    type LotusJson = SystemStateLotusJson;

    #[cfg(test)]
    fn snapshots() -> Vec<(serde_json::Value, Self)> {
        vec![
            (json!({}), State::default_latest_version()),
            (
                json!({
                    "BuiltinActors": {
                       "/": "baeaaaaa"
                   },
                }),
                State::V19(fil_actor_system_state::v19::State {
                    builtin_actors: Default::default(),
                }),
            ),
        ]
    }

    fn into_lotus_json(self) -> Self::LotusJson {
        SystemStateLotusJson {
            builtin_actors: self.builtin_actors_cid().copied(),
        }
    }

    // Returns the latest version that has the shape of the JSON.
    fn from_lotus_json(lotus_json: Self::LotusJson) -> Self {
        match lotus_json.builtin_actors {
            Some(builtin_actors) => {
                State::V19(fil_actor_system_state::v19::State { builtin_actors })
            }
            None => State::default_latest_version(),
        }
    }
}
crate::test_snapshots!(State);
