use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::net::TcpListener;

use super::*;

const WAN_IP: &str = "urn:schemas-upnp-org:service:WANIPConnection:1";
const WAN_PPP: &str = "urn:schemas-upnp-org:service:WANPPPConnection:1";

fn service(kind: &str, control: &str) -> String {
    format!(
        "<service>\n<serviceType>{kind}</serviceType><SCPDURL>/x</SCPDURL><controlURL>{control}</controlURL></service>"
    )
}

fn description(services: &str) -> String {
    format!(
        "<?xml version=\"1.0\"?>\n<root xmlns=\"urn:schemas-upnp-org:device-1-0\"><!-- <service> --><device><serviceList>{}{services}</serviceList></device></root>",
        service("urn:schemas-upnp-org:service:WANCommonInterfaceConfig:1", "/common")
    )
}

fn answer(fields: &[(&str, &str)]) -> String {
    let fields: String = fields.iter().map(|(k, v)| format!("<{k}>{v}</{k}>")).collect();
    format!(
        "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"x\"><s:Body><u:R xmlns:u=\"y\">{fields}</u:R></s:Body></s:Envelope>"
    )
}

/// Before an answer: the connection ends ahead of its `Content-Length`.
const CUT_SHORT: &str = "cut short:";

/// A gateway on loopback: its device description, and the answers to each `<control> <action>`.
struct Router {
    description: String,
    answers: HashMap<&'static str, String>,
}

/// Runs `process_on` against `router` until it ends or `interrupt_after` has passed; returns the
/// commands the router got, their bodies and the addresses learned.
async fn drive(
    router: Router,
    interrupt_after: Duration,
) -> (Vec<String>, Vec<String>, Vec<Service>) {
    let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ssdp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let (web, search) = (http.local_addr().unwrap(), ssdp.local_addr().unwrap());
    let requests = Arc::new(Mutex::new((Vec::new(), Vec::new())));
    let seen = Arc::clone(&requests);
    tokio::spawn(async move {
        let mut buf = [0; 1024];
        loop {
            let (_, from) = ssdp.recv_from(&mut buf).await.unwrap();
            let reply =
                format!("HTTP/1.1 200 OK\r\nSt: igd\r\nLOCATION: http://{web}/desc.xml\r\n\r\n");
            ssdp.send_to(reply.as_bytes(), from).await.unwrap();
        }
    });
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = http.accept().await.unwrap();
            let mut request = Vec::new();
            while framed(&request) != Some(true)
                && !(request.starts_with(b"GET") && split_headers(&request).is_some())
            {
                stream.read_buf(&mut request).await.unwrap();
            }
            let (headers, body) = split_headers(&request).unwrap();
            let body = String::from_utf8_lossy(body).into_owned();
            let reply = if headers.starts_with("GET /desc.xml ") {
                router.description.clone()
            } else {
                let path = headers.split(' ').nth(1).unwrap();
                let action = header(&headers, "soapaction").unwrap().trim_matches('"');
                let command = format!("{path} {}", action.split_once('#').unwrap().1);
                let reply = router.answers.get(command.as_str()).cloned().unwrap_or_default();
                let mut seen = seen.lock();
                seen.0.push(command);
                seen.1.push(body);
                reply
            };
            let reply = match reply.strip_prefix(CUT_SHORT) {
                Some(reply) => format!("HTTP/1.1 500 x\r\nContent-Length: 999\r\n\r\n{reply}"),
                None => format!("HTTP/1.1 200 OK\r\nServer: x\r\n\r\n{reply}"),
            };
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    let learned = Mutex::new(Vec::new());
    let learn = |s| learned.lock().push(s);
    let (tx, mut rx) = watch::channel(false);
    tokio::spawn(async move {
        tokio::time::sleep(interrupt_after).await;
        let _ = tx.send(true);
        std::future::pending::<()>().await;
    });
    process_on(search, 9999, "test v1", Some(&learn), &mut rx).await;
    let (commands, bodies) = std::mem::take(&mut *requests.lock());
    (commands, bodies, learned.into_inner())
}

const FOREVER: Duration = Duration::from_secs(1 << 30);

fn connected(ip: &str) -> [String; 2] {
    [
        answer(&[("NewConnectionStatus", "Connected"), ("NewUptime", "5")]),
        answer(&[("NewExternalIPAddress", ip)]),
    ]
}

#[tokio::test(start_paused = true)]
async fn maps_on_the_second_service_renews_and_removes() {
    let [status, ip] = connected("1.2.3.4");
    let router = Router {
        description: description(&(service(WAN_PPP, "/ppp") + &service(WAN_IP, "ip"))),
        answers: HashMap::from([
            ("/ppp GetStatusInfo", answer(&[("NewConnectionStatus", "Disconnected")])),
            ("/ip GetStatusInfo", status),
            ("/ip GetExternalIPAddress", ip),
            ("/ip AddPortMapping", answer(&[])),
            ("/ip DeletePortMapping", answer(&[])),
        ]),
    };
    let (commands, bodies, learned) = drive(router, REANNOUNCE_PERIOD * 3 / 2).await;
    let want = [
        "/ppp GetStatusInfo",
        "/ip GetStatusInfo",
        "/ip GetExternalIPAddress",
        "/ip GetExternalIPAddress",
        "/ip AddPortMapping",
        "/ip AddPortMapping",
        "/ip DeletePortMapping",
    ];
    assert_eq!(commands, want);
    let args = "<NewRemoteHost></NewRemoteHost><NewExternalPort>9999</NewExternalPort><NewProtocol>TCP</NewProtocol>";
    assert!(bodies[4].contains(args), "{}", bodies[4]);
    assert!(bodies[4].contains("<NewInternalClient>127.0.0.1</NewInternalClient>"));
    assert!(bodies[4].contains("<NewPortMappingDescription>test v1</NewPortMappingDescription>"));
    assert!(bodies[6].contains(&format!("\">{args}</u:DeletePortMapping>")), "{}", bodies[6]);
    let ip = NetAddr::from_ip("1.2.3.4".parse().unwrap());
    assert_eq!(learned, [Service::new(ip, 9999)]);
}

#[tokio::test(start_paused = true)]
async fn a_private_external_address_or_no_igd_maps_nothing() {
    let [status, ip] = connected("192.168.7.1");
    let private = Router {
        description: description(&service(WAN_IP, "/ip")),
        answers: HashMap::from([("/ip GetStatusInfo", status), ("/ip GetExternalIPAddress", ip)]),
    };
    let (commands, _, learned) = drive(private, FOREVER).await;
    assert_eq!(commands, ["/ip GetStatusInfo", "/ip GetExternalIPAddress"]);
    assert!(learned.is_empty());
    let printer = Router {
        description: service("urn:schemas-upnp-org:service:Printer:1", "/print"),
        answers: HashMap::new(),
    };
    assert!(drive(printer, FOREVER).await.0.is_empty());
}

/// A refusal that is cut off ahead of its `errorCode` is one too.
#[tokio::test(start_paused = true)]
async fn a_refused_mapping_is_still_deleted() {
    let refusal = answer(&[("errorCode", "718"), ("errorDescription", "")]);
    let cut = format!("{CUT_SHORT}{}", refusal.split_once("<errorCode>").unwrap().0);
    for refusal in [refusal, cut] {
        let [status, ip] = connected("1.2.3.4");
        let router = Router {
            description: description(&service(WAN_IP, "/ip")),
            answers: HashMap::from([
                ("/ip GetStatusInfo", status),
                ("/ip GetExternalIPAddress", ip),
                ("/ip AddPortMapping", refusal),
            ]),
        };
        let (commands, ..) = drive(router, FOREVER).await;
        assert_eq!(commands[3..], ["/ip AddPortMapping", "/ip DeletePortMapping"]);
    }
}

#[tokio::test(start_paused = true)]
async fn each_search_waits_two_seconds_for_an_answer() {
    let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let start = Instant::now();
    assert!(discover(silent.local_addr().unwrap()).await.is_empty());
    assert_eq!(start.elapsed(), DISCOVER_DELAY * 4);
    let mut buf = [0; 1024];
    for target in SEARCHES {
        let n = silent.recv(&mut buf).await.unwrap();
        let want = format!(
            "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nST: {target}\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\n\r\n"
        );
        assert_eq!(buf[..n], *want.as_bytes());
    }
}

#[test]
fn response_bodies_are_read_as_miniupnpc_reads_them() {
    let check = |response: &str, want: &str, whole| {
        assert_eq!(String::from_utf8(body(response.as_bytes())).unwrap(), want, "{response}");
        assert_eq!(framed(response.as_bytes()), whole, "{response}");
    };
    check("HTTP/1.1 200 OK\r\nA: b\r\n", "", None);
    check("HTTP/1.1 200 OK\r\nA: b\r\n\r\nbody", "body", None);
    check("HTTP/1.1 500 no\nA: b\n\nbody", "body", None);
    check("HTTP/1.1 200 OK\r\ncontent-LENGTH:  3\r\n\r\nbody", "bod", Some(true));
    check("HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nbody", "body", Some(false));
    let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
    check(&format!("{chunked}3;x=y\r\nabc\r\n1\r\nd\r\n0\r\n\r\n"), "abcd", Some(true));
    check(&format!("{chunked}3\r\nab"), "ab", Some(false));
    check(&format!("{chunked}ffffffffffffffff\r\nab"), "ab", Some(false));
}

#[test]
fn urls_are_split_and_joined_as_miniupnpc_does() {
    assert_eq!(split_url("http://a.b/c"), Some(("a.b", 80, "/c")));
    assert_eq!(split_url("http://1.2.3.4:5/"), Some(("1.2.3.4", 5, "/")));
    for bad in ["http://1.2.3.4", "ftp://a/", "", "http://a:x/", "http://a:70000/"] {
        assert_eq!(split_url(bad), None, "{bad}");
    }
    let at = "http://1.2.3.4:5/desc/x.xml";
    assert_eq!(absolute_url("", at, "/ctl"), "http://1.2.3.4:5/ctl");
    assert_eq!(absolute_url("", at, "ctl"), "http://1.2.3.4:5/ctl");
    assert_eq!(absolute_url("http://5.6.7.8", at, "/ctl"), "http://5.6.7.8/ctl");
    assert_eq!(absolute_url("", at, "http://9.9.9.9/ctl"), "http://9.9.9.9/ctl");
    assert_eq!(absolute_url("é", at, "ctl"), "é/ctl");
}

#[test]
fn the_xml_reader_is_as_lenient_as_minixml() {
    let get = |xml: &str| value(xml.as_bytes(), "v");
    assert_eq!(get("<v>1</v>").as_deref(), Some("1"));
    assert_eq!(get("<a:v b='>' c=\"/\">1</a:v>").as_deref(), Some("1"));
    assert_eq!(get("<v> 1\n</v>").as_deref(), Some(" 1\n"));
    assert_eq!(get("<v><![CDATA[<x>]]></v>").as_deref(), Some("<x>"));
    assert_eq!(get("<v>1</v><v>2</v>").as_deref(), Some("2"), "the last one counts");
    assert_eq!(get("<v></v>").as_deref(), Some(""));
    assert_eq!(get("<v>1<w>2</w></v>"), None, "only the innermost element counts");
    // Input cut off anywhere ends the reading.
    let whole = "<?xml?><!-- c --><a:v b='c'>1</a:v><v><![CDATA[x]]></v>";
    for end in 0..=whole.len() {
        let _ = get(&whole[..end]);
    }
}

#[test]
fn reserved_addresses_are_not_public() {
    for ip in ["1.2.3.4", "172.32.0.1", "100.128.0.1", "223.255.255.255"] {
        assert!(is_public(ip), "{ip}");
    }
    for ip in ["", "x", "::1", "0.1.2.3", "10.0.0.1", "100.127.0.1", "172.31.0.1", "255.1.1.1"] {
        assert!(!is_public(ip), "{ip}");
    }
}
