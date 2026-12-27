//! Recovery from the members' own unverified shares, with every member connected.
// Core: v24.1.0-rc.3 src/llmq/net_signing.cpp:381-387; src/llmq/signing_shares.cpp:1633-1673

use dash_llmq::dkg::bls::secret_to_public;

use super::faults::collect;
use super::workers::{logged, run, signed, verifiable};
use super::*;
use crate::sigshares::pool::run_task;
use crate::sigshares::runtime::Work;

/// Our share and `theirs`, of a quorum of threshold two whose public key is that of `key`. The
/// fake recovery returns our share's signature.
fn session(key: u8, theirs: SigShare) -> Fx {
    let q = Arc::new(FakeQuorum {
        quorum_public_key: secret_to_public(
            &BlsSkValue::from_canonical(&scalar(key), BlsSchemeKind::Basic).unwrap(),
        ),
        ..Arc::into_inner(verifiable(2)).unwrap()
    });
    let fx = fixture_with(q, 0, Arc::new(FakeOperatorSigner::default()));
    let woken = || fx.rt.dispatch_wakeup.pending().swap(false, Ordering::SeqCst);
    fx.rt.on_sig_share(PEER, vec![theirs]);
    assert_eq!(pending(&fx), 0, "deferred");
    assert!(!woken(), "one share is not enough");
    fx.rt.async_sign(fx.q.clone(), ID, MSG);
    assert!(woken());
    fx.rt.dispatch_pass(&ReferenceVerifier);
    assert!(woken(), "a recovery is queued");
    fx.log.take();
    fx
}

const OURS: u8 = 10;
const RECOVERED: Ev = Ev::Recovered {
    consider: true,
    s_free: true,
};

#[test]
fn a_valid_recovery_is_applied_and_verifies_no_share() {
    // Their share is bad, and nobody finds out.
    let fx = session(OURS, signed(1, 2, ID));
    let (_, lines) = logged(|| fx.rt.dispatch_pass(&ReferenceVerifier));
    assert_eq!(fx.log.take(), [RECOVERED]);
    assert!(!lines.iter().any(|l| l.contains("Recover")), "{lines:?}");
    assert_eq!((pending(&fx), aborts(&fx)), (0, 0));
}

#[test]
fn an_invalid_recovery_verifies_the_shares_and_bans_the_bad_ones_sender() {
    let fx = session(OURS + 1, signed(1, 2, ID));
    let (_, lines) = logged(|| fx.rt.dispatch_pass(&ReferenceVerifier));
    assert_eq!(fx.log.take(), []);
    let line = format!(
        "DEBUG llmq-sigs message=CSigSharesManager::RecoverOptimistically -- recovered signature is invalid, verifying 1 sig shares. signHash={}",
        hex(&dash_evo::locks::sign_hash(T, &QH.into(), &ID, &MSG))
    );
    assert_eq!(lines.iter().filter(|l| **l == line).count(), 1, "{lines:?}");
    assert_eq!(pending(&fx), 1);

    fx.rt.dispatch_pass(&ReferenceVerifier);
    assert_eq!(fx.log.take(), [Ev::Misbehaving(PEER, 100), Ev::RemoveNode(PEER, Some(0))]);
}

#[test]
fn an_invalid_recovery_leaves_the_session_to_verified_shares() {
    let fx = session(OURS + 1, signed(1, 1, ID));
    let mut work = Vec::new();
    fx.rt.dispatcher_pass(true, || false, |w| work.push(w));
    assert!(fx.rt.dispatcher_idles());
    let Some(Work::Recover(recovery)) = work.pop() else {
        panic!("a recovery is queued");
    };
    fx.rt.recover_task(recovery);
    assert_eq!(fx.log.take(), []);
    assert!(fx.rt.dispatch_wakeup.pending().load(Ordering::SeqCst));
    fx.rt.dispatch_pass(&ReferenceVerifier);
    assert_eq!(fx.log.take(), [RECOVERED]);
}

#[test]
fn a_share_that_waited_a_second_is_verified() {
    let fx = fixture_with(verifiable(3), 0, Arc::new(FakeOperatorSigner::default()));
    fx.rt.on_sig_share(PEER, vec![signed(1, 2, ID)]);
    let after = |ms| {
        fx.rt.h.facts.now_ms.store(NOW_MS + ms, Ordering::Relaxed);
        fx.rt.dispatch_pass(&ReferenceVerifier);
        fx.log.take()
    };
    assert_eq!(after(999), []);
    assert_eq!(after(1_000), [Ev::Misbehaving(PEER, 100), Ev::RemoveNode(PEER, Some(0))]);
}

#[test]
fn a_read_error_sends_the_shares_to_verification_without_aborting() {
    let fx = session(OURS, signed(1, 1, ID));
    let mut work = collect(&fx);
    assert_eq!(work.len(), 1);
    *fx.rt.h.intake.read_fault.lock().unwrap() = Some(SigningFault::Storage("db".into()));
    let ((), lines) = logged(|| run_task(|| run(&fx.rt, work.pop().unwrap(), &ReferenceVerifier)));
    assert!(
        lines.iter().any(|l| l.contains("sig-shares fault: recovered-signature storage fault: db")),
        "{lines:?}"
    );
    assert_eq!(fx.log.take(), []);
    assert_eq!((pending(&fx), aborts(&fx)), (1, 0));
}

#[test]
fn a_stop_leaves_the_queued_recovery_unrun() {
    let fx = session(OURS, signed(1, 1, ID));
    let mut work = 0;
    fx.rt.dispatcher_pass(true, || true, |_| work += 1);
    assert_eq!((work, fx.log.take()), (0, vec![]));
}
