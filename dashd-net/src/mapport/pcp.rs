//! Core's `common/pcp.cpp`: one port mapping by the Port Control Protocol (RFC 6887), and by
//! NAT-PMP (RFC 6886) for a gateway that does not know it.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use dash_p2p::sock::network_error_string;
use dash_p2p::{NetAddr, Service};
use tokio::net::UdpSocket;
use tokio::time::{Instant, timeout_at};

/// The port that gateways take PCP and NAT-PMP requests on.
pub(super) const SERVER_PORT: u16 = 5351;
/// How often a request is sent, and how long each answer is waited for.
const TRIES: u32 = 3;
const TIMEOUT_PER_TRY: Duration = Duration::from_secs(1);

const NATPMP_VERSION: u8 = 0;
const PCP_VERSION: u8 = 2;
/// The bit that marks an answer to an opcode.
const RESPONSE: u8 = 0x80;
const NATPMP_GET_EXTERNAL: u8 = 0;
const NATPMP_MAP_TCP: u8 = 2;
const PCP_MAP: u8 = 1;
const PROTOCOL_TCP: u8 = 6;

/// The length of a NAT-PMP answer without a value, as to an unknown version.
const NATPMP_HEADER_LEN: usize = 8;
const NATPMP_EXTERNAL_LEN: usize = 12;
const NATPMP_MAP_LEN: usize = 16;
/// A PCP request or answer: its header, then the MAP opcode's data.
const PCP_HEADER_LEN: usize = 24;
const PCP_MAP_LEN: usize = PCP_HEADER_LEN + 36;
/// The largest PCP packet.
const PCP_MAX_LEN: usize = 1100;

const UNSUPPORTED_VERSION: u8 = 1;
const NATPMP_NO_RESOURCES: u16 = 4;
const PCP_NO_RESOURCES: u8 = 8;

/// Core's `NATPMP_RESULT_STR`, by result code.
const NATPMP_RESULTS: [&str; 6] = [
    "SUCCESS",
    "UNSUPP_VERSION",
    "NOT_AUTHORIZED",
    "NETWORK_FAILURE",
    "NO_RESOURCES",
    "UNSUPP_OPCODE",
];
/// Core's `PCP_RESULT_STR`, by result code.
const PCP_RESULTS: [&str; 14] = [
    "SUCCESS",
    "UNSUPP_VERSION",
    "NOT_AUTHORIZED",
    "MALFORMED_REQUEST",
    "UNSUPP_OPCODE",
    "UNSUPP_OPTION",
    "MALFORMED_OPTION",
    "NETWORK_FAILURE",
    "NO_RESOURCES",
    "UNSUPP_PROTOCOL",
    "USER_EX_QUOTA",
    "CANNOT_PROVIDE_EXTERNAL",
    "ADDRESS_MISMATCH",
    "EXCESSIVE_REMOTE_PEER",
];

/// Identifies a mapping of ours in requests and answers.
pub(super) type Nonce = [u8; 12];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MappingError {
    Network,
    Protocol,
    UnsupportedVersion,
    /// Usually: the port is mapped for another host.
    NoResources,
}

/// A mapping the gateway made; `lifetime` is in seconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Mapping {
    version: u8,
    internal: Service,
    pub(super) external: Service,
    pub(super) lifetime: u32,
}

// Core: v24.1.0-rc.3 common/pcp.cpp:515-524 MappingResult::ToString
impl fmt::Display for Mapping {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let protocol = if self.version == NATPMP_VERSION {
            "natpmp"
        } else {
            "pcp"
        };
        write!(f, "{protocol}:{} -> {} (for {}s)", self.external, self.internal, self.lifetime)
    }
}

fn result_string(names: &[&str], code: u16) -> String {
    format!("{} (code {code})", names.get(usize::from(code)).unwrap_or(&"(unknown)"))
}

/// The bytes at `at`; answers have their length checked first.
fn bytes<const N: usize>(buf: &[u8], at: usize) -> [u8; N] {
    let mut out = [0; N];
    out.copy_from_slice(&buf[at..at + N]);
    out
}

/// An address as 16 bytes, an IPv4 one mapped into IPv6.
// Core: v24.1.0-rc.3 common/pcp.cpp:182-201 PCPWrapAddress
fn wrap(ip: IpAddr) -> [u8; 16] {
    match ip {
        IpAddr::V4(ip) => ip.to_ipv6_mapped(),
        IpAddr::V6(ip) => ip,
    }
    .octets()
}

/// A UDP socket from `bind` to the gateway, and the address it sends from.
async fn connect(
    protocol: &str,
    bind: SocketAddr,
    gateway: SocketAddr,
) -> Result<(UdpSocket, SocketAddr), MappingError> {
    let warn = |what: &str, e: &std::io::Error| {
        tracing::warn!(target: "net", "{protocol}: {what}: {}", network_error_string(e));
        MappingError::Network
    };
    let sock = UdpSocket::bind(bind).await.map_err(|e| warn("Could not bind to address", &e))?;
    sock.connect(gateway).await.map_err(|e| warn("Could not connect to gateway", &e))?;
    let from = sock.local_addr().map_err(|e| warn("Could not get sock name", &e))?;
    Ok((sock, from))
}

/// Sends `request` up to [`TRIES`] times and returns the first answer that `check` takes.
// Core: v24.1.0-rc.3 common/pcp.cpp:219-284 PCPSendRecv
async fn send_recv(
    sock: &UdpSocket,
    protocol: &str,
    request: &[u8],
    check: impl Fn(&[u8]) -> Result<(), &'static str>,
) -> Result<Vec<u8>, MappingError> {
    let warn = |what: &str, e: &std::io::Error| {
        tracing::warn!(target: "net", "{protocol}: {what}: {}", network_error_string(e));
        MappingError::Network
    };
    let mut buf = [0; PCP_MAX_LEN];
    for attempt in 0..TRIES {
        if attempt > 0 {
            tracing::debug!(target: "net", "{protocol}: Retrying ({attempt})");
        }
        sock.send(request).await.map_err(|e| warn("Could not send request", &e))?;
        let deadline = Instant::now() + TIMEOUT_PER_TRY;
        while Instant::now() < deadline {
            let Ok(received) = timeout_at(deadline, sock.recv(&mut buf)).await else {
                tracing::debug!(target: "net", "{protocol}: Timeout");
                break;
            };
            let n = received.map_err(|e| warn("Could not receive response", &e))?;
            let response = &buf[..n];
            tracing::debug!(target: "net", "{protocol}: Received response of {n} bytes: {}", Hex(response));
            match check(response) {
                Ok(()) => return Ok(response.to_vec()),
                Err(why) => tracing::warn!(target: "net", "{protocol}: {why}"),
            }
        }
    }
    tracing::debug!(target: "net", "{protocol}: Giving up after {TRIES} tries");
    Err(MappingError::Network)
}

struct Hex<'a>(&'a [u8]);

impl fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

/// Core's `NATPMPRequestPortMap`: the gateway's external address, then a mapping of `port`.
// Core: v24.1.0-rc.3 common/pcp.cpp:288-405
pub(super) async fn natpmp_request_port_map(
    gateway: &NetAddr,
    server_port: u16,
    port: u16,
    lifetime: u32,
) -> Result<Mapping, MappingError> {
    tracing::debug!(target: "net", "natpmp: Requesting port mapping port {port} from gateway {gateway}");
    let to = Service::new(gateway.clone(), server_port).to_socket_addr();
    let to = to.filter(SocketAddr::is_ipv4).ok_or(MappingError::Network)?;
    let (sock, internal) = connect("natpmp", (Ipv4Addr::UNSPECIFIED, 0).into(), to).await?;

    let request = [NATPMP_VERSION, NATPMP_GET_EXTERNAL];
    let response = send_recv(&sock, "natpmp", &request, |response| {
        if response.len() < NATPMP_EXTERNAL_LEN {
            return Err("Response too small");
        }
        if response[..2] != [NATPMP_VERSION, RESPONSE | NATPMP_GET_EXTERNAL] {
            return Err("Response to wrong command");
        }
        Ok(())
    })
    .await?;
    let result = u16::from_be_bytes(bytes(&response, 2));
    if result != 0 {
        let result = natpmp_result_string(result);
        tracing::warn!(target: "net", "natpmp: Getting external address failed with result {result}");
        return Err(MappingError::Protocol);
    }
    let external = NetAddr::ipv4(bytes(&response, 8));

    let mut request = vec![NATPMP_VERSION, NATPMP_MAP_TCP, 0, 0];
    request.extend(port.to_be_bytes());
    request.extend(port.to_be_bytes());
    request.extend(lifetime.to_be_bytes());
    let response = send_recv(&sock, "natpmp", &request, |response| {
        if response.len() < NATPMP_MAP_LEN {
            return Err("Response too small");
        }
        if response[..2] != [NATPMP_VERSION, RESPONSE | NATPMP_MAP_TCP] {
            return Err("Response to wrong command");
        }
        if response[8..10] != port.to_be_bytes() {
            return Err("Response port doesn't match request");
        }
        Ok(())
    })
    .await?;
    let result = u16::from_be_bytes(bytes(&response, 2));
    if result != 0 {
        tracing::warn!(target: "net", "natpmp: Port mapping failed with result {}", natpmp_result_string(result));
        return Err(if result == NATPMP_NO_RESOURCES {
            MappingError::NoResources
        } else {
            MappingError::Protocol
        });
    }
    Ok(Mapping {
        version: NATPMP_VERSION,
        internal: Service::new(NetAddr::from_ip(internal.ip()), port),
        external: Service::new(external, u16::from_be_bytes(bytes(&response, 10))),
        lifetime: u32::from_be_bytes(bytes(&response, 12)),
    })
}

/// Core's `NATPMPResultString`, whose argument is a `uint8_t`: only the low byte is named.
fn natpmp_result_string(code: u16) -> String {
    result_string(&NATPMP_RESULTS, code & 0xff)
}

/// Core's `PCPRequestPortMap`: a mapping of `port` on `bind`, which is any address for IPv4 and
/// the address to open for IPv6.
// Core: v24.1.0-rc.3 common/pcp.cpp:407-513
pub(super) async fn request_port_map(
    nonce: &Nonce,
    gateway: &NetAddr,
    server_port: u16,
    bind: &NetAddr,
    port: u16,
    lifetime: u32,
) -> Result<Mapping, MappingError> {
    tracing::debug!(target: "net", "pcp: Requesting port mapping for addr {bind} port {port} from gateway {gateway}");
    let to = Service::new(gateway.clone(), server_port).to_socket_addr();
    let from = Service::new(bind.clone(), 0).to_socket_addr();
    let (Some(to), Some(from)) = (to, from) else {
        return Err(MappingError::Network);
    };
    if to.is_ipv4() != from.is_ipv4() {
        return Err(MappingError::Network);
    }
    let (sock, internal) = connect("pcp", from, to).await?;
    let internal_addr = Service::from_socket_addr(internal).addr;
    tracing::debug!(target: "net", "pcp: Internal address after connect: {internal_addr}");

    let mut request = vec![PCP_VERSION, PCP_MAP, 0, 0];
    request.extend(lifetime.to_be_bytes());
    request.extend(wrap(internal.ip()));
    request.extend(nonce);
    request.extend([PROTOCOL_TCP, 0, 0, 0]);
    request.extend(port.to_be_bytes());
    // The external port and address asked for.
    request.extend(port.to_be_bytes());
    request.extend(wrap(from.ip()));
    debug_assert_eq!(request.len(), PCP_MAP_LEN);

    let response = send_recv(&sock, "pcp", &request, |response| {
        if is_unsupported_version(response) {
            return Ok(());
        }
        if response.len() < PCP_MAP_LEN {
            return Err("Response too small");
        }
        if response[..2] != [PCP_VERSION, RESPONSE | PCP_MAP] {
            return Err("Response to wrong command");
        }
        let map = &response[PCP_HEADER_LEN..];
        if map[..12] != *nonce {
            return Err("Mapping nonce mismatch");
        }
        if map[12] != PROTOCOL_TCP || map[16..18] != port.to_be_bytes() {
            return Err("Response protocol or port doesn't match request");
        }
        Ok(())
    })
    .await?;
    if is_unsupported_version(&response) {
        return Err(MappingError::UnsupportedVersion);
    }
    let result = response[3];
    if result != 0 {
        let name = result_string(&PCP_RESULTS, result.into());
        tracing::warn!(target: "net", "pcp: Mapping failed with result {name}");
        return Err(if result == PCP_NO_RESOURCES {
            MappingError::NoResources
        } else {
            MappingError::Protocol
        });
    }
    let map = &response[PCP_HEADER_LEN..];
    let external = NetAddr::from_ip(Ipv6Addr::from(bytes::<16>(map, 20)).into());
    Ok(Mapping {
        version: PCP_VERSION,
        internal: Service::new(internal_addr, port),
        external: Service::new(external, u16::from_be_bytes(bytes(map, 18))),
        lifetime: u32::from_be_bytes(bytes(&response, 4)),
    })
}

/// A NAT-PMP gateway's answer to a PCP request (RFC 6887, appendix A).
fn is_unsupported_version(response: &[u8]) -> bool {
    response.len() == NATPMP_HEADER_LEN
        && response[0] == NATPMP_VERSION
        && response[3] == UNSUPPORTED_VERSION
}

#[cfg(test)]
#[path = "pcp_tests.rs"]
pub(super) mod tests;
