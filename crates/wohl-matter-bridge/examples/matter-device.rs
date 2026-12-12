//! Run the wohl Matter bridge as a real commissionable Matter device, for
//! INTEROP testing against an independent controller (chip-tool).
//!
//! This is the falsification test for the verified-core / commissioning work:
//! the CI `wasmtime --invoke 'run()'` gate proves rs-matter agrees with
//! rs-matter; this proves an INDEPENDENT implementation (the official CHIP
//! reference controller) can commission us and read an attribute. If chip-tool
//! cannot, we've found a real spec-divergence bug that CI never would.
//!
//! Build: `cargo build -p wohl-matter-bridge --features rs-matter-backend \
//!            --example matter-device`
//! The device needs per-device commissioning credentials
//! (`$WOHL_COMMISSIONING_CONFIG`, see `wohl_matter_bridge::provisioning`)
//! and opens a commissioning window only when the owner's trigger file
//! (`<state_dir>/open-commissioning`) exists at startup. It exposes a
//! WaterLeakDetector (device type 0x0043) on endpoint 1 with
//! BooleanState (0x0045) StateValue, served from the attribute cache.

use std::path::PathBuf;

use wohl_matter_bridge::{RsMatterBridge, RsMatterConfig};

/// Minimal stderr logger (std-only, no new dependency): without one,
/// every `log::warn!` in the bridge — including the presence worker's
/// actuator and watchdog-pulse failures — is a silent no-op, and the
/// interop harness's device.log cannot show why a lane misbehaved.
struct StderrLog;

impl log::Log for StderrLog {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, r: &log::Record<'_>) {
        eprintln!("[{}] {}", r.level(), r.args());
    }
    fn flush(&self) {}
}

static LOGGER: StderrLog = StderrLog;

fn main() -> std::io::Result<()> {
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
    let state_dir = std::env::var("WOHL_MATTER_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("wohl-matter-interop"));
    std::fs::create_dir_all(&state_dir)?;
    eprintln!("[matter-device] state_dir = {}", state_dir.display());

    let bridge = RsMatterBridge::new(RsMatterConfig {
        state_dir,
        ..Default::default()
    });

    eprintln!(
        "[matter-device] starting commissionable device — owner-provisioned credentials, \
         WaterLeakDetector BooleanState on endpoint 1"
    );
    let Some(handle) = bridge.start_commissioning()? else {
        eprintln!(
            "[matter-device] no commissioning credentials provisioned \
             (set WOHL_COMMISSIONING_CONFIG); refusing to start"
        );
        std::process::exit(3);
    };

    match handle.join() {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => {
            eprintln!("[matter-device] device exited with error: {e:?}");
            std::process::exit(1);
        }
        Err(_) => {
            eprintln!("[matter-device] device thread panicked");
            std::process::exit(2);
        }
    }
}
