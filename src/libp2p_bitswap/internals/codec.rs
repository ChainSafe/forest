// Copyright 2019-2026 ChainSafe Systems
// SPDX-License-Identifier: Apache-2.0, MIT

use std::io;

use asynchronous_codec::{FramedRead, FramedWrite};
use futures::{
    SinkExt, StreamExt,
    io::{AsyncRead, AsyncWrite},
};
use libp2p::request_response;
use smallvec::SmallVec;

use crate::libp2p_bitswap::{bitswap_pb::message::BlockPresenceType, prefix::Prefix, *};

/// Maximum size of a single bitswap message we accept, matching the 2 MiB block
/// size in the [bitswap spec].
///
/// [bitswap spec]: https://github.com/ipfs/specs/blob/main/BITSWAP.md
pub(in crate::libp2p_bitswap) const MAX_BUF_SIZE: usize = 1024 * 1024 * 2;

/// The payload of a `bitswap` request. Outbound requests always carry exactly one message
/// (enforced by the `assert_eq!` in `write_request`) and inbound requests are typically
/// decoded into just a few parts, so the common case is kept off the heap with inline storage.
pub type BitswapMessages = SmallVec<[BitswapMessage; 1]>;

fn codec() -> prost_codec::Codec<bitswap_pb::Message> {
    prost_codec::Codec::<bitswap_pb::Message>::new(MAX_BUF_SIZE)
}

#[derive(Default, Debug, Clone)]
pub struct BitswapRequestResponseCodec;

impl request_response::Codec for BitswapRequestResponseCodec {
    type Protocol = &'static str;
    type Request = BitswapMessages;
    type Response = ();

    async fn read_request<T>(&mut self, _: &Self::Protocol, io: &mut T) -> IOResult<Self::Request>
    where
        T: AsyncRead + Send + Unpin,
    {
        let pb_msg: bitswap_pb::Message = FramedRead::new(io, codec())
            .next()
            .await
            .ok_or(std::io::ErrorKind::UnexpectedEof)??;

        metrics::inbound_stream_count().inc();

        let mut parts = BitswapMessages::new();
        for entry in pb_msg.wantlist.unwrap_or_default().entries {
            let cid = Cid::try_from(entry.block.as_ref()).map_err(io::Error::other)?;
            parts.push(BitswapMessage::Request(BitswapRequest {
                ty: entry.want_type().into(),
                cid,
                send_dont_have: entry.send_dont_have,
                cancel: entry.cancel,
            }));
        }

        for payload in pb_msg.payload {
            let prefix = Prefix::new(&payload.prefix).map_err(io::Error::other)?;
            let cid = prefix.to_cid(&payload.data).map_err(io::Error::other)?;
            parts.push(BitswapMessage::Response(
                cid,
                BitswapResponse::Block(payload.data.into()),
            ));
        }

        for presence in pb_msg.block_presences {
            let cid = Cid::try_from(presence.cid.as_ref()).map_err(io::Error::other)?;
            let have = presence.r#type() == BlockPresenceType::Have;
            parts.push(BitswapMessage::Response(cid, BitswapResponse::Have(have)));
        }

        Ok(parts)
    }

    /// Just close the outbound stream,
    /// the actual responses will come from new inbound stream
    /// and be received in `read_request`
    async fn read_response<T>(&mut self, _: &Self::Protocol, _: &mut T) -> IOResult<Self::Response>
    where
        T: AsyncRead + Send + Unpin,
    {
        Ok(())
    }

    /// Sending both `bitswap` requests and responses
    async fn write_request<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
        mut messages: Self::Request,
    ) -> IOResult<()>
    where
        T: AsyncWrite + Send + Unpin,
    {
        assert_eq!(
            messages.len(),
            1,
            "It's only supported to send a single message" // libp2p-bitswap doesn't support batch sending
        );

        let data = messages.swap_remove(0).into_proto()?;
        let mut framed = FramedWrite::new(io, codec());
        framed.send(data).await?;
        framed.close().await?;

        metrics::outbound_stream_count().inc();

        Ok(())
    }

    // Sending `FIN` header and close the stream
    async fn write_response<T>(
        &mut self,
        _: &Self::Protocol,
        _: &mut T,
        _: Self::Response,
    ) -> IOResult<()>
    where
        T: AsyncWrite + Send + Unpin,
    {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::multihash::prelude::*;
    use futures::io::Cursor;
    use request_response::Codec as _;
    use rstest::rstest;

    const PROTOCOL: &str = "/ipfs/bitswap/1.2.0";

    fn cid(data: &[u8]) -> Cid {
        Cid::new_v1(
            fvm_ipld_encoding::IPLD_RAW,
            MultihashCode::Identity.digest(data),
        )
    }

    async fn read(frame: &[u8]) -> IOResult<BitswapMessages> {
        BitswapRequestResponseCodec
            .read_request(&PROTOCOL, &mut Cursor::new(frame))
            .await
    }

    /// The valid frames were produced by `boxo` (the protobuf lib Lotus uses); the malformed one must not decode.
    #[rstest]
    // AddEntry(cid, 1, pb.Message_Wantlist_Have, true)
    #[case::have_request(
        Some(vec![BitswapMessage::Request(BitswapRequest::new_have(cid(b"forest")).send_dont_have(true))]),
        &[0x16, 0x0a, 0x14, 0x0a, 0x12, 0x0a, 0x0a, 0x01, 0x55, 0x00, 0x06, 0x66, 0x6f, 0x72, 0x65, 0x73, 0x74, 0x10, 0x01, 0x20, 0x01, 0x28, 0x01],
    )]
    // Cancel(cid)
    #[case::cancel(
        Some(vec![BitswapMessage::Request(BitswapRequest::new_cancel(cid(b"forest")))]),
        &[0x12, 0x0a, 0x10, 0x0a, 0x0e, 0x0a, 0x0a, 0x01, 0x55, 0x00, 0x06, 0x66, 0x6f, 0x72, 0x65, 0x73, 0x74, 0x18, 0x01],
    )]
    // AddDontHave(cid)
    #[case::dont_have(
        Some(vec![BitswapMessage::Response(cid(b"forest"), BitswapResponse::Have(false))]),
        &[0x12, 0x0a, 0x00, 0x22, 0x0e, 0x0a, 0x0a, 0x01, 0x55, 0x00, 0x06, 0x66, 0x6f, 0x72, 0x65, 0x73, 0x74, 0x10, 0x01],
    )]
    // AddBlock(blocks.NewBlockWithCid([]byte("forest"), cid))
    #[case::block(
        Some(vec![BitswapMessage::Response(cid(b"forest"), BitswapResponse::Block(b"forest".to_vec()))]),
        &[0x12, 0x0a, 0x00, 0x1a, 0x0e, 0x0a, 0x04, 0x01, 0x55, 0x00, 0x06, 0x12, 0x06, 0x66, 0x6f, 0x72, 0x65, 0x73, 0x74],
    )]
    // AddEntry(forest, 1, pb.Message_Wantlist_Have, true); AddEntry(lotus, 1, pb.Message_Wantlist_Block, false)
    // AddBlock(blocks.NewBlockWithCid([]byte("forest"), forest)); AddDontHave(lotus)
    #[case::multi_entry(
        Some(vec![
            BitswapMessage::Request(BitswapRequest::new_block(cid(b"lotus"))),
            BitswapMessage::Request(BitswapRequest::new_have(cid(b"forest")).send_dont_have(true)),
            BitswapMessage::Response(cid(b"forest"), BitswapResponse::Block(b"forest".to_vec())),
            BitswapMessage::Response(cid(b"lotus"), BitswapResponse::Have(false)),
        ]),
        &[0x44, 0x0a, 0x23, 0x0a, 0x0d, 0x0a, 0x09, 0x01, 0x55, 0x00, 0x05, 0x6c, 0x6f, 0x74, 0x75, 0x73, 0x10, 0x01, 0x0a, 0x12, 0x0a, 0x0a, 0x01, 0x55, 0x00, 0x06, 0x66, 0x6f, 0x72, 0x65, 0x73, 0x74, 0x10, 0x01, 0x20, 0x01, 0x28, 0x01, 0x1a, 0x0e, 0x0a, 0x04, 0x01, 0x55, 0x00, 0x06, 0x12, 0x06, 0x66, 0x6f, 0x72, 0x65, 0x73, 0x74, 0x22, 0x0d, 0x0a, 0x09, 0x01, 0x55, 0x00, 0x05, 0x6c, 0x6f, 0x74, 0x75, 0x73, 0x10, 0x01],
    )]
    // Well-formed protobuf, but the single wantlist entry's `block` (0xFF) is not a valid CID.
    #[case::invalid_cid(None, &[0x07, 0x0a, 0x05, 0x0a, 0x03, 0x0a, 0x01, 0xff])]
    #[tokio::test]
    async fn decodes_lotus_frames(
        #[case] expected: Option<Vec<BitswapMessage>>,
        #[case] frame: &[u8],
    ) {
        assert_eq!(read(frame).await.ok().map(|m| m.into_vec()), expected);
    }
}
