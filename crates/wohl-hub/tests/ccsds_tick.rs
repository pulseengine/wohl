//! wohl#161: in `--ccsds` mode the hub must run its periodic duties
//! (door timeouts, health checks, dispatcher expiry) from an internal
//! tick source. A door-contact sensor reports edges only, so after the
//! "open" packet the stream is silent — exactly the situation in which
//! `door_open_too_long` must still fire.
//!
//! Red before the fix: `run_ccsds_mode` produced no `SensorEvent::Tick`,
//! so the scheduler never dispatched channel 2 (door timeout check).

use relay_ccsds::sensor_wire::{self, SensorPacket};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

// rivet: verifies SWREQ-DIAG-001
#[test]
fn ccsds_mode_fires_door_timeout_without_json_ticks() {
    let dir = std::env::temp_dir().join(format!("wohl-ccsds-tick-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("wohl.yaml");
    std::fs::write(
        &cfg,
        "scheduler:\n  tick_rate_ms: 50\n\ncontacts:\n  - id: 7\n    zone: 1\n    name: front_door\n    max_open_sec: 2\n",
    )
    .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_wohl-hub"))
        .args(["--ccsds", "--config"])
        .arg(&cfg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn wohl-hub");

    // One contact-open packet, then silence. stdin stays OPEN (dropping it
    // would EOF the loop); the timeout must come from the hub's own clock.
    let mut stdin = child.stdin.take().expect("stdin");
    let pkt = SensorPacket {
        device_id: 7,
        sequence: 1,
        sensor_type: sensor_wire::SENSOR_CONTACT,
        quality: 0,
        zone_id: 1,
        value: 1, // open
    };
    let mut buf = [0u8; sensor_wire::PACKET_SIZE];
    sensor_wire::encode_packet(&pkt, &mut buf);
    stdin.write_all(&buf).unwrap();
    stdin.flush().unwrap();

    let stdout = child.stdout.take().expect("stdout");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    // max_open_sec = 2 and a 50 ms tick put the alert at ~5 s (the
    // channel-2 slot fires every 60th tick = every 3 s); 20 s is the
    // generous CI bound, not the expected latency.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut saw = false;
    while Instant::now() < deadline && !saw {
        if let Ok(line) = rx.recv_timeout(Duration::from_millis(200)) {
            saw = line.contains("door_open_too_long");
        }
    }

    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        saw,
        "--ccsds mode never emitted door_open_too_long for a door left \
         open past max_open_sec (wohl#161: no internal tick source)"
    );
}
