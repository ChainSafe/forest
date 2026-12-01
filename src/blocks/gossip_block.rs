// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

use cid::Cid;
use fvm_ipld_encoding::tuple::*;

use crate::blocks::CachingBlockHeader;

/// Block message used as serialized `gossipsub` messages for blocks topic.
#[cfg_attr(test, derive(derive_quickcheck_arbitrary::Arbitrary, Default))]
#[derive(Clone, Debug, PartialEq, Serialize_tuple, Deserialize_tuple)]
pub struct GossipBlock {
    pub header: CachingBlockHeader,
    #[serde(with = "crate::utils::encoding::cbor_gen_array")]
    pub bls_messages: Vec<Cid>,
    #[serde(with = "crate::utils::encoding::cbor_gen_array")]
    pub secpk_messages: Vec<Cid>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use fvm_ipld_encoding::{from_slice, to_vec};

    /// CBOR of a gossip block, encoded as a plain tuple to bypass the encoder's limits.
    fn gossip_block_cbor(bls_messages: usize, secpk_messages: usize) -> Vec<u8> {
        let header = CachingBlockHeader::default();
        let cid = *header.cid();
        to_vec(&(header, vec![cid; bls_messages], vec![cid; secpk_messages])).unwrap()
    }

    #[test]
    fn messages_at_lotus_limit_decode() {
        let block = from_slice::<GossipBlock>(&gossip_block_cbor(8192, 8192)).unwrap();
        assert_eq!(block.bls_messages.len(), 8192);
        assert_eq!(block.secpk_messages.len(), 8192);
    }

    #[test]
    fn bls_messages_over_lotus_limit_do_not_decode() {
        assert!(from_slice::<GossipBlock>(&gossip_block_cbor(8193, 0)).is_err());
    }

    #[test]
    fn secpk_messages_over_lotus_limit_do_not_decode() {
        assert!(from_slice::<GossipBlock>(&gossip_block_cbor(0, 8193)).is_err());
    }
}
