//! Presence lane: the controllable bridged endpoint's hold logic and
//! downstream actuator (SWARCH-WOHL-010, SWREQ-MATTER-006/-007).
//!
//! The bridge exposes one controllable On/Off Plug-in Unit endpoint.
//! Commands land here through [`spawn_worker`]'s channel:
//!
//! - **On** forwards downstream immediately and cancels any pending
//!   off-delay.
//! - **Off** starts a configurable off-delay (default 45 min, clamped
//!   to 30–60 min) and forwards only when it expires without an
//!   intervening On. A fresh Off during a running hold restarts the
//!   delay (each absence edge restarts the "no presence for the
//!   configured delay" window).
//! - A **heartbeat** (default 10 min) re-sends the current downstream
//!   target state even without an edge, so a downstream state changed
//!   outside the bridge converges back within one heartbeat period.
//! - A failed downstream call is retried with exponential backoff
//!   (capped at 60 s) and never crashes the worker; the latest target
//!   state always wins over a stale unsent one.
//!
//! The downstream endpoint address, input name and credentials come
//! only from an owner-provisioned runtime configuration file
//! ([`PresenceConfig::load`]); none of them is ever logged.
//!
//! [`HoldMachine`] is pure (no clock, no I/O) so the hold semantics
//! are unit-testable; the worker owns the clock and the actuator.

use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

/// Default off-delay: 45 minutes.
pub const DEFAULT_OFF_DELAY_SECS: u64 = 45 * 60;
/// Allowed off-delay range: 30–60 minutes (SWREQ-MATTER-006).
pub const OFF_DELAY_RANGE_SECS: core::ops::RangeInclusive<u64> = (30 * 60)..=(60 * 60);
/// Default state heartbeat: 10 minutes (SWREQ-MATTER-007).
pub const DEFAULT_HEARTBEAT_SECS: u64 = 10 * 60;

/// Runtime configuration for the presence lane, loaded from an
/// owner-provisioned file outside the repository. Plain `key = value`
/// lines, `#` comments. Keys: `url`, `input`, `user`, `pass`,
/// `off_delay_secs`, `heartbeat_secs`.
#[derive(Clone)]
pub struct PresenceConfig {
    /// Downstream controller base URL, e.g. `http://<host>` (LAN).
    pub url: String,
    /// Name of the downstream automation input to drive.
    pub input: String,
    /// Optional HTTP Basic credentials.
    pub user: Option<String>,
    pub pass: Option<String>,
    /// Optional second input pulsed after every successful state send,
    /// for a downstream liveness watchdog (SWREQ-MATTER-008): no pulse
    /// for the downstream's watchdog window means the bridge (or its
    /// path) is dead, and the downstream falls back to present.
    pub hb_input: Option<String>,
    pub off_delay_secs: u64,
    pub heartbeat_secs: u64,
}

// Deliberately no Debug derive: a {:?} of the config in a log line or
// panic message would leak the URL and credentials.
impl core::fmt::Debug for PresenceConfig {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PresenceConfig")
            .field("off_delay_secs", &self.off_delay_secs)
            .field("heartbeat_secs", &self.heartbeat_secs)
            .finish_non_exhaustive()
    }
}

impl PresenceConfig {
    /// Load from `path`. `Ok(None)` when the file does not exist (the
    /// presence lane is simply not provisioned); `Err` on a present
    /// but unparseable file, so a provisioning typo is loud rather
    /// than a silently dead lane.
    pub fn load(path: &Path) -> Result<Option<Self>, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("presence config unreadable: {e}")),
        };
        let mut url = None;
        let mut input = None;
        let mut user = None;
        let mut pass = None;
        let mut hb_input = None;
        let mut off_delay_secs = DEFAULT_OFF_DELAY_SECS;
        let mut heartbeat_secs = DEFAULT_HEARTBEAT_SECS;
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                return Err(format!(
                    "presence config line {}: expected key = value",
                    n + 1
                ));
            };
            let (k, v) = (k.trim(), v.trim().to_string());
            match k {
                "url" => url = Some(v.trim_end_matches('/').to_string()),
                "input" => input = Some(v),
                "user" => user = Some(v),
                "pass" => pass = Some(v),
                "hb_input" => hb_input = Some(v),
                "off_delay_secs" => {
                    off_delay_secs = v.parse().map_err(|_| {
                        format!("presence config line {}: bad off_delay_secs", n + 1)
                    })?
                }
                "heartbeat_secs" => {
                    heartbeat_secs = v.parse().map_err(|_| {
                        format!("presence config line {}: bad heartbeat_secs", n + 1)
                    })?
                }
                other => {
                    return Err(format!(
                        "presence config line {}: unknown key {other}",
                        n + 1
                    ));
                }
            }
        }
        let url = url.ok_or("presence config: missing url")?;
        let input = input.ok_or("presence config: missing input")?;
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err("presence config: url must start with http:// or https://".into());
        }
        // Clamp instead of refusing: a slightly out-of-range delay is an
        // owner intent worth honoring at the nearest allowed value, and
        // the clamp is observable in the worker's startup log line.
        // WOHL_PRESENCE_ALLOW_SHORT_DELAYS is a TEST-ONLY escape so the
        // CI interop harness can run the hold in seconds; production
        // deployments must not set it.
        let off_delay_secs = if std::env::var_os("WOHL_PRESENCE_ALLOW_SHORT_DELAYS").is_some() {
            off_delay_secs.max(1)
        } else {
            off_delay_secs
                .max(*OFF_DELAY_RANGE_SECS.start())
                .min(*OFF_DELAY_RANGE_SECS.end())
        };
        Ok(Some(Self {
            url,
            input,
            user,
            pass,
            hb_input,
            off_delay_secs,
            heartbeat_secs: heartbeat_secs.max(1),
        }))
    }

    /// The config path: `$WOHL_PRESENCE_CONFIG`, else
    /// `/etc/wohl/presence.conf`.
    pub fn default_path() -> std::path::PathBuf {
        std::env::var_os("WOHL_PRESENCE_CONFIG")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("/etc/wohl/presence.conf"))
    }
}

/// Pure hold state machine. Times are seconds on the caller's
/// monotonic clock; the machine never reads a clock itself.
///
/// Before the first command the presence state is UNKNOWN, and unknown
/// defaults to present (SWREQ-MATTER-008, owner decision 2026-12-04):
/// the downstream rooms must heat on their normal schedule rather than
/// stay in eco on data the bridge does not have. Only a real command
/// may ever assert "away".
#[derive(Debug)]
pub struct HoldMachine {
    /// `None` until the first Matter command after boot: presence
    /// unknown. Unknown targets present; it never asserts away.
    commanded: Option<bool>,
    pending_off_at: Option<u64>,
    last_sent_at: Option<u64>,
    off_delay_secs: u64,
    heartbeat_secs: u64,
}

impl HoldMachine {
    pub fn new(off_delay_secs: u64, heartbeat_secs: u64) -> Self {
        Self {
            commanded: None,
            pending_off_at: None,
            last_sent_at: None,
            off_delay_secs,
            heartbeat_secs,
        }
    }

    /// The state the downstream input should currently hold: on while
    /// commanded on, still on while an off-delay is pending, and on
    /// while presence is unknown (present-by-default).
    pub fn target(&self) -> bool {
        self.commanded.unwrap_or(true) || self.pending_off_at.is_some()
    }

    /// The commanded (Matter-visible) state. Unknown reads as on, the
    /// same present-by-default the downstream target uses.
    pub fn commanded(&self) -> bool {
        self.commanded.unwrap_or(true)
    }

    /// Apply an accepted OnOff command. Returns the state to send
    /// downstream now, if any.
    pub fn command(&mut self, on: bool, now: u64) -> Option<bool> {
        if on {
            self.commanded = Some(true);
            self.pending_off_at = None;
            self.last_sent_at = Some(now);
            Some(true)
        } else {
            let was_on_downstream = self.target();
            self.commanded = Some(false);
            if was_on_downstream {
                self.pending_off_at = Some(now + self.off_delay_secs);
            }
            None
        }
    }

    /// Advance time. Returns the state to send downstream now, if any
    /// (an expired hold's Off, or a heartbeat re-send).
    pub fn tick(&mut self, now: u64) -> Option<bool> {
        // No let-chain: the MSRV toolchain (1.87) predates their stabilization.
        if self.pending_off_at.is_some_and(|t| now >= t) {
            self.pending_off_at = None;
            self.last_sent_at = Some(now);
            return Some(false);
        }
        match self.last_sent_at {
            Some(sent) if now.saturating_sub(sent) < self.heartbeat_secs => None,
            _ => {
                self.last_sent_at = Some(now);
                Some(self.target())
            }
        }
    }

    /// Seconds until the next scheduled event (hold expiry or
    /// heartbeat), at least 1.
    pub fn next_wake_in(&self, now: u64) -> u64 {
        let hold = self.pending_off_at.map(|t| t.saturating_sub(now));
        let beat = match self.last_sent_at {
            Some(sent) => (sent + self.heartbeat_secs).saturating_sub(now),
            None => 0,
        };
        hold.into_iter().chain([beat]).min().unwrap_or(beat).max(1)
    }
}

/// The downstream call, abstracted for tests.
pub trait Actuator: Send {
    /// Drive the downstream input to `on`. An `Err` is logged and
    /// retried by the worker; it must not panic.
    fn send(&self, on: bool) -> Result<(), String>;

    /// Pulse the liveness watchdog input, if one is configured
    /// (SWREQ-MATTER-008). Best-effort: the worker logs an `Err` but
    /// never retries it — a missing pulse makes the downstream
    /// watchdog fall back to present, which is the safe direction.
    fn pulse(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Blocking HTTP GET actuator:
/// `GET {url}/dev/sps/io/{input}/{On|Off}`, optional HTTP Basic auth,
/// 5 s connect/read timeouts, success on any 2xx status.
pub struct HttpActuator {
    config: PresenceConfig,
}

impl HttpActuator {
    pub fn new(config: PresenceConfig) -> Self {
        Self { config }
    }
}

impl HttpActuator {
    /// One blocking GET `{base_path}/dev/sps/io/{input}/{cmd}`.
    fn get_io(&self, input: &str, cmd: &str) -> Result<(), String> {
        let c = &self.config;
        let rest = c
            .url
            .strip_prefix("http://")
            .ok_or("only http:// is supported on the LAN path")?;
        let (host_port, base_path) = match rest.split_once('/') {
            Some((hp, p)) => (hp, format!("/{p}")),
            None => (rest, String::new()),
        };
        let addr = if host_port.contains(':') {
            host_port.to_string()
        } else {
            format!("{host_port}:80")
        };
        let path = format!("{base_path}/dev/sps/io/{input}/{cmd}");

        let mut req = format!("GET {path} HTTP/1.1\r\nHost: {host_port}\r\n");
        if let (Some(u), Some(p)) = (&c.user, &c.pass) {
            req.push_str(&format!(
                "Authorization: Basic {}\r\n",
                base64(format!("{u}:{p}").as_bytes())
            ));
        }
        req.push_str("Connection: close\r\n\r\n");

        let timeout = Duration::from_secs(5);
        let sock_addr = std::net::ToSocketAddrs::to_socket_addrs(&addr)
            .map_err(|e| format!("resolve failed: {e}"))?
            .next()
            .ok_or("resolve returned no address")?;
        let mut stream =
            TcpStream::connect_timeout(&sock_addr, timeout).map_err(|e| format!("connect: {e}"))?;
        stream.set_read_timeout(Some(timeout)).ok();
        stream.set_write_timeout(Some(timeout)).ok();
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("write: {e}"))?;
        // Read until the status line is complete: a single read may
        // return a partial first segment on a slow or split delivery.
        let mut status_line = [0u8; 64];
        let mut n = 0;
        loop {
            let got = stream
                .read(&mut status_line[n..])
                .map_err(|e| format!("read: {e}"))?;
            n += got;
            if got == 0 || n == status_line.len() || status_line[..n].contains(&b'\n') {
                break;
            }
        }
        let head = String::from_utf8_lossy(&status_line[..n]);
        let code = head
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or_else(|| "malformed HTTP status line".to_string())?;
        if (200..300).contains(&code) {
            Ok(())
        } else {
            Err(format!("downstream answered HTTP {code}"))
        }
    }
}

impl Actuator for HttpActuator {
    fn send(&self, on: bool) -> Result<(), String> {
        let input = self.config.input.clone();
        self.get_io(&input, if on { "On" } else { "Off" })
    }

    fn pulse(&self) -> Result<(), String> {
        match &self.config.hb_input {
            Some(hb) => {
                let hb = hb.clone();
                self.get_io(&hb, "Pulse")
            }
            None => Ok(()),
        }
    }
}

/// Standard base64 (RFC 4648, with padding) — hand-rolled to keep the
/// crate dependency-free on the default feature set.
fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Spawn the presence worker thread: it owns the [`HoldMachine`] and
/// the actuator, consumes OnOff commands from `rx`, and drives hold
/// expiry, the heartbeat and the retry/backoff loop. It never panics
/// on actuator failures and runs for the life of the process.
#[cfg(feature = "rs-matter-backend")]
pub fn spawn_worker(
    config: PresenceConfig,
    actuator: Box<dyn Actuator>,
    rx: std::sync::mpsc::Receiver<bool>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Instant;

    log::info!(
        "[wohl-presence] lane enabled: off_delay={}s heartbeat={}s",
        config.off_delay_secs,
        config.heartbeat_secs
    );
    std::thread::Builder::new()
        .name("wohl-presence".into())
        .spawn(move || {
            let start = Instant::now();
            let now_s = move || start.elapsed().as_secs();
            let mut machine = HoldMachine::new(config.off_delay_secs, config.heartbeat_secs);
            let mut unsent: Option<bool> = None;
            let mut attempts: u32 = 0;
            let mut retry_at: u64 = 0;
            loop {
                let now = now_s();
                // Wake for the machine's next event or the next retry,
                // whichever is sooner.
                let mut wait = machine.next_wake_in(now);
                if unsent.is_some() {
                    wait = wait.min(retry_at.saturating_sub(now).max(1));
                }
                match rx.recv_timeout(Duration::from_secs(wait)) {
                    Ok(on) => {
                        log::info!("[wohl-presence] command: {}", if on { "On" } else { "Off" });
                        if let Some(send) = machine.command(on, now_s()) {
                            unsent = Some(send);
                            attempts = 0;
                            retry_at = 0;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        log::warn!("[wohl-presence] command channel closed; worker exiting");
                        return;
                    }
                }
                let now = now_s();
                if let Some(send) = machine.tick(now) {
                    // The freshest target wins over a stale unsent value.
                    unsent = Some(send);
                    if attempts == 0 {
                        retry_at = 0;
                    }
                }
                // No let-chain: the MSRV toolchain (1.87) predates their stabilization.
                if let (Some(state), true) = (unsent, now >= retry_at) {
                    match actuator.send(state) {
                        Ok(()) => {
                            log::info!(
                                "[wohl-presence] downstream set {}",
                                if state { "On" } else { "Off" }
                            );
                            unsent = None;
                            attempts = 0;
                            // Liveness pulse for the downstream watchdog
                            // (SWREQ-MATTER-008): best-effort, no retry —
                            // a missing pulse fails toward present.
                            if let Err(e) = actuator.pulse() {
                                eprintln!("[TMPDEBUG] pulse ERR: {e}");
                                log::warn!("[wohl-presence] watchdog pulse failed: {e}");
                            } else {
                                eprintln!("[TMPDEBUG] pulse ok");
                            }
                        }
                        Err(e) => {
                            attempts = attempts.saturating_add(1);
                            let backoff = 1u64 << attempts.min(6); // 2..64 s
                            retry_at = now + backoff.min(60);
                            log::warn!(
                                "[wohl-presence] downstream call failed (attempt {attempts}, retry in {}s): {e}",
                                retry_at - now
                            );
                        }
                    }
                }
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DELAY: u64 = 2700; // 45 min
    const BEAT: u64 = 600; // 10 min

    fn machine() -> HoldMachine {
        HoldMachine::new(DELAY, BEAT)
    }

    // rivet: verifies SWREQ-MATTER-006
    #[test]
    fn on_forwards_immediately() {
        let mut m = machine();
        assert_eq!(m.command(true, 100), Some(true));
        assert!(m.commanded());
        assert!(m.target());
    }

    /// Tick `m` once per second over `from..=to` and return the time
    /// of the first downstream Off, if any. Heartbeat re-sends of On
    /// are expected along the way and ignored.
    fn first_off(m: &mut HoldMachine, from: u64, to: u64) -> Option<u64> {
        (from..=to).find(|&t| m.tick(t) == Some(false))
    }

    // rivet: verifies SWREQ-MATTER-006
    #[test]
    fn off_does_not_forward_before_the_hold_expires() {
        let mut m = machine();
        m.command(true, 0);
        assert_eq!(m.command(false, 10), None, "Off must not forward at once");
        assert!(m.target(), "downstream stays on during the hold");
        assert!(!m.commanded(), "but the commanded state is off");
        // Scanning every second: the first (and only) downstream Off
        // lands exactly at hold expiry; heartbeats before it re-send On.
        assert_eq!(first_off(&mut m, 11, 10 + DELAY + BEAT), Some(10 + DELAY));
        assert!(!m.target());
    }

    // rivet: verifies SWREQ-MATTER-006
    #[test]
    fn on_during_the_hold_cancels_it() {
        let mut m = machine();
        m.command(true, 0);
        m.command(false, 10);
        assert_eq!(m.command(true, 20), Some(true), "On forwards and cancels");
        // Far past the cancelled deadline: no Off may ever appear.
        assert_eq!(first_off(&mut m, 21, 10 + 2 * DELAY), None);
        assert!(m.target());
    }

    // rivet: verifies SWREQ-MATTER-006
    #[test]
    fn a_fresh_off_restarts_the_hold_window() {
        let mut m = machine();
        m.command(true, 0);
        m.command(false, 10);
        m.command(true, 20);
        m.command(false, 1000);
        // The old deadline (10 + DELAY) no longer applies; the Off
        // lands at the restarted window's expiry.
        assert_eq!(
            first_off(&mut m, 1001, 1000 + DELAY + BEAT),
            Some(1000 + DELAY)
        );
    }

    // rivet: verifies SWREQ-MATTER-006
    #[test]
    fn off_when_already_off_downstream_starts_no_hold() {
        let mut m = machine();
        // Establish a KNOWN off: command Off (from unknown-present this
        // starts a hold) and let the hold expire.
        m.command(false, 0);
        assert_eq!(first_off(&mut m, 1, DELAY + BEAT), Some(DELAY));
        assert!(!m.target());
        // A second Off on a known-off downstream starts no new hold:
        // the next tick is a heartbeat re-sending Off, not an expiry.
        assert_eq!(m.command(false, DELAY + 5), None);
        assert_eq!(m.next_wake_in(DELAY + 5), BEAT - 5, "heartbeat, no hold");
    }

    // rivet: verifies SWREQ-MATTER-008
    #[test]
    fn unknown_presence_targets_present() {
        let m = machine();
        assert!(m.target(), "no data yet: present-by-default");
        assert!(m.commanded(), "Matter-visible state reads on, not away");
    }

    // rivet: verifies SWREQ-MATTER-008
    #[test]
    fn unknown_presence_never_sends_away() {
        let mut m = machine();
        // Scan a long unknown period: every emitted state is On.
        assert_eq!(first_off(&mut m, 0, 4 * BEAT), None);
    }

    // rivet: verifies SWREQ-MATTER-008
    #[test]
    fn first_off_command_from_unknown_gets_the_hold() {
        let mut m = machine();
        // Unknown counts as present downstream, so the first Off is an
        // away edge and must honor the off-delay, not drop eco at once.
        assert_eq!(m.command(false, 7), None);
        assert!(m.target(), "hold keeps downstream on");
        assert_eq!(first_off(&mut m, 8, 7 + DELAY + BEAT), Some(7 + DELAY));
    }

    // rivet: verifies SWREQ-MATTER-007
    #[test]
    fn heartbeat_resends_current_state_without_an_edge() {
        let mut m = machine();
        m.command(true, 0);
        assert_eq!(m.tick(BEAT - 1), None, "not due yet");
        assert_eq!(m.tick(BEAT), Some(true), "heartbeat re-sends On");
        assert_eq!(m.tick(BEAT + 1), None, "sent; next beat in a full period");
        assert_eq!(m.tick(2 * BEAT), Some(true));
    }

    // rivet: verifies SWREQ-MATTER-007
    #[test]
    fn heartbeat_during_a_hold_resends_on() {
        let mut m = machine();
        m.command(true, 0);
        m.command(false, 10);
        // Inside the hold the downstream target is still On.
        assert_eq!(m.tick(BEAT), Some(true), "hold keeps downstream on");
    }

    // rivet: verifies SWREQ-MATTER-007
    // rivet: verifies SWREQ-MATTER-008
    #[test]
    fn first_tick_sends_initial_state() {
        let mut m = machine();
        // Nothing ever sent and no data yet: the first tick aligns
        // downstream at boot to PRESENT, never to away (a restart while
        // the input was Off must not latch the rooms in eco).
        assert_eq!(m.tick(0), Some(true));
    }

    #[test]
    fn next_wake_tracks_hold_and_heartbeat() {
        let mut m = machine();
        m.command(true, 0);
        assert_eq!(m.next_wake_in(0), BEAT);
        m.command(false, 10);
        // Hold at 10+DELAY, heartbeat at 0+BEAT: heartbeat is sooner.
        assert_eq!(m.next_wake_in(10), BEAT - 10);
        let _ = m.tick(BEAT);
        // After the beat (sent at BEAT): the next heartbeat at 2*BEAT
        // is still sooner than the hold expiry at 10 + DELAY.
        assert_eq!(m.next_wake_in(BEAT + 1), BEAT - 1);
    }

    #[test]
    fn config_load_parses_and_clamps() {
        let dir = std::env::temp_dir().join("wohl-presence-test-config");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("presence.conf");
        std::fs::write(
            &path,
            "# test\nurl = http://127.0.0.1:8080/\ninput = VI_Test\nuser = u\npass = p\noff_delay_secs = 60\nheartbeat_secs = 5\n",
        )
        .unwrap();
        let c = PresenceConfig::load(&path).unwrap().unwrap();
        assert_eq!(c.url, "http://127.0.0.1:8080", "trailing slash stripped");
        assert_eq!(c.input, "VI_Test");
        assert_eq!(
            c.off_delay_secs,
            *OFF_DELAY_RANGE_SECS.start(),
            "60s clamps up to the 30-min floor"
        );
        assert_eq!(c.heartbeat_secs, 5);
        assert_eq!(c.hb_input, None, "hb_input is optional");
        std::fs::remove_file(&path).unwrap();
    }

    // rivet: verifies SWREQ-MATTER-008
    #[test]
    fn config_hb_input_parses_and_pulse_is_noop_without_it() {
        let dir = std::env::temp_dir().join("wohl-presence-test-config3");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("presence.conf");
        std::fs::write(
            &path,
            "url = http://127.0.0.1:9\ninput = VI_Test\nhb_input = VI_TestHB\n",
        )
        .unwrap();
        let c = PresenceConfig::load(&path).unwrap().unwrap();
        assert_eq!(c.hb_input.as_deref(), Some("VI_TestHB"));
        std::fs::remove_file(&path).unwrap();

        // Without hb_input a pulse is Ok(()) and makes no network call
        // (port 9 would refuse; Ok proves it never connected).
        let mut no_hb = c.clone();
        no_hb.hb_input = None;
        assert_eq!(HttpActuator::new(no_hb).pulse(), Ok(()));
    }

    #[test]
    fn config_missing_file_is_none_not_error() {
        assert!(
            PresenceConfig::load(Path::new("/nonexistent/wohl/presence.conf"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn config_present_but_broken_is_an_error() {
        let dir = std::env::temp_dir().join("wohl-presence-test-config2");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("presence.conf");
        std::fs::write(&path, "url = http://h\n").unwrap();
        assert!(
            PresenceConfig::load(&path).is_err(),
            "missing input is loud"
        );
        std::fs::write(&path, "nonsense line\n").unwrap();
        assert!(PresenceConfig::load(&path).is_err());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn config_debug_leaks_no_values() {
        let c = PresenceConfig {
            url: "http://secret-host".into(),
            input: "secret-input".into(),
            user: Some("secret-user".into()),
            pass: Some("secret-pass".into()),
            hb_input: Some("secret-hb".into()),
            off_delay_secs: DEFAULT_OFF_DELAY_SECS,
            heartbeat_secs: DEFAULT_HEARTBEAT_SECS,
        };
        let s = format!("{c:?}");
        for leak in [
            "secret-host",
            "secret-input",
            "secret-user",
            "secret-pass",
            "secret-hb",
        ] {
            assert!(!s.contains(leak), "Debug output leaked {leak}: {s}");
        }
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        assert_eq!(base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(b"user:pass"), "dXNlcjpwYXNz");
    }
}

#[cfg(test)]
mod actuator_wire {
    //! The HTTP actuator against a real socket: path shapes and the
    //! full send+pulse cycle under a server that drains its requests.
    use super::*;
    use std::io::{BufRead as _, BufReader};
    use std::net::TcpListener;

    /// Accept `iters` connections; read the request line, drain the
    /// remaining headers (an undrained close can RST the response away),
    /// respond 200, and record each path.
    fn serve(iters: usize) -> (u16, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            let mut paths = Vec::new();
            for _ in 0..iters {
                let (mut s, _) = listener.accept().unwrap();
                let mut r = BufReader::new(&s);
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                let mut hdr = String::new();
                while r.read_line(&mut hdr).is_ok() {
                    if hdr == "\r\n" || hdr == "\n" || hdr.is_empty() {
                        break;
                    }
                    hdr.clear();
                }
                paths.push(line.split_whitespace().nth(1).unwrap_or("?").to_string());
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOn"
                );
            }
            paths
        });
        (port, h)
    }

    fn actuator(port: u16) -> HttpActuator {
        HttpActuator::new(PresenceConfig {
            url: format!("http://127.0.0.1:{port}"),
            input: "VI_Test".into(),
            user: None,
            pass: None,
            hb_input: Some("VI_TestHB".into()),
            off_delay_secs: DEFAULT_OFF_DELAY_SECS,
            heartbeat_secs: DEFAULT_HEARTBEAT_SECS,
        })
    }

    // rivet: verifies SWREQ-MATTER-008
    #[test]
    fn send_then_pulse_hit_the_expected_paths() {
        let (port, h) = serve(2);
        let a = actuator(port);
        a.send(true).unwrap();
        a.pulse().unwrap();
        assert_eq!(
            h.join().unwrap(),
            vec!["/dev/sps/io/VI_Test/On", "/dev/sps/io/VI_TestHB/Pulse"]
        );
    }

    // rivet: verifies SWREQ-MATTER-008
    #[test]
    fn repeated_send_pulse_cycles_lose_nothing() {
        const N: usize = 200;
        let (port, h) = serve(2 * N);
        let a = actuator(port);
        for i in 0..N {
            a.send(true).unwrap_or_else(|e| panic!("send {i}: {e}"));
            a.pulse().unwrap_or_else(|e| panic!("pulse {i}: {e}"));
        }
        let paths = h.join().unwrap();
        let pulses = paths.iter().filter(|p| p.ends_with("/Pulse")).count();
        assert_eq!(pulses, N, "every cycle's pulse must arrive");
    }
}
