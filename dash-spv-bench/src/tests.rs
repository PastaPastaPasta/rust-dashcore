use std::fs;

use dash_spv::network::NetworkEvent;
use dash_spv::test_utils::{test_socket_address, MockNetworkManager};
use key_wallet::wallet::managed_wallet_info::transaction_building::AccountTypePreference;

use super::*;

const MNEMONIC: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
const TPUB_ACCOUNT_0: &str = "tpubDC5FSnBiZDMmhiuCmWAYsLwgLYrrT9rAqvTySfuCCrgsWz8wxMXUS9Tb9iVMvcRbvFcAHGkMD5Kx8koh4GquNGNTfohfk7pgjhaPCdXpoba";

#[test]
fn mobile_runtime_matches_the_ffi() {
    assert_eq!(MOBILE_WORKER_THREADS, dash_spv_ffi::MOBILE_WORKER_THREADS);
    assert_eq!(MOBILE_MAX_BLOCKING_THREADS, dash_spv_ffi::MOBILE_MAX_BLOCKING_THREADS);
}

#[test]
fn storage_is_emptied_unless_kept() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("store");
    assert!(storage_dir(None, true).is_err());
    assert!(storage_dir(Some(dir.clone()), true).is_err(), "kept a missing directory");
    assert!(!dir.exists());

    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("row"), "x").unwrap();
    assert_eq!(storage_dir(Some(dir.clone()), true).unwrap().0, dir);
    assert!(dir.join("row").exists(), "a kept store lost its files");
    assert_eq!(storage_dir(Some(dir.clone()), false).unwrap().0, dir);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
}

/// The first receive addresses of the wallets `lines` give.
fn addresses(lines: &[&str]) -> Vec<String> {
    let mut manager = Wallets::new(Network::Regtest);
    let lines: Vec<_> = lines.iter().map(|line| line.to_string()).collect();
    let ids = add_wallets(&mut manager, &lines, 7).unwrap();
    let first = |id| {
        assert_eq!(manager.get_wallet_info(id).unwrap().birth_height(), 7);
        manager.next_receive_address(id, 0, AccountTypePreference::BIP44, false).unwrap()
    };
    ids.iter().map(first).map(|address| address.to_string()).collect()
}

/// A mnemonic and its account-0 key (key-wallet-manager's import test) give one address.
#[test]
fn a_wallet_line_is_an_xpub_or_a_mnemonic() {
    let found = addresses(&[MNEMONIC, TPUB_ACCOUNT_0]);
    assert_eq!(found.len(), 2);
    assert_eq!(found[0], found[1]);

    let mut mainnet = Wallets::new(Network::Mainnet);
    let error = add_wallets(&mut mainnet, &[TPUB_ACCOUNT_0.to_string()], 0).unwrap_err();
    assert!(error.to_string().contains("wallet from xpub"), "{error}");
}

fn handler() -> Arc<BenchEventHandler> {
    Arc::new(BenchEventHandler::new(Arc::new(Dashboard::new())))
}

/// The idle window of a client that keeps `connected` peers, with no other activity.
async fn idle_with(connected: u32) -> IdleWindow {
    let dir = tempfile::tempdir().unwrap();
    let config = ClientConfig::regtest().with_storage_path(dir.path().join("store"));
    let network = MockNetworkManager::new();
    network.set_connected(connected);
    let wallet = Arc::new(RwLock::new(Wallets::new(Network::Regtest)));
    let handler = handler();
    let handlers = vec![handler.clone() as Arc<dyn EventHandler>];
    let client = DashSpvClient::new(config, network, wallet, handlers).await.unwrap();
    client.run().await.unwrap();
    let seen = idle(&client, &handler, Duration::from_millis(100)).await;
    client.stop().await;
    seen
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connected_peer_fails_a_no_network_run() {
    idle_with(0).await.check().unwrap();
    let error = idle_with(1).await.check().unwrap_err().to_string();
    assert!(error.contains("idle_connected:             1"), "{error}");
}

#[test]
fn a_connection_that_left_or_a_client_error_fails_a_no_network_run() {
    let seen = handler();
    seen.on_network_event(&NetworkEvent::PeerDisconnected(test_socket_address(1)));
    seen.idle_window(0).check().unwrap();
    seen.on_network_event(&NetworkEvent::PeerConnected(test_socket_address(1)));
    let error = seen.idle_window(0).check().unwrap_err().to_string();
    assert!(error.contains("idle_peer_connected_events: 1"), "{error}");

    let failed = handler();
    failed.on_error("the sync loop ended");
    let error = failed.idle_window(0).check().unwrap_err().to_string();
    assert!(error.contains("the sync loop ended"), "{error}");
}
