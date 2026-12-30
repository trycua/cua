//! What the tests that send to a local ingest share.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub type Bodies = Arc<Mutex<Vec<String>>>;

fn read_request(mut s: TcpStream) -> Option<String> {
    s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = s.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_lowercase();
    let len: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    while buf.len() < head_end + len {
        let n = s.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let _ = s.write_all(
        b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
    );
    Some(String::from_utf8_lossy(&buf[head_end..]).into_owned())
}

/// A local ingest: its port, and the body of each request it got.
pub fn mock_ingest() -> (u16, Bodies) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let bodies: Bodies = Arc::default();
    let sink = bodies.clone();
    std::thread::spawn(move || {
        for s in listener.incoming().flatten() {
            if let Some(b) = read_request(s) {
                sink.lock().unwrap().push(b);
            }
        }
    });
    (port, bodies)
}

/// Reporting to the ingest on `port`.
pub fn config(port: u16) -> cua_crash::Config {
    cua_crash::Config {
        dsn: format!("http://publickey@127.0.0.1:{port}/42"),
        release: Some("cua-spaces-desktop@0.0.0-test".into()),
        environment: "local".into(),
        shell: "swift".into(),
        component: "core".into(),
    }
}
