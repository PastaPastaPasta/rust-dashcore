use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dash_spv::test_utils::{find_available_port, retain_test_dir, retain_test_dir_now};
use dash_spv::Network;
use dashcore::address::NetworkUnchecked;
use dashcore::consensus::encode::serialize_hex;
use dashcore::{Address, Amount, Transaction, Txid};
use dashcore_rpc::jsonrpc::{self, http::simple_http::SimpleHttpTransport};
use dashcore_rpc::{Client, RpcApi};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;

use super::sut::{
    PeerWait, Progress, SpvUnderTest, Stopped, WalletBalance, WalletSeen, WalletWait,
};

const START_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_TIMEOUT: Duration = Duration::from_secs(60);
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const START_POLL_INTERVAL: Duration = Duration::from_millis(50);
const STDERR_TAIL_LINES: usize = 50;
const RPC_IN_WARMUP: i32 = -28;
const RPC_INVALID_ADDRESS_OR_KEY: i32 = -5;

#[derive(Clone, Copy, Debug)]
enum PeerChange {
    Connected(SocketAddr),
    Disconnected(SocketAddr),
}

#[derive(Debug)]
enum RpcCallError {
    Exited(String),
    Rpc {
        code: i32,
        message: String,
    },
    Transport(String),
}

struct RdashdProcess {
    child: Mutex<Option<Child>>,
    exited: Mutex<Option<ExitStatus>>,
    cookie: Mutex<Option<String>>,
    stopping: AtomicBool,
    datadir: PathBuf,
    stderr_path: PathBuf,
    debug_log_path: PathBuf,
    rpc_port: u16,
    log_offset: u64,
    retain_fresh: bool,
    exit_tx: watch::Sender<Option<String>>,
}

impl RdashdProcess {
    fn retain_now(&self) {
        retain_test_dir_now(&self.datadir, &format!("rdashd-{}", self.rpc_port));
    }

    fn stderr_tail(&self) -> String {
        let text = fs::read_to_string(&self.stderr_path).unwrap_or_default();
        tail_lines(&text, STDERR_TAIL_LINES)
    }

    fn debug_log_since(&self) -> String {
        let bytes = fs::read(&self.debug_log_path).unwrap_or_default();
        let start = usize::try_from(self.log_offset).unwrap_or(usize::MAX).min(bytes.len());
        String::from_utf8_lossy(&bytes[start..]).into_owned()
    }

    fn format_exit(&self, status: ExitStatus) -> String {
        format!(
            "rdashd (rpc port {}) exited early with {status}\nlast {STDERR_TAIL_LINES} lines of stderr:\n{}",
            self.rpc_port,
            self.stderr_tail()
        )
    }

    fn check_alive(&self) -> Result<(), String> {
        if let Some(status) = *self.exited.lock() {
            return Err(self.format_exit(status));
        }
        let exited = {
            let mut guard = self.child.lock();
            let Some(child) = guard.as_mut() else {
                return Ok(());
            };
            match child.try_wait() {
                Ok(Some(status)) => {
                    *guard = None;
                    Some(status)
                }
                Ok(None) => None,
                Err(e) => return Err(format!("try_wait on rdashd failed: {e}")),
            }
        };
        if let Some(status) = exited {
            *self.exited.lock() = Some(status);
            if !self.stopping.load(Ordering::Acquire) {
                self.retain_now();
                let msg = self.format_exit(status);
                let _ = self.exit_tx.send(Some(msg.clone()));
                return Err(msg);
            }
        }
        Ok(())
    }

    fn kill_child(&self) {
        let mut guard = self.child.lock();
        if let Some(mut child) = guard.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    async fn rpc_call(&self, method: &str, params: Vec<Value>) -> Result<Value, RpcCallError> {
        self.check_alive().map_err(RpcCallError::Exited)?;
        let cookie = self
            .cookie
            .lock()
            .clone()
            .ok_or_else(|| RpcCallError::Transport("RPC cookie not initialized".to_owned()))?;
        let port = self.rpc_port;
        let method_owned = method.to_owned();
        let res = tokio::task::spawn_blocking(move || {
            let client = build_rpc_client(port, &cookie);
            client.call::<Value>(&method_owned, &params)
        })
        .await
        .map_err(|e| RpcCallError::Transport(format!("RPC task join error: {e}")))?;

        match res {
            Ok(v) => Ok(v),
            Err(dashcore_rpc::Error::JsonRpc(jsonrpc::Error::Rpc(e))) => {
                self.check_alive().map_err(RpcCallError::Exited)?;
                Err(RpcCallError::Rpc {
                    code: e.code,
                    message: e.message,
                })
            }
            Err(e) => {
                self.check_alive().map_err(RpcCallError::Exited)?;
                tokio::time::sleep(Duration::from_millis(20)).await;
                self.check_alive().map_err(RpcCallError::Exited)?;
                Err(RpcCallError::Transport(e.to_string()))
            }
        }
    }

    async fn rpc_ok(&self, method: &str, params: Vec<Value>) -> Value {
        match self.rpc_call(method, params).await {
            Ok(v) => v,
            Err(RpcCallError::Exited(msg)) => panic!("{msg}"),
            Err(other) => {
                self.retain_now();
                panic!(
                    "rdashd RPC `{method}` failed: {other:?}\nlast {STDERR_TAIL_LINES} lines of stderr:\n{}",
                    self.stderr_tail()
                );
            }
        }
    }
}

pub(super) struct RdashdSpv {
    proc: Arc<RdashdProcess>,
    exit_rx: watch::Receiver<Option<String>>,
    peer_rx: broadcast::Receiver<PeerChange>,
    mempool_rx: mpsc::UnboundedReceiver<Txid>,
    connected_peers: HashSet<SocketAddr>,
    peer_task: Option<JoinHandle<()>>,
    mempool_task: Option<JoinHandle<()>>,
    _temp_dir: Option<TempDir>,
}

impl RdashdSpv {
    pub(super) async fn spawn(
        binary: &Path,
        datadir: Option<PathBuf>,
        mnemonic: &str,
        peers: &[SocketAddr],
    ) -> Result<Self, String> {
        let (datadir, temp_dir, retain_fresh) = match datadir {
            Some(dir) => (dir, None, false),
            None => {
                let tmp = TempDir::new().map_err(|e| format!("create rdashd temp dir: {e}"))?;
                (tmp.path().to_path_buf(), Some(tmp), true)
            }
        };

        prepare_datadir(&datadir, mnemonic)?;

        let debug_log_path = datadir.join("regtest").join("debug.log");
        let log_offset = fs::metadata(&debug_log_path).map(|m| m.len()).unwrap_or(0);
        let cookie_path = datadir.join("regtest").join(".cookie");
        let _ = fs::remove_file(&cookie_path);

        let stderr_path = datadir.join("rdashd-stderr.log");
        let stderr_file = File::create(&stderr_path)
            .map_err(|e| format!("create {}: {e}", stderr_path.display()))?;

        let rpc_port = find_available_port();
        let mut cmd = Command::new(binary);
        cmd.arg("-regtest")
            .arg("-spv")
            .arg(format!("-datadir={}", datadir.display()))
            .arg("-spvwallet=w.txt")
            .arg("-blocksonly=0")
            .arg("-rpcthreads=2")
            .arg(format!("-rpcport={rpc_port}"))
            .arg("-rpcbind=127.0.0.1")
            .arg("-rpcallowip=127.0.0.1")
            .arg("-server=1")
            .arg("-daemon=0")
            .arg("-daemonwait=0")
            .arg("-shrinkdebugfile=0")
            .arg("-printtoconsole=0")
            .arg("-debug=net")
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file));

        if peers.is_empty() {
            cmd.arg("-connect=0");
        } else {
            for peer in peers {
                cmd.arg(format!("-connect={peer}"));
            }
        }

        let child = cmd.spawn().map_err(|e| format!("spawn {} failed: {e}", binary.display()))?;

        let (exit_tx, exit_rx) = watch::channel(None);
        let proc = Arc::new(RdashdProcess {
            child: Mutex::new(Some(child)),
            exited: Mutex::new(None),
            cookie: Mutex::new(None),
            stopping: AtomicBool::new(false),
            datadir,
            stderr_path,
            debug_log_path,
            rpc_port,
            log_offset,
            retain_fresh,
            exit_tx,
        });

        let (peer_tx, peer_rx) = broadcast::channel(256);
        let (mempool_tx, mempool_rx) = mpsc::unbounded_channel();

        let mut sut = Self {
            proc,
            exit_rx,
            peer_rx,
            mempool_rx,
            connected_peers: HashSet::new(),
            peer_task: None,
            mempool_task: None,
            _temp_dir: temp_dir,
        };

        sut.wait_ready(&cookie_path).await?;
        let initial_peers: HashMap<u64, SocketAddr> =
            parse_peer_entries(&sut.proc.rpc_ok("getpeerinfo", vec![]).await).into_iter().collect();
        sut.connected_peers = initial_peers.values().copied().collect();
        sut.peer_task = Some(spawn_peer_poller(Arc::clone(&sut.proc), initial_peers, peer_tx));
        sut.mempool_task = Some(spawn_mempool_poller(Arc::clone(&sut.proc), mempool_tx));
        Ok(sut)
    }

    async fn wait_ready(&mut self, cookie_path: &Path) -> Result<(), String> {
        let deadline = Instant::now() + START_TIMEOUT;
        let mut last_err = String::from("waiting for cookie");
        loop {
            self.proc.check_alive()?;
            if let Ok(raw) = fs::read_to_string(cookie_path) {
                let cookie = raw.trim().to_owned();
                if !cookie.is_empty() {
                    let port = self.proc.rpc_port;
                    let cookie_clone = cookie.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        let client = build_rpc_client(port, &cookie_clone);
                        client.call::<Value>("getspvinfo", &[])
                    })
                    .await
                    .map_err(|e| format!("RPC task join error: {e}"))?;

                    match res {
                        Ok(_) => {
                            *self.proc.cookie.lock() = Some(cookie);
                            return Ok(());
                        }
                        Err(e) => {
                            if rpc_error_code(&e) == Some(RPC_IN_WARMUP) {
                                last_err = format!("warmup: {e}");
                            } else {
                                last_err = e.to_string();
                            }
                        }
                    }
                }
            }
            if Instant::now() >= deadline {
                self.proc.kill_child();
                self.proc.retain_now();
                return Err(format!(
                    "rdashd (rpc port {}) did not answer getspvinfo within {START_TIMEOUT:?} \
                     (last error: {last_err})\nlast {STDERR_TAIL_LINES} lines of stderr:\n{}",
                    self.proc.rpc_port,
                    self.proc.stderr_tail()
                ));
            }
            tokio::time::sleep(START_POLL_INTERVAL).await;
        }
    }

    fn panic_if_exited(&self) {
        if let Some(msg) = self.exit_rx.borrow().as_ref() {
            panic!("{msg}");
        }
        if let Err(msg) = self.proc.check_alive() {
            panic!("{msg}");
        }
    }

    fn apply_peer_change(&mut self, change: PeerChange) {
        match change {
            PeerChange::Connected(addr) => {
                self.connected_peers.insert(addr);
            }
            PeerChange::Disconnected(addr) => {
                self.connected_peers.remove(&addr);
            }
        }
    }

    async fn fetch_current_peers(&self) -> HashSet<SocketAddr> {
        let arr = self.proc.rpc_ok("getpeerinfo", vec![]).await;
        parse_peer_entries(&arr).into_iter().map(|(_, addr)| addr).collect()
    }

    fn stop_pollers(&mut self) {
        self.proc.stopping.store(true, Ordering::Release);
        if let Some(t) = self.peer_task.take() {
            t.abort();
        }
        if let Some(t) = self.mempool_task.take() {
            t.abort();
        }
    }
}

impl Drop for RdashdSpv {
    fn drop(&mut self) {
        self.stop_pollers();
        self.proc.kill_child();
        if self.proc.retain_fresh {
            retain_test_dir(&self.proc.datadir, &format!("rdashd-{}", self.proc.rpc_port));
        }
    }
}

#[async_trait]
impl SpvUnderTest for RdashdSpv {
    async fn stop(mut self: Box<Self>) -> Stopped {
        self.panic_if_exited();
        self.stop_pollers();

        let spv_info = self.proc.rpc_ok("getspvinfo", vec![]).await;
        let progress = parse_progress(&spv_info);
        let balances = self.proc.rpc_ok("getbalances", vec![]).await;
        let bal = parse_balances(&balances);
        let txs = self
            .proc
            .rpc_ok("listtransactions", vec![json!("*"), json!(1_000_000), json!(0), json!(true)])
            .await;
        let txids = parse_txids(&txs);
        let transaction_count = txids.len();

        let _ = self.proc.rpc_ok("stop", vec![]).await;

        let mut child = self.proc.child.lock().take();
        if let Some(ref mut c) = child {
            let deadline = Instant::now() + STOP_TIMEOUT;
            let status = loop {
                match c.try_wait() {
                    Ok(Some(status)) => break status,
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            let _ = c.kill();
                            let _ = c.wait();
                            self.proc.retain_now();
                            panic!(
                                "rdashd (rpc port {}) did not exit within {STOP_TIMEOUT:?} after stop RPC\n\
                                 last {STDERR_TAIL_LINES} lines of stderr:\n{}",
                                self.proc.rpc_port,
                                self.proc.stderr_tail()
                            );
                        }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    Err(e) => {
                        self.proc.retain_now();
                        panic!("waiting for rdashd stop failed: {e}");
                    }
                }
            };
            if status.code() != Some(0) {
                self.proc.retain_now();
                panic!(
                    "rdashd (rpc port {}) exited with {status} after stop RPC\n\
                     last {STDERR_TAIL_LINES} lines of stderr:\n{}",
                    self.proc.rpc_port,
                    self.proc.stderr_tail()
                );
            }
        }

        let log = self.proc.debug_log_since();
        if !log.contains("Shutdown: done") {
            self.proc.retain_now();
            panic!(
                "rdashd (rpc port {}) debug.log lacks `Shutdown: done` after clean exit:\n{}",
                self.proc.rpc_port,
                tail_lines(&log, STDERR_TAIL_LINES)
            );
        }

        Stopped {
            progress,
            txids,
            transaction_count,
            spendable: bal.spendable,
        }
    }

    async fn wait_progress(
        &mut self,
        pred: &(dyn for<'p> Fn(&'p Progress) -> bool + Send + Sync),
        timeout: Duration,
    ) -> Result<Progress, Progress> {
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        loop {
            self.panic_if_exited();
            let info = self.proc.rpc_ok("getspvinfo", vec![]).await;
            let snap = parse_progress(&info);
            if pred(&snap) {
                return Ok(snap);
            }
            tokio::select! {
                _ = &mut deadline => {
                    self.panic_if_exited();
                    return Err(snap);
                }
                _ = self.exit_rx.changed() => {
                    self.panic_if_exited();
                }
                _ = tokio::time::sleep(POLL_INTERVAL) => {}
            }
        }
    }

    async fn balance(&self) -> WalletBalance {
        self.panic_if_exited();
        let val = self.proc.rpc_ok("getbalances", vec![]).await;
        parse_balances(&val)
    }

    async fn transaction_count(&self) -> usize {
        self.panic_if_exited();
        let txs = self
            .proc
            .rpc_ok("listtransactions", vec![json!("*"), json!(1_000_000), json!(0), json!(true)])
            .await;
        parse_txids(&txs).len()
    }

    async fn has_transaction(&self, txid: &Txid) -> bool {
        self.panic_if_exited();
        match self.proc.rpc_call("gettransaction", vec![json!(txid.to_string())]).await {
            Ok(_) => true,
            Err(RpcCallError::Rpc {
                code: RPC_INVALID_ADDRESS_OR_KEY,
                ..
            }) => false,
            Err(RpcCallError::Exited(msg)) => panic!("{msg}"),
            Err(other) => {
                self.proc.retain_now();
                panic!("gettransaction({txid}) failed: {other:?}");
            }
        }
    }

    async fn receive_address(&self) -> Address {
        self.panic_if_exited();
        let info = self.proc.rpc_ok("getspvinfo", vec![]).await;
        let first = info["receive_addresses"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("getspvinfo missing receive_addresses[0]: {info}"));
        let unchecked: Address<NetworkUnchecked> =
            first.parse().unwrap_or_else(|e| panic!("invalid address `{first}`: {e}"));
        unchecked
            .require_network(Network::Regtest)
            .unwrap_or_else(|e| panic!("non-regtest address `{first}`: {e}"))
    }

    async fn wait_wallet(&mut self, what: WalletWait, timeout: Duration) -> Option<WalletSeen> {
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        match what {
            WalletWait::SyncedHeight(target) => loop {
                self.panic_if_exited();
                let info = self.proc.rpc_ok("getspvinfo", vec![]).await;
                let height = info["wallet_synced_height"].as_u64().unwrap_or(0) as u32;
                if height >= target {
                    return Some(WalletSeen::SyncedHeight(height));
                }
                tokio::select! {
                    _ = &mut deadline => {
                        self.panic_if_exited();
                        return None;
                    }
                    _ = self.exit_rx.changed() => {
                        self.panic_if_exited();
                    }
                    _ = tokio::time::sleep(POLL_INTERVAL) => {}
                }
            },
            WalletWait::MempoolTx => loop {
                self.panic_if_exited();
                tokio::select! {
                    _ = &mut deadline => {
                        self.panic_if_exited();
                        return None;
                    }
                    _ = self.exit_rx.changed() => {
                        self.panic_if_exited();
                    }
                    maybe = self.mempool_rx.recv() => match maybe {
                        Some(txid) => return Some(WalletSeen::MempoolTx(txid)),
                        None => {
                            self.panic_if_exited();
                            return None;
                        }
                    }
                }
            },
        }
    }

    async fn wait_peer(&mut self, what: PeerWait, timeout: Duration) -> bool {
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        match what {
            PeerWait::Connected => loop {
                self.panic_if_exited();
                tokio::select! {
                    _ = &mut deadline => {
                        self.panic_if_exited();
                        return false;
                    }
                    _ = self.exit_rx.changed() => {
                        self.panic_if_exited();
                    }
                    res = self.peer_rx.recv() => match res {
                        Ok(change) => {
                            self.apply_peer_change(change);
                            if matches!(change, PeerChange::Connected(_)) {
                                return true;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => {
                            self.panic_if_exited();
                            return false;
                        }
                    }
                }
            },
            PeerWait::Disconnected(target) => loop {
                self.panic_if_exited();
                tokio::select! {
                    _ = &mut deadline => {
                        self.panic_if_exited();
                        return false;
                    }
                    _ = self.exit_rx.changed() => {
                        self.panic_if_exited();
                    }
                    res = self.peer_rx.recv() => match res {
                        Ok(change) => {
                            self.apply_peer_change(change);
                            if matches!(
                                change,
                                PeerChange::Disconnected(addr)
                                    if target.is_none_or(|t| t == addr)
                            ) {
                                return true;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => {
                            self.panic_if_exited();
                            return false;
                        }
                    }
                }
            },
            PeerWait::AllDisconnected(addrs) => {
                self.panic_if_exited();
                let wanted: HashSet<SocketAddr> = addrs.into_iter().collect();
                loop {
                    loop {
                        match self.peer_rx.try_recv() {
                            Ok(change) => self.apply_peer_change(change),
                            Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                            Err(_) => break,
                        }
                    }
                    let mut remaining: HashSet<SocketAddr> = wanted
                        .iter()
                        .copied()
                        .filter(|a| self.connected_peers.contains(a))
                        .collect();
                    while !remaining.is_empty() {
                        self.panic_if_exited();
                        tokio::select! {
                            _ = &mut deadline => {
                                self.panic_if_exited();
                                return false;
                            }
                            _ = self.exit_rx.changed() => {
                                self.panic_if_exited();
                            }
                            res = self.peer_rx.recv() => match res {
                                Ok(change) => {
                                    self.apply_peer_change(change);
                                    match change {
                                        PeerChange::Disconnected(addr) => {
                                            remaining.remove(&addr);
                                        }
                                        PeerChange::Connected(addr) if wanted.contains(&addr) => {
                                            remaining.insert(addr);
                                        }
                                        _ => {}
                                    }
                                }
                                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(broadcast::error::RecvError::Closed) => {
                                    self.panic_if_exited();
                                    return false;
                                }
                            }
                        }
                    }
                    let still_live = self.fetch_current_peers().await;
                    if wanted.is_disjoint(&still_live) {
                        return true;
                    }
                    tokio::select! {
                        _ = &mut deadline => {
                            self.panic_if_exited();
                            return false;
                        }
                        _ = self.exit_rx.changed() => {
                            self.panic_if_exited();
                        }
                        _ = tokio::time::sleep(POLL_INTERVAL) => {}
                    }
                }
            }
        }
    }

    fn skip_peer_events(&mut self) {
        loop {
            match self.peer_rx.try_recv() {
                Ok(change) => self.apply_peer_change(change),
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    }

    async fn broadcast(&self, tx: &Transaction) -> Result<Txid, String> {
        self.panic_if_exited();
        let hex = serialize_hex(tx);
        match self.proc.rpc_call("sendrawtransaction", vec![json!(hex)]).await {
            Ok(val) => {
                let s = val
                    .as_str()
                    .ok_or_else(|| format!("sendrawtransaction returned non-string: {val}"))?;
                Txid::from_str(s).map_err(|e| format!("invalid txid `{s}`: {e}"))
            }
            Err(RpcCallError::Exited(msg)) => panic!("{msg}"),
            Err(RpcCallError::Rpc {
                code,
                message,
            }) => Err(format!("sendrawtransaction RPC error {code}: {message}")),
            Err(RpcCallError::Transport(e)) => Err(e),
        }
    }
}

fn spawn_peer_poller(
    proc: Arc<RdashdProcess>,
    mut prev: HashMap<u64, SocketAddr>,
    tx: broadcast::Sender<PeerChange>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if proc.stopping.load(Ordering::Acquire) {
                return;
            }
            if proc.check_alive().is_err() {
                return;
            }
            match proc.rpc_call("getpeerinfo", vec![]).await {
                Ok(val) => {
                    let current: HashMap<u64, SocketAddr> =
                        parse_peer_entries(&val).into_iter().collect();
                    for (id, addr) in &prev {
                        if !current.contains_key(id) {
                            let _ = tx.send(PeerChange::Disconnected(*addr));
                        }
                    }
                    for (id, addr) in &current {
                        if !prev.contains_key(id) {
                            let _ = tx.send(PeerChange::Connected(*addr));
                        }
                    }
                    prev = current;
                }
                Err(RpcCallError::Exited(_)) => return,
                Err(_) if proc.stopping.load(Ordering::Acquire) => return,
                Err(_) => {}
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
}

fn caught_up_height(info: &Value) -> Option<u32> {
    let headers = info["headers"].as_u64()? as u32;
    let filters_committed = info["filters_committed"].as_u64()? as u32;
    let wallet_synced_height = info["wallet_synced_height"].as_u64()? as u32;
    (filters_committed == headers && wallet_synced_height == headers).then_some(headers)
}

fn collect_new_mempool_txs(val: &Value, seen: &mut HashSet<Txid>) -> Vec<Txid> {
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    let mut newly_seen = Vec::new();
    for entry in arr {
        let Some(confs) = entry["confirmations"].as_i64() else {
            continue;
        };
        let Some(txid) = entry["txid"].as_str().and_then(|s| Txid::from_str(s).ok()) else {
            continue;
        };
        if confs != 0 {
            seen.insert(txid);
            continue;
        }
        if seen.insert(txid) {
            newly_seen.push(txid);
        }
    }
    newly_seen
}

fn spawn_mempool_poller(
    proc: Arc<RdashdProcess>,
    tx: mpsc::UnboundedSender<Txid>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut seen: HashSet<Txid> = HashSet::new();
        loop {
            if proc.stopping.load(Ordering::Acquire) {
                return;
            }
            if proc.check_alive().is_err() {
                return;
            }
            let before = match proc.rpc_call("getspvinfo", vec![]).await {
                Ok(val) => val,
                Err(RpcCallError::Exited(_)) => return,
                Err(_) if proc.stopping.load(Ordering::Acquire) => return,
                Err(_) => {
                    tokio::time::sleep(POLL_INTERVAL).await;
                    continue;
                }
            };
            let Some(height) = caught_up_height(&before) else {
                tokio::time::sleep(POLL_INTERVAL).await;
                continue;
            };
            let txs = match proc
                .rpc_call(
                    "listtransactions",
                    vec![json!("*"), json!(1_000_000), json!(0), json!(true)],
                )
                .await
            {
                Ok(val) => val,
                Err(RpcCallError::Exited(_)) => return,
                Err(_) if proc.stopping.load(Ordering::Acquire) => return,
                Err(_) => {
                    tokio::time::sleep(POLL_INTERVAL).await;
                    continue;
                }
            };
            let after = match proc.rpc_call("getspvinfo", vec![]).await {
                Ok(val) => val,
                Err(RpcCallError::Exited(_)) => return,
                Err(_) if proc.stopping.load(Ordering::Acquire) => return,
                Err(_) => {
                    tokio::time::sleep(POLL_INTERVAL).await;
                    continue;
                }
            };
            if caught_up_height(&after) == Some(height) {
                for txid in collect_new_mempool_txs(&txs, &mut seen) {
                    if tx.send(txid).is_err() {
                        return;
                    }
                }
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
}

fn prepare_datadir(datadir: &Path, mnemonic: &str) -> Result<(), String> {
    let regtest = datadir.join("regtest");
    fs::create_dir_all(&regtest).map_err(|e| format!("create {}: {e}", regtest.display()))?;
    set_mode(datadir, 0o700)?;
    set_mode(&regtest, 0o700)?;
    let wallet_path = regtest.join("w.txt");
    fs::write(&wallet_path, format!("{mnemonic}\n"))
        .map_err(|e| format!("write {}: {e}", wallet_path.display()))?;
    set_mode(&wallet_path, 0o600)?;
    Ok(())
}

fn set_mode(path: &Path, mode: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .map_err(|e| format!("chmod {:o} {}: {e}", mode, path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

fn build_rpc_client(port: u16, cookie: &str) -> Client {
    let url = format!("http://127.0.0.1:{port}");
    let transport = SimpleHttpTransport::builder()
        .url(&url)
        .expect("invalid rpc url")
        .cookie_auth(cookie)
        .timeout(RPC_TIMEOUT)
        .build();
    Client::from_jsonrpc(jsonrpc::Client::with_transport(transport))
}

fn rpc_error_code(error: &dashcore_rpc::Error) -> Option<i32> {
    match error {
        dashcore_rpc::Error::JsonRpc(jsonrpc::Error::Rpc(e)) => Some(e.code),
        _ => None,
    }
}

fn parse_progress(info: &Value) -> Progress {
    Progress {
        headers: info["headers"].as_u64().unwrap_or(0) as u32,
        filter_headers: info["filter_headers"].as_u64().unwrap_or(0) as u32,
        filters_committed: info["filters_committed"].as_u64().unwrap_or(0) as u32,
        synced: info["synced"].as_bool().unwrap_or(false),
        mempool_synced: info["mempool"].as_str() == Some("Synced"),
    }
}

fn parse_balances(val: &Value) -> WalletBalance {
    let mine = &val["mine"];
    let trusted = duffs_from_dash_json(&mine["trusted"], "mine.trusted");
    let pending = duffs_from_dash_json(&mine["untrusted_pending"], "mine.untrusted_pending");
    let immature = duffs_from_dash_json(&mine["immature"], "mine.immature");
    WalletBalance {
        spendable: trusted + pending,
        immature,
    }
}

fn duffs_from_dash_json(val: &Value, field: &str) -> u64 {
    let btc = val.as_f64().unwrap_or_else(|| panic!("getbalances missing float `{field}`: {val}"));
    Amount::from_btc(btc)
        .unwrap_or_else(|e| panic!("invalid DASH amount `{btc}` in `{field}`: {e}"))
        .to_sat()
}

fn parse_txids(val: &Value) -> HashSet<Txid> {
    val.as_array()
        .unwrap_or_else(|| panic!("listtransactions returned non-array: {val}"))
        .iter()
        .filter_map(|e| e["txid"].as_str())
        .map(|s| Txid::from_str(s).unwrap_or_else(|e| panic!("invalid txid `{s}`: {e}")))
        .collect()
}

fn parse_peer_entries(val: &Value) -> Vec<(u64, SocketAddr)> {
    val.as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let id = e["id"].as_u64()?;
            let addr = e["addr"].as_str()?.parse::<SocketAddr>().ok()?;
            Some((id, addr))
        })
        .collect()
}

fn tail_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return "(empty)".to_owned();
    }
    lines[lines.len().saturating_sub(max_lines)..].join("\n")
}

#[test]
fn stderr_tail_keeps_last_50_lines() {
    let text: String = (1..=80).map(|n| format!("line-{n}\n")).collect();
    let tail = tail_lines(&text, STDERR_TAIL_LINES);
    let lines: Vec<&str> = tail.lines().collect();
    assert_eq!(lines.len(), 50);
    assert_eq!(lines[0], "line-31");
    assert_eq!(lines[49], "line-80");
    assert_eq!(tail_lines("", STDERR_TAIL_LINES), "(empty)");
}

#[test]
fn mempool_poller_requires_caught_up_height_and_skips_mined_txs() {
    use dashcore::hashes::Hash as _;

    assert_eq!(
        caught_up_height(&json!({
            "headers": 120,
            "filters_committed": 120,
            "wallet_synced_height": 120
        })),
        Some(120)
    );
    assert_eq!(
        caught_up_height(&json!({
            "headers": 120,
            "filters_committed": 119,
            "wallet_synced_height": 120
        })),
        None
    );
    assert_eq!(
        caught_up_height(&json!({
            "headers": 120,
            "filters_committed": 120,
            "wallet_synced_height": 119
        })),
        None
    );

    let mined = Txid::from_byte_array([1; 32]);
    let mempool = Txid::from_byte_array([2; 32]);
    let mut seen = HashSet::new();

    let first = collect_new_mempool_txs(
        &json!([
            { "txid": mined.to_string(), "confirmations": 3 },
            { "txid": mempool.to_string(), "confirmations": 0 },
            { "txid": mempool.to_string(), "confirmations": 0 },
        ]),
        &mut seen,
    );
    assert_eq!(first, vec![mempool]);

    let after_reorg = collect_new_mempool_txs(
        &json!([
            { "txid": mined.to_string(), "confirmations": 0 },
            { "txid": mempool.to_string(), "confirmations": 0 },
        ]),
        &mut seen,
    );
    assert!(after_reorg.is_empty());
}

#[tokio::test]
async fn rdashd_killed_mid_run_fails_promptly() {
    let super::sut::SpvImpl::Rdashd(binary) = super::sut::SpvImpl::from_env() else {
        return;
    };
    let mut sut = RdashdSpv::spawn(&binary, None, super::helpers::EMPTY_MNEMONIC, &[])
        .await
        .expect("spawn rdashd -spv");
    let rpc_port = sut.proc.rpc_port;
    let proc = Arc::clone(&sut.proc);
    let started = Instant::now();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut guard = proc.child.lock();
        if let Some(child) = guard.as_mut() {
            let _ = child.kill();
        }
    });

    let err = tokio::spawn(async move {
        let _ = sut.wait_wallet(WalletWait::MempoolTx, Duration::from_secs(30)).await;
    })
    .await
    .expect_err("killing rdashd mid-wait must panic the test");

    assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
    let panic = err.into_panic();
    let msg = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(msg.contains("exited early"), "unexpected panic: {msg}");
    assert!(msg.contains("last 50 lines of stderr"), "unexpected panic: {msg}");

    if let Ok(retain_dir) = std::env::var("DASHD_TEST_RETAIN_DIR") {
        let test_name = std::thread::current().name().unwrap_or("unknown").replace(':', "_");
        let test_dir = Path::new(&retain_dir).join(test_name);
        let _ = fs::remove_dir_all(test_dir.join(format!("rdashd-{rpc_port}")));
        let _ = fs::remove_dir(&test_dir);
    }
}
