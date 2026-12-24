//! Runs the suite against the nodes that the environment (or `.env`) names; see `.env.example`.

use dashcore_rpc::Auth;
use tracing::trace;
use tracing_subscriber::EnvFilter;

const DEFAULT_WALLET_NODE_RPC_URL: &str = "http://127.0.0.1:20002";
const DEFAULT_EVO_NODE_RPC_URL: &str = "http://127.0.0.1:20302";

fn get_rpc_urls() -> (Option<String>, Option<String>) {
    let wallet_node_url = std::env::var("WALLET_NODE_RPC_URL").ok().filter(|s| !s.is_empty());

    let evo_node_rpc_url = std::env::var("EVO_NODE_RPC_URL").ok().filter(|s| !s.is_empty());

    (wallet_node_url, evo_node_rpc_url)
}

fn get_auth() -> (Auth, Auth) {
    let wallet_node_auth = std::env::var("WALLET_NODE_RPC_COOKIE")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|cookie| Auth::CookieFile(cookie.into()))
        .unwrap_or_else(|| {
            std::env::var("WALLET_NODE_RPC_USER")
                .ok()
                .filter(|s| !s.is_empty())
                .map(|user| {
                    Auth::UserPass(user, std::env::var("WALLET_NODE_RPC_PASS").unwrap_or_default())
                })
                .unwrap_or(Auth::None)
        });

    let evo_node_auth = std::env::var("EVO_NODE_RPC_COOKIE")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|cookie| Auth::CookieFile(cookie.into()))
        .unwrap_or_else(|| {
            std::env::var("EVO_NODE_RPC_USER")
                .ok()
                .filter(|s| !s.is_empty())
                .map(|user| {
                    Auth::UserPass(user, std::env::var("EVO_NODE_RPC_PASS").unwrap_or_default())
                })
                .unwrap_or(Auth::None)
        });

    (wallet_node_auth, evo_node_auth)
}

fn main() {
    let filter = EnvFilter::new("jsonrpc=trace,dashcore_rpc=trace,integration_test=trace");
    tracing_subscriber::fmt().with_env_filter(filter).with_target(true).init();
    dotenvy::dotenv().ok();

    let (wallet_node_auth, evo_node_auth) = get_auth();
    let (wallet_node_rpc_url, evo_node_rpc_url) = get_rpc_urls();

    let wallet_node_rpc_url =
        wallet_node_rpc_url.unwrap_or(DEFAULT_WALLET_NODE_RPC_URL.to_string());
    let evo_node_rpc_url = evo_node_rpc_url.unwrap_or(DEFAULT_EVO_NODE_RPC_URL.to_string());

    let wallet_node_auth_type = match &wallet_node_auth {
        Auth::UserPass(_, _) => "UserPass",
        Auth::CookieFile(_) => "CookieFile",
        Auth::None => "None",
    };

    let evo_node_auth_type = match &evo_node_auth {
        Auth::UserPass(_, _) => "UserPass",
        Auth::CookieFile(_) => "CookieFile",
        Auth::None => "None",
    };

    trace!(target: "integration_test", "Wallet node RPC URL: {}", &wallet_node_rpc_url);
    trace!(target: "integration_test", "Wallet node Auth: {:?}", wallet_node_auth_type);
    trace!(target: "integration_test", "Evo node RPC URL: {}", &evo_node_rpc_url);
    trace!(target: "integration_test", "Evo node RPC Auth: {:?}", evo_node_auth_type);

    integration_test::run_wallet_node(&wallet_node_rpc_url, wallet_node_auth);
    integration_test::run_evo_node(&evo_node_rpc_url, evo_node_auth);
}
