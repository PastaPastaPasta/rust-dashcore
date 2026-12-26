//! Our own addresses (Core's `mapLocalHost`, `net.cpp:180-340`) and the outbound peers' time
//! offsets (`node/timeoffsets.cpp`): connection-manager state the handshake and address paths
//! read (D14).

use std::collections::{BTreeMap, VecDeque};
use std::net::IpAddr;

use crate::conn::Peer;
use crate::netaddr::{NetAddr, Network, Service};
use crate::netcore::NetCore;

/// Core's `LOCAL_*` address scores.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(i32)]
pub enum LocalScore {
    /// `LOCAL_NONE`: unknown.
    None = 0,
    /// `LOCAL_IF`: an address a local interface listens on.
    If,
    /// `LOCAL_BIND`: an address bound explicitly.
    Bind,
    /// `LOCAL_MAPPED`: reported by PCP or NAT-PMP.
    Mapped,
    /// `LOCAL_MANUAL`: `-externalip`.
    Manual,
}

/// Core's `LocalServiceInfo`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LocalInfo {
    score: i32,
    port: u16,
}

/// Core's `mapLocalHost`.
#[derive(Debug, Default)]
pub(crate) struct LocalHost(BTreeMap<NetAddr, LocalInfo>);

/// Core's `TimeOffsets::MAX_SIZE`.
const MAX_TIME_OFFSETS: usize = 50;

/// The samples the median needs.
const MIN_TIME_OFFSETS: usize = 5;

/// Core's `TimeOffsets::WARN_THRESHOLD`, in seconds.
const TIME_OFFSET_WARN_THRESHOLD: u64 = 10 * 60;

const CLOCK_WARNING: &str = "Your computer's date and time appear to be more than 10 minutes out of sync with the network, this may lead to consensus failure. After you've confirmed your computer's clock, this message should no longer appear when you restart your node. Without a restart, it should stop showing automatically after you've connected to a sufficient number of new outbound peers, which may take some time. You can inspect the `timeoffset` field of the `getpeerinfo` and `getnetworkinfo` RPC methods to get more info.";

/// Core's `TimeOffsets`: the last offsets of the outbound peers' clocks from ours, in seconds.
// Core: v24.1.0-rc.3 src/node/timeoffsets.cpp
#[derive(Debug, Default)]
pub(crate) struct TimeOffsets(VecDeque<i64>);

impl TimeOffsets {
    fn add(&mut self, offset: i64) {
        if self.0.len() >= MAX_TIME_OFFSETS {
            self.0.pop_front();
        }
        self.0.push_back(offset);
        tracing::debug!(
            target: "net",
            "Added time offset {offset:+}s, total samples {}",
            self.0.len()
        );
    }

    fn median(&self) -> i64 {
        if self.0.len() < MIN_TIME_OFFSETS {
            return 0;
        }
        let mut sorted: Vec<_> = self.0.iter().copied().collect();
        sorted.sort_unstable();
        sorted[sorted.len() / 2]
    }

    fn out_of_sync(&self) -> bool {
        self.median().unsigned_abs() > TIME_OFFSET_WARN_THRESHOLD
    }
}

/// Core's `CNetAddr::GetReachabilityFrom`: how well a peer on `partner` reaches `ours`.
// Core: netaddress.cpp:709-790 GetExtNetwork, GetReachabilityFrom
fn reachability_from(ours: &NetAddr, partner: &NetAddr, allow_private_net: bool) -> i32 {
    const UNREACHABLE: i32 = 0;
    const DEFAULT: i32 = 1;
    const TEREDO: i32 = 2;
    const IPV6_WEAK: i32 = 3;
    const IPV4: i32 = 4;
    const IPV6_STRONG: i32 = 5;
    const PRIVATE: i32 = 6;

    /// `GetExtNetwork`: the network, or Teredo as its own.
    #[derive(PartialEq)]
    enum Ext {
        Net(Network),
        Teredo,
    }
    let ext = |a: &NetAddr| {
        if a.is_rfc4380() {
            Ext::Teredo
        } else {
            Ext::Net(a.network(allow_private_net))
        }
    };
    if !ours.is_routable(allow_private_net) || ours.is_internal() {
        return UNREACHABLE;
    }
    let tunnel = ours.is_rfc3964() || ours.is_rfc6052() || ours.is_rfc6145();
    let (our, their) = (ext(ours), ext(partner));
    use Network as N;
    match their {
        Ext::Net(N::Ipv4) => match our {
            Ext::Net(N::Ipv4) => IPV4,
            _ => DEFAULT,
        },
        Ext::Net(N::Ipv6) => match our {
            Ext::Teredo => TEREDO,
            Ext::Net(N::Ipv4) => IPV4,
            Ext::Net(N::Ipv6) if tunnel => IPV6_WEAK,
            Ext::Net(N::Ipv6) => IPV6_STRONG,
            _ => DEFAULT,
        },
        Ext::Net(N::Onion) => match our {
            Ext::Net(N::Ipv4) => IPV4,
            Ext::Net(N::Onion) => PRIVATE,
            _ => DEFAULT,
        },
        Ext::Net(N::I2p) => match our {
            Ext::Net(N::I2p) => PRIVATE,
            _ => DEFAULT,
        },
        Ext::Net(N::Cjdns) => match our {
            Ext::Net(N::Cjdns) => PRIVATE,
            _ => DEFAULT,
        },
        Ext::Teredo => match our {
            Ext::Teredo => TEREDO,
            Ext::Net(N::Ipv6) => IPV6_WEAK,
            Ext::Net(N::Ipv4) => IPV4,
            _ => DEFAULT,
        },
        Ext::Net(N::Unroutable | N::Internal) => match our {
            Ext::Teredo => TEREDO,
            Ext::Net(N::Ipv6) => IPV6_WEAK,
            Ext::Net(N::Ipv4) => IPV4,
            Ext::Net(N::Onion) => PRIVATE,
            _ => DEFAULT,
        },
    }
}

impl NetCore {
    /// Core's `MaybeFlipIPv6toCJDNS`: an IPv6 address in `fc00::/8` is CJDNS when CJDNS is
    /// reachable.
    // Core: netbase.cpp:833-840 MaybeFlipIPv6toCJDNS
    pub fn maybe_flip_ipv6_to_cjdns(&self, s: Service) -> Service {
        dash_netaddr::maybe_flip_ipv6_to_cjdns(s, self.is_reachable(Network::Cjdns))
    }

    /// Core's `AddLocal(addr, score)`: learns one of our addresses, or raises its score.
    // Core: net.cpp:284-310 AddLocal
    pub fn add_local(&self, addr: Service, score: LocalScore) -> bool {
        let cfg = self.config();
        let addr = self.maybe_flip_ipv6_to_cjdns(addr);
        if !addr.addr.is_routable(cfg.allow_private_net) && cfg.params.require_routable_external_ip
        {
            return false;
        }
        let score = score as i32;
        if !cfg.discover && score < LocalScore::Manual as i32 {
            return false;
        }
        if !self.is_reachable(addr.addr.network(cfg.allow_private_net)) {
            return false;
        }
        tracing::info!("AddLocal({addr},{score})");
        let mut local = self.local.lock();
        match local.0.get_mut(&addr.addr) {
            None => {
                local.0.insert(
                    addr.addr.clone(),
                    LocalInfo {
                        score,
                        port: addr.port,
                    },
                );
            }
            Some(info) if score >= info.score => {
                info.score = score + 1;
                info.port = addr.port;
            }
            Some(_) => {}
        }
        true
    }

    /// Core's `mapLocalHost`, in the map's order: each of our addresses with its port and
    /// score (`LocalServiceInfo`), as `getnetworkinfo` lists them.
    pub fn local_addresses(&self) -> Vec<(NetAddr, u16, i32)> {
        let local = self.local.lock();
        local.0.iter().map(|(addr, info)| (addr.clone(), info.port, info.score)).collect()
    }

    /// Core's `Discover`: with `-discover`, each of `interfaces` (the name and address of every
    /// interface that is up and not loopback, in `getifaddrs` order, which the host reads: SB0
    /// L5) becomes ours at `LOCAL_IF`, on our listen port. On Windows they are the addresses of the
    /// computer's name.
    // Core: net.cpp:3843-3887 Discover, :312-315 AddLocal(CNetAddr)
    pub fn discover(&self, interfaces: &[(String, IpAddr)]) {
        let cfg = self.config();
        if !cfg.discover {
            return;
        }
        for (name, ip) in interfaces {
            let addr = NetAddr::from_ip(*ip);
            if !self.add_local(Service::new(addr.clone(), cfg.listen_port), LocalScore::If) {
                continue;
            }
            if cfg!(windows) {
                tracing::info!("Discover: {name} - {addr}");
            } else if ip.is_ipv4() {
                tracing::info!("Discover: IPv4 {name}: {addr}");
            } else {
                tracing::info!("Discover: IPv6 {name}: {addr}");
            }
        }
    }

    /// Core's `RemoveLocal`.
    pub fn remove_local(&self, addr: &Service) {
        tracing::info!("RemoveLocal({addr})");
        self.local.lock().0.remove(&addr.addr);
    }

    /// Core's `SeenLocal`: a peer reported this address of ours; raises its score if known.
    // Core: net.cpp:325-334 SeenLocal
    pub fn seen_local(&self, addr: &Service) -> bool {
        match self.local.lock().0.get_mut(&addr.addr) {
            Some(info) => {
                info.score += 1;
                true
            }
            None => false,
        }
    }

    /// Core's `IsLocal(addr)`: whether the address (any port) is one of ours.
    pub fn is_local(&self, addr: &NetAddr) -> bool {
        self.local.lock().0.contains_key(addr)
    }

    /// Core's `GetLocal(peer)`: our best address for `peer`, by reachability then score, never
    /// crossing between a privacy network and another network.
    // Core: net.cpp:177-206 GetLocal
    fn get_local(&self, peer: &Peer) -> Option<Service> {
        let cfg = self.config();
        if !cfg.listen {
            return None;
        }
        let through = peer.network();
        let through_privacy = peer.inbound_onion() || peer.addr().service.addr.is_privacy_net();
        let mut best: Option<Service> = None;
        let (mut best_score, mut best_reach) = (-1, -1);
        for (addr, info) in &self.local.lock().0 {
            if addr.network(cfg.allow_private_net) != through
                && (addr.is_privacy_net() || through_privacy)
            {
                continue;
            }
            let reach = reachability_from(addr, &peer.addr().service.addr, cfg.allow_private_net);
            if reach > best_reach || (reach == best_reach && info.score > best_score) {
                best = Some(Service::new(addr.clone(), info.port));
                best_reach = reach;
                best_score = info.score;
            }
        }
        best
    }

    /// The active masternode's file-local `GetLocal(addr, paddrPeer)`: our best address toward
    /// `partner`, by reachability then score, skipping an onion or I2P address on either side
    /// unless both are on one network. `None` without `-listen`, or when every address is
    /// skipped.
    // Core: active/masternode.cpp:17-48 at v24.0.0
    pub fn local_toward(&self, partner: &NetAddr) -> Option<Service> {
        let cfg = self.config();
        if !cfg.listen {
            return None;
        }
        let their = partner.network(cfg.allow_private_net);
        let mut best: Option<Service> = None;
        let (mut best_score, mut best_reach) = (-1, -1);
        for (addr, info) in &self.local.lock().0 {
            if addr.network(cfg.allow_private_net) != their
                && (addr.is_privacy_net() || partner.is_privacy_net())
            {
                continue;
            }
            let reach = reachability_from(addr, partner, cfg.allow_private_net);
            if reach > best_reach || (reach == best_reach && info.score > best_score) {
                best = Some(Service::new(addr.clone(), info.port));
                best_reach = reach;
                best_score = info.score;
            }
        }
        best.filter(|_| best_score >= 0)
    }

    /// Core's `GetLocalAddress(peer)`: `NetCore::get_local`, else Core's default `CNetAddr()`
    /// (the IPv6 `::`) on our listen port.
    // Core: net.cpp:232-235 GetLocalAddress
    pub fn local_address(&self, peer: &Peer) -> Service {
        self.get_local(peer)
            .unwrap_or_else(|| Service::new(NetAddr::default(), self.config().listen_port))
    }

    /// Core's `IsPeerAddrLocalGood`: the peer's view of our address can teach us our external
    /// address.
    // Core: net.cpp:244-250 IsPeerAddrLocalGood
    pub fn is_peer_addr_local_good(&self, peer: &Peer) -> bool {
        let cfg = self.config();
        let Some(local) = peer.addr_local() else {
            return false;
        };
        cfg.discover
            && peer.addr().service.addr.is_routable(cfg.allow_private_net)
            && local.addr.is_routable(cfg.allow_private_net)
            && self.is_reachable(local.addr.network(cfg.allow_private_net))
    }

    /// Core's `GetLocalAddrForPeer`: the address to advertise to `peer`, sometimes the one the
    /// peer says it sees, or none when unroutable. Draws from a fresh context, as Core's
    /// function-local `FastRandomContext`.
    // Core: net.cpp:252-281 GetLocalAddrForPeer
    pub fn local_addr_for_peer(&self, peer: &Peer) -> Option<Service> {
        let cfg = self.config();
        let mut local = self.local_address(peer);
        if self.is_peer_addr_local_good(peer) {
            let score = self.local.lock().0.get(&local.addr).map_or(0, |i| i.score);
            let bits = if score > LocalScore::Manual as i32 {
                3
            } else {
                1
            };
            if !local.addr.is_routable(cfg.allow_private_net) || self.new_rng().randbits(bits) == 0
            {
                let seen = peer.addr_local().expect("checked by is_peer_addr_local_good");
                if peer.is_inbound() {
                    local = seen;
                } else {
                    local.addr = seen.addr;
                }
            }
        }
        if local.addr.is_routable(cfg.allow_private_net) {
            tracing::debug!(target: "net", "Advertising address {local} to peer={}", peer.id());
            Some(local)
        } else {
            None
        }
    }

    /// Core's `TimeOffsets::Add` and `WarnIfOutOfSync`, for an outbound peer's offset.
    // Core: v24.1.0-rc.3 src/net_processing.cpp:4390-4395
    pub fn add_time_offset(&self, offset: i64) {
        self.time_offsets.lock().add(offset);
        if let Some(warning) = self.clock_warning() {
            tracing::warn!("{warning}");
        }
    }

    /// Core's `TimeOffsets::Median`: 0 until five samples.
    pub fn time_offset(&self) -> i64 {
        self.time_offsets.lock().median()
    }

    /// Core's `g_timeoffset_warning`: set while the median is more than ten minutes off.
    pub fn clock_warning(&self) -> Option<&'static str> {
        self.time_offsets.lock().out_of_sync().then_some(CLOCK_WARNING)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(n: u8) -> NetAddr {
        NetAddr::ipv4([1, 2, 3, n])
    }

    fn time_offsets(samples: impl IntoIterator<Item = i64>) -> TimeOffsets {
        let mut offsets = TimeOffsets::default();
        samples.into_iter().for_each(|offset| offsets.add(offset));
        offsets
    }

    // Core: v24.1.0-rc.3 src/test/timeoffsets_tests.cpp:25-49
    #[test]
    fn timeoffsets() {
        let mut offsets = time_offsets([]);
        assert_eq!(offsets.median(), 0);
        for (n, offset, median) in [
            (1, 0, 0),
            (1, -1, 0),
            (1, -2, 0),
            (1, -3, 0),
            (1, -4, -2),
            (4, 5, 0),
            (41, 10, 10),
            (25, 15, 15),
        ] {
            (0..n).for_each(|_| offsets.add(offset));
            assert_eq!(offsets.median(), median, "{n} of {offset}");
        }
        assert_eq!(offsets.0.len(), MAX_TIME_OFFSETS);
    }

    // Core: v24.1.0-rc.3 src/test/timeoffsets_tests.cpp:59-66
    #[test]
    fn timeoffsets_warning() {
        let minutes = |m: &[i64]| time_offsets(m.iter().map(|m| m * 60)).out_of_sync();
        assert!(minutes(&[-60, -40, -30, 0, 10]));
        assert!(minutes(&[11; 5]));
        assert!(!minutes(&[60; 4]));
        assert!(!minutes(&[3; 100]));
        assert!(!time_offsets([600; 5]).out_of_sync());
        assert!(time_offsets([-601; 5]).out_of_sync());
        assert!(time_offsets([i64::MIN; 5]).out_of_sync());
    }

    #[test]
    fn reachability() {
        let v4 = ip(1);
        let v6 = NetAddr::from_ip("2001:db9::1".parse().unwrap());
        assert_eq!(reachability_from(&v4, &v4, false), 4);
        assert_eq!(reachability_from(&v6, &v6, false), 5);
        assert_eq!(reachability_from(&v6, &v4, false), 1);
        assert_eq!(reachability_from(&NetAddr::ipv4([10, 0, 0, 1]), &v4, false), 0);
    }
}
