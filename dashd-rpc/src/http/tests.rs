use std::net::TcpStream;
use std::sync::Barrier;

use super::*;
use crate::net::resolve_numeric;
use crate::testutil::test_args;

fn server(argv: &[&str]) -> HttpServer {
    let t = test_args(&[&["-rpcport=0"], argv].concat());
    HttpServer::init(&t.args, &resolve_numeric, Arc::new(|| false)).unwrap()
}

/// The IPv4 listener.
fn addr(http: &HttpServer) -> SocketAddr {
    *http.local_addrs().iter().find(|a| a.is_ipv4()).unwrap()
}

/// Sends `request` and reads until the server closes, or is quiet for a second once it has
/// answered (a loaded box may take long to answer at all); `Date` is masked.
fn exchange(addr: SocketAddr, request: &[u8]) -> String {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    stream.write_all(request).unwrap();
    let mut out = Vec::new();
    let mut buf = [0; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => {
                out.extend_from_slice(b"<closed>");
                break;
            }
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                stream.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8(out).unwrap();
    text.split("\r\n")
        .map(|l| {
            if l.starts_with("Date: ") {
                "Date: X"
            } else {
                l
            }
        })
        .collect::<Vec<_>>()
        .join("\r\n")
}

fn echo_handler(http: &HttpServer) {
    http.register_handler("/echo/", false, |mut req, path| {
        let body = req.read_body();
        let reply =
            format!("{:?} {} {path} {}", req.method(), req.uri(), String::from_utf8_lossy(&body));
        req.write_header("X-Test", "1");
        req.write_reply(HTTP_OK, reply.as_bytes());
    });
}

#[test]
fn requests_reach_their_handler_by_prefix() {
    let mut http = server(&[]);
    echo_handler(&http);
    http.register_handler("/exact", true, |mut req, _| req.write_reply(HTTP_OK, b"exact"));
    http.start();
    let a = addr(&http);
    assert_eq!(
        exchange(a, b"POST /echo/x?y HTTP/1.1\r\nContent-Length: 2\r\n\r\nhi"),
        "HTTP/1.1 200 OK\r\nX-Test: 1\r\nDate: X\r\nContent-Length: 21\r\nContent-Type: text/html; charset=ISO-8859-1\r\n\r\nPost /echo/x?y x?y hi"
    );
    assert!(exchange(a, b"GET /exact HTTP/1.1\r\n\r\n").ends_with("\r\n\r\nexact"));
    assert_eq!(
        exchange(a, b"GET /exact/ HTTP/1.1\r\n\r\n"),
        "HTTP/1.1 404 Not Found\r\nDate: X\r\nContent-Length: 0\r\nContent-Type: text/html; charset=ISO-8859-1\r\n\r\n"
    );
    // Core knows GET, POST, HEAD and PUT; libevent lets DELETE through to Core.
    assert_eq!(
        exchange(a, b"DELETE /echo/ HTTP/1.1\r\n\r\n"),
        "HTTP/1.1 405 Method Not Allowed\r\nDate: X\r\nContent-Length: 0\r\nContent-Type: text/html; charset=ISO-8859-1\r\n\r\n"
    );
    // HTTP/1.0 without keep-alive: no length, the connection closes.
    assert_eq!(
        exchange(a, b"GET /exact HTTP/1.0\r\n\r\n"),
        "HTTP/1.0 200 OK\r\nContent-Type: text/html; charset=ISO-8859-1\r\n\r\nexact<closed>"
    );
    http.interrupt();
    http.stop();
}

#[test]
fn malformed_requests_get_error_pages_and_close() {
    let mut http = server(&[]);
    echo_handler(&http);
    http.start();
    let page = |code: u16| {
        let reason = reply::phrase(code);
        let body = format!(
            "<HTML><HEAD>\n<TITLE>{code} {reason}</TITLE>\n</HEAD><BODY>\n<H1>{reason}</H1>\n</BODY></HTML>\n"
        );
        format!(
            "HTTP/1.1 {code} {reason}\r\nContent-Type: text/html\r\nConnection: close\r\nDate: X\r\nContent-Length: {}\r\n\r\n{body}<closed>",
            body.len()
        )
    };
    let a = addr(&http);
    assert_eq!(exchange(a, b"garbage\r\n\r\n"), page(400));
    assert_eq!(exchange(a, b"OPTIONS / HTTP/1.1\r\n\r\n"), page(501));
    let expect = b"POST / HTTP/1.1\r\nExpect: x\r\nContent-Length: 1\r\n\r\n";
    assert_eq!(exchange(a, expect), page(417));
    let huge = b"POST / HTTP/1.1\r\nContent-Length: 99999999999\r\n\r\n";
    assert_eq!(exchange(a, huge), page(413));
    http.interrupt();
    http.stop();
}

#[test]
fn a_dropped_request_answers_500() {
    let mut http = server(&[]);
    http.register_handler("/", false, |_, _| {});
    http.start();
    assert!(
        exchange(addr(&http), b"GET / HTTP/1.1\r\n\r\n").ends_with("\r\n\r\nUnhandled request")
    );
    http.interrupt();
    http.stop();
}

#[test]
fn a_panicking_handler_leaves_its_worker_running() {
    let mut http = server(&["-rpcthreads=1"]);
    http.register_handler("/panic", true, |_, _| panic!("a handler bug"));
    http.register_handler("/", true, |mut req, _| req.write_reply(HTTP_OK, b"ok"));
    http.start();
    let a = addr(&http);
    assert!(exchange(a, b"GET /panic HTTP/1.1\r\n\r\n").contains("\r\n\r\nUnhandled request"));
    // The only worker still runs requests, and stops when asked.
    assert!(exchange(a, b"GET / HTTP/1.1\r\n\r\n").ends_with("\r\n\r\nok"));
    http.interrupt();
    http.stop();
}

/// `-rpcservertimeout` below -1 closes connections at once; -1 and 0 mean no timeout.
#[test]
fn a_negative_server_timeout_closes_at_once() {
    let mut http = server(&["-rpcservertimeout=-5"]);
    http.register_handler("/", true, |mut req, _| req.write_reply(HTTP_OK, b"ok"));
    http.start();
    // As the probe saw it: an idle connection reads end of stream at once.
    let mut idle = TcpStream::connect(addr(&http)).unwrap();
    idle.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    assert_eq!(idle.read(&mut [0; 1]).unwrap(), 0);
    http.stop();
    for none in ["-1", "0"] {
        let http = server(&[&format!("-rpcservertimeout={none}")]);
        assert_eq!(http.shared.timeout, None);
    }
}

/// `evhttp_set_timeout` takes an `int`, so Core's value is cut to 32 bits; the largest timeout
/// left serves requests rather than overflowing the clock.
#[test]
fn the_server_timeout_is_cut_to_32_bits() {
    for (arg, timeout) in [
        ("4294967301", Some(Duration::from_secs(5))),
        ("4294967295", None),
        ("4294967291", Some(Duration::ZERO)),
        ("9223372036854775807", None),
        ("2147483647", Some(Duration::from_secs(2_147_483_647))),
    ] {
        let http = server(&[&format!("-rpcservertimeout={arg}")]);
        assert_eq!(http.shared.timeout, timeout, "{arg}");
    }
    let mut http = server(&["-rpcservertimeout=2147483647"]);
    echo_handler(&http);
    http.start();
    let reply = exchange(addr(&http), b"GET /echo/x HTTP/1.1\r\nConnection: close\r\n\r\n");
    assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply}");
    http.stop();
}

/// `stop` waits until a reply in flight is written, however slowly its client reads.
#[test]
fn stop_waits_for_a_reply_to_be_written() {
    const SIZE: usize = 8 << 20;
    let mut http = server(&[]);
    http.register_handler("/", true, |mut req, _| req.write_reply(HTTP_OK, vec![b'x'; SIZE]));
    http.start();
    let mut stream = TcpStream::connect(addr(&http)).unwrap();
    stream.write_all(b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n").unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    // The reply has started, and fills the socket's buffers while nobody reads.
    let mut first = [0u8; 1];
    stream.read_exact(&mut first).unwrap();
    let stopper = std::thread::spawn(move || http.stop());
    std::thread::sleep(Duration::from_millis(200));
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).unwrap();
    stopper.join().unwrap();
    let text = String::from_utf8_lossy(&rest);
    let body = text.split_once("\r\n\r\n").unwrap().1;
    assert_eq!(body.len(), SIZE);
}

/// A client that never stops sending keeps neither the other clients from their replies nor
/// `stop` from returning: with empty chunk-size lines, which are refused after a while, and with
/// one-byte chunks that stay within every limit.
#[test]
fn an_endless_sender_leaves_the_others_served() {
    let padded = format!("1{}\nx\n", " ".repeat(60));
    for flood in ["\n", &padded] {
        let mut http = server(&["-rpcthreads=1"]);
        echo_handler(&http);
        http.start();
        let a = addr(&http);
        let flood = flood.repeat((1 << 20) / flood.len());
        let (sending, sent) = mpsc::channel();
        let sender = std::thread::spawn(move || {
            // Refused connections are opened again until the server has stopped.
            while let Ok(mut stream) = TcpStream::connect(a) {
                let head = b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n";
                let mut written = stream.write_all(head);
                while written.is_ok() {
                    written = stream.write_all(flood.as_bytes());
                    let _ = sending.send(());
                }
            }
        });
        for _ in 0..3 {
            sent.recv_timeout(Duration::from_secs(60)).unwrap();
        }
        let reply = exchange(a, b"GET /echo/x HTTP/1.1\r\nConnection: close\r\n\r\n");
        assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply}");
        let (stopped, stop) = mpsc::channel();
        std::thread::spawn(move || {
            http.stop();
            let _ = stopped.send(());
        });
        stop.recv_timeout(Duration::from_secs(60)).expect("the server stops");
        sender.join().unwrap();
    }
}

/// The first bytes of a reply, or the error of a read that waited `wait` for them.
fn reply_within(stream: &mut TcpStream, wait: Duration) -> io::Result<String> {
    stream.set_read_timeout(Some(wait)).unwrap();
    let mut buf = [0; 4096];
    let n = stream.read(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf[..n]).into_owned())
}

const MINUTE: Duration = Duration::from_secs(60);
const ASK: &[u8] = b"GET /echo/x HTTP/1.1\r\n\r\n";

/// `server` with room for `most` connections, which may be idle for `idle` when it is full.
fn small_server(argv: &[&str], most: usize, idle: Duration) -> HttpServer {
    let mut http = server(argv);
    http.limit_connections(most);
    http.events.as_mut().unwrap().idle_when_full = idle;
    http
}

/// With every place taken by a connection that asks for nothing, a caller waits and is not
/// refused; it is served once the idle timeout closes one, also where there is none otherwise.
#[test]
fn a_caller_waits_until_silent_connections_time_out() {
    let short = Duration::from_secs(4);
    for (timeout, idle) in [("4", MINUTE * 10), ("0", short), ("-1", short), ("600", short)] {
        let mut http = small_server(&[&format!("-rpcservertimeout={timeout}")], 2, idle);
        echo_handler(&http);
        http.start();
        let a = addr(&http);
        let _silent: Vec<_> = (0..2).map(|_| TcpStream::connect(a).unwrap()).collect();
        let mut caller = TcpStream::connect(a).unwrap();
        caller.write_all(ASK).unwrap();
        let waits = reply_within(&mut caller, Duration::from_millis(300)).unwrap_err().kind();
        assert!(matches!(waits, io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut), "{waits:?}");
        let reply = reply_within(&mut caller, MINUTE).unwrap();
        assert!(reply.starts_with("HTTP/1.1 200 OK"), "{timeout}: {reply}");
        http.stop();
    }
}

/// A reply that is still being written is not cut off when all places are taken, however long its
/// client reads nothing.
#[test]
fn a_slow_reader_gets_its_whole_reply_when_full() {
    const SIZE: usize = 64 << 20;
    let idle = Duration::from_secs(1);
    let mut http = small_server(&["-rpcservertimeout=0"], 1, idle);
    http.register_handler("/", false, |mut req, _| {
        req.write_reply(HTTP_OK, vec![b'x'; SIZE].as_slice());
    });
    http.start();
    let mut slow = TcpStream::connect(addr(&http)).unwrap();
    slow.write_all(ASK).unwrap();
    slow.set_read_timeout(Some(MINUTE)).unwrap();
    slow.peek(&mut [0]).unwrap();
    std::thread::sleep(idle * 4);
    let mut reply = Vec::new();
    slow.read_to_end(&mut reply).unwrap();
    assert!(reply.starts_with(b"HTTP/1.1 200 OK"));
    let body = reply.windows(4).position(|end| end == b"\r\n\r\n").unwrap() + 4;
    assert_eq!(reply.len() - body, SIZE);
    http.stop();
}

/// The listeners take turns: a caller on one is not behind all that wait on the other.
#[test]
fn a_place_goes_to_the_other_listener_next() {
    let mut http = small_server(&[], 1, MINUTE * 10);
    let (order, served) = mpsc::channel();
    let (go, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    http.register_handler("/", false, move |mut req, path| {
        order.send(path.to_owned()).unwrap();
        if path == "first" {
            wait.lock().unwrap().recv().unwrap();
        }
        req.write_reply(HTTP_OK, b"");
    });
    http.start();
    let &[a, b] = http.local_addrs() else {
        return http.stop();
    };
    let ask = |addr: SocketAddr, name: &str| {
        let mut caller = TcpStream::connect(addr).unwrap();
        caller.write_all(format!("GET /{name} HTTP/1.1\r\n\r\n").as_bytes()).unwrap();
        caller
    };
    let _first = ask(a, "first");
    assert_eq!(served.recv_timeout(MINUTE).unwrap(), "first");
    let _waiting = [ask(a, "a"), ask(a, "a"), ask(a, "a"), ask(b, "b")];
    go.send(()).unwrap();
    let next: Vec<_> = (0..4).map(|_| served.recv_timeout(MINUTE).unwrap()).collect();
    assert_eq!(next, ["b", "a", "a", "a"]);
    http.stop();
}

/// Callers that keep their connections and go on asking give their places up while all are taken:
/// a reply then closes its connection and says so, and the next caller is served, on either
/// listener. With a place free, connections stay open.
#[test]
fn a_busy_caller_gives_its_place_to_a_waiting_one() {
    let mut http = small_server(&["-rpcservertimeout=0"], 2, MINUTE * 10);
    echo_handler(&http);
    http.start();
    let closes = |reply: &str| {
        assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply}");
        reply.contains("\r\nConnection: close\r\n")
    };
    let mut busy = TcpStream::connect(addr(&http)).unwrap();
    for _ in 0..2 {
        busy.write_all(ASK).unwrap();
        assert!(!closes(&reply_within(&mut busy, MINUTE).unwrap()));
    }
    let mut other = TcpStream::connect(addr(&http)).unwrap();
    other.write_all(ASK).unwrap();
    assert!(closes(&reply_within(&mut other, MINUTE).unwrap()));
    let _silent = TcpStream::connect(addr(&http)).unwrap();
    for &a in http.local_addrs() {
        let mut waiting = TcpStream::connect(a).unwrap();
        waiting.write_all(ASK).unwrap();
        busy.write_all(ASK).unwrap();
        assert!(closes(&reply_within(&mut busy, MINUTE).unwrap()));
        assert_eq!(busy.read(&mut [0; 1]).unwrap(), 0);
        assert!(closes(&reply_within(&mut waiting, MINUTE).unwrap()));
        busy = TcpStream::connect(a).unwrap();
    }
    http.stop();
}

/// All places count as taken while a caller waits for the one that a connection gives up, so no
/// reply in between keeps its connection open; they count as free once nobody waits.
#[test]
fn a_place_is_free_only_when_nobody_waits_for_it() {
    let mut http = small_server(&[], 1, MINUTE * 10);
    let full = |http: &HttpServer| http.shared.replies.full.load(Ordering::SeqCst);
    let mut events = http.events.take().unwrap();
    let _client = TcpStream::connect(addr(&http)).unwrap();
    // The connection may reach the listener's queue late.
    while events.conns.is_empty() {
        for i in 0..events.listeners.len() {
            events.accept(&http.shared, i);
        }
    }
    let token = *events.conns.keys().next().unwrap();
    assert!(full(&http));
    events.close(token);
    assert!(events.conns.is_empty() && full(&http));

    let mut http = small_server(&["-rpcservertimeout=0"], 2, MINUTE * 10);
    echo_handler(&http);
    http.start();
    let reaches = |state: bool| {
        let start = Instant::now();
        while full(&http) != state {
            assert!(start.elapsed() < MINUTE, "full is never {state}");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let [mut stays, leaves] = [(); 2].map(|()| TcpStream::connect(addr(&http)).unwrap());
    reaches(true);
    drop(leaves);
    reaches(false);
    stays.write_all(ASK).unwrap();
    let reply = reply_within(&mut stays, MINUTE).unwrap();
    assert!(!reply.contains("\r\nConnection: close\r\n"), "{reply}");
    http.stop();
}

/// Where the reply to a request on connection 7 of `http`, which has not started, goes, and its
/// client.
fn reply_to(http: &HttpServer) -> (ReplyTo, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (stream, _) = listener.accept().unwrap();
    stream.set_nonblocking(true).unwrap();
    let reply = ReplyTo {
        conn: 7,
        link: Arc::new(Link::new(mio::net::TcpStream::from_std(stream))),
        peer: Peer {
            major: 1,
            minor: 1,
            ..Peer::default()
        },
        replies: Arc::clone(&http.shared.replies),
    };
    (reply, client)
}

/// A worker tells the event thread of its reply only when something is left to do: the client is
/// to be read again, the connection closes, or the socket did not take all of it.
#[test]
fn a_worker_leaves_the_event_thread_only_what_is_left() {
    let http = server(&[]);
    let left = || http.events.as_ref().unwrap().replies.try_recv().ok();
    let send = |body: &[u8], before: &dyn Fn(&mut ReplyTo)| {
        let (mut reply, client) = reply_to(&http);
        before(&mut reply);
        let link = Arc::clone(&reply.link);
        reply.send(HTTP_OK, Vec::new(), body);
        (link, client)
    };

    let (link, mut client) = send(b"alone", &|_| {});
    assert!(left().is_none());
    assert!(link.watch().is_some());
    assert!(reply_within(&mut client, MINUTE).unwrap().ends_with("\r\n\r\nalone"));

    let (_link, mut client) = send(b"watched", &|reply| assert!(reply.link.watch().is_none()));
    let (conn, reply) = left().unwrap();
    assert_eq!((conn, reply.sent, reply.close), (7, reply.bytes.len(), false));
    assert!(reply_within(&mut client, MINUTE).unwrap().ends_with("\r\n\r\nwatched"));

    let (_link, mut client) = send(b"last", &|reply| reply.peer.close = true);
    let (_, reply) = left().unwrap();
    assert_eq!((reply.sent, reply.close), (reply.bytes.len(), true));
    assert!(reply_within(&mut client, MINUTE).unwrap().ends_with("\r\n\r\nlast"));

    // Windows takes any number of bytes in one write.
    if !cfg!(windows) {
        let (_link, _client) = send(&vec![b'x'; 64 << 20], &|_| {});
        let (_, reply) = left().unwrap();
        assert!(0 < reply.sent && reply.sent < reply.bytes.len() && !reply.close);
    }

    http.shared.replies.full.store(true, Ordering::SeqCst);
    let (_link, mut client) = send(b"full", &|_| {});
    assert!(left().unwrap().1.close);
    let reply = reply_within(&mut client, MINUTE).unwrap();
    assert!(reply.contains("\r\nConnection: close\r\n"), "{reply}");
}

/// Reads until `n` replies have come, which end in their bodies `ok<path>;`.
fn bodies(stream: &mut TcpStream, n: usize) -> Vec<String> {
    let mut text = String::new();
    while text.matches(';').count() < n + text.matches("; charset").count() {
        text += &reply_within(stream, MINUTE).unwrap();
    }
    text.split("ok/").skip(1).map(|t| t.split(';').next().unwrap().to_owned()).collect()
}

/// What a client sends while a worker has its request is read after the reply: requests together
/// in one segment, one that comes during the call, one in two parts, and one after a pause.
#[test]
fn requests_that_come_during_a_call_are_answered_in_order() {
    let mut http = server(&[]);
    let (entered, during) = mpsc::channel();
    let (go, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    http.register_handler("/", false, move |mut req, path| {
        if path.starts_with("slow") {
            entered.send(()).unwrap();
            wait.lock().unwrap().recv().unwrap();
        }
        req.write_reply(HTTP_OK, format!("ok/{path};"));
    });
    http.start();
    let mut client = TcpStream::connect(addr(&http)).unwrap();
    let get = |path: &str| format!("GET /{path} HTTP/1.1\r\n\r\n").into_bytes();
    for round in 0..50 {
        client.write_all(&[get("a"), get("b"), get("c")].concat()).unwrap();
        assert_eq!(bodies(&mut client, 3), ["a", "b", "c"], "{round}");

        client.write_all(&get("slow1")).unwrap();
        during.recv_timeout(MINUTE).unwrap();
        client.write_all(&get("d")).unwrap();
        go.send(()).unwrap();
        assert_eq!(bodies(&mut client, 2), ["slow1", "d"], "{round}");

        client.write_all(&[get("slow2"), b"GET /e HT".to_vec()].concat()).unwrap();
        during.recv_timeout(MINUTE).unwrap();
        go.send(()).unwrap();
        assert_eq!(bodies(&mut client, 1), ["slow2"], "{round}");
        client.write_all(b"TP/1.1\r\n\r\n").unwrap();
        assert_eq!(bodies(&mut client, 1), ["e"], "{round}");
    }
    http.stop();
}

/// A client that has closed its side gets its reply and then the end of the connection, whether it
/// closed with the request or during the call.
#[test]
fn a_client_that_closes_its_side_is_answered_and_closed() {
    let mut http = server(&["-rpcservertimeout=0"]);
    let (entered, during) = mpsc::channel();
    let (go, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    http.register_handler("/", false, move |mut req, _| {
        entered.send(()).unwrap();
        wait.lock().unwrap().recv().unwrap();
        req.write_reply(HTTP_OK, b"ok");
    });
    http.start();
    for with_request in [true, false] {
        let mut client = TcpStream::connect(addr(&http)).unwrap();
        client.write_all(ASK).unwrap();
        if with_request {
            client.shutdown(Shutdown::Write).unwrap();
        }
        during.recv_timeout(MINUTE).unwrap();
        if !with_request {
            client.shutdown(Shutdown::Write).unwrap();
        }
        go.send(()).unwrap();
        client.set_read_timeout(Some(MINUTE)).unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert!(reply.ends_with("\r\n\r\nok"), "{reply}");
    }
    http.stop();
}

/// The idle timeout counts from the reply that a worker has written, however long the call took.
#[test]
fn the_idle_timeout_counts_from_the_reply() {
    let mut http = server(&["-rpcservertimeout=2"]);
    http.register_handler("/", false, |mut req, _| {
        std::thread::sleep(Duration::from_secs(3));
        req.write_reply(HTTP_OK, b"slow");
    });
    http.start();
    let mut client = TcpStream::connect(addr(&http)).unwrap();
    client.write_all(ASK).unwrap();
    assert!(reply_within(&mut client, MINUTE).unwrap().ends_with("\r\n\r\nslow"));
    let replied = Instant::now();
    assert_eq!(client.read(&mut [0; 1]).unwrap(), 0);
    let idle = replied.elapsed();
    assert!(Duration::from_millis(1500) < idle && idle < MINUTE / 2, "{idle:?}");
    http.stop();
}

/// A connection is looked at again one timeout after the last look while a worker has its request,
/// and closes one timeout after the reply, neither sooner nor later. A full server looks as well
/// where there is no timeout.
#[test]
fn a_deadline_follows_the_reply() {
    const IDLE: Duration = Duration::from_secs(5);
    for (timeout, most, wait) in
        [("9", 2, Some(9)), ("9", 1, Some(5)), ("0", 1, Some(5)), ("0", 2, None)]
    {
        let mut http = small_server(&[&format!("-rpcservertimeout={timeout}")], most, IDLE);
        let wait = wait.map(Duration::from_secs);
        let (
            ReplyTo {
                link,
                ..
            },
            _client,
        ) = reply_to(&http);
        let mut events = http.events.take().unwrap();
        let read = Instant::now();
        let conn = Conn {
            link: Arc::clone(&link),
            peer: "127.0.0.1:1".parse().unwrap(),
            parser: Parser::new(),
            out: Vec::new(),
            sent: 0,
            blocked: false,
            awaiting: true,
            closing: false,
            eof: false,
            active: read,
        };
        events.conns.insert(7, conn);
        let mut deadline = || events.deadlines(&http.shared).map(|(_, due)| due).next();
        assert_eq!(deadline(), wait.map(|wait| read + wait));
        let replied = read + Duration::from_secs(3);
        *link.answer() = Answer::Written(replied);
        assert_eq!(deadline(), wait.map(|wait| replied + wait));
    }
}

/// The poll announces a connection only when something can be done for it: not while it is idle,
/// not while the client leaves a reply unread, whatever it sends meanwhile, and not while a worker
/// has its request.
#[test]
fn a_connection_that_can_t_go_on_wakes_nobody() {
    let mut http = server(&[]);
    echo_handler(&http);
    let mut events = http.events.take().unwrap();
    let mut client = TcpStream::connect(addr(&http)).unwrap();
    while events.conns.is_empty() {
        for i in 0..events.listeners.len() {
            events.accept(&http.shared, i);
        }
    }
    let token = *events.conns.keys().next().unwrap();
    let mut ready = Events::with_capacity(8);
    let mut round = |events: &mut EventLoop| {
        events.poll.poll(&mut ready, Some(Duration::from_millis(200))).unwrap();
        let announced = !ready.is_empty();
        if announced {
            events.drive(&http.shared, token);
        }
        announced
    };
    assert!((0..20).any(|_| !round(&mut events)));

    let mut size = 0;
    while !events.conns[&token].sending() {
        size += 4 << 20;
        events.conns.get_mut(&token).unwrap().out = vec![b'x'; 4 << 20];
        events.drive(&http.shared, token);
    }
    client.write_all(ASK).unwrap();
    assert!((0..20).any(|_| !round(&mut events)));
    assert!(events.conns[&token].sending() && events.conns[&token].blocked);

    let reader = std::thread::spawn(move || {
        client.read_exact(&mut vec![0; size]).unwrap();
        client
    });
    let start = Instant::now();
    while !events.conns[&token].awaiting {
        round(&mut events);
        assert!(start.elapsed() < MINUTE, "the reply is never written or the request never read");
    }
    let mut client = reader.join().unwrap();
    assert!((0..20).any(|_| !round(&mut events)));
    client.write_all(ASK).unwrap();
    assert!((0..20).any(|_| !round(&mut events)));
    assert!(events.conns[&token].awaiting && !events.conns[&token].blocked);
}

/// `stop` interrupts the queue itself: the workers exit without an `interrupt` first.
#[test]
fn stop_alone_stops() {
    let mut http = server(&[]);
    http.start();
    http.stop();
}

#[test]
fn a_full_queue_answers_503() {
    let mut http = server(&["-rpcthreads=1", "-rpcworkqueue=1"]);
    let (entered, release) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
    let (e, r) = (Arc::clone(&entered), Arc::clone(&release));
    http.register_handler("/block", true, move |mut req, _| {
        e.wait();
        r.wait();
        req.write_reply(HTTP_OK, b"done");
    });
    http.register_handler("/", true, |mut req, _| req.write_reply(HTTP_OK, b"ok"));
    http.start();
    let a = addr(&http);
    // These wait for the worker: they ask the server to close once answered.
    let slow = |path: &str| {
        let request = format!("GET {path} HTTP/1.1\r\nConnection: close\r\n\r\n");
        move || exchange(a, request.as_bytes())
    };
    let blocked = std::thread::spawn(slow("/block"));
    entered.wait();
    // The worker is busy: one request waits in the queue, the next is refused.
    let queued = std::thread::spawn(slow("/"));
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while http.shared.queue.state.lock().unwrap().queue.is_empty() {
        assert!(std::time::Instant::now() < deadline, "the request was never queued");
        std::thread::yield_now();
    }
    let refused = exchange(a, b"GET / HTTP/1.1\r\n\r\n");
    release.wait();
    assert_eq!(
        refused,
        "HTTP/1.1 503 Service Unavailable\r\nDate: X\r\nContent-Length: 25\r\nContent-Type: text/html; charset=ISO-8859-1\r\n\r\nWork queue depth exceeded"
    );
    let blocked = blocked.join().unwrap();
    assert!(blocked.ends_with("done<closed>"), "{blocked}");
    assert!(queued.join().unwrap().ends_with("ok<closed>"));
    http.interrupt();
    http.stop();
}

#[test]
fn external_users_have_their_own_queue() {
    let http = server(&["-rpcexternaluser=ext,other"]);
    assert_eq!(http.external_users(), ["ext", "other"]);
    let req = |auth: &str| HttpRequest {
        method: Method::Post,
        uri: "/".into(),
        headers: vec![("Authorization".into(), auth.into())],
        body: Vec::new(),
        peer: "127.0.0.1:1".parse().unwrap(),
        out_headers: Vec::new(),
        reply: None,
        shutdown_requested: Arc::new(|| false),
    };
    // "ext:pw", "other:", "ext", "nope:pw"
    assert!(is_external(&http.shared, &req("Basic ZXh0OnB3")));
    assert!(is_external(&http.shared, &req("Basic  b3RoZXI6 ")));
    assert!(!is_external(&http.shared, &req("Basic ZXh0")));
    assert!(!is_external(&http.shared, &req("Basic bm9wZTpwdw==")));
    assert!(!is_external(&http.shared, &req("Bearer ZXh0OnB3")));
}

#[test]
fn clients_outside_the_allow_list_are_refused() {
    let http = server(&["-rpcallowip=10.0.0.0/8"]);
    http.register_handler("/", true, |mut req, _| req.write_reply(HTTP_OK, b"ok"));
    let request = || Request {
        method: Method::Get,
        uri: "/".into(),
        major: 1,
        minor: 1,
        headers: Vec::new(),
        body: Vec::new(),
        proxy: false,
    };
    let status = |peer: &str| {
        let (reply, mut client) = reply_to(&http);
        dispatch(&http.shared, request(), peer.parse().unwrap(), reply);
        let reply = reply_within(&mut client, MINUTE).unwrap();
        reply.split(' ').nth(1).unwrap().parse::<u16>().unwrap()
    };
    // An allowed request is queued, which an interrupted queue refuses.
    http.shared.queue.interrupt();
    assert_eq!(status("10.1.2.3:5"), HTTP_SERVICE_UNAVAILABLE);
    // The loopback networks are always allowed.
    assert_eq!(status("127.9.9.9:5"), HTTP_SERVICE_UNAVAILABLE);
    assert_eq!(status("[::1]:5"), HTTP_SERVICE_UNAVAILABLE);
    assert_eq!(status("[::ffff:10.0.0.1]:5"), HTTP_SERVICE_UNAVAILABLE);
    assert_eq!(status("11.0.0.1:5"), HTTP_FORBIDDEN);
    assert_eq!(status("[::2]:5"), HTTP_FORBIDDEN);
}

#[test]
fn a_bad_allowip_fails_init_with_core_s_message() {
    let t = test_args(&["-rpcport=0", "-rpcallowip=10.0.0.0/33"]);
    let err = HttpServer::init(&t.args, &resolve_numeric, Arc::new(|| false)).err().unwrap();
    assert_eq!(err, InitError::AllowIp(
        "Invalid -rpcallowip subnet specification: 10.0.0.0/33. Valid are a single IP (e.g. 1.2.3.4), a network/netmask (e.g. 1.2.3.4/255.255.255.0) or a network/CIDR (e.g. 1.2.3.4/24).".into()
    ));
}

#[test]
fn binding_follows_rpcbind_only_with_rpcallowip() {
    let port = |http: &HttpServer| {
        http.local_addrs().iter().map(|a| a.ip().to_string()).collect::<Vec<_>>()
    };
    assert_eq!(port(&server(&[])), ["::1", "127.0.0.1"]);
    assert_eq!(port(&server(&["-rpcbind=127.0.0.2"])), ["::1", "127.0.0.1"]);
    assert_eq!(
        port(&server(&["-rpcbind=127.0.0.2", "-rpcbind=[::1]", "-rpcallowip=127.0.0.1"])),
        ["127.0.0.2", "::1"]
    );
    let t = test_args(&["-rpcport=0", "-rpcbind=192.0.2.1", "-rpcallowip=127.0.0.1"]);
    assert_eq!(
        HttpServer::init(&t.args, &resolve_numeric, Arc::new(|| false)).err(),
        Some(InitError::Bind)
    );
}

/// Two nodes on one RPC port: the second one doesn't start.
#[test]
fn a_port_with_a_listener_is_refused() {
    let local = ["-rpcbind=127.0.0.1", "-rpcallowip=127.0.0.1"];
    let first = server(&local);
    let port = format!("-rpcport={}", addr(&first).port());
    let t = test_args(&[&port, local[0], local[1]]);
    let second = HttpServer::init(&t.args, &resolve_numeric, Arc::new(|| false));
    assert_eq!(second.err(), Some(InitError::Bind));
}

#[test]
fn interrupted_servers_refuse_and_stop_after_requests_in_flight() {
    let mut http = server(&[]);
    let (entered, release) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
    let (e, r) = (Arc::clone(&entered), Arc::clone(&release));
    http.register_handler("/slow", true, move |mut req, _| {
        e.wait();
        r.wait();
        req.write_reply(HTTP_OK, b"late");
    });
    http.start();
    let a = addr(&http);
    // An idle connection, open before the interrupt.
    let mut idle = TcpStream::connect(a).unwrap();
    let slow = std::thread::spawn(move || exchange(a, b"GET /slow HTTP/1.1\r\n\r\n"));
    entered.wait();
    http.interrupt();
    let refused = exchange(a, b"GET /slow HTTP/1.1\r\n\r\n");
    assert!(
        refused.starts_with(
            "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/html\r\nConnection: close\r\n"
        ),
        "{refused}"
    );
    let stopper = std::thread::spawn(move || http.stop());
    release.wait();
    // The request in flight is answered before the server stops.
    assert!(slow.join().unwrap().contains("\r\n\r\nlate"));
    stopper.join().unwrap();
    // Stopping closed the idle connection and the listeners.
    idle.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    assert_eq!(idle.read(&mut [0; 1]).unwrap(), 0);
    assert!(TcpStream::connect(a).is_err());
}

#[test]
fn replies_close_while_shutting_down() {
    let t = test_args(&["-rpcport=0"]);
    let mut http = HttpServer::init(&t.args, &resolve_numeric, Arc::new(|| true)).unwrap();
    http.register_handler("/", true, |mut req, _| req.write_reply(HTTP_OK, b"bye"));
    http.start();
    assert_eq!(
        exchange(addr(&http), b"GET / HTTP/1.1\r\n\r\n"),
        "HTTP/1.1 200 OK\r\nConnection: close\r\nDate: X\r\nContent-Length: 3\r\nContent-Type: text/html; charset=ISO-8859-1\r\n\r\nbye<closed>"
    );
    http.interrupt();
    http.stop();
}

/// The idle timeout is paused while a worker answers: a call longer than `-rpcservertimeout`
/// still gets its reply (from libevent 2.1.9, `evhttp` stops reading while a request is
/// handled), while an idle connection beside it is closed.
#[test]
fn the_idle_timeout_waits_for_a_running_call() {
    let mut http = server(&["-rpcservertimeout=1"]);
    http.register_handler("/slow", true, |mut req, _| {
        std::thread::sleep(Duration::from_secs(3));
        req.write_reply(HTTP_OK, b"slow");
    });
    http.start();
    let a = addr(&http);
    let mut idle = TcpStream::connect(a).unwrap();
    idle.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let reply = exchange(a, b"GET /slow HTTP/1.1\r\nConnection: close\r\n\r\n");
    assert!(reply.ends_with("\r\n\r\nslow<closed>"), "{reply}");
    assert_eq!(idle.read(&mut [0; 1]).unwrap(), 0);
    http.interrupt();
    http.stop();
}

/// A worker takes the normal queue's requests before the external users' (Dash's second queue
/// runs only when no other request waits).
#[test]
fn normal_requests_run_before_external_ones() {
    let mut http = server(&["-rpcthreads=1", "-rpcexternaluser=ext"]);
    let (started, release) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
    let order = Arc::new(Mutex::new(Vec::new()));
    {
        let (started, release, order) =
            (Arc::clone(&started), Arc::clone(&release), Arc::clone(&order));
        http.register_handler("/", false, move |mut req, path| {
            if path == "block" {
                started.wait();
                release.wait();
            }
            order.lock().unwrap().push(path.to_owned());
            req.write_reply(HTTP_OK, b"");
        });
    }
    http.start();
    let a = addr(&http);
    let send = |path: &'static str, auth: &'static str| {
        std::thread::spawn(move || {
            let request = format!("GET /{path} HTTP/1.1\r\n{auth}Connection: close\r\n\r\n");
            exchange(a, request.as_bytes())
        })
    };
    let queued = |external: bool| loop {
        let state = http.shared.queue.state.lock().unwrap();
        if !(if external {
            &state.external
        } else {
            &state.queue
        })
        .is_empty()
        {
            break;
        }
        drop(state);
        std::thread::sleep(Duration::from_millis(10));
    };
    // The only worker is busy; an external request ("ext:pw") queues first, then a normal one.
    let blocker = send("block", "");
    started.wait();
    let external = send("external", "Authorization: Basic ZXh0OnB3\r\n");
    queued(true);
    let normal = send("normal", "");
    queued(false);
    release.wait();
    for client in [blocker, external, normal] {
        assert!(client.join().unwrap().starts_with("HTTP/1.1 200 OK"));
    }
    assert_eq!(*order.lock().unwrap(), ["block", "normal", "external"]);
    http.interrupt();
    http.stop();
}
