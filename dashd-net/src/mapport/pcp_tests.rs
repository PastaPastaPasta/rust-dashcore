use std::sync::Arc;

use parking_lot::Mutex;

use super::*;

const PORT: u16 = 9999;
const NONCE: Nonce = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
const LOOPBACK: [u8; 4] = [127, 0, 0, 1];

/// A mock gateway on loopback: its port, and each request it got.
pub(in crate::mapport) struct Gateway {
    pub(in crate::mapport) port: u16,
    pub(in crate::mapport) requests: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Gateway {
    /// One that answers each request with the packets `script` gives.
    pub(in crate::mapport) async fn start(
        mut script: impl FnMut(&[u8]) -> Vec<Vec<u8>> + Send + 'static,
    ) -> Self {
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = sock.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        tokio::spawn(async move {
            let mut buf = [0; PCP_MAX_LEN];
            loop {
                let (n, from) = sock.recv_from(&mut buf).await.unwrap();
                seen.lock().push(buf[..n].to_vec());
                for reply in script(&buf[..n]) {
                    sock.send_to(&reply, from).await.unwrap();
                }
            }
        });
        Self {
            port,
            requests,
        }
    }

    async fn pcp(&self) -> Result<Mapping, MappingError> {
        let (gateway, any) = (NetAddr::ipv4(LOOPBACK), NetAddr::ipv4([0; 4]));
        request_port_map(&NONCE, &gateway, self.port, &any, PORT, 2400).await
    }

    async fn natpmp(&self) -> Result<Mapping, MappingError> {
        natpmp_request_port_map(&NetAddr::ipv4(LOOPBACK), self.port, PORT, 2400).await
    }
}

/// The answer to the PCP request `request`: 1.2.3.4 and `external_port` for `lifetime`.
pub(in crate::mapport) fn pcp_answer(
    request: &[u8],
    result: u8,
    external_port: u16,
    lifetime: u32,
) -> Vec<u8> {
    let mut out = request.to_vec();
    out[1] |= RESPONSE;
    out[3] = result;
    out[4..8].copy_from_slice(&lifetime.to_be_bytes());
    out[8..24].fill(0);
    out[42..44].copy_from_slice(&external_port.to_be_bytes());
    out[44..].copy_from_slice(&wrap(IpAddr::from([1, 2, 3, 4])));
    out
}

/// The answer to the NAT-PMP request `request`.
pub(in crate::mapport) fn natpmp_answer(
    request: &[u8],
    result: u8,
    external_port: u16,
    lifetime: u32,
) -> Vec<u8> {
    let mut out = vec![0, RESPONSE | request[1], 0, result, 0, 0, 0, 9];
    if request[1] == NATPMP_GET_EXTERNAL {
        out.extend([1, 2, 3, 4]);
    } else {
        out.extend(&request[4..6]);
        out.extend(external_port.to_be_bytes());
        out.extend(lifetime.to_be_bytes());
    }
    out
}

/// A NAT-PMP gateway's answer to a PCP request.
pub(in crate::mapport) const UNKNOWN_VERSION: [u8; 8] = [0, 0x81, 0, 1, 0, 0, 0, 9];

fn service(ip: [u8; 4], port: u16) -> Service {
    Service::new(NetAddr::ipv4(ip), port)
}

#[tokio::test(start_paused = true)]
async fn pcp_maps_the_port() {
    let gateway = Gateway::start(|r| vec![pcp_answer(r, 0, 40000, 1200)]).await;
    let mapping = gateway.pcp().await.unwrap();
    assert_eq!(mapping.external, service([1, 2, 3, 4], 40000));
    assert_eq!(mapping.to_string(), "pcp:1.2.3.4:40000 -> 127.0.0.1:9999 (for 1200s)");

    let mut want = vec![2, 1, 0, 0, 0, 0, 0x09, 0x60];
    // Our address toward the gateway.
    want.extend([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 127, 0, 0, 1]);
    want.extend(NONCE);
    want.extend([6, 0, 0, 0, 0x27, 0x0f, 0x27, 0x0f]);
    // No external address asked for.
    want.extend([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0, 0, 0, 0]);
    assert_eq!(*gateway.requests.lock(), [want]);
}

#[tokio::test(start_paused = true)]
async fn natpmp_maps_the_port() {
    let gateway = Gateway::start(|r| vec![natpmp_answer(r, 0, 40000, 1200)]).await;
    let mapping = gateway.natpmp().await.unwrap();
    assert_eq!(mapping.external, service([1, 2, 3, 4], 40000));
    assert_eq!(mapping.to_string(), "natpmp:1.2.3.4:40000 -> 127.0.0.1:9999 (for 1200s)");
    let map = [0, 2, 0, 0, 0x27, 0x0f, 0x27, 0x0f, 0, 0, 0x09, 0x60];
    assert_eq!(*gateway.requests.lock(), [vec![0, 0], map.to_vec()]);
}

#[tokio::test(start_paused = true)]
async fn a_refusal_is_told_by_its_kind() {
    for (result, error) in [
        (PCP_NO_RESOURCES, MappingError::NoResources),
        (2, MappingError::Protocol),
        (99, MappingError::Protocol),
    ] {
        let gateway = Gateway::start(move |r| vec![pcp_answer(r, result, 0, 0)]).await;
        assert_eq!(gateway.pcp().await, Err(error), "{result}");
    }
    let gateway = Gateway::start(|_| vec![UNKNOWN_VERSION.to_vec()]).await;
    assert_eq!(gateway.pcp().await, Err(MappingError::UnsupportedVersion));

    for (address, mapping, error, requests) in [
        (3, 0, MappingError::Protocol, 1),
        (4, 0, MappingError::Protocol, 1),
        (0, 4, MappingError::NoResources, 2),
        (0, 8, MappingError::Protocol, 2),
    ] {
        let script = move |r: &[u8]| {
            let result = if r[1] == NATPMP_GET_EXTERNAL {
                address
            } else {
                mapping
            };
            vec![natpmp_answer(r, result, PORT, 2400)]
        };
        let gateway = Gateway::start(script).await;
        assert_eq!(gateway.natpmp().await, Err(error), "{address} {mapping}");
        assert_eq!(gateway.requests.lock().len(), requests);
    }
}

/// Packets that answer something else do not end the wait for ours.
#[tokio::test(start_paused = true)]
async fn other_answers_are_skipped() {
    let gateway = Gateway::start(|r| {
        let good = pcp_answer(r, 0, 40000, 1200);
        let with = |at: usize, value: u8| {
            let mut other = good.clone();
            other[at] = value;
            other
        };
        let mut out = vec![Vec::new(), good[..PCP_MAP_LEN - 1].to_vec(), r.to_vec()];
        // Another version, opcode, nonce, protocol and internal port.
        out.extend([with(0, 1), with(1, 0x82), with(24, 0), with(36, 17), with(41, 0)]);
        out.push(good.clone());
        out
    })
    .await;
    assert_eq!(gateway.pcp().await.unwrap().external.port, 40000);
    assert_eq!(gateway.requests.lock().len(), 1);

    let gateway = Gateway::start(|r| {
        let good = natpmp_answer(r, 0, 40000, 1200);
        let mut other_port = good.clone();
        other_port[8] ^= u8::from(r[1] == NATPMP_MAP_TCP);
        let other_command = [&[0, 0x81], &good[2..]].concat();
        vec![good[..good.len() - 1].to_vec(), other_command, other_port, good]
    })
    .await;
    assert_eq!(gateway.natpmp().await.unwrap().external, service([1, 2, 3, 4], 40000));
}

#[tokio::test(start_paused = true)]
async fn a_silent_gateway_is_asked_three_times() {
    let gateway = Gateway::start(|_| Vec::new()).await;
    let start = Instant::now();
    assert_eq!(gateway.pcp().await, Err(MappingError::Network));
    assert_eq!(start.elapsed().as_secs(), 3);
    assert_eq!(gateway.requests.lock().len(), 3);
    assert_eq!(gateway.natpmp().await, Err(MappingError::Network));
    assert_eq!(start.elapsed().as_secs(), 6);
    assert_eq!(gateway.requests.lock()[3..], [[0, 0], [0, 0], [0, 0]]);
}

#[tokio::test]
async fn gateways_of_the_wrong_kind_are_refused() {
    let (v4, v6) = (NetAddr::ipv4(LOOPBACK), NetAddr::from_ip(Ipv6Addr::LOCALHOST.into()));
    let mixed = request_port_map(&NONCE, &v6, 1, &v4, PORT, 2400).await;
    assert_eq!(mixed, Err(MappingError::Network));
    let natpmp = natpmp_request_port_map(&v6, 1, PORT, 2400).await;
    assert_eq!(natpmp, Err(MappingError::Network));
}

#[test]
fn results_have_cores_names() {
    assert_eq!(result_string(&PCP_RESULTS, 13), "EXCESSIVE_REMOTE_PEER (code 13)");
    assert_eq!(result_string(&PCP_RESULTS, 14), "(unknown) (code 14)");
    assert_eq!(natpmp_result_string(4), "NO_RESOURCES (code 4)");
    assert_eq!(natpmp_result_string(0x105), "UNSUPP_OPCODE (code 5)");
}
