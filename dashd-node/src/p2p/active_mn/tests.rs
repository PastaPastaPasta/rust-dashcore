use std::sync::Arc;

use dash_dml::MnList;
use dash_dml::store::StoreError;
use dash_primitives::BlockHash;
use dashd_chainstate::chain::{NoWaitGuard, WaitError, genesis_block};
use dashd_masternode::active::state::ListError;
use dashd_masternode::active::worker::ListForBlock;

use super::super::amb::{node, regtest};
use super::*;

// Core: active/masternode.cpp:184-194 at v24.0.0
#[test]
fn core_only_list_unavailable_is_block_data_unavailable() {
    let list = Arc::new(MnList::default_pre_dip3());
    assert!(Arc::ptr_eq(&list_reply(Ok(Ok(Arc::clone(&list)))).unwrap(), &list));
    let block = BlockHash::from([7; 32]);
    assert_eq!(
        list_reply(Ok(Err(StoreError::ListUnavailable(block)))).unwrap_err(),
        ListError::Unavailable(block)
    );
    for fault in
        [StoreError::read("disk"), StoreError::inconsistent("diff"), StoreError::NotBuilt("evo")]
    {
        assert_eq!(
            list_reply(Ok(Err(fault.clone()))).unwrap_err(),
            ListError::Fault(fault),
            "a fault, not a skip"
        );
    }
    assert!(matches!(
        list_reply(Err(WaitError::Disconnected)).unwrap_err(),
        ListError::Fault(StoreError::Read { .. })
    ));
}

// Core: active/masternode.cpp:132; evo/deterministicmns.h:796-799 at v24.0.0
#[test]
fn core_node_lists_answer_from_v_and_refuse_the_no_wait_marker() {
    let dir = tempfile::tempdir().unwrap();
    let mut node = node(dir.path(), &["-connect=0", "-dnsseed=0", "-fixedseeds=0", "-listen=0"]);
    node.stop_net();
    let v = node.chain().unwrap().handle().clone();
    let genesis = v.view_handle().lookup(&genesis_block(&regtest()).hash()).unwrap();
    let lists = node_lists(v);
    assert_eq!(lists.list_for_block(genesis).unwrap().len(), 0);
    let _marked = NoWaitGuard::set();
    let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = lists.list_for_block(genesis);
    }));
    assert!(refused.is_err(), "a marked thread never issues the chain command");
}

mod local_facts {
    use std::sync::Arc;

    use dash_p2p::local::LocalScore;
    use dash_p2p::{ConnectionType, NetAddr, Permissions, Service};
    use dash_params::{ChainParamsBuilder, Network, Release};
    use dashd_masternode::active::ActiveState;
    use dashd_masternode::active::state::{LocalFacts, LogLine, get_local_address};
    use dashd_p2p::fingerprint::{IdentityOptions, local_identity};
    use dashd_p2p::sim::{Sim, SimPeer};

    use super::super::{LocalFactsSource, assemble, peer_locals, toward_v4};

    fn sim(network: Network) -> Sim {
        let params = Arc::new(ChainParamsBuilder::new(network, Release::V24_0).build().unwrap());
        let identity = local_identity(&params, &IdentityOptions::new()).unwrap();
        Sim::new(params, identity)
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap()
    }

    fn source(sim: &Sim, rt: &tokio::runtime::Runtime) -> LocalFactsSource {
        LocalFactsSource::new(Arc::clone(&sim.core), rt.handle().clone())
    }

    fn peer(sim: &Sim, n: u8) -> SimPeer {
        sim.connect(n, ConnectionType::OutboundFullRelay, Permissions::NONE)
    }

    fn public() -> Service {
        Service::new(NetAddr::ipv4([1, 2, 3, 4]), 19999)
    }

    fn kept() -> ActiveState {
        ActiveState {
            service: Service::new(NetAddr::ipv4([9, 9, 9, 9]), 1),
            ..ActiveState::default()
        }
    }

    fn resolve(facts: &LocalFacts) -> (ActiveState, Result<(), LogLine>) {
        let mut st = kept();
        let found = get_local_address(&mut st, facts);
        (st, found)
    }

    // Core: active/masternode.cpp:237-240 at v24.0.0
    #[test]
    fn core_local_v4_address_is_found_first() {
        let (sim, rt) = (sim(Network::Testnet3), runtime());
        let _peer = peer(&sim, 1);
        assert!(sim.core.add_local(public(), LocalScore::Manual));
        let facts = source(&sim, &rt).collect(|_| None);
        assert!(facts.require_routable && facts.listen);
        assert_eq!(facts.local_toward_v4, Some(public()));
        assert_eq!(facts.valid, [public()]);
        let (st, found) = resolve(&facts);
        assert!(found.is_ok());
        assert_eq!(st.service, public());
    }

    // Core: active/masternode.cpp:241-246 at v24.0.0
    #[test]
    fn core_chain_without_routable_requirement_takes_loopback() {
        let (sim, rt) = (sim(Network::Regtest), runtime());
        let facts = source(&sim, &rt).collect(|_| None);
        assert!(!facts.require_routable);
        let (st, found) = resolve(&facts);
        assert!(found.is_ok());
        let port = sim.core.config().listen_port;
        assert_eq!(st.service, Service::new(NetAddr::ipv4([127, 0, 0, 1]), port));
    }

    // Core: active/masternode.cpp:250-259 at v24.0.0
    #[test]
    fn core_first_ipv4_peer_with_a_valid_local_address() {
        let (sim, rt) = (sim(Network::Testnet3), runtime());
        let _peers = (peer(&sim, 1), peer(&sim, 2));
        // Both reads rank one table toward an IPv4 partner, so this branch needs the table to
        // gain the address between them, as it can in Core between `GetLocal` and the walk.
        let toward = toward_v4(&sim.core);
        assert!(sim.core.add_local(public(), LocalScore::Manual));
        let facts = assemble(&sim.core, toward, peer_locals(&sim.core));
        assert_eq!(facts.local_toward_v4, None);
        assert_eq!(facts.peers.len(), 2);
        assert!(facts.peers.iter().all(|p| p.is_ipv4 && p.local_addr == Some(public())));
        let (st, found) = resolve(&facts);
        assert!(found.is_ok());
        assert_eq!(st.service, public());
        // Read at once, the same table takes the first branch.
        assert_eq!(source(&sim, &rt).collect(|_| None).local_toward_v4, Some(public()));
    }

    // Core: active/masternode.cpp:260-265 at v24.0.0
    #[test]
    fn core_empty_peer_table_is_an_error() {
        let (sim, rt) = (sim(Network::Testnet3), runtime());
        let facts = source(&sim, &rt).collect(|_| None);
        assert!(facts.peers.is_empty());
        let (st, found) = resolve(&facts);
        let Err(LogLine::Error {
            function: "GetLocalAddress",
            message,
        }) = found
        else {
            panic!("an error line");
        };
        assert!(message.starts_with("Can't detect valid external address."));
        assert_eq!(st.error, message);
    }

    // Core: active/masternode.cpp:248-267 at v24.0.0
    #[test]
    fn core_peers_without_a_usable_address_keep_the_service() {
        let (sim, rt) = (sim(Network::Testnet3), runtime());
        let _peer = peer(&sim, 1);
        let facts = source(&sim, &rt).collect(|_| None);
        assert_eq!(facts.peers.len(), 1);
        assert!(facts.valid.is_empty());
        let (st, found) = resolve(&facts);
        assert!(found.is_ok());
        assert_eq!(st.service, kept().service);
    }

    // Core: active/masternode.cpp:157-161 at v24.0.0
    #[test]
    fn core_inbound_check_runs_only_toward_the_planned_service() {
        let (sim, rt) = (sim(Network::Regtest), runtime());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ours = Service::from_socket_addr(listener.local_addr().unwrap());
        let source = source(&sim, &rt);
        assert!(!source.collect(|_| None).self_connect_ok);
        let mut asked = None;
        let facts = source.collect(|facts| {
            asked = Some(facts.self_connect_ok);
            Some(ours.clone())
        });
        assert_eq!(asked, Some(false), "planned before the connect");
        assert!(facts.self_connect_ok);
        let unlistened = tokio::net::TcpSocket::new_v4().unwrap();
        unlistened.set_reuseaddr(false).unwrap();
        unlistened.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let refused = Service::from_socket_addr(unlistened.local_addr().unwrap());
        assert!(!source.collect(|_| Some(refused.clone())).self_connect_ok);
    }
}

pub(crate) mod tip_worker {
    use std::collections::HashMap;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use dash_args::ArgsManager;
    use dash_consensus::BlockId;
    use dash_consensus::deployments::dip0003_enforced;
    use dash_dml::store::StoreError;
    use dash_dml::testkit::dmn_with;
    use dash_dml::{MnList, MnType};
    use dash_evo::types::ProTxHash;
    use dash_netaddr::{NetAddr, Service};
    use dash_params::{ChainParamsBuilder, ChainSetup, LlmqParams, LlmqType, Network, Release};
    use dash_pkc::bls::BlsSchemeKind;
    use dash_primitives::{AddrV1, BlockHash, NetInfo, NetInfoV1, ServiceV1};
    use dashd_chainstate::chain::{
        Barrier, Blocking, Queued, RecordingAbort, ServiceWait, ValidationSignals, WaitError,
        no_wait_marked,
    };
    use dashd_masternode::active::state::{ListError, LocalFacts};
    use dashd_masternode::active::worker::{CheckedListForBlock, ListForBlock, TipEvent};
    use dashd_masternode::active::{ActiveMasternode, State, parse};
    use dashd_quorums::tip::{
        NetQuorumTip, QuorumConnectionsCheck, QuorumScan, RecoveryScan, Scanned, Tip, TipFault,
        TipSteps, TipWorker, TypeScan,
    };
    use dashd_quorums::{Role, TipRef};

    use super::super::{ActiveDuties, ActiveTip, ActiveWiring, CollectFacts, TipEntries, wire};
    use crate::test_log::logged;

    const HEIGHT: u32 = 100_000;

    fn params() -> Arc<ChainSetup> {
        let p =
            Arc::new(ChainParamsBuilder::new(Network::Regtest, Release::V24_0).build().unwrap());
        assert!(dip0003_enforced(HEIGHT as i32, &p));
        p
    }

    fn id(n: u32) -> BlockId {
        BlockId(n)
    }

    /// Lists by block; the first call waits for `gate` when one is set.
    #[derive(Default)]
    struct Lists {
        by_block: Mutex<HashMap<BlockId, Result<Arc<MnList>, ListError>>>,
        calls: Mutex<Vec<(BlockId, Option<String>)>>,
        gate: Mutex<Option<mpsc::Receiver<()>>>,
        panics_at: Mutex<Vec<BlockId>>,
    }

    struct Shared(Arc<Lists>);

    impl ListForBlock for Shared {
        fn list_for_block(&self, block: BlockId) -> Result<Arc<MnList>, ListError> {
            let lists = &self.0;
            let thread = std::thread::current().name().map(str::to_owned);
            lists.calls.lock().unwrap().push((block, thread));
            if lists.panics_at.lock().unwrap().contains(&block) {
                panic!("the list read panicked");
            }
            if let Some(gate) = lists.gate.lock().unwrap().take() {
                gate.recv_timeout(Duration::from_secs(60)).unwrap();
            }
            lists
                .by_block
                .lock()
                .unwrap()
                .get(&block)
                .cloned()
                .unwrap_or_else(|| Ok(Arc::new(MnList::default_pre_dip3())))
        }
    }

    /// Entries `n` at `HEIGHT + n` on `n - 1`; the tip `tip`.
    struct Entries(Option<BlockId>);

    impl TipEntries for Entries {
        fn entry(&self, id: BlockId) -> Option<(u32, Option<BlockId>)> {
            Some((HEIGHT + id.0, id.0.checked_sub(1).map(BlockId)))
        }

        fn tip(&self) -> Option<BlockId> {
            self.0
        }
    }

    fn ours() -> Service {
        Service::new(NetAddr::ipv4([127, 0, 0, 1]), 19899)
    }

    /// Regtest facts by default: the loopback service, the inbound check passing toward what is
    /// planned. A hook, if set, runs once as the next collection starts.
    #[derive(Default)]
    struct Facts(
        Mutex<Vec<Option<Service>>>,
        Mutex<Option<LocalFacts>>,
        Mutex<Option<Box<dyn FnOnce() + Send>>>,
    );

    impl CollectFacts for Arc<Facts> {
        fn collect_facts(&self, planned: &dyn Fn(&LocalFacts) -> Option<Service>) -> LocalFacts {
            let hook = self.2.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
            let mut facts = self.1.lock().unwrap().clone().unwrap_or(LocalFacts {
                listen: true,
                require_routable: false,
                local_toward_v4: None,
                loopback_listen: ours(),
                peers: Vec::new(),
                valid: Vec::new(),
                self_connect_ok: false,
            });
            let target = planned(&facts);
            facts.self_connect_ok = target.is_some();
            self.0.lock().unwrap().push(target);
            facts
        }
    }

    fn active() -> Arc<ActiveMasternode> {
        let args = ArgsManager::new();
        args.force_set_arg("-masternodeblsprivkey", &"01".repeat(32));
        Arc::new(ActiveMasternode::new(parse(&args).unwrap().unwrap()))
    }

    /// A list holding `active`'s masternode at [`ours`].
    pub(crate) fn list_with(active: &ActiveMasternode) -> Arc<MnList> {
        let dmn = dmn_with(1, MnType::Regular, |_, cold| {
            cold.version = 2;
            cold.pub_key_operator =
                dash_dml::OperatorKey::from_value(active.pubkey(), BlsSchemeKind::Basic);
            cold.net_info = Arc::new(NetInfo::Legacy(NetInfoV1::new(ServiceV1::new(
                AddrV1::from_bytes(ours().addr.v1_bytes()),
                ours().port,
            ))));
        });
        let mut list = MnList::default_pre_dip3();
        list.insert_for_tests(dmn);
        Arc::new(list)
    }

    pub(crate) struct Rig {
        pub(crate) active: Arc<ActiveMasternode>,
        lists: Arc<Lists>,
        facts: Arc<Facts>,
        pub(crate) abort: Arc<RecordingAbort>,
        params: Arc<ChainSetup>,
    }

    impl Rig {
        pub(crate) fn new() -> Self {
            Self {
                active: active(),
                lists: Arc::default(),
                facts: Arc::default(),
                abort: Arc::default(),
                params: params(),
            }
        }

        /// On a chain that requires a routable external address.
        fn routable() -> Self {
            let params = Arc::new(
                ChainParamsBuilder::new(Network::Testnet3, Release::V24_0).build().unwrap(),
            );
            assert!(params.require_routable_external_ip);
            assert!(dip0003_enforced(HEIGHT as i32, &params));
            Self {
                params,
                ..Self::new()
            }
        }

        pub(crate) fn tip(&self, tip: Option<BlockId>) -> ActiveTip {
            ActiveTip {
                active: Arc::clone(&self.active),
                lists: Box::new(CheckedListForBlock::new(
                    Shared(Arc::clone(&self.lists)),
                    no_wait_marked,
                )),
                entries: Box::new(Entries(tip)),
                params: Arc::clone(&self.params),
                local: Box::new(Arc::clone(&self.facts)),
                abort: self.abort.clone(),
                ehf: None,
                gov: None,
                duties: None,
            }
        }

        pub(crate) fn set(&self, block: u32, list: Result<Arc<MnList>, ListError>) {
            self.lists.by_block.lock().unwrap().insert(id(block), list);
        }

        fn calls(&self) -> Vec<BlockId> {
            self.lists.calls.lock().unwrap().iter().map(|(b, _)| *b).collect()
        }
    }

    // Core: active/context.cpp:92-98; validationinterface.cpp:193 at v24.0.0
    #[test]
    fn core_signals_listener_only_posts_and_the_worker_keeps_order() {
        let rig = Rig::new();
        let (release, gate) = mpsc::channel();
        *rig.lists.gate.lock().unwrap() = Some(gate);
        let wiring = wire(rig.tip(None), None, Arc::default()).unwrap();
        let signals = ValidationSignals::default();
        signals.register(Arc::clone(&wiring.listener));
        let abort = Arc::new(RecordingAbort::default());
        let running = signals.start(abort.clone()).unwrap();
        for n in 1..=3 {
            signals.enqueue(Queued::UpdatedBlockTip {
                new: id(n),
                fork: Some(id(n - 1)),
                ibd: false,
            });
        }
        // The signals thread runs all three while the worker is held at its first list.
        let (synced, done) = mpsc::channel();
        let queue = signals.clone();
        std::thread::spawn(move || synced.send(queue.sync(&mut Blocking)).unwrap());
        assert_eq!(done.recv_timeout(Duration::from_secs(60)).unwrap(), Ok(()));
        assert!(rig.calls().len() <= 1);
        release.send(()).unwrap();
        running.stop().unwrap().unwrap();
        assert!(abort.reports().is_empty());
        signals.unregister(&wiring.listener);
        drop(wiring.listener);
        drop(wiring.startup);
        wiring.worker.join().unwrap();
        assert_eq!(rig.calls(), [id(1), id(2), id(3)]);
        assert!(
            rig.lists.calls.lock().unwrap().iter().all(|(_, t)| t.as_deref() == Some("am1-tip"))
        );
        assert!(rig.abort.reports().is_empty());
    }

    // Core: active/context.cpp:94-95 at v24.0.0
    #[test]
    fn core_ibd_and_disconnect_only_tips_are_skipped() {
        let rig = Rig::new();
        let tip = rig.tip(None);
        tip.updated_block_tip(
            TipEvent {
                new: id(1),
                fork: None,
                ibd: true,
            },
            None,
        );
        tip.updated_block_tip(
            TipEvent {
                new: id(1),
                fork: Some(id(1)),
                ibd: false,
            },
            None,
        );
        assert!(rig.calls().is_empty());
    }

    /// The DKG's tip update with the manager's state as it ran.
    struct SeenDuties {
        active: Arc<ActiveMasternode>,
        seen: Mutex<Vec<(BlockId, bool, State)>>,
    }

    impl ActiveDuties for SeenDuties {
        fn updated_block_tip(&self, new: BlockId, ibd: bool) {
            self.seen.lock().unwrap().push((new, ibd, self.active.snapshot().state));
        }
    }

    /// DK1-L3: `ActiveContext::UpdatedBlockTip` calls `qdkgsman->UpdatedBlockTip` last, after
    /// the manager's update (here its `Init`, which makes it READY), and never for an IBD or a
    /// disconnect-only tip; a tip whose manager update returns early still reaches it.
    // Core: v24.0.0 src/active/context.cpp:93-113 ActiveContext::UpdatedBlockTip
    #[test]
    fn core_the_dkg_hears_the_tip_after_the_masternode_manager() {
        let rig = Rig::new();
        rig.set(5, Ok(list_with(&rig.active)));
        let seen = Arc::new(SeenDuties {
            active: Arc::clone(&rig.active),
            seen: Mutex::default(),
        });
        let tip = ActiveTip {
            duties: Some(Arc::clone(&seen) as _),
            ..rig.tip(Some(id(5)))
        };
        tip.updated_block_tip(
            TipEvent {
                new: id(5),
                fork: None,
                ibd: true,
            },
            None,
        );
        tip.updated_block_tip(
            TipEvent {
                new: id(5),
                fork: Some(id(5)),
                ibd: false,
            },
            None,
        );
        assert!(seen.seen.lock().unwrap().is_empty());
        tip.updated_block_tip(
            TipEvent {
                new: id(5),
                fork: None,
                ibd: false,
            },
            None,
        );
        assert_eq!(*seen.seen.lock().unwrap(), [(id(5), false, State::Ready)]);
        struct NoEntries;
        impl TipEntries for NoEntries {
            fn entry(&self, _: BlockId) -> Option<(u32, Option<BlockId>)> {
                None
            }
            fn tip(&self) -> Option<BlockId> {
                None
            }
        }
        let rig = Rig::new();
        let seen = Arc::new(SeenDuties {
            active: Arc::clone(&rig.active),
            seen: Mutex::default(),
        });
        let tip = ActiveTip {
            duties: Some(Arc::clone(&seen) as _),
            entries: Box::new(NoEntries),
            ..rig.tip(None)
        };
        tip.updated_block_tip(
            TipEvent {
                new: id(1),
                fork: None,
                ibd: false,
            },
            None,
        );
        assert!(rig.calls().is_empty(), "the manager returned at the missing entry");
        assert_eq!(seen.seen.lock().unwrap().len(), 1);
    }

    /// A duty that waits for its gate at each tip.
    struct Gated(Mutex<std::sync::mpsc::Receiver<()>>);

    impl ActiveDuties for Gated {
        fn updated_block_tip(&self, _: BlockId, _: bool) {
            let _ = self.0.lock().unwrap().recv();
        }
    }

    /// [`Blocking`] that tells when V starts to wait.
    struct Waiting(mpsc::Sender<()>);

    impl ServiceWait for Waiting {
        fn wait(&mut self, _: &Barrier) -> Result<(), WaitError> {
            unreachable!("a release point waits for its condition")
        }

        fn wait_until(
            &mut self,
            wake: &crossbeam_channel::Receiver<()>,
            done: &mut dyn FnMut() -> bool,
        ) -> Result<(), WaitError> {
            self.0.send(()).unwrap();
            Blocking.wait_until(wake, done)
        }
    }

    /// BL-1400: V passes a release point while `am1-tip` has five tips open, and with a sixth
    /// waits until the worker has finished them all. Tips in initial block download don't count.
    // Core: v24.0.0 src/validation.cpp:3727-3733 LimitValidationInterfaceQueue
    #[test]
    fn v_waits_for_a_masternode_worker_that_is_too_far_behind() {
        let rig = Rig::new();
        rig.set(5, Ok(list_with(&rig.active)));
        let (open, gate) = std::sync::mpsc::channel();
        let tip = ActiveTip {
            duties: Some(Arc::new(Gated(Mutex::new(gate)))),
            ..rig.tip(Some(id(5)))
        };
        let wiring = wire(tip, None, Arc::default()).unwrap();
        let listener = wiring.listener;
        for _ in 0..5 {
            listener.updated_block_tip(id(5), None, false);
        }
        for _ in 0..20 {
            listener.updated_block_tip(id(5), None, true);
        }
        let (done, passed) = mpsc::channel();
        {
            let listener = Arc::clone(&listener);
            std::thread::spawn(move || done.send(listener.release_point(&mut Blocking)));
        }
        assert_eq!(
            passed.recv_timeout(Duration::from_secs(20)),
            Ok(Ok(())),
            "V passes with five tips open"
        );
        listener.updated_block_tip(id(5), None, false);
        let (waits, waiting) = mpsc::channel();
        let v = {
            let listener = Arc::clone(&listener);
            std::thread::spawn(move || listener.release_point(&mut Waiting(waits)))
        };
        waiting.recv_timeout(Duration::from_secs(20)).expect("V waits with six tips open");
        for _ in 0..6 {
            std::thread::sleep(Duration::from_millis(20));
            assert!(!v.is_finished(), "V waits for every open tip");
            open.send(()).unwrap();
        }
        v.join().unwrap().unwrap();
        drop(listener);
        wiring.worker.join().unwrap();
    }

    /// A duty that logs its name and the manager's state as it ran.
    struct Named(&'static str, Arc<ActiveMasternode>, Arc<Mutex<Vec<(&'static str, State)>>>);

    impl ActiveDuties for Named {
        fn updated_block_tip(&self, _: BlockId, ibd: bool) {
            assert!(!ibd);
            self.2.lock().unwrap().push((self.0, self.1.snapshot().state));
        }
    }

    /// `ActiveContext::UpdatedBlockTip` runs `ehf_sighandler` after the manager's update and
    /// before the DKG's, and neither for an IBD or a disconnect-only tip.
    // Core: v24.0.3 src/active/context.cpp:93-113 ActiveContext::UpdatedBlockTip
    #[test]
    fn core_the_ehf_signer_hears_the_tip_before_the_dkg() {
        let rig = Rig::new();
        rig.set(5, Ok(list_with(&rig.active)));
        let log = Arc::new(Mutex::new(Vec::new()));
        let duty =
            |name| Some(Arc::new(Named(name, Arc::clone(&rig.active), Arc::clone(&log))) as _);
        let tip = ActiveTip {
            ehf: duty("ehf"),
            duties: duty("dkg"),
            ..rig.tip(Some(id(5)))
        };
        for (fork, ibd) in [(None, true), (Some(id(5)), false)] {
            tip.updated_block_tip(
                TipEvent {
                    new: id(5),
                    fork,
                    ibd,
                },
                None,
            );
        }
        assert!(log.lock().unwrap().is_empty());
        tip.updated_block_tip(
            TipEvent {
                new: id(5),
                fork: None,
                ibd: false,
            },
            None,
        );
        assert_eq!(*log.lock().unwrap(), [("ehf", State::Ready), ("dkg", State::Ready)]);
    }

    // Core: init.cpp:2452-2466, :2538-2547; active/context.cpp:88-91 at v24.0.0
    #[test]
    fn core_startup_init_runs_before_the_listener_hears_the_broadcast() {
        let rig = Rig::new();
        rig.set(4, Ok(list_with(&rig.active)));
        rig.set(5, Ok(list_with(&rig.active)));
        let wiring = wire(rig.tip(Some(id(5))), None, Arc::default()).unwrap();
        // The kick before `Init` is `CDSNotificationInterface`'s alone.
        wiring.listener.initialize_current_block_tip(Some(id(5)), false);
        wiring.startup.init();
        assert_eq!(rig.active.snapshot().state, State::Ready);
        assert_eq!(rig.calls(), [id(5)]);
        assert_eq!(*rig.facts.0.lock().unwrap(), [Some(ours())], "checked inbound once");
        wiring.listener.initialize_current_block_tip(Some(id(5)), false);
        drop(wiring.listener);
        drop(wiring.startup);
        wiring.worker.join().unwrap();
        // The broadcast's tip, READY: the old and new lists, nothing reset, no second check.
        assert_eq!(rig.calls(), [id(5), id(4), id(5)]);
        assert_eq!(rig.active.snapshot().state, State::Ready);
        assert_eq!(*rig.facts.0.lock().unwrap(), [Some(ours()), None]);
    }

    fn ready(rig: &Rig) -> ActiveTip {
        rig.set(5, Ok(list_with(&rig.active)));
        let tip = rig.tip(Some(id(5)));
        tip.init();
        assert_eq!(rig.active.snapshot().state, State::Ready);
        tip
    }

    /// What both workers did, in order, and a signal for each question to V.
    #[derive(Clone)]
    struct Steps {
        log: Arc<Mutex<Vec<String>>>,
        read: mpsc::Sender<()>,
        /// Stops each tip before its recovery, which reports then, until the test sends or drops
        /// its end.
        hold: Option<Arc<Mutex<mpsc::Receiver<()>>>>,
    }

    impl Steps {
        fn note(&self, what: String) {
            self.log.lock().unwrap().push(what);
        }
    }

    fn who(role: &Role) -> &'static str {
        match role {
            Role::Masternode {
                pro_tx: Some(_),
                ..
            } => "registered",
            Role::Masternode {
                ..
            } => "nobody",
            _ => panic!("a masternode"),
        }
    }

    impl QuorumConnectionsCheck for Steps {
        fn check(&self, _: LlmqType, _: &LlmqParams, tip: &TipRef, role: &Role, _: QuorumScan) {
            self.note(format!("check {} as {}", tip.height, who(role)));
        }
    }

    impl TipSteps for Steps {
        /// The tip whose question found the quorum.
        type Q = i32;

        fn scan(&self, tip: &Tip, types: &[(LlmqType, usize)]) -> Vec<TypeScan<i32>> {
            let _ = self.read.send(());
            let found = |_| {
                Ok(Scanned {
                    connections: QuorumScan::default(),
                    quorums: vec![(tip.at.hash, tip.at.height)],
                })
            };
            types.iter().map(found).collect()
        }

        fn cleanup_expired_data_requests(&self) {
            if let Some(hold) = &self.hold {
                let _ = hold.lock().unwrap().recv();
            }
        }

        fn trigger_recovery(
            &self,
            role: Role,
            tip: &Tip,
            scans: Vec<RecoveryScan<i32>>,
        ) -> Result<(), TipFault> {
            if self.hold.is_none() {
                return Ok(());
            }
            let found = scans.into_iter().flat_map(|(_, q)| q.unwrap());
            let found: Vec<_> = found.map(|(_, asked_at)| asked_at).collect();
            self.note(format!("recovery {} as {} over {found:?}", tip.at.height, who(&role)));
            Ok(())
        }

        fn start_cleanup_old_quorum_data(&self, _: &Tip) {}
    }

    impl ActiveDuties for Steps {
        fn updated_block_tip(&self, new: BlockId, _: bool) {
            self.note(format!("dkg {}", new.0));
        }
    }

    /// A masternode's two workers with one listener, as the node wires them.
    struct Workers {
        wiring: ActiveWiring,
        quorum: Arc<TipWorker>,
        quorum_thread: JoinHandle<()>,
        steps: Steps,
        read: mpsc::Receiver<()>,
    }

    const PATIENCE: Duration = Duration::from_secs(60);

    impl Workers {
        fn new(rig: &Rig, tip: ActiveTip, dkg: bool) -> Self {
            Self::holding(rig, tip, dkg, None)
        }

        fn holding(rig: &Rig, tip: ActiveTip, dkg: bool, hold: Option<mpsc::Receiver<()>>) -> Self {
            let (sender, read) = mpsc::channel();
            let steps = Steps {
                log: Arc::default(),
                read: sender,
                hold: hold.map(|hold| Arc::new(Mutex::new(hold))),
            };
            let active = Arc::clone(&rig.active);
            let role = Arc::new(move || Role::Masternode {
                pro_tx: active.pro_tx_hash().map(ProTxHash::from),
                watching: false,
            });
            let llmqs =
                vec![(LlmqType::LlmqTest, *rig.params.consensus.llmq(LlmqType::LlmqTest).unwrap())];
            let quorum_tip = NetQuorumTip::new(role, Arc::new(|| true), llmqs, steps.clone())
                .with_connections_check(Arc::new(steps.clone()));
            let resolve = Box::new(|id: BlockId| {
                Some(Tip {
                    id,
                    at: TipRef {
                        height: id.0 as i32,
                        hash: BlockHash::from([id.0 as u8; 32]),
                    },
                })
            });
            let (quorum, quorum_thread) =
                TipWorker::spawn(quorum_tip, resolve, Box::new(|_| {})).unwrap();
            let duties = dkg.then(|| Arc::new(steps.clone()) as Arc<dyn ActiveDuties>);
            let wiring = wire(
                ActiveTip {
                    duties,
                    ..tip
                },
                Some(Arc::clone(&quorum)),
                Arc::new(AtomicBool::new(true)),
            )
            .unwrap();
            Self {
                wiring,
                quorum,
                quorum_thread,
                steps,
                read,
            }
        }

        /// Both workers joined in the order of `Net::stop`, and what they did.
        fn stop(self) -> Vec<String> {
            let (done, stopped) = mpsc::channel();
            let Workers {
                wiring,
                quorum,
                quorum_thread,
                steps,
                ..
            } = self;
            std::thread::spawn(move || {
                drop(wiring.listener);
                drop(wiring.startup);
                let active = wiring.worker.join().is_ok();
                quorum.close();
                done.send((active, quorum_thread.join().is_ok()))
            });
            assert_eq!(stopped.recv_timeout(PATIENCE), Ok((true, true)), "both workers end");
            std::mem::take(&mut *steps.log.lock().unwrap())
        }
    }

    /// BL-1538: a block ends our registration, and the masternode's worker is still at its list
    /// read when `d-q-tip` has read what it needs. The check waits and runs without an identity.
    /// With the old one it would keep the old quorums' links and dial their members again. The DKG
    /// hears of the block after the check.
    // Core: v24.0.0 src/init.cpp:2167, :2210; src/active/context.cpp:93-113
    #[test]
    fn core_the_quorum_check_runs_with_the_identity_at_its_own_block() {
        let rig = Rig::new();
        let workers = Workers::new(&rig, ready(&rig), true);
        let (release, gate) = mpsc::channel();
        *rig.lists.gate.lock().unwrap() = Some(gate);
        workers.wiring.listener.updated_block_tip(id(6), Some(id(5)), false);
        workers.read.recv_timeout(PATIENCE).expect("the check reads V while the identity is open");
        std::thread::sleep(Duration::from_millis(200));
        assert!(workers.steps.log.lock().unwrap().is_empty(), "no check with the old identity");
        release.send(()).unwrap();
        let log = workers.stop();
        assert_eq!(rig.active.snapshot().state, State::Removed);
        assert_eq!(log, ["check 6 as nobody", "dkg 6"]);
    }

    /// BL-1533: two blocks come, and the first one's recovery is stopped. Its DKG step runs without
    /// it, and the manager goes on to the second block, which ends our registration. That block's
    /// check still waits for the first one's recovery, which keeps the role and the quorums of its
    /// own block, and its DKG step for its check. The validation queue's sync waits for both blocks'
    /// recoveries, and not for a third block's, which comes after it.
    #[test]
    fn the_dkg_goes_on_while_a_recovery_runs_and_a_second_block_arrives() {
        let rig = Rig::new();
        rig.set(4, Ok(list_with(&rig.active)));
        let (release, hold) = mpsc::channel();
        let workers = Workers::holding(&rig, ready(&rig), true, Some(hold));
        workers.wiring.listener.updated_block_tip(id(5), Some(id(4)), false);
        workers.wiring.listener.updated_block_tip(id(6), Some(id(5)), false);
        let (synced, sync) = mpsc::channel();
        let tips = workers.wiring.tips.upgrade().expect("the listener lives").barrier();
        workers.wiring.listener.updated_block_tip(id(7), Some(id(6)), false);
        std::thread::spawn(move || {
            tips.wait();
            let _ = synced.send(());
        });
        let within_20_s = |seen: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while !seen() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        within_20_s(&|| rig.active.snapshot().state == State::Removed);
        let (state, so_far) =
            (rig.active.snapshot().state, workers.steps.log.lock().unwrap().clone());
        let sync_waits = || sync.recv_timeout(Duration::from_millis(200)).is_err();
        assert!(sync_waits(), "for the first block");
        release.send(()).unwrap();
        within_20_s(&|| workers.steps.log.lock().unwrap().iter().any(|l| l == "dkg 6"));
        assert!(sync_waits(), "for the second block's recovery, after its DKG step");
        release.send(()).unwrap();
        sync.recv_timeout(PATIENCE).expect("the sync ends before the third block's recovery");
        drop(release);
        let log = workers.stop();
        let first = ["check 5 as registered", "dkg 5"];
        assert_eq!((state, so_far), (State::Removed, first.map(str::to_owned).to_vec()));
        assert_eq!(log[..2], first);
        assert_eq!(log[2..4], ["recovery 5 as registered over [5]", "check 6 as nobody"]);
        let mut last = log[4..].to_vec();
        last.sort();
        let (sixth, seventh) = ("recovery 6 as nobody over [6]", "recovery 7 as nobody over [7]");
        assert_eq!(last, ["check 7 as nobody", "dkg 6", "dkg 7", sixth, seventh]);
    }

    /// The manager's update of the next tip waits for the check, which reads the identity the
    /// manager holds: with no DKG to wait for it, and at a tip the manager itself skips.
    #[test]
    fn the_masternode_goes_on_to_the_next_tip_only_after_the_check() {
        for startup in [false, true] {
            let rig = Rig::new();
            rig.set(4, Ok(list_with(&rig.active)));
            let workers = Workers::new(&rig, ready(&rig), false);
            let log_lock = workers.steps.log.lock().unwrap();
            if startup {
                workers.wiring.listener.initialize_current_block_tip(Some(id(5)), true);
            } else {
                workers.wiring.listener.updated_block_tip(id(5), Some(id(4)), false);
            }
            workers.wiring.listener.updated_block_tip(id(6), Some(id(5)), false);
            workers.read.recv_timeout(PATIENCE).unwrap();
            std::thread::sleep(Duration::from_millis(200));
            assert_eq!(rig.active.snapshot().state, State::Ready, "{startup}");
            drop(log_lock);
            let log = workers.stop();
            assert_eq!(rig.active.snapshot().state, State::Removed);
            assert_eq!(log, ["check 5 as registered", "check 6 as nobody"], "{startup}");
        }
    }

    /// Startup's broadcast before the masternode's `Init` has run reaches neither worker.
    #[test]
    fn an_unarmed_startup_tip_reaches_neither_worker() {
        let rig = Rig::new();
        let workers = Workers::new(&rig, ready(&rig), true);
        workers.wiring.started.store(false, std::sync::atomic::Ordering::SeqCst);
        workers.wiring.listener.initialize_current_block_tip(Some(id(5)), false);
        workers.wiring.started.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(workers.stop().is_empty());
    }

    /// The manager's update panics at a tip: its end drops, so the check of that tip and the next
    /// still run, and the DKG hears of neither.
    #[test]
    fn a_panic_in_the_masternodes_update_does_not_stop_the_check() {
        let rig = Rig::new();
        *rig.lists.panics_at.lock().unwrap() = vec![id(6)];
        let workers = Workers::new(&rig, ready(&rig), true);
        workers.wiring.listener.updated_block_tip(id(6), Some(id(5)), false);
        workers.wiring.listener.updated_block_tip(id(7), Some(id(6)), false);
        assert_eq!(workers.stop(), ["check 6 as registered", "check 7 as registered"]);
        assert_eq!(rig.abort.reports().len(), 1);
    }

    /// Startup's broadcast runs on V while the signals thread may already post updates: both
    /// workers hear the tips in one order, so neither waits for a tip the other has behind it.
    #[test]
    fn tips_posted_from_two_threads_do_not_lock_the_workers() {
        const EACH: usize = 200;
        let rig = Rig::new();
        rig.set(4, Ok(list_with(&rig.active)));
        let workers = Workers::new(&rig, ready(&rig), true);
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            for startup in [true, false] {
                let (listener, start) = (&workers.wiring.listener, &start);
                s.spawn(move || {
                    start.wait();
                    for _ in 0..EACH {
                        if startup {
                            listener.initialize_current_block_tip(Some(id(5)), false);
                        } else {
                            listener.updated_block_tip(id(5), Some(id(4)), false);
                        }
                    }
                });
            }
        });
        let log = workers.stop();
        assert_eq!(log.iter().filter(|l| *l == "dkg 5").count(), 2 * EACH);
        assert_eq!(log.iter().filter(|l| *l == "check 5 as registered").count(), 3 * EACH);
    }

    /// `Net::stop` unregisters the listener, then joins `am1-tip`. V may still hold the listener in
    /// a wait for its workers and post nothing more, so no tip may be left with one end.
    #[test]
    fn no_tip_reaches_the_quorum_worker_alone() {
        let rig = Rig::new();
        let workers = Workers::new(&rig, ready(&rig), true);
        let signals = ValidationSignals::default();
        signals.register(Arc::clone(&workers.wiring.listener));
        let running = signals.start(Arc::new(RecordingAbort::default())).unwrap();
        let kept_by_v = Arc::clone(&workers.wiring.listener);
        signals.unregister(&workers.wiring.listener);
        signals.enqueue(Queued::UpdatedBlockTip {
            new: id(6),
            fork: Some(id(5)),
            ibd: false,
        });
        running.stop().unwrap().unwrap();
        assert!(workers.read.try_recv().is_err());
        workers.quorum.barrier().wait_for_tip(id(6));
        drop(kept_by_v);
        assert!(workers.stop().is_empty());
    }

    // Core: active/masternode.cpp:184-194 at v24.0.0
    #[test]
    fn core_block_data_unavailable_from_ready_logs_and_keeps_the_state() {
        let rig = Rig::new();
        let tip = ready(&rig);
        let before = rig.active.snapshot();
        let block = BlockHash::from([7; 32]);
        rig.set(5, Err(ListError::Unavailable(block)));
        let ((), log) = logged(|| {
            tip.updated_block_tip(
                TipEvent {
                    new: id(6),
                    fork: Some(id(5)),
                    ibd: false,
                },
                None,
            )
        });
        assert_eq!(rig.active.snapshot(), before);
        assert!(rig.abort.reports().is_empty());
        let line = format!(
            "CActiveMasternodeManager::UpdatedBlockTip -- masternode list unavailable: {}\n",
            StoreError::ListUnavailable(block)
        );
        assert!(log.iter().any(|(_, l)| *l == line), "{log:?}");
    }

    // Core: active/masternode.cpp:184-194 at v24.0.0
    #[test]
    fn core_list_fault_aborts_and_leaves_no_identity_in_use() {
        let rig = Rig::new();
        let tip = ready(&rig);
        rig.set(6, Err(ListError::Fault(StoreError::read("disk"))));
        tip.updated_block_tip(
            TipEvent {
                new: id(6),
                fork: Some(id(5)),
                ibd: false,
            },
            None,
        );
        let st = rig.active.snapshot();
        assert_eq!(st.state, State::SomeError);
        assert_eq!((st.pro_tx_hash, st.outpoint), (None, None));
        assert_eq!(rig.abort.reports().len(), 1);
    }

    // Core: init.cpp:2538-2539; active/masternode.cpp:132 at v24.0.0
    #[test]
    fn core_startup_list_fault_aborts() {
        let rig = Rig::new();
        rig.set(5, Err(ListError::Fault(StoreError::inconsistent("diff"))));
        rig.tip(Some(id(5))).init();
        assert_eq!(rig.abort.reports().len(), 1);
        assert_eq!(rig.active.pro_tx_hash(), None);
    }

    // Core: init.cpp:2462 at v24.0.0
    #[test]
    fn unarmed_listener_ignores_the_startup_kick() {
        let rig = Rig::new();
        let wiring = wire(rig.tip(None), None, Arc::default()).unwrap();
        wiring.listener.initialize_current_block_tip(Some(id(5)), false);
        drop(wiring.listener);
        drop(wiring.startup);
        wiring.worker.join().unwrap();
        assert!(rig.calls().is_empty());
    }

    /// Facts on a routable chain: `-listen` as given, a public IPv4 local address if `found`.
    fn routable_facts(listen: bool, found: bool) -> LocalFacts {
        let public = Service::new(NetAddr::ipv4([1, 2, 3, 4]), 19999);
        LocalFacts {
            listen,
            require_routable: true,
            local_toward_v4: found.then(|| public.clone()),
            loopback_listen: ours(),
            peers: Vec::new(),
            valid: if found {
                vec![public]
            } else {
                Vec::new()
            },
            self_connect_ok: false,
        }
    }

    /// With `-listen=0` on a routable chain, or no usable local address, `Init` stops with
    /// SOME_ERROR before `GetListForBlock`: a faulty list is never read, so nothing aborts. Once
    /// the checks pass, the list is read and its fault aborts.
    // Core: active/masternode.cpp:119-132, :224-226 at v24.0.0
    #[test]
    fn core_init_reads_the_list_only_after_the_listen_and_address_checks() {
        for (listen, found, message) in [
            (false, true, "Masternode must accept connections from outside."),
            (true, false, "Can't detect valid external address."),
        ] {
            let rig = Rig::routable();
            *rig.facts.1.lock().unwrap() = Some(routable_facts(listen, found));
            rig.set(5, Err(ListError::Fault(StoreError::read("disk"))));
            rig.set(6, Err(ListError::Unavailable(BlockHash::from([7; 32]))));
            let tip = rig.tip(Some(id(5)));
            tip.init();
            tip.updated_block_tip(
                TipEvent {
                    new: id(6),
                    fork: Some(id(5)),
                    ibd: false,
                },
                None,
            );
            let st = rig.active.snapshot();
            assert_eq!(st.state, State::SomeError);
            assert!(st.error.starts_with(message), "{}", st.error);
            assert!(rig.calls().is_empty(), "no list read: {:?}", rig.calls());
            assert!(rig.abort.reports().is_empty());
            assert_eq!(*rig.facts.0.lock().unwrap(), [None, None], "no inbound check");

            *rig.facts.1.lock().unwrap() = Some(routable_facts(true, true));
            tip.init();
            assert_eq!(rig.calls(), [id(5)]);
            assert_eq!(rig.abort.reports().len(), 1);
            tip.updated_block_tip(
                TipEvent {
                    new: id(6),
                    fork: Some(id(5)),
                    ibd: false,
                },
                None,
            );
            assert_eq!(rig.calls(), [id(5), id(6)]);
            assert_eq!(rig.abort.reports().len(), 2);
        }
    }

    /// The first panic in a tip's work is `AbortNode` with V's signals thread's text; the worker
    /// then processes no more tips, as that thread stops, and still ends when its senders go.
    // Core: validationinterface.cpp:193 at v24.0.0
    #[test]
    fn a_panicking_tip_aborts_once_and_the_worker_processes_no_more_tips() {
        let rig = Rig::new();
        *rig.lists.panics_at.lock().unwrap() = vec![id(1), id(2)];
        let wiring = wire(rig.tip(None), None, Arc::default()).unwrap();
        wiring.listener.updated_block_tip(id(1), Some(id(0)), false);
        wiring.listener.updated_block_tip(id(2), Some(id(1)), false);
        drop(wiring.listener);
        drop(wiring.startup);
        wiring.worker.join().expect("the worker did not die");
        assert_eq!(rig.calls(), [id(1)]);
        assert_eq!(
            rig.abort.messages(),
            ["a validation interface listener panicked: the list read panicked"]
        );
    }

    /// Not READY as the tip worker reads the state is `Init`, even if startup's `Init` makes the
    /// state READY before the worker takes the lock: no READY comparison, and a list error is
    /// `Init`'s unhandled exception, not READY's skipped tip.
    // Core: active/masternode.cpp:179-180, :222-226; active/masternode.h:54 at v24.0.0
    #[test]
    fn core_not_ready_as_read_is_init_even_if_the_state_turns_ready() {
        for unavailable in [false, true] {
            let rig = Rig::new();
            rig.set(5, Ok(list_with(&rig.active)));
            if unavailable {
                rig.set(6, Err(ListError::Unavailable(BlockHash::from([7; 32]))));
            }
            let startup = rig.tip(Some(id(5)));
            *rig.facts.2.lock().unwrap() = Some(Box::new(move || startup.init()));
            assert_ne!(rig.active.snapshot().state, State::Ready);
            rig.tip(None).updated_block_tip(
                TipEvent {
                    new: id(6),
                    fork: Some(id(5)),
                    ibd: false,
                },
                None,
            );
            assert_eq!(rig.calls(), [id(5), id(6)]);
            // Core's `Init` with block 6's list, which lacks this masternode, keeps the identity
            // startup's `Init` set; the READY comparison would reset it as REMOVED.
            let st = rig.active.snapshot();
            assert_eq!(st.state, State::Ready);
            assert!(st.pro_tx_hash.is_some());
            let aborts = rig.abort.messages();
            if unavailable {
                assert_eq!(aborts.len(), 1, "{aborts:?}");
            } else {
                assert!(aborts.is_empty(), "{aborts:?}");
            }
        }
    }
}
