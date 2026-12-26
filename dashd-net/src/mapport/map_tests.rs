use std::sync::atomic::{AtomicU32, Ordering};

use dash_p2p::store::NoStore;
use dash_p2p::{NetConfig, NetEvents, PeerHandle, Service, ServiceFlags};
use dash_params::{ChainParamsBuilder, Network as CoreNetwork, Release};
use dashd_p2p::fingerprint::{IdentityOptions, local_services};
use tokio::time::Instant;

use super::pcp::tests::{Gateway, UNKNOWN_VERSION, natpmp_answer, pcp_answer};
use super::*;

const PORT: u16 = 9999;

struct Quiet;
impl NetEvents for Quiet {
    fn wake(&self) {}
    fn initialize(&self, _: &NetCore, _: &PeerHandle, _: ServiceFlags) {}
    fn finalize(&self, _: &NetCore, _: &PeerHandle) {}
}

fn core(discover: bool) -> Arc<NetCore> {
    let params = ChainParamsBuilder::new(CoreNetwork::Regtest, Release::V24_0).build().unwrap();
    let services = local_services(&IdentityOptions::new());
    let mut cfg = NetConfig::new(Arc::new(params), services);
    cfg.listen_port = PORT;
    cfg.discover = discover;
    cfg.connect = Some(Vec::new());
    NetCore::new(
        cfg,
        tokio::runtime::Handle::current(),
        Arc::new(NoStore),
        Arc::new(crate::SystemResolver::default()),
        Arc::new(dash_clock::SystemClock),
        Arc::new(Quiet),
    )
    .unwrap()
}

fn options(ipv4: bool) -> MapPortOptions {
    MapPortOptions {
        natpmp: true,
        gateway: Arc::new(move |net| {
            (ipv4 && net == Network::Ipv4).then(|| NetAddr::ipv4([127, 0, 0, 1]))
        }),
        local_addresses: Arc::new(Vec::new),
    }
}

fn mapped(core: &NetCore) -> Vec<(NetAddr, u16)> {
    core.local_addresses().into_iter().map(|(addr, port, _)| (addr, port)).collect()
}

#[tokio::test(start_paused = true)]
async fn a_mapping_becomes_a_local_address_and_is_renewed() {
    let gateway = Gateway::start(|r| vec![pcp_answer(r, 0, 40000, 1200)]).await;
    let core = core(true);
    for _ in 0..50 {
        let after = map(&core, &options(true), gateway.port, &[7; 12]).await.unwrap();
        // Half to five eighths of the lifetime granted.
        assert!((600_000..750_000).contains(&after.as_millis()), "{after:?}");
    }
    assert_eq!(mapped(&core), [(NetAddr::ipv4([1, 2, 3, 4]), 40000)]);
}

#[tokio::test(start_paused = true)]
async fn natpmp_is_used_only_where_pcp_is_unknown() {
    let gateway = Gateway::start(|r| {
        vec![match r[0] {
            0 => natpmp_answer(r, 0, 40001, 2400),
            _ => UNKNOWN_VERSION.to_vec(),
        }]
    })
    .await;
    let core = core(true);
    assert!(map(&core, &options(true), gateway.port, &[7; 12]).await.is_some());
    assert_eq!(gateway.requests.lock().iter().map(|r| r[0]).collect::<Vec<_>>(), [2, 0, 0]);
    assert_eq!(mapped(&core), [(NetAddr::ipv4([1, 2, 3, 4]), 40001)]);

    let refusing = Gateway::start(|r| vec![pcp_answer(r, 2, 0, 0)]).await;
    assert_eq!(map(&core, &options(true), refusing.port, &[7; 12]).await, None);
    assert_eq!(refusing.requests.lock().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn no_gateway_a_short_lifetime_and_no_discovery() {
    let gateway = Gateway::start(|r| vec![pcp_answer(r, 0, PORT, 29)]).await;
    let quiet = core(false);
    assert_eq!(map(&quiet, &options(false), gateway.port, &[7; 12]).await, None);
    assert_eq!(gateway.requests.lock().len(), 0);
    assert_eq!(
        map(&quiet, &options(true), gateway.port, &[7; 12]).await,
        None,
        "29 s is too short"
    );
    assert_eq!(gateway.requests.lock().len(), 1);
    assert_eq!(mapped(&quiet), [], "-discover=0");
}

/// A mapping is renewed with the same nonce until a renewal fails; the next attempt, five
/// minutes later, has a new one.
#[tokio::test(start_paused = true)]
async fn renewals_keep_the_nonce_and_failures_wait() {
    let asked = AtomicU32::new(0);
    let gateway = Gateway::start(move |r| {
        let refused = asked.fetch_add(1, Ordering::SeqCst) == 2;
        vec![pcp_answer(
            r,
            if refused {
                2
            } else {
                0
            },
            PORT,
            2400,
        )]
    })
    .await;
    let (core, opts) = (core(true), options(true));
    let start = Instant::now();
    let four = async {
        while gateway.requests.lock().len() < 4 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    tokio::select! {
        () = run(&core, &opts, gateway.port) => {}
        () = four => {}
    }
    let nonces: Vec<_> = gateway.requests.lock().iter().map(|r| r[24..36].to_vec()).collect();
    assert_eq!(nonces[0], nonces[1]);
    assert_eq!(nonces[1], nonces[2]);
    assert_ne!(nonces[2], nonces[3]);
    // Two renewals of 1,200 to 1,500 s, then the wait after a failure.
    assert!((2700..=3302).contains(&start.elapsed().as_secs()), "{:?}", start.elapsed());
}

#[tokio::test(start_paused = true)]
async fn stopping_does_not_wait_for_the_gateway() {
    let rt = tokio::runtime::Handle::current();
    let off = MapPortOptions {
        natpmp: false,
        ..options(false)
    };
    assert!(MapPort::start(&rt, core(true), off).is_none());
    let map_port = MapPort::start(&rt, core(true), options(false)).unwrap();
    let start = Instant::now();
    map_port.stop().await;
    assert_eq!(start.elapsed(), Duration::ZERO);
}

#[tokio::test]
async fn service_addresses_print_as_cores() {
    let gateway = NetAddr::from_ip("fe80::1".parse().unwrap()).with_scope_id(3);
    assert_eq!(gateway.to_string(), "fe80::1%3");
    let to = Service::new(gateway, 5351).to_socket_addr().unwrap();
    assert_eq!(to.to_string(), "[fe80::1%3]:5351");
}
