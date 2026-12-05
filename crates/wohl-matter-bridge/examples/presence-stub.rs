//! Stub downstream controller for the presence-lane interop test
//! (SWREQ-MATTER-006/-007 verification criteria).
//!
//! Stands in for the building-automation controller the bridge's HTTP
//! actuator drives. The CI matter-interop job runs it on loopback,
//! points the bridge at it via `WOHL_PRESENCE_CONFIG`, and asserts
//! against its observation endpoints.
//!
//! Routes (all GET, HTTP/1.1, single-threaded):
//!   - `/dev/sps/io/<input>/On` | `.../Off` — the actuator's call;
//!     records the state and bumps the call counter. Answers 401
//!     while a failure window (`/fail/<n>`) is armed.
//!   - `/dev/sps/io/<input>/Pulse` — the liveness watchdog pulse
//!     (SWREQ-MATTER-008); bumps the pulse counter only.
//!   - `/state` — current recorded state: `On`, `Off` or `none`.
//!   - `/count` — number of actuator calls accepted so far.
//!   - `/pulses` — number of watchdog pulses received so far.
//!   - `/force/On` | `/force/Off` — set the state out-of-band WITHOUT
//!     counting, simulating a manual override; the heartbeat red
//!     control asserts the bridge repairs this within one period.
//!   - `/fail/<n>` — answer the next `n` actuator calls with 401
//!     (the fail-soft error-path check).
//!
//! Binds 127.0.0.1 on the port in `PRESENCE_STUB_PORT` (default 0 =
//! ephemeral) and prints `LISTENING <port>` on stdout when ready.
//! std-only: no dependencies, no features.

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;

fn respond(stream: &mut std::net::TcpStream, code: u16, reason: &str, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {code} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn main() -> std::io::Result<()> {
    let port: u16 = std::env::var("PRESENCE_STUB_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(0);
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    println!("LISTENING {}", listener.local_addr()?.port());
    // Line-buffered stdout may hold the port back from the harness.
    std::io::Write::flush(&mut std::io::stdout())?;

    let mut state: Option<bool> = None;
    let mut count: u64 = 0;
    let mut pulses: u64 = 0;
    let mut fail_next: u64 = 0;

    for stream in listener.incoming() {
        let mut stream = match stream {
            Ok(s) => s,
            Err(_) => continue,
        };
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        if let Err(e) = reader.read_line(&mut line) {
            // A silently dropped request is indistinguishable from a
            // request that never happened; say so for the harness logs.
            eprintln!("[stub] request read error: {e}");
            continue;
        }
        // Drain the remaining request headers before responding. Closing
        // the socket with unread bytes in the kernel buffer makes TCP
        // send RST instead of FIN, which can discard the response on the
        // client side — an intermittent failure the never-retried
        // watchdog pulse (SWREQ-MATTER-008) cannot absorb.
        let mut hdr = String::new();
        while reader.read_line(&mut hdr).is_ok() {
            if hdr == "\r\n" || hdr == "\n" || hdr.is_empty() {
                break;
            }
            hdr.clear();
        }
        let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
        eprintln!("[stub] {}", path);

        if let Some(rest) = path.strip_prefix("/dev/sps/io/") {
            if rest.ends_with("/Pulse") {
                pulses += 1;
                respond(&mut stream, 200, "OK", "pulsed");
                continue;
            }
            let on = match rest.rsplit_once('/').map(|(_, s)| s) {
                Some("On") => Some(true),
                Some("Off") => Some(false),
                _ => None,
            };
            match on {
                Some(v) if fail_next > 0 => {
                    fail_next -= 1;
                    let _ = v;
                    respond(&mut stream, 401, "Unauthorized", "armed failure");
                }
                Some(v) => {
                    state = Some(v);
                    count += 1;
                    respond(&mut stream, 200, "OK", if v { "On" } else { "Off" });
                }
                None => respond(&mut stream, 404, "Not Found", "bad state"),
            }
        } else if path == "/state" {
            let body = match state {
                Some(true) => "On",
                Some(false) => "Off",
                None => "none",
            };
            respond(&mut stream, 200, "OK", body);
        } else if path == "/count" {
            respond(&mut stream, 200, "OK", &count.to_string());
        } else if path == "/pulses" {
            respond(&mut stream, 200, "OK", &pulses.to_string());
        } else if path == "/force/On" {
            state = Some(true);
            respond(&mut stream, 200, "OK", "forced On");
        } else if path == "/force/Off" {
            state = Some(false);
            respond(&mut stream, 200, "OK", "forced Off");
        } else if let Some(n) = path.strip_prefix("/fail/") {
            match n.parse::<u64>() {
                Ok(n) => {
                    fail_next = n;
                    respond(&mut stream, 200, "OK", "armed");
                }
                Err(_) => respond(&mut stream, 404, "Not Found", "bad count"),
            }
        } else {
            respond(&mut stream, 404, "Not Found", "unknown route");
        }
    }
    Ok(())
}
