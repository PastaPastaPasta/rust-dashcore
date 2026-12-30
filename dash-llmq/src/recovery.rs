//! When a session's shares are recovered, and when the result is checked.

use std::collections::BTreeMap;

use dash_evo::types::ProTxHash;
use dash_params::{LlmqParams, LlmqParamsExt};

use crate::dkg::bls::{BlsSigValue, member_id, recover_signature};

/// Core's recovery outcome before the recovered signature's optional verification.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "recovery returns the signature without an allocation"
)]
pub enum TryRecover {
    NotEnough,
    Failed,
    Recovered {
        sig: BlsSigValue,
        self_verify: bool,
    },
}

/// Core's first-threshold-share recovery in ascending member index, with its wrapping counter.
// Core: v24.0.0 src/llmq/signing_shares.cpp:681-762 CSigSharesManager::TryRecoverSig
pub fn try_recover(
    params: &LlmqParams,
    members: &[ProTxHash],
    shares: &BTreeMap<u16, BlsSigValue>,
    counter: &mut u32,
) -> TryRecover {
    if shares.len() < usize::from(params.threshold) {
        return TryRecover::NotEnough;
    }
    if params.is_single_member()
        && let Some((_, sig)) = shares.first_key_value()
    {
        return TryRecover::Recovered {
            sig: sig.clone(),
            self_verify: false,
        };
    }
    let mut sigs = Vec::with_capacity(usize::from(params.threshold));
    let mut ids = Vec::with_capacity(usize::from(params.threshold));
    for (index, sig) in shares.iter().take(usize::from(params.threshold)) {
        let Some(member) = members.get(usize::from(*index)) else {
            return TryRecover::Failed;
        };
        sigs.push(sig);
        ids.push(member_id(member));
    }
    let Some(sig) = recover_signature(&sigs, &ids) else {
        return TryRecover::Failed;
    };
    let self_verify = counter.is_multiple_of(100);
    *counter = counter.wrapping_add(1);
    TryRecover::Recovered {
        sig,
        self_verify,
    }
}

#[cfg(test)]
pub(crate) mod tests;
