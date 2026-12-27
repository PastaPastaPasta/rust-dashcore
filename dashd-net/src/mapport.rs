//! Core's `mapport.cpp` (P8e): with `-natpmp`, the `mapport` task asks the home router to
//! forward our listen port, by PCP or else NAT-PMP, and to open it for our IPv6 addresses. It
//! renews the mappings while the node runs; they end by themselves after it stops.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use dash_p2p::local::LocalScore;
use dash_p2p::{NetAddr, NetCore, Network};
use tokio::sync::watch;
use tokio::task::JoinHandle;

mod pcp;

use pcp::{Mapping, MappingError, Nonce};

/// The lifetime a mapping is asked for, in seconds: twice Core's
/// `PORT_MAPPING_REANNOUNCE_PERIOD`.
const LIFETIME: u32 = 2 * 20 * 60;
/// The wait after a failed attempt.
const RETRY_PERIOD: Duration = Duration::from_secs(5 * 60);

/// What `StartMapPort` enables, and what it reads from the host.
pub struct MapPortOptions {
    /// `-natpmp`.
    pub natpmp: bool,
    /// Core's `QueryDefaultGateway` for IPv4 or IPv6, read for each attempt.
    pub gateway: Arc<dyn Fn(Network) -> Option<NetAddr> + Send + Sync>,
    /// Core's `GetLocalAddresses`, read for each attempt.
    pub local_addresses: Arc<dyn Fn() -> Vec<NetAddr> + Send + Sync>,
}

/// The running port mapping: Core's `mapport` thread.
pub struct MapPort {
    interrupt: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl MapPort {
    /// Core's `StartMapPort`: `None` when it is not enabled.
    // Core: v24.1.0-rc.3 mapport.cpp:149-155 StartThreadMapPort, :185-189 StartMapPort
    pub fn start(
        rt: &tokio::runtime::Handle,
        core: Arc<NetCore>,
        opts: MapPortOptions,
    ) -> Option<Self> {
        if !opts.natpmp {
            return None;
        }
        let (interrupt, mut rx) = watch::channel(false);
        let task = rt.spawn(async move {
            tracing::info!("mapport thread start");
            tokio::select! {
                biased;
                _ = rx.wait_for(|i| *i) => {}
                () = run(&core, &opts, pcp::SERVER_PORT) => {}
            }
            tracing::info!("mapport thread exit");
        });
        Some(Self {
            interrupt,
            task,
        })
    }

    /// Core's `InterruptMapPort`.
    // Core: v24.1.0-rc.3 mapport.cpp:191-197
    pub fn interrupt(&self) {
        self.interrupt.send_replace(true);
    }

    /// Core's `StopMapPort`. A request under way is given up, for which Core waits.
    // Core: v24.1.0-rc.3 mapport.cpp:199-205
    pub async fn stop(self) {
        self.interrupt();
        let _ = self.task.await;
    }
}

// Core: v24.1.0-rc.3 mapport.cpp:126-147 ThreadMapPort
async fn run(core: &NetCore, opts: &MapPortOptions, server_port: u16) {
    loop {
        // One nonce for all mappings, which the RFC allows, and for their renewals.
        let mut nonce = Nonce::default();
        core.rand().rand_bytes(&mut nonce, false);
        while let Some(renew_after) = map(core, opts, server_port, &nonce).await {
            tokio::time::sleep(renew_after).await;
        }
        tokio::time::sleep(RETRY_PERIOD).await;
    }
}

/// One round of Core's `ProcessPCP`: maps the listen port on the IPv4 gateway and for each
/// public IPv6 address of the host. Returns when to renew, or `None` when nothing was mapped.
// Core: v24.1.0-rc.3 mapport.cpp:35-124 ProcessPCP
async fn map(
    core: &NetCore,
    opts: &MapPortOptions,
    server_port: u16,
    nonce: &Nonce,
) -> Option<Duration> {
    let cfg = core.config();
    let port = cfg.listen_port;
    let mut lifetime = LIFETIME;
    let (mut mapped, mut no_resources) = (false, false);
    let mut handle = |result: Result<Mapping, MappingError>| match result {
        Ok(mapping) => {
            tracing::info!(target: "net", "portmap: Added mapping {mapping}");
            lifetime = lifetime.min(mapping.lifetime);
            core.add_local(mapping.external, LocalScore::Mapped);
            mapped = true;
        }
        Err(e) => no_resources |= e == MappingError::NoResources,
    };

    match (opts.gateway)(Network::Ipv4) {
        None => {
            tracing::debug!(target: "net", "portmap: Could not determine IPv4 default gateway");
        }
        Some(gateway) => {
            tracing::debug!(target: "net", "portmap: gateway [IPv4]: {gateway}");
            let any = NetAddr::from_ip(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
            let mut result =
                pcp::request_port_map(nonce, &gateway, server_port, &any, port, LIFETIME).await;
            if matches!(result, Err(MappingError::UnsupportedVersion)) {
                tracing::debug!(target: "net", "portmap: Got unsupported PCP version response, falling back to NAT-PMP");
                result = pcp::natpmp_request_port_map(&gateway, server_port, port, LIFETIME).await;
            }
            handle(result);
        }
    }

    match (opts.gateway)(Network::Ipv6) {
        None => {
            tracing::debug!(target: "net", "portmap: Could not determine IPv6 default gateway");
        }
        Some(gateway) => {
            tracing::debug!(target: "net", "portmap: gateway [IPv6]: {gateway}");
            for addr in (opts.local_addresses)() {
                if addr.is_routable(cfg.allow_private_net) && addr.is_ipv6() {
                    let result =
                        pcp::request_port_map(nonce, &gateway, server_port, &addr, port, LIFETIME);
                    handle(result.await);
                }
            }
        }
    }

    if no_resources {
        tracing::warn!(target: "net", "portmap: At least one mapping failed because of a NO_RESOURCES error. This usually indicates that the port is already used on the router. If this is the only instance of bitcoin running on the network, this will resolve itself automatically. Otherwise, you might want to choose a different P2P port to prevent this conflict.");
    }
    if lifetime < 30 {
        tracing::warn!(target: "net", "portmap: Got impossibly short mapping lifetime of {lifetime} seconds");
        return None;
    }
    mapped.then(|| {
        // RFC 6887 11.2.1: a renewal goes out between 1/2 and 5/8 of the lifetime.
        let (min, max) = (lifetime / 2, lifetime * 5 / 8);
        let after = u64::from(min) * 1000 + core.new_rng().randrange(u64::from(max - min) * 1000);
        Duration::from_millis(after)
    })
}

#[cfg(test)]
#[path = "mapport/map_tests.rs"]
mod tests;
