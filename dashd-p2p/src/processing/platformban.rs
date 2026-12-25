//! Core's `ProcessPlatformBanMessage` (`net_processing.cpp:4051-4147` at v24.1.0-rc.3).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use dash_consensus::BlsCtx;
use dash_consensus::hash::HashWriter;
use dash_consensus::primitives::{CoreWrite, write_compact_size};
use dash_evo::locks::{SigRead, read_eager_sig, sign_hash};
use dash_num::Hash256;
use dash_p2p::policy::Throw;
use dash_p2p::{CommandString, PeerHandle};
use dash_p2p_core::{InvType, Inventory, PlatformBan};
use dash_params::{LlmqParams, LlmqType};
use dash_pkc::bls::core::{BlsSigValue, BlsVerdict, verify_insecure};
use dash_types::{Hashable, Numeric};

use super::logic::PeerLogic;
use super::registry::{Extension, HandlerCx, HandlerResult, NetHandler, PostRegion};
use super::seams::{Interrupted, PlatformBans, PlatformQuorums};

const WINDOW: i64 = 576;
const WINDOW_TOLERANCE: i64 = 5;
const PLATFORMBAN_REQUEST_PREFIX: &[u8] = b"PlatformPoSeBan";
/// DKG intervals past its active ones in which a Platform quorum may still sign.
// Core: v24.1.0-rc.3 llmq/params.h:517
const PLATFORM_QUORUM_SLACK: usize = 2;

static COMMANDS: [CommandString; 1] = [CommandString::PLATFORMBAN];

/// Core's platform-ban cache and quorum lookup for one processor.
pub struct PlatformBanHandler {
    bans: Arc<dyn PlatformBans>,
    quorums: Arc<dyn PlatformQuorums>,
}

impl PlatformBanHandler {
    /// A handler backed by the supplied AM1/SP1 seams.
    pub fn new(bans: Arc<dyn PlatformBans>, quorums: Arc<dyn PlatformQuorums>) -> Self {
        Self {
            bans,
            quorums,
        }
    }
}

impl Default for PlatformBanHandler {
    fn default() -> Self {
        Self::new(Arc::new(super::seams::NoPlatformBans), Arc::new(super::seams::NoPlatformQuorums))
    }
}

impl std::fmt::Debug for PlatformBanHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlatformBanHandler").finish_non_exhaustive()
    }
}

impl NetHandler for PlatformBanHandler {
    fn commands(&self) -> &'static [CommandString] {
        &COMMANDS
    }

    fn extension(&self) -> Option<Extension> {
        Some(Extension::PlatformBan)
    }

    fn process_message(
        &mut self,
        _: &mut HandlerCx<'_>,
        _: &CommandString,
        _: &[u8],
    ) -> Result<(), Throw> {
        unreachable!("the registry calls process_message_result")
    }

    fn process_message_result(
        &mut self,
        cx: &mut HandlerCx<'_>,
        cmd: &CommandString,
        payload: &[u8],
    ) -> Result<HandlerResult, Throw> {
        if *cmd != CommandString::PLATFORMBAN
            || !self.bans.enabled()
            || !self.quorums.enabled()
            || !cx.mn_net.blockchain_synced()
        {
            return Ok(HandlerResult::Done);
        }

        let mut data = payload;
        let ban: PlatformBan = cx.read(&mut data)?;
        // Core's PlatformBanMessage wraps this field with legacy=false (meta.h:178-180),
        // so its eager read always uses the basic scheme regardless of the view scheme.
        let sig = match read_eager_sig(ban.sig().as_bytes(), BlsCtx::BASIC) {
            SigRead::Unreadable => return Err(Throw::ios_failure("malleable BLS object")),
            SigRead::Invalid => None,
            SigRead::Valid(sig) => Some(sig),
        };
        let inv_hash = ban.hash();
        let inv_hash_bytes = inv_hash.to_lendian();
        let inv = Inventory::new(InvType::PlatformBan, inv_hash);

        // Core deliberately checks its dedupe cache before every expensive read.
        if self.bans.already_have(&inv_hash_bytes) {
            cx.post_process(super::registry::MessageProcessingResult {
                to_erase: Some(inv),
                ..Default::default()
            });
            return Ok(HandlerResult::Done);
        }

        let list = cx.mn_net.tip_list();
        let protx = *ban.pro_tx_hash().as_bytes();
        // A list that cannot name the entry's type is treated as Core's missing entry.
        let Some(mn_type) = list.operator(&protx).and_then(|_| list.mn_type(&protx)) else {
            return score_and_erase(cx, inv, 1).map(|()| HandlerResult::Done);
        };
        if !mn_type.is_evo() {
            tracing::info!(
                target: "llmq",
                "PLATFORMBAN -- hash: {} protx_hash: {} unexpected type of node",
                inv_hash,
                ban.pro_tx_hash()
            );
            return score_and_erase(cx, inv, 100).map(|()| HandlerResult::Done);
        }

        // Core: v24.1.0-rc.3 net_processing.cpp:4087-4101; no block has a negative height
        let requested = i64::from(ban.requested_height());
        let tip = i64::from(cx.snap.tip.tip_height);
        let height = u32::try_from(requested).ok().filter(|_| requested <= tip);
        let Some(height) = height.filter(|_| tip - WINDOW <= requested) else {
            tracing::info!(
                target: "llmq",
                "PLATFORMBAN -- hash: {} protx_hash: {} unexpected height: {} tip: {}",
                inv_hash,
                ban.pro_tx_hash(),
                ban.requested_height(),
                tip
            );
            if tip + WINDOW_TOLERANCE < requested || tip - WINDOW - WINDOW_TOLERANCE > requested {
                return score_and_erase(cx, inv, 10).map(|()| HandlerResult::Done);
            }
            return score_and_erase(cx, inv, 1).map(|()| HandlerResult::Done);
        };

        let params = Arc::clone(&cx.core.config().params);
        let llmq_type = params.consensus.llmq_type_platform;
        let count = params.consensus.llmq(llmq_type).map_or(0, eligible_quorum_count);
        let check = Check {
            quorums: Arc::clone(&self.quorums),
            ban: ban.clone(),
            sig,
            llmq_type,
            bls: cx.ctx.bls(),
            height,
            count,
        };
        Ok(HandlerResult::Continue(Box::new(Pending {
            bans: Arc::clone(&self.bans),
            ban,
            inv,
            llmq_type,
            check: Box::pin(check.verdict()),
            answer: None,
        })))
    }

    fn already_have(&self, inv: &Inventory) -> bool {
        inv.inv_type() == InvType::PlatformBan
            && self.bans.already_have(&inv.inv_hash().to_lendian())
    }
}

/// Core's `PlatformEligibleQuorumCount`: how many of the newest Platform quorums may sign.
// Core: v24.1.0-rc.3 llmq/params.h:517-533
fn eligible_quorum_count(params: &LlmqParams) -> usize {
    let active = usize::from(params.signing_active_quorum_count);
    if params.use_rotation {
        (1 + PLATFORM_QUORUM_SLACK) * active
    } else {
        active + PLATFORM_QUORUM_SLACK
    }
}

/// What the quorum named by a ban makes of it.
#[derive(Clone, Copy, Debug)]
enum Verdict {
    MissingQuorum,
    BadSignature,
    /// Signed well by a quorum that couldn't sign at the ban's height. Not scored: nodes before
    /// v24.1 accept and relay it.
    NoSigningQuorum,
    Valid,
}

/// The checks against the quorum, in Core's order: the signature costs a false ban's sender 100
/// points whichever mined quorum it names, before the scan is paid for.
// Core: v24.1.0-rc.3 net_processing.cpp:4103-4136
struct Check {
    quorums: Arc<dyn PlatformQuorums>,
    ban: PlatformBan,
    sig: Option<BlsSigValue>,
    llmq_type: LlmqType,
    bls: BlsCtx,
    height: u32,
    count: usize,
}

impl Check {
    async fn verdict(self) -> Result<Verdict, Throw> {
        let quorum_hash = *self.ban.quorum_hash().as_bytes();
        let key = self.quorums.quorum_pubkey(self.llmq_type, quorum_hash).await?;
        let Some(key) = key else {
            return Ok(Verdict::MissingQuorum);
        };
        let (id, msg_hash) = signed_hashes(&self.ban);
        let hash = sign_hash(self.llmq_type, &self.ban.quorum_hash(), &id, &msg_hash);
        let valid = self.sig.as_ref().is_some_and(|sig| {
            verify_insecure(sig, &key, &hash, self.bls.scheme()) == BlsVerdict::Valid
        });
        if !valid {
            return Ok(Verdict::BadSignature);
        }
        let signing =
            self.quorums.is_signing_quorum(self.llmq_type, quorum_hash, self.height, self.count);
        Ok(if signing.await? {
            Verdict::Valid
        } else {
            Verdict::NoSigningQuorum
        })
    }
}

/// The message loop completes this check and tail before popping another peer message.
struct Pending {
    bans: Arc<dyn PlatformBans>,
    ban: PlatformBan,
    inv: Inventory,
    llmq_type: LlmqType,
    check: Pin<Box<dyn Future<Output = Result<Verdict, Throw>> + Send>>,
    answer: Option<Result<Verdict, Throw>>,
}

impl PostRegion for Pending {
    fn poll(
        &mut self,
        _: &mut PeerLogic,
        _: &PeerHandle,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), Interrupted>> {
        self.answer = Some(std::task::ready!(self.check.as_mut().poll(cx)));
        Poll::Ready(Ok(()))
    }

    fn tail(self: Box<Self>, cx: &mut HandlerCx<'_>) -> Result<(), Throw> {
        let Self {
            bans,
            ban,
            inv,
            llmq_type,
            answer,
            ..
        } = *self;
        let inv_hash = inv.inv_hash();
        let mut result = super::registry::MessageProcessingResult {
            to_erase: Some(inv),
            ..Default::default()
        };
        match answer.expect("the driver polls the check to completion")? {
            Verdict::MissingQuorum => {
                tracing::info!(
                    target: "llmq",
                    "PLATFORMBAN -- hash: {} protx_hash: {} missing quorum_hash: {} llmq_type: {}",
                    inv_hash,
                    ban.pro_tx_hash(),
                    ban.quorum_hash(),
                    llmq_type.to_base()
                );
                return score_and_erase(cx, inv, 100);
            }
            Verdict::BadSignature => {
                let (id, msg_hash) = signed_hashes(&ban);
                tracing::info!(
                    target: "llmq",
                    "PLATFORMBAN -- hash: {} protx_hash: {} request_id: {} msg_hash: {} sig validation failed",
                    inv_hash,
                    ban.pro_tx_hash(),
                    Hash256::from_lendian(id),
                    Hash256::from_lendian(msg_hash)
                );
                return score_and_erase(cx, inv, 100);
            }
            Verdict::NoSigningQuorum => {
                tracing::debug!(
                    target: "net",
                    "PLATFORMBAN -- hash: {} protx_hash: {} quorum_hash: {} is not a signing quorum at height: {}",
                    inv_hash,
                    ban.pro_tx_hash(),
                    ban.quorum_hash(),
                    ban.requested_height()
                );
            }
            Verdict::Valid => {
                tracing::info!(
                    target: "llmq",
                    "PLATFORMBAN -- hash: {} protx_hash: {} height: {} peer={}",
                    inv_hash,
                    ban.pro_tx_hash(),
                    ban.requested_height(),
                    cx.id()
                );
                if bans.set(inv_hash.to_lendian(), ban) {
                    tracing::info!(
                        target: "llmq",
                        "PLATFORMBAN -- hash: {} forward message to other nodes",
                        inv_hash
                    );
                    result.inventory.push(inv);
                }
            }
        }
        cx.post_process(result);
        Ok(())
    }
}

/// The request id and message hash a ban's signature covers.
fn signed_hashes(ban: &PlatformBan) -> ([u8; 32], [u8; 32]) {
    let protx = *ban.pro_tx_hash().as_bytes();
    let height = ban.requested_height();
    (platform_ban_request_id(&protx, height), platform_ban_message_hash(&protx, height))
}

fn score_and_erase(cx: &mut HandlerCx<'_>, inv: Inventory, score: i32) -> Result<(), Throw> {
    let mut result = super::registry::MessageProcessingResult::misbehaving(score, "");
    result.to_erase = Some(inv);
    cx.post_process(result);
    Ok(())
}

fn write_prefix(w: &mut impl CoreWrite) {
    write_compact_size(PLATFORMBAN_REQUEST_PREFIX.len() as u64, w);
    w.write(PLATFORMBAN_REQUEST_PREFIX);
}

/// Core's `SerializeHash(("PlatformPoSeBan", (protx, height)))` request id
/// (`net_processing.cpp:4113-4115` at v24.1.0-rc.3).
pub fn platform_ban_request_id(protx: &[u8; 32], height: i32) -> [u8; 32] {
    let mut w = HashWriter::new();
    write_prefix(&mut w);
    w.write(protx);
    w.write(&height.to_le_bytes());
    w.finish()
}

/// Core's `SerializeHash((protx, height))` message hash
/// (`net_processing.cpp:4114-4116` at v24.1.0-rc.3).
pub fn platform_ban_message_hash(protx: &[u8; 32], height: i32) -> [u8; 32] {
    let mut w = HashWriter::new();
    w.write(protx);
    w.write(&height.to_le_bytes());
    w.finish()
}

#[cfg(test)]
mod tests {
    use dash_params::{ChainParamsBuilder, LlmqType, Network, Release};

    use super::*;

    #[test]
    fn request_id_has_the_platform_prefix() {
        let protx: [u8; 32] = core::array::from_fn(|i| i as u8);
        assert_eq!(
            platform_ban_message_hash(&protx, 123),
            [
                0x0f, 0xff, 0xd0, 0xb3, 0x07, 0xf4, 0xa8, 0x76, 0xda, 0x89, 0x4f, 0x48, 0xa8, 0x57,
                0x99, 0x1b, 0x3f, 0x10, 0x95, 0x5b, 0x79, 0xfb, 0xed, 0x8c, 0x19, 0x5e, 0x2c, 0x6b,
                0x1f, 0x9e, 0xfe, 0x81,
            ]
        );
        assert_eq!(
            platform_ban_request_id(&protx, 123),
            [
                0x09, 0x5c, 0x71, 0x82, 0x93, 0x78, 0x27, 0xc2, 0x26, 0x37, 0xb8, 0x46, 0xfb, 0xd8,
                0xef, 0x94, 0xe9, 0x3d, 0xd1, 0x30, 0x75, 0x6c, 0x67, 0xba, 0xd1, 0x82, 0x36, 0x25,
                0x19, 0x3e, 0x0d, 0x10,
            ]
        );
    }

    // Core: v24.1.0-rc.3 test/llmq_params_tests.cpp:193, :219-221
    #[test]
    fn the_eligible_quorums_are_cores_counts() {
        for (network, llmq_type, count) in [
            (Network::Main, LlmqType::Llmq100_67, 26),
            (Network::Main, LlmqType::Llmq60_75, 96),
            (Network::Regtest, LlmqType::LlmqTestDip0024, 6),
        ] {
            let chain = ChainParamsBuilder::new(network, Release::V24_0).build().unwrap();
            let params = chain.consensus.llmq(llmq_type).expect("a quorum type of the network");
            assert_eq!(eligible_quorum_count(params), count, "{llmq_type:?}");
        }
    }

    #[test]
    fn sign_hash_is_bound_to_the_request_and_message() {
        let q = dash_primitives::QuorumHash::from([2; 32]);
        let a = platform_ban_request_id(&[1; 32], 12);
        let b = platform_ban_message_hash(&[1; 32], 12);
        let h = sign_hash(LlmqType::LlmqTestPlatform, &q, &a, &b);
        assert_ne!(h, sign_hash(LlmqType::LlmqTestPlatform, &q, &a, &[0; 32]));
    }
}
