//! A streamed body with `Server::with_compression`, over a real connection.
//!
//! * It is chunked, says how it is encoded and that it varies, and decodes to the whole.
//! * One whose source fails partway is cut: the chunked body never ends, encoded or not, so a
//!   client knows it does not have the whole.
#![cfg(feature = "compression")]

use actus::prelude::*;
use futures_util::StreamExt;
use std::io::Read;
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const LINES: i64 = 20_000;

fn line(n: i64) -> String {
    format!("{{\"line\":{n}}}\n")
}

struct Long;

#[controller]
impl Long {
    routes! {
        GET "{lines}" => lines(lines: i64),
    }

    /// `lines` lines, failing after them when they are not [`LINES`].
    pub async fn lines(&self, lines: i64) -> Reply {
        let chunks = futures_util::stream::iter((0..lines).map(|n| Ok(Bytes::from(line(n)))));
        let failed = futures_util::stream::iter((lines != LINES).then_some(())).then(|()| async {
            // A pause, in which what came before is sent.
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            Err(std::io::Error::other("the source is gone"))
        });
        let body = reply::stream(chunks.chain(failed));
        Ok(build_reply()
            .header("Content-Type", "application/json")
            .body(body)
            .done())
    }
}

app_routes! {
    routes {
        "long" => Long,
    }
}

async fn spawn() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server =
        Server::new(init().await.unwrap()).with_compression(actus_server::CompressionLayer::new());
    tokio::spawn(server.run_with_shutdown_listener(listener, std::future::pending::<()>()));
    addr
}

/// `GET /long/{lines}`: the lowercased head, the body without its chunked framing, and whether that
/// framing ended.
async fn get(addr: SocketAddr, lines: i64, accept: &str) -> (String, Vec<u8>, bool) {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let raw = format!(
        "GET /long/{lines} HTTP/1.1\r\nHost: x\r\nAccept-Encoding: {accept}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(raw.as_bytes()).await.unwrap();
    let mut received = Vec::new();
    stream.read_to_end(&mut received).await.unwrap();
    let split = received
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a header terminator");
    let head = String::from_utf8_lossy(&received[..split]).to_ascii_lowercase();
    let (mut rest, mut body) = (&received[split + 4..], Vec::new());
    loop {
        let Some(end) = rest.windows(2).position(|w| w == b"\r\n") else {
            return (head, body, false);
        };
        let size = usize::from_str_radix(std::str::from_utf8(&rest[..end]).unwrap(), 16).unwrap();
        if size == 0 {
            return (head, body, true);
        }
        body.extend_from_slice(&rest[end + 2..end + 2 + size]);
        rest = &rest[end + 2 + size + 2..];
    }
}

fn decoded(encoding: &str, body: &[u8]) -> (String, bool) {
    let mut out = Vec::new();
    let read = match encoding {
        "br" => Read::read_to_end(&mut brotli::Decompressor::new(body, 4096), &mut out),
        "gzip" => Read::read_to_end(&mut flate2::read::GzDecoder::new(body), &mut out),
        _ => Read::read_to_end(&mut &*body, &mut out),
    };
    (String::from_utf8(out).unwrap(), read.is_ok())
}

#[tokio::test]
async fn a_streamed_body_is_encoded_and_decodes_to_the_whole() {
    let addr = spawn().await;
    let whole: String = (0..LINES).map(line).collect();
    for encoding in ["br", "gzip"] {
        let (head, body, ended) = get(addr, LINES, encoding).await;
        assert!(head.starts_with("http/1.1 200"), "{head}");
        assert!(head.contains("transfer-encoding: chunked"), "{head}");
        assert!(
            head.contains(&format!("content-encoding: {encoding}")),
            "{head}"
        );
        assert!(head.contains("vary: accept-encoding"), "{head}");
        assert!(
            ended && body.len() < whole.len() / 2,
            "{} bytes",
            body.len()
        );
        assert_eq!(decoded(encoding, &body), (whole.clone(), true));
    }
    let (head, body, ended) = get(addr, LINES, "identity").await;
    assert!(!head.contains("content-encoding"), "{head}");
    assert_eq!((body, ended), (whole.into_bytes(), true));
}

#[tokio::test]
async fn a_streamed_body_that_fails_never_ends() {
    let addr = spawn().await;
    let begun: String = (0..50).map(line).collect();
    for encoding in ["br", "gzip", "identity"] {
        let (head, body, ended) = get(addr, 50, encoding).await;
        assert!(head.starts_with("http/1.1 200"), "{head}");
        assert!(!ended, "{encoding}: the chunked body ended");
        let (read, whole) = decoded(encoding, &body);
        assert!(begun.starts_with(&read), "{encoding}: {read}");
        assert_eq!(
            whole,
            encoding == "identity",
            "{encoding}: the encoding ended"
        );
    }
}
