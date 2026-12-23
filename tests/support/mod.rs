//! Local servers and a stand-in zwinger, shared by the tests that run a whole eval.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

/// `check` grants every `--require` except one on a path the profile lists under deny_read.
#[allow(dead_code)] // not every test uses it
pub const FAKE_ZWINGER: &str = r#"#!/bin/sh
if [ "$1" = check ]; then
  prof=$2; shift 4
  reqs=""; all=ok
  while [ $# -gt 0 ]; do
    r=$2; shift 2
    acc=${r%%:*}; p=${r#*:}; ok=true
    if grep '^deny_read:' "$prof" | grep -qF "\"$p\""; then ok=false; all=unmet; fi
    reqs="$reqs${reqs:+,}{\"access\":\"$acc\",\"path\":\"$p\",\"allowed\":$ok}"
  done
  echo "{\"schema\":\"zwinger-check/1\",\"result\":\"$all\",\"refusal\":null,\"requires\":[$reqs]}"
  exit 0
fi
shift 3
exec "$@"
"#;

pub type Seen = Arc<Mutex<Vec<String>>>;

/// A server on a thread: `answer(path, request)` gives each whole response.
pub fn serve(answer: impl Fn(&str, &str) -> String + Send + 'static) -> (String, Seen) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Seen::default();
    let log = seen.clone();
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let mut sock = sock.unwrap();
            let slow = std::time::Duration::from_secs(10);
            sock.set_read_timeout(Some(slow)).unwrap();
            let (mut buf, mut chunk) = (Vec::new(), [0u8; 8192]);
            loop {
                let n = sock.read(&mut chunk).unwrap_or(0);
                buf.extend_from_slice(&chunk[..n]);
                if n == 0 || whole(&String::from_utf8_lossy(&buf), buf.len()) {
                    break;
                }
            }
            let text = String::from_utf8_lossy(&buf).to_string();
            let path = text.split(' ').nth(1).unwrap_or("").to_string();
            log.lock().unwrap().push(text.clone());
            let _ = sock.write_all(answer(&path, &text).as_bytes());
        }
    });
    (url, seen)
}

fn whole(text: &str, len: usize) -> bool {
    text.find("\r\n\r\n").is_some_and(|i| {
        let body = text[..i].lines().find_map(|l| {
            let l = l.to_ascii_lowercase();
            l.strip_prefix("content-length:")?.trim().parse().ok()
        });
        len >= i + 4 + body.unwrap_or(0usize)
    })
}

pub fn http(status: &str, body: &str) -> String {
    let len = body.len();
    format!("HTTP/1.1 {status}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}")
}
