use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::sync::Barrier;

use super::*;
use crate::net::resolve_numeric;
use crate::server::Command;
use crate::testutil::{FakeControl, test_args};

fn call(addr: SocketAddr, method: &str) -> String {
    post(addr, &format!(r#"{{"method":"{method}","id":1}}"#)).1
}

/// The status and the body of a request with `-rpcuser=u -rpcpassword=p`, its connection closed
/// after the reply.
fn post(addr: SocketAddr, body: &str) -> (u16, String) {
    let request = format!(
        "POST / HTTP/1.1\r\nAuthorization: Basic dTpw\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(addr).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    let (head, body) = reply.split_once("\r\n\r\n").unwrap();
    assert_eq!(head.contains("Content-Type: application/json"), !body.is_empty(), "{head}");
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    assert_eq!(head.contains("Content-Length: "), status != 204, "{head}");
    (status, body.to_owned())
}

/// A server that answers `uptime` with 100.
fn serve(option: &str, commands: impl FnOnce(&RpcServer), test: impl FnOnce(SocketAddr)) {
    serve_warming(
        option,
        |server| {
            commands(server);
            server.set_warmup_finished();
        },
        test,
    );
}

/// [`serve`], still in warmup unless `commands` ends it.
fn serve_warming(option: &str, commands: impl FnOnce(&RpcServer), test: impl FnOnce(SocketAddr)) {
    let t = test_args(&["-rpcport=0", "-rpcuser=u", "-rpcpassword=p", option]);
    let server = Arc::new(RpcServer::new(Arc::new(FakeControl::default())));
    crate::commands::register_control_commands(&server);
    commands(&server);
    server.start();
    let mut http = HttpServer::init(&t.args, &resolve_numeric, Arc::new(|| false)).unwrap();
    let rpc = HttpRpc::start(Arc::clone(&server), &http, &t.args).unwrap();
    http.start();
    test(*http.local_addrs().iter().find(|a| a.is_ipv4()).unwrap());
    server.interrupt();
    http.interrupt();
    rpc.stop(&http);
    http.stop();
}

/// Calls run side by side: one that waits does not hold up the others (Core's workers share
/// nothing but the command table).
#[test]
fn a_running_call_does_not_block_others() {
    let (entered, release) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
    let (e, r) = (Arc::clone(&entered), Arc::clone(&release));
    let wait = Command::new("waitfornewblock", move |_| {
        e.wait();
        r.wait();
        Ok(UniValue::Null)
    });
    serve(
        "-rpcthreads=2",
        |server| server.append_command(wait),
        |addr| {
            let waiting = std::thread::spawn(move || call(addr, "waitfornewblock"));
            entered.wait();
            assert!(call(addr, "uptime").starts_with(r#"{"result":100,"error":null"#));
            release.wait();
            assert_eq!(waiting.join().unwrap(), "{\"result\":null,\"error\":null,\"id\":1}\n");
        },
    );
}

/// Requests of the version 2.0 beside the legacy ones: which member the reply has, its status, and
/// what is not answered.
// Core: test/functional/interface_rpc.py
#[test]
fn a_request_is_answered_in_its_version() {
    const MISSING: &str = r#""error":{"code":-32601,"message":"Method not found"}"#;
    const NO_METHOD: &str = r#""error":{"code":-32600,"message":"Missing method"}"#;
    const VERSION: &str = r#""error":{"code":-32600,"message":"JSON-RPC version not supported"}"#;
    let same = |status, request: &str, reply: String| (status, request.to_owned(), reply + "\n");
    let silent = |request: &str| (204, request.to_owned(), String::new());
    let cases = [
        same(
            200,
            r#"{"method":"uptime","id":1}"#,
            r#"{"result":100,"error":null,"id":1}"#.into(),
        ),
        same(200, r#"{"method":"uptime"}"#, r#"{"result":100,"error":null}"#.into()),
        same(
            200,
            r#"{"jsonrpc":"1.0","method":"uptime","id":"a"}"#,
            r#"{"result":100,"error":null,"id":"a"}"#.into(),
        ),
        same(404, r#"{"method":"no","id":1}"#, format!(r#"{{"result":null,{MISSING},"id":1}}"#)),
        same(
            200,
            r#"{"jsonrpc":"2.0","method":"uptime","id":1}"#,
            r#"{"jsonrpc":"2.0","result":100,"id":1}"#.into(),
        ),
        // A null is an id.
        same(
            200,
            r#"{"jsonrpc":"2.0","method":"uptime","id":null}"#,
            r#"{"jsonrpc":"2.0","result":100,"id":null}"#.into(),
        ),
        same(
            200,
            r#"{"jsonrpc":"2.0","method":"no","id":1}"#,
            format!(r#"{{"jsonrpc":"2.0",{MISSING},"id":1}}"#),
        ),
        silent(r#"{"jsonrpc":"2.0","method":"uptime"}"#),
        silent(r#"{"jsonrpc":"2.0","method":"no"}"#),
        // What is no request is refused by HTTP in either version.
        same(400, r#"{"jsonrpc":"2.0","id":1}"#, format!(r#"{{"jsonrpc":"2.0",{NO_METHOD},"id":1}}"#)),
        same(400, r#"{"jsonrpc":"3.0","method":"uptime"}"#, format!(r#"{{"result":null,{VERSION}}}"#)),
        same(
            400,
            r#"{"jsonrpc":2,"method":"uptime","id":1}"#,
            r#"{"result":null,"error":{"code":-32600,"message":"jsonrpc field must be a string"},"id":1}"#
                .into(),
        ),
        same(200, "[]", "[]".into()),
        silent(r#"[{"jsonrpc":"2.0","method":"uptime"},{"jsonrpc":"2.0"}]"#),
        same(
            200,
            r#"[{"jsonrpc":"2.0","method":"uptime"},{"jsonrpc":"2.0","method":"no","id":2},{"method":"uptime"},{"jsonrpc":"2.1","id":4}]"#,
            format!(
                r#"[{{"jsonrpc":"2.0",{MISSING},"id":2}},{{"result":100,"error":null}},{{"result":null,{VERSION},"id":4}}]"#
            ),
        ),
        // Core reads each element into the same request.
        same(
            200,
            r#"[5,{"jsonrpc":"2.0","method":"uptime","id":2},5]"#,
            {
                let error = r#""error":{"code":-32600,"message":"Invalid Request object"}"#;
                format!(
                    r#"[{{"result":null,{error},"id":null}},{{"jsonrpc":"2.0","result":100,"id":2}},{{"jsonrpc":"2.0",{error},"id":2}}]"#
                )
            },
        ),
    ];
    serve(
        "-rpcthreads=1",
        |_| {},
        |addr| {
            for (status, request, reply) in cases {
                assert_eq!(post(addr, &request), (status, reply), "{request}");
            }
        },
    );
}

/// During warmup, and to a user with a whitelist: a request of the version 2.0 is refused as a
/// legacy one is, but its error comes with the status 200, and to a notification with none.
// Core: httprpc.cpp:247-288
#[test]
fn warmup_and_whitelist_answer_in_the_version() {
    let warming = r#""error":{"code":-28,"message":"RPC server started"}"#;
    serve_warming(
        "-rpcthreads=1",
        |_| {},
        |addr| {
            for (request, status, reply) in [
                (
                    r#"{"method":"uptime","id":1}"#,
                    500,
                    format!(r#"{{"result":null,{warming},"id":1}}"#),
                ),
                (
                    r#"{"jsonrpc":"2.0","method":"uptime","id":1}"#,
                    200,
                    format!(r#"{{"jsonrpc":"2.0",{warming},"id":1}}"#),
                ),
                (r#"{"jsonrpc":"2.0","method":"uptime"}"#, 204, String::new()),
            ] {
                let reply = if reply.is_empty() {
                    reply
                } else {
                    reply + "\n"
                };
                assert_eq!(post(addr, request), (status, reply), "{request}");
            }
        },
    );

    let not_an_object = concat!(
        r#"{"result":null,"error":{"code":-32600,"message":"Invalid Request object"},"id":null}"#,
        "\n"
    );
    serve(
        "-rpcwhitelist=u:uptime",
        |_| {},
        |addr| {
            for (request, status, reply) in [
                (r#"{"jsonrpc":"2.0","method":"uptime"}"#, 204, ""),
                (r#"{"jsonrpc":"2.0","method":"help"}"#, 403, ""),
                (
                    r#"[{"jsonrpc":"2.0","method":"uptime"},{"jsonrpc":"2.0","method":"help"}]"#,
                    403,
                    "",
                ),
                (r#"[{"jsonrpc":"2.0","method":"uptime"},5]"#, 400, not_an_object),
            ] {
                assert_eq!(post(addr, request), (status, reply.to_owned()), "{request}");
            }
        },
    );
}
