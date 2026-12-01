// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

use std::sync::LazyLock;

use prometheus_client::{
    encoding::EncodeLabelSet,
    metrics::{counter::Counter, family::Family},
};

use super::ValidationStatus;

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

pub(super) fn record(status: ValidationStatus) {
    DRAND_GOSSIP_ENTRIES
        .get_or_create(&ReasonLabel {
            reason: status.into(),
        })
        .inc();
}
