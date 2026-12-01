// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

use std::sync::LazyLock;

use libp2p::gossipsub::MessageAcceptance;
use prometheus_client::{
    encoding::EncodeLabelSet,
    metrics::{counter::Counter, family::Family},
};

/// Why a gossiped `drand` entry got its verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub(super) enum Reason {
    Verified,
    InvalidSignature,
    Malformed,
    OffEpoch,
    Stale,
    Duplicate,
}

impl From<Reason> for MessageAcceptance {
    fn from(reason: Reason) -> Self {
        match reason {
            Reason::Verified => MessageAcceptance::Accept,
            Reason::InvalidSignature | Reason::Malformed => MessageAcceptance::Reject,
            Reason::OffEpoch | Reason::Stale | Reason::Duplicate => MessageAcceptance::Ignore,
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ReasonLabel {
    reason: &'static str,
}

// Exported as `drand_gossip_entries_total`.
static DRAND_GOSSIP_ENTRIES: LazyLock<Family<ReasonLabel, Counter>> = LazyLock::new(|| {
    let metric = Family::default();
    crate::metrics::default_registry().register(
        "drand_gossip_entries",
        "drand beacon entries received over gossipsub, by the reason for their validation verdict",
        metric.clone(),
    );
    metric
});

pub(super) fn record(reason: Reason) {
    DRAND_GOSSIP_ENTRIES
        .get_or_create(&ReasonLabel {
            reason: reason.into(),
        })
        .inc();
}
