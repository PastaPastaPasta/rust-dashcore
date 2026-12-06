//! The lookup suite on the masternode owner over a testnet host and its store: the rig owner's
//! lookup tests, with Core's replies applied as payload inputs and tip changes as headers.

use std::mem;
use std::time::Duration;

use async_trait::async_trait;
use dash_kv::Commit;
use dash_mnlist::{CaptureRig, Lookup, MnRequest, RequestKey};
use dash_params::LlmqType;
use dash_pkc::bls::BlsSchemeKind;
use tokio::sync::{oneshot, watch, Mutex};
use tokio::task::yield_now;
use tokio::time::{timeout, Instant};

use super::mn_open::{captured, testnet_host_at};
use super::mn_owner::{apply, oracle, payload, read, spawn};
use super::step::{bridged, PEER};
use super::*;
use crate::client::chain::mn_owner::{MnInput, MnOwner, MnPayload};
use crate::client::chain::MnOpened;
use crate::client::mn_status::{MnCommand, MnHandle, MnStatus, Resolved};
use crate::client::quorum_lookup::{QuorumLookupBridge, QuorumLookupEngine, QuorumQuery};
use crate::error::SpvError;
use crate::storage::store::Subscriber;

/// A Platform quorum mined at this height, one block above the synced lists.
const MINED: u32 = 1_574_531;
/// The deadline of every lookup. The clock is paused, so it fires only once nothing can run.
const DEADLINE: Duration = Duration::from_secs(10);

/// The owner on an Established testnet host at `MINED`, loaded from the rows of an engine synced
/// to `MINED - 1` whose retention ran at `MINED`, with the chain's subscribers started.
struct Suite {
    _dir: tempfile::TempDir,
    host: SpvChainHost,
    owner: MnOwner,
    oracle: Arc<parking_lot::Mutex<CaptureRig>>,
}

async fn suite() -> Suite {
    let dir = tempfile::tempdir().unwrap();
    let h = mem(&dir);
    let (host, setup) = testnet_host_at(&h, MINED, false).await;
    let mut rig = CaptureRig::testnet(1_574_496);
    rig.advance(MINED - 1);
    rig.chain.set_tip(MINED);
    let CaptureRig {
        engine,
        chain,
        config,
    } = &mut rig;
    engine.tip_changed(chain, config).expect("the rig's chain reads");
    h.commit_mn(rig.engine.take_dirty(), Commit::Buffered).unwrap();
    let owner = spawn(&h, &host, &setup);
    host.start_subscribers().await.unwrap();
    super::mn_owner::at_gen(&owner, 1).await;
    assert_eq!(*owner.probe.outcomes.lock(), vec![MnOpened::Loaded]);
    assert!(h.locator(Subscriber::Masternodes).unwrap().is_some());
    Suite {
        _dir: dir,
        host,
        owner,
        oracle: Arc::new(parking_lot::Mutex::new(oracle())),
    }
}

impl Suite {
    fn handle(&self) -> &MnHandle {
        &self.owner.handle
    }

    fn platform(&self) -> LlmqType {
        self.oracle.lock().config.params().consensus.llmq_type_platform
    }

    /// The lookup at `height` of Core's Platform quorum mined at `MINED`.
    fn query(&self, height: u32) -> QuorumQuery {
        let llmq_type = self.platform();
        QuorumQuery {
            llmq_type,
            quorum_hash: self.oracle.lock().quorum(llmq_type, 1_574_520).expect("Core lists it").0,
            height,
        }
    }

    /// The next outstanding request Core's captures answer, as a payload.
    fn next_payload(&self) -> NextPayload {
        let oracle = Arc::clone(&self.oracle);
        Box::new(move |engine| {
            let oracle = oracle.lock();
            engine.requests().iter().find_map(|r| payload(&oracle, r))
        })
    }

    /// Applies Core's reply to every outstanding request the captures hold, each as one input,
    /// until none is left.
    async fn pump(&self) {
        loop {
            let mut next = self.next_payload();
            let Some(p) = read(&self.owner, move |e| next(e)).await else {
                return;
            };
            apply(&self.owner, p).await.0.expect("Core's reply applies");
        }
    }

    /// Makes the owner pump right after it replies to its next command.
    async fn pump_after_next_command(&self) {
        let next = self.next_payload();
        self.owner.inputs.send(MnInput::AfterNextCommand(next)).await.expect("the owner runs");
    }

    /// Reports `keys` as failed, queued together so no command runs between them.
    async fn fail(&self, keys: Vec<RequestKey>) {
        let mut answers = Vec::new();
        for key in keys {
            let (reply, answer) = oneshot::channel();
            let input = MnInput::Payload {
                payload: MnPayload::Failed(key),
                reply,
            };
            self.owner.inputs.send(input).await.expect("the owner runs");
            answers.push(answer);
        }
        for answer in answers {
            answer.await.expect("a reply").0.expect("a failure applies");
        }
    }

    /// Fails the outstanding `getmnlistd`s to `heights`.
    async fn fail_targets(&self, heights: &'static [u32]) {
        let keys = read(&self.owner, |e| {
            e.requests()
                .into_iter()
                .filter(|r| {
                    matches!(r, MnRequest::MnListDiff { target_height, .. } if heights.contains(target_height))
                })
                .map(|r| r.key())
                .collect::<Vec<_>>()
        })
        .await;
        assert_eq!(keys.len(), heights.len(), "each target is asked");
        self.fail(keys).await;
    }

    /// The key of the outstanding `getmnlistd` to `height`.
    async fn key_to(&self, height: u32) -> RequestKey {
        read(&self.owner, move |e| {
            e.requests()
                .into_iter()
                .find(|r| matches!(r, MnRequest::MnListDiff { target_height, .. } if *target_height == height))
                .expect("asked")
                .key()
        })
        .await
    }

    /// Accepts the capture's header at `height`, and waits until the owner ran on it.
    async fn set_tip(&self, height: u32) {
        let reply = self.host.handle().headers(PEER, bridged(&[captured(height)])).await.unwrap();
        assert_eq!((reply.stop, reply.refused), (None, None));
        let seq = reply.snap.tip_seq;
        timeout(DEADLINE, self.handle().status.clone().wait_for(|s| s.tip_seq == seq))
            .await
            .expect("the owner ran on the new tip")
            .expect("the owner runs");
    }

    /// Waits until the owner published `lookup_waits == n`.
    async fn waits(&self, n: usize) {
        timeout(DEADLINE, self.handle().status.clone().wait_for(|s| s.lookup_waits == n))
            .await
            .expect("the waits reach n")
            .expect("the owner runs");
    }
}

type NextPayload = crate::client::chain::mn_owner::NextPayload;

/// The handle, recording each `Resolve` the bridge sends and the owner's answer.
struct Recorder<'a> {
    handle: &'a MnHandle,
    calls: Mutex<Vec<(bool, Resolved)>>,
}

impl<'a> Recorder<'a> {
    fn new(handle: &'a MnHandle) -> Self {
        Self {
            handle,
            calls: Mutex::new(Vec::new()),
        }
    }

    /// Yields until `n` calls are recorded. It panics if they never come, as no deadline fires
    /// on the paused clock while this task yields.
    async fn wait_calls(&self, n: usize) {
        for _ in 0..10_000 {
            if self.calls.lock().await.len() >= n {
                return;
            }
            yield_now().await;
        }
        panic!("fewer than {n} calls");
    }

    async fn take(&self) -> Vec<(bool, Resolved)> {
        mem::take(&mut *self.calls.lock().await)
    }
}

#[async_trait]
impl QuorumLookupEngine for Recorder<'_> {
    fn status(&self) -> watch::Receiver<MnStatus> {
        self.handle.status.clone()
    }

    async fn resolve(&self, query: QuorumQuery, reask: bool) -> Option<(Resolved, u64)> {
        let reply = self.handle.resolve(query, reask).await;
        if let Some((resolved, _)) = &reply {
            self.calls.lock().await.push((reask, resolved.clone()));
        }
        reply
    }
}

fn asked(reasked: bool) -> Resolved {
    Resolved::Asked {
        reasked,
    }
}

fn answer(lookup: Lookup, reasked: bool) -> Resolved {
    Resolved::Answer {
        lookup,
        reasked,
    }
}

/// A lookup waits for its fetch, Core's reply finds the quorum with its commitment, and a later
/// query is answered with no new request and no wait.
#[tokio::test(start_paused = true)]
async fn a_fetched_quorum_is_found_then_answered_at_once() {
    let s = suite().await;
    let q = s.query(MINED);
    let core_key = s.oracle.lock().quorum(q.llmq_type, 1_574_520).expect("Core lists it").1;
    let bridge = QuorumLookupBridge::default();

    let (found, ()) = tokio::join!(bridge.lookup(s.handle(), q, DEADLINE), async {
        s.waits(1).await;
        s.pump().await;
    });
    let found = found.expect("found");
    assert_eq!(found.commitment.quorum_hash(), q.quorum_hash);
    assert_eq!(found.quorum.public_key().to_bytes(BlsSchemeKind::Basic).as_slice(), core_key);

    let requests = read(&s.owner, |e| e.requests()).await;
    let gen = s.handle().status.borrow().gen;
    let recorder = Recorder::new(s.handle());
    assert_eq!(bridge.lookup(&recorder, q, DEADLINE).await.expect("cached"), found);
    assert_eq!(recorder.take().await, vec![(true, answer(Lookup::Found(found), false))]);
    assert_eq!(read(&s.owner, |e| e.requests()).await, requests);
    assert_eq!(s.handle().status.borrow().gen, gen);
    assert_eq!(s.handle().status.borrow().lookup_waits, 0);
}

/// Each lock reply carries the generation after its own call: a check that moved the best
/// ChainLock is stamped with the generation it published, and the same check again moves
/// nothing.
#[tokio::test(start_paused = true)]
async fn a_lock_reply_carries_the_generation_after_its_own_call() {
    let s = suite().await;
    let cl = s.oracle.lock().chainlock(1_574_516).expect("captured");
    let verify = || async {
        let (reply, answer) = oneshot::channel();
        s.handle()
            .cmd
            .send(MnCommand::VerifyChainLock {
                cl: cl.clone(),
                peer: crate::network::PeerRef::mock(
                    "127.0.0.1:19999".parse().expect("an address"),
                    0,
                ),
                reply,
            })
            .await
            .expect("the owner runs");
        answer.await.expect("a reply")
    };
    let before = s.handle().status.borrow().gen;
    let (outcome, gen) = verify().await;
    let v = outcome.expect("Core's ChainLock verifies");
    assert_eq!((v.height, v.block_hash), (cl.height(), cl.block_hash()));
    assert!(gen > before, "the best ChainLock moved");
    assert_eq!(gen, s.handle().status.borrow().gen, "stamped after its own call");
    let (again, same) = verify().await;
    assert!(again.is_ok());
    assert_eq!(same, gen, "a repeated check moves nothing");

    let (reply, answer) = oneshot::channel();
    s.handle()
        .cmd
        .send(MnCommand::ClearPendingChainLock {
            cl,
            reply,
        })
        .await
        .expect("runs");
    assert_eq!(answer.await.expect("a reply"), (false, gen), "no ChainLock is held");
}

/// Five lookups wait, so a sixth reads `Busy`. A failed request that leaves the waits full
/// moves `gen`, and the sixth asks again once and reads `Busy` again, which moves nothing; the
/// failure that frees a slot lets the sixth register, on a chain that never moves.
#[tokio::test(start_paused = true)]
async fn a_failure_that_frees_a_slot_lets_a_busy_query_proceed() {
    let s = suite().await;
    let waiting = [MINED, 1_574_480, 1_574_470, 1_574_460, 1_574_450].map(|h| s.query(h));
    let sixth = s.query(1_574_440);
    for q in waiting {
        let (resolved, _) = s.handle().resolve(q, false).await.expect("runs");
        assert_eq!(resolved, asked(false), "{}", q.height);
    }
    assert_eq!(s.handle().status.borrow().lookup_waits, 5);

    let bridge = QuorumLookupBridge::default();
    let recorder = Recorder::new(s.handle());
    let lookup = bridge.lookup(&recorder, sixth, DEADLINE);
    tokio::pin!(lookup);
    let mut status = s.handle().status.clone();
    tokio::select! {
        _ = &mut lookup => panic!("a busy query waits"),
        _ = async {
            recorder.wait_calls(1).await;
            assert_eq!(recorder.take().await, vec![(true, Resolved::Busy)]);
            let gen = status.borrow_and_update().gen;
            s.fail(vec![s.key_to(1_574_432).await]).await;
            assert!(status.borrow().gen > gen, "the failure moved gen");
            assert_eq!(status.borrow().lookup_waits, 5, "and freed no slot");
            recorder.wait_calls(1).await;
            assert_eq!(recorder.take().await, vec![(true, Resolved::Busy)], "progress woke it");
            for _ in 0..10 {
                yield_now().await;
            }
            assert!(recorder.calls.lock().await.is_empty(), "a Busy reply wakes nothing");
            s.fail(vec![s.key_to(1_574_470).await]).await;
            s.waits(5).await;
            recorder.wait_calls(1).await;
        } => {}
    }
    assert_eq!(recorder.take().await, vec![(true, asked(false))]);
    let waiting =
        read(&s.owner, move |e| e.is_waiting(sixth.llmq_type, &sixth.quorum_hash, sixth.height))
            .await;
    assert!(waiting, "the sixth query registered in the freed slot");
}

/// The payload that answers a query lands right after the owner replied `Asked` and before
/// the bridge waits: the publication is already there when it waits, so it is not stranded.
#[tokio::test(start_paused = true)]
async fn a_publication_between_the_reply_and_the_wait_is_not_missed() {
    let s = suite().await;
    let q = s.query(MINED);
    s.pump_after_next_command().await;
    let recorder = Recorder::new(s.handle());
    let found = QuorumLookupBridge::default().lookup(&recorder, q, DEADLINE).await;
    assert_eq!(found.expect("found").commitment.quorum_hash(), q.quorum_hash);
    let calls = recorder.take().await;
    assert_eq!(calls[0], (true, asked(false)));
    assert_eq!(calls.len(), 2, "one wake, then the answer");
}

/// An answer already present when `Resolve` runs comes back as `Answer`, not `Asked`, stamped
/// with the generation that published it.
#[tokio::test(start_paused = true)]
async fn a_payload_before_resolve_is_answered_not_asked() {
    let s = suite().await;
    let q = s.query(MINED);
    let (first, _) = s.handle().resolve(q, false).await.expect("runs");
    assert_eq!(first, asked(false));
    s.pump().await;
    let published = s.handle().status.borrow().gen;
    let (resolved, gen) = s.handle().resolve(q, false).await.expect("runs");
    assert!(
        matches!(&resolved, Resolved::Answer { lookup: Lookup::Found(f), reasked: false } if f.commitment.quorum_hash() == q.quorum_hash)
    );
    assert_eq!(gen, published);
}

/// `Resolve` first, then the payload, while another query's wait already asked for it: the
/// reply is `Asked`, and the payload's publication wakes it to `Found`.
#[tokio::test(start_paused = true)]
async fn resolve_then_payload_is_asked_then_found() {
    let s = suite().await;
    let q = s.query(MINED);
    let (first, _) = s.handle().resolve(q, false).await.expect("runs");
    assert_eq!(first, asked(false));
    s.pump_after_next_command().await;
    let (second, gen) = s.handle().resolve(q, false).await.expect("runs");
    assert_eq!(second, asked(false));
    let woke =
        timeout(DEADLINE, s.handle().status.clone().wait_for(|st| st.gen > gen || st.stopped))
            .await
            .expect("the payload's publication wakes it")
            .expect("the owner runs")
            .gen;
    let (third, at) = s.handle().resolve(q, false).await.expect("runs");
    assert!(matches!(
        third,
        Resolved::Answer {
            lookup: Lookup::Found(_),
            reasked: false
        }
    ));
    assert_eq!(at, woke);
}

/// A query whose fetch fails is woken, re-asks once and then answers `unavailable`; a second
/// query on the same tip may not re-ask. A tip-only change, with no payload, gives the quorum
/// a new re-ask.
#[tokio::test(start_paused = true)]
async fn a_tip_only_change_resets_the_reask_budget() {
    let s = suite().await;
    let q = s.query(1_574_470);
    let bridge = QuorumLookupBridge::default();
    let recorder = Recorder::new(s.handle());

    let (first, ()) = tokio::join!(bridge.lookup(&recorder, q, DEADLINE), async {
        s.waits(1).await;
        s.fail_targets(&[1_574_432, 1_574_470]).await;
        recorder.wait_calls(2).await;
        s.waits(1).await;
        s.fail_targets(&[1_574_432, 1_574_470]).await;
    });
    assert!(matches!(first, Err(SpvError::QuorumLookupError(m)) if m.starts_with("unavailable")));
    assert_eq!(
        recorder.take().await,
        vec![
            (true, asked(false)),
            (true, asked(true)),
            (false, answer(Lookup::Unavailable, false)),
        ],
        "the first fetch spends no re-ask; woken by its failure, it re-asks once, and woken by \
         that failure it answers"
    );

    let second = bridge.lookup(&recorder, q, DEADLINE).await;
    assert!(matches!(second, Err(SpvError::QuorumLookupError(m)) if m.starts_with("unavailable")));
    assert_eq!(recorder.take().await, vec![(false, answer(Lookup::Unavailable, false))]);

    s.set_tip(MINED + 1).await;
    assert_eq!(s.handle().status.borrow().lookup_waits, 0);
    let (third, ()) = tokio::join!(bridge.lookup(&recorder, q, DEADLINE), async {
        s.waits(1).await;
        s.fail_targets(&[1_574_432, 1_574_470]).await;
    });
    assert!(matches!(third, Err(SpvError::QuorumLookupError(m)) if m.starts_with("unavailable")));
    assert_eq!(
        recorder.take().await,
        vec![(true, asked(true)), (false, answer(Lookup::Unavailable, false))],
        "the new tip gives the quorum one re-ask"
    );
}

/// A stopped owner answers at once: a waiting query, and any query after it.
#[tokio::test(start_paused = true)]
async fn a_stopped_owner_answers_at_once() {
    let s = suite().await;
    let q = s.query(MINED);
    let bridge = QuorumLookupBridge::default();
    let start = Instant::now();
    let (waiting, ()) = tokio::join!(bridge.lookup(s.handle(), q, DEADLINE), async {
        s.waits(1).await;
        let (ack, done) = oneshot::channel();
        s.handle().cmd.send(MnCommand::Stop(ack)).await.expect("runs");
        done.await.expect("acked");
    });
    assert!(matches!(waiting, Err(SpvError::QuorumLookupError(m)) if m.starts_with("unavailable")));
    assert!(s.handle().status.borrow().stopped);
    let after = bridge.lookup(s.handle(), q, DEADLINE).await;
    assert!(matches!(after, Err(SpvError::QuorumLookupError(m)) if m.starts_with("unavailable")));
    assert_eq!(start.elapsed(), Duration::ZERO, "no deadline was reached");
}
