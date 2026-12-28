//! The signing quorum lookup over route B: [`SigningQuorums`] answers `CQuorumManager`'s
//! `GetQuorum`, `IsQuorumActive` and `SelectQuorumForSigning` for the signing runtime, each as a
//! [`QuorumHandle`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use dash_dml::StoreError;
use dash_evo::llmq::{MemberError, OperatorKeyView as _};
use dash_evo::types::ProTxHash;
use dash_llmq::dkg::bls::{BlsPkValue, BlsSkValue};
use dash_llmq::quorum::{QuorumKeys, QuorumView};
use dash_llmq::sigenv::{QuorumLookup, SigningQuorum};
use dash_params::{ChainSetup, LlmqParams, LlmqType};
use dash_primitives::QuorumHash;
use dashd_chainstate::chain::reply::no_wait_marked;
use dashd_chainstate::chain::{ChainQuery, OnV, OnVMembersError};
use dashd_chainstate::llmq::quorum::{NodeQuorum, QuorumPtr};

use super::runtime::SigningLookup;
use crate::chain::{ChainQuorums, ReadAt, store_error};

const NO_WAIT_LOOKUP: &str = "signing quorum lookup from a no-wait task: it waits on V";

/// One quorum object as the signing code reads it: chainstate's [`NodeQuorum`] with its members'
/// proTxHashes and operator keys in commitment order, its type's parameters and its base height.
#[derive(Debug)]
pub struct QuorumHandle {
    quorum: Arc<NodeQuorum>,
    quorum_hash: QuorumHash,
    params: LlmqParams,
    members: Vec<ProTxHash>,
    operator_keys: Vec<BlsPkValue>,
    base_height: i32,
}

impl QuorumHandle {
    fn new(quorum: QuorumPtr, params: LlmqParams, base_height: i32) -> Self {
        let members = quorum.members.iter().map(|m| m.pro_tx_hash).collect();
        let operator_keys = quorum.members.iter().map(|m| m.operator_key()).collect();
        Self {
            quorum_hash: quorum.commitment.quorum_hash(),
            quorum: quorum.0,
            params,
            members,
            operator_keys,
            base_height,
        }
    }

    /// The chainstate quorum object, shared with route B's caches.
    pub fn quorum(&self) -> &Arc<NodeQuorum> {
        &self.quorum
    }

    /// `m_quorum_base_block_index->nHeight`.
    pub fn base_height(&self) -> i32 {
        self.base_height
    }

    fn keys(&self) -> MutexGuard<'_, QuorumKeys> {
        self.quorum.keys.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn view(&self) -> QuorumView<'_> {
        QuorumView {
            llmq: &self.params,
            commitment: &self.quorum.commitment,
            fields: self.quorum.commitment.bls(),
            members: &self.members,
            operator_keys: &self.operator_keys,
        }
    }
}

// Core: v24.0.2 src/llmq/quorums.cpp:139-185
impl SigningQuorum for QuorumHandle {
    fn llmq_type(&self) -> LlmqType {
        self.quorum.llmq_type
    }

    fn quorum_hash(&self) -> &QuorumHash {
        &self.quorum_hash
    }

    fn params(&self) -> &LlmqParams {
        &self.params
    }

    fn members(&self) -> &[ProTxHash] {
        &self.members
    }

    fn is_member(&self, p: &ProTxHash) -> bool {
        self.view().is_member(p)
    }

    fn is_valid_member(&self, p: &ProTxHash) -> bool {
        self.view().is_valid_member(p)
    }

    fn member_index(&self, p: &ProTxHash) -> Option<u16> {
        self.view().member_index(p).and_then(|i| u16::try_from(i).ok())
    }

    fn has_verification_vector(&self) -> bool {
        self.keys().has_vvec()
    }

    fn quorum_public_key(&self) -> &BlsPkValue {
        self.quorum.commitment.bls().quorum_public_key.value()
    }

    fn pub_key_share(&self, member: u16) -> Option<BlsPkValue> {
        let share = self.keys().pub_key_share(&self.view(), usize::from(member));
        share.is_valid().then_some(share)
    }

    fn sk_share(&self) -> Option<BlsSkValue> {
        self.keys().sk_share().filter(|sk| sk.is_valid()).cloned()
    }
}

/// [`QuorumLookup`] over route B ([`ChainQuorums`]). A call may wait on V, so none may run on a
/// no-wait-marked thread or on V's own. A route-B fault, or V not running, is `Err`, never "no
/// quorum".
///
/// The active quorums of a type are read once for each published tip: signing asks for them several
/// times a message, and the answer changes only with the tip. They are read again after a quorum was
/// built or a built one's keys were set, so that a kept handle is of the object V's cache has.
pub struct SigningQuorums {
    chain: Arc<ChainQuorums>,
    setup: Arc<ChainSetup>,
    active: Mutex<Active>,
}

/// The active quorums of each type asked for since `at`.
#[derive(Default)]
struct Active {
    at: Option<ReadAt>,
    by_type: HashMap<LlmqType, Arc<[ActiveQuorum]>>,
}

struct ActiveQuorum {
    hash: QuorumHash,
    /// Set by the first [`QuorumLookup::get_quorum`].
    handle: OnceLock<Arc<QuorumHandle>>,
}

impl SigningQuorums {
    pub fn new(chain: Arc<ChainQuorums>, setup: Arc<ChainSetup>) -> Self {
        Self {
            chain,
            setup,
            active: Mutex::default(),
        }
    }

    /// The active quorums of type `t` kept for `at`, if any.
    fn known_active(&self, at: ReadAt, t: LlmqType) -> Option<Arc<[ActiveQuorum]>> {
        let known = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        (known.at == Some(at)).then(|| known.by_type.get(&t).cloned()).flatten()
    }

    fn keep_active(&self, at: ReadAt, t: LlmqType, active: Arc<[ActiveQuorum]>) {
        let mut known = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        let old = (known.at != Some(at)).then(|| std::mem::take(&mut *known));
        known.at = Some(at);
        known.by_type.entry(t).or_insert(active);
        drop(known);
        drop(old);
    }

    fn params(&self, t: LlmqType) -> Result<LlmqParams, StoreError> {
        let params = self.setup.consensus.llmq(t).copied();
        params.ok_or_else(|| StoreError::inconsistent(format!("a signing lookup of LLMQ type {t}")))
    }

    /// `f` on V, then the quorums it met built on this thread (BL-1072).
    fn on_v<T: Send + 'static>(
        &self,
        f: impl for<'v> FnOnce(&OnV<'v>, &ChainQuery<'_>) -> Result<T, OnVMembersError> + Send + 'static,
    ) -> Result<T, StoreError> {
        debug_assert!(!no_wait_marked(), "{NO_WAIT_LOOKUP}");
        let got = self.chain.on_v_built(f).ok_or(StoreError::NotBuilt(
            "the signing quorum lookup of a node whose V is not running",
        ))?;
        got.map_err(store_error)
    }
}

/// `quorum` as a handle, with its base height from V's index.
fn handle(
    q: &ChainQuery<'_>,
    quorum: QuorumPtr,
    params: LlmqParams,
) -> Result<QuorumHandle, OnVMembersError> {
    let entry = q.chain.reader().entry(quorum.base);
    let height = entry.and_then(|e| i32::try_from(e.height).ok()).ok_or_else(|| {
        let e =
            StoreError::inconsistent(format!("quorum base {} outside V's index", quorum.base_hash));
        OnVMembersError::Members(MemberError::View(e))
    })?;
    Ok(QuorumHandle::new(quorum, params, height))
}

impl QuorumLookup for SigningQuorums {
    type Quorum = QuorumHandle;
    type Error = StoreError;

    // Core: v24.0.2 src/llmq/quorumsman.h:142 GetQuorum(type, quorumHash)
    fn get_quorum(
        &self,
        t: LlmqType,
        h: &QuorumHash,
    ) -> Result<Option<Arc<QuorumHandle>>, StoreError> {
        let (params, hash) = (self.params(t)?, *h);
        debug_assert!(!no_wait_marked(), "{NO_WAIT_LOOKUP}");
        let active = self.chain.read_at().and_then(|at| self.known_active(at, t));
        let active = active.as_ref().and_then(|a| a.iter().find(|q| q.hash == hash));
        if let Some(quorum) = active.and_then(|q| q.handle.get()) {
            return Ok(Some(quorum.clone()));
        }
        let quorum = self.on_v(move |o, q| {
            let Some(quorum) = q.bind(o).quorum(t, &hash)? else {
                return Ok(None);
            };
            handle(q, quorum, params).map(|h| Some(Arc::new(h)))
        })?;
        if let (Some(active), Some(quorum)) = (active, &quorum) {
            let _ = active.handle.set(quorum.clone());
        }
        Ok(quorum)
    }

    // Core: v24.0.2 src/llmq/signing.cpp:701-712 IsQuorumActive
    fn is_quorum_active(&self, t: LlmqType, h: &QuorumHash) -> Result<bool, StoreError> {
        let Some(params) = self.setup.consensus.llmq(t) else {
            return Ok(false);
        };
        debug_assert!(!no_wait_marked(), "{NO_WAIT_LOOKUP}");
        let count = usize::from(params.keep_old_connections);
        let at = self.chain.read_at();
        if let Some(active) = at.and_then(|at| self.known_active(at, t)) {
            return Ok(active.iter().any(|q| q.hash == *h));
        }
        let (tip, active) = self.on_v(move |o, q| {
            let snapshot = q.chain.snapshot();
            if !snapshot.has_tip() {
                return Ok((None, Vec::new()));
            }
            let tip = snapshot.active.tip();
            let scanned = q.bind(o).scan_quorums(t, tip, count)?;
            // Once V has left blocks of the published chain the scan may miss their quorums, so
            // it is kept only when V's tip is the published one.
            let settled = q.chain.private_tip().is_some_and(|(v_tip, _)| v_tip.id == tip);
            Ok((settled.then_some(tip), scanned))
        })?;
        let active: Arc<[ActiveQuorum]> = active
            .iter()
            .map(|q| ActiveQuorum {
                hash: q.commitment.quorum_hash(),
                handle: OnceLock::new(),
            })
            .collect();
        if let Some(at) = at
            && tip == Some(at.tip)
        {
            self.keep_active(at, t, active.clone());
        }
        Ok(active.iter().any(|q| q.hash == *h))
    }

    // Core: v24.0.2 src/llmq/quorumsman.cpp:741-812, quorumsman.h:214-223 SelectQuorumForSigning
    fn select_quorum_for_signing(
        &self,
        t: LlmqType,
        selection_hash: &[u8; 32],
        sign_height: i32,
        sign_offset: i32,
    ) -> Result<Option<Arc<QuorumHandle>>, StoreError> {
        let (params, selection_hash) = (self.params(t)?, *selection_hash);
        self.on_v(move |o, q| {
            let chosen =
                q.bind(o).select_quorum_for_signing(t, &selection_hash, sign_height, sign_offset);
            let Some(quorum) = chosen? else {
                return Ok(None);
            };
            handle(q, quorum, params).map(|h| Some(Arc::new(h)))
        })
    }
}

impl SigningLookup for SigningQuorums {
    fn base_height(&self, quorum: &QuorumHandle) -> i32 {
        quorum.base_height
    }
}
