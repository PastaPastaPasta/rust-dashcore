//! callers PORT SECONDS N:BODY...: N callers each, one connection a caller, for SECONDS. Prints for each group
//! `calls seconds bytes` and all latencies in ns. A throwaway client for callers_probe.py, never for node/integration.
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::Barrier;
use std::time::{Duration, Instant};

fn call(stream: &mut TcpStream, request: &[u8], buf: &mut Vec<u8>) -> usize {
    stream.write_all(request).unwrap();
    let mut have = 0;
    let mut need = usize::MAX;
    while have < need {
        if buf.len() - have < 65536 {
            buf.resize(buf.len() * 2, 0);
        }
        let n = stream.read(&mut buf[have..]).unwrap();
        assert!(n > 0, "the node closed the connection");
        have += n;
        if need == usize::MAX
            && let Some(end) = buf[..have].windows(4).position(|w| w == b"\r\n\r\n")
        {
            let head = std::str::from_utf8(&buf[..end]).unwrap();
            assert!(head.starts_with("HTTP/1.1 200"), "{head}");
            let length = head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).unwrap();
            need = end + 4 + length.parse::<usize>().unwrap();
        }
    }
    assert_eq!(have, need);
    have
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (port, seconds) = (args[1].clone(), args[2].parse().unwrap());
    let groups: Vec<(usize, &str)> =
        args[3..].iter().map(|a| a.split_once(':').unwrap()).map(|(n, b)| (n.parse().unwrap(), b)).collect();
    let start = Arc::new(Barrier::new(groups.iter().map(|g| g.0).sum()));
    let threads: Vec<Vec<_>> = groups
        .iter()
        .map(|&(n, body)| {
            let request = format!(
                "POST / HTTP/1.1\r\nHost: x\r\nAuthorization: Basic dTpw\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            (0..n)
                .map(|_| {
                    let (request, start, port) = (request.clone(), start.clone(), port.clone());
                    std::thread::spawn(move || {
                        let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
                        stream.set_nodelay(true).unwrap();
                        let mut buf = vec![0; 1 << 18];
                        call(&mut stream, request.as_bytes(), &mut buf);
                        start.wait();
                        let begin = Instant::now();
                        let (mut took, mut bytes) = (Vec::new(), 0);
                        while begin.elapsed() < Duration::from_secs(seconds) {
                            let t = Instant::now();
                            bytes += call(&mut stream, request.as_bytes(), &mut buf);
                            took.push(t.elapsed().as_nanos());
                        }
                        (took, begin.elapsed(), bytes)
                    })
                })
                .collect()
        })
        .collect();
    for group in threads {
        let done: Vec<_> = group.into_iter().map(|t| t.join().expect("a caller ends")).collect();
        let calls: usize = done.iter().map(|d| d.0.len()).sum();
        let rate: f64 = done.iter().map(|d| d.0.len() as f64 / d.1.as_secs_f64()).sum();
        let bytes: usize = done.iter().map(|d| d.2).sum();
        let all: Vec<String> = done.iter().flat_map(|d| &d.0).map(u128::to_string).collect();
        println!("{calls} {rate:.2} {bytes} {}", all.join(","));
    }
}
