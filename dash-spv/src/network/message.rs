//! What the network hands its consumers: peer messages, their kinds and network events.

use std::net::SocketAddr;

use dashcore::network::message::NetworkMessage;
use dashcore::{BlockHash, Header};

use crate::network::PeerRef;

/// A peer message plus whatever the network layer worked out while decoding it.
#[derive(Debug, Clone)]
pub struct InboundMessage {
    msg: NetworkMessage,
    pub(super) from: Option<PeerRef>,
    header_hashes: Option<Vec<BlockHash>>,
    pub(crate) wire: u64,
}

impl InboundMessage {
    pub fn new(msg: NetworkMessage) -> Self {
        Self {
            msg,
            from: None,
            header_hashes: None,
            wire: 0,
        }
    }

    /// Headers message carrying the hashes computed during DIP-25 decompression (which
    /// must hash every header to rebuild `prev_blockhash`), so they are not hashed twice.
    pub fn new_headers(headers_with_hashes: Vec<(Header, BlockHash)>) -> Self {
        let (headers, hashes) = headers_with_hashes.into_iter().unzip();
        Self {
            msg: NetworkMessage::Headers(headers),
            from: None,
            header_hashes: Some(hashes),
            wire: 0,
        }
    }

    pub(crate) fn sender(&self) -> Option<&PeerRef> {
        self.from.as_ref()
    }

    pub(crate) fn with_sender(mut self, peer: PeerRef) -> Self {
        self.from = Some(peer);
        self
    }

    pub(super) fn hash_capacity_bytes(&self) -> usize {
        self.header_hashes.as_ref().map_or(0, |v| v.capacity() * size_of::<BlockHash>())
    }

    pub fn header_hashes(&self) -> Option<&[BlockHash]> {
        self.header_hashes.as_deref()
    }

    pub fn into_inner(self) -> NetworkMessage {
        self.msg
    }
}

impl std::ops::Deref for InboundMessage {
    type Target = NetworkMessage;

    fn deref(&self) -> &Self::Target {
        &self.msg
    }
}

impl From<NetworkMessage> for InboundMessage {
    fn from(msg: NetworkMessage) -> Self {
        Self::new(msg)
    }
}

/// Message kinds a sync manager can subscribe to; the pump routes by mapping `cmd()` back to one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MessageType {
    Headers,
    Inv,
    CfHeaders,
    CFilter,
    Block,
    MnListDiff,
    QrInfo,
    Tx,
    IsDLock,
    ChainLock,
    MerkleBlock,
    NotFound,
}

impl MessageType {
    pub const ALL: [Self; 12] = [
        Self::Headers,
        Self::Inv,
        Self::CfHeaders,
        Self::CFilter,
        Self::Block,
        Self::MnListDiff,
        Self::QrInfo,
        Self::Tx,
        Self::IsDLock,
        Self::ChainLock,
        Self::MerkleBlock,
        Self::NotFound,
    ];

    pub fn cmd(self) -> &'static str {
        match self {
            MessageType::Headers => "headers",
            MessageType::Inv => "inv",
            MessageType::CfHeaders => "cfheaders",
            MessageType::CFilter => "cfilter",
            MessageType::Block => "block",
            MessageType::MnListDiff => "mnlistdiff",
            MessageType::QrInfo => "qrinfo",
            MessageType::Tx => "tx",
            MessageType::IsDLock => "isdlock",
            MessageType::ChainLock => "clsig",
            MessageType::MerkleBlock => "merkleblock",
            MessageType::NotFound => "notfound",
        }
    }

    pub fn from_cmd(cmd: &str) -> Option<MessageType> {
        Some(match cmd {
            "headers" => MessageType::Headers,
            "inv" => MessageType::Inv,
            "cfheaders" => MessageType::CfHeaders,
            "cfilter" => MessageType::CFilter,
            "block" => MessageType::Block,
            "mnlistdiff" => MessageType::MnListDiff,
            "qrinfo" => MessageType::QrInfo,
            "tx" => MessageType::Tx,
            "isdlock" => MessageType::IsDLock,
            "clsig" => MessageType::ChainLock,
            "merkleblock" => MessageType::MerkleBlock,
            "notfound" => MessageType::NotFound,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetworkEvent {
    PeersUpdated {
        /// Addresses of every connected peer.
        addresses: Vec<SocketAddr>,
        /// Best tip height advertised across those peers.
        best_height: u32,
    },
    PeerConnected(SocketAddr),
    PeerDisconnected(SocketAddr),
    /// A subscriber stopped taking the message kinds `kinds`: once per stall.
    SubscriberStalled {
        kinds: Vec<MessageType>,
    },
    /// A configured peer failed `failures` times in a row, the last as `last`: once per streak.
    /// A report only; the peer is dialled as before.
    PinnedPeerFailing {
        addr: SocketAddr,
        failures: u32,
        last: String,
    },
}
