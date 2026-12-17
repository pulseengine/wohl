//! SWREQ-DIAG-002 negative controls: the planted stale sensor.
//!
//! A leased contact that stops delivering good-quality evidence must
//! activate its fallback (`sensor_stale`) — both when it goes fully
//! silent and when it keeps sending packets whose CCSDS quality byte is
//! STALE/ERROR (traffic is not evidence; Refs #162).

use relay_ccsds::sensor_wire::{self, SensorPacket};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

fn spawn_hub(tag: &str) -> (Child, ChildStdin, Receiver<String>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("wohl-stale-{}-{}", tag, std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("wohl.yaml");
    std::fs::write(
        &cfg,
        "scheduler:\n  tick_rate_ms: 50\n\ncontacts:\n  - id: 7\n    zone: 1\n    name: front_door\n    max_open_sec: 600\n    staleness_lease_sec: 2\n",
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

    let stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    (child, stdin, rx, dir)
}

fn contact_packet(sequence: u16, quality: u8) -> [u8; sensor_wire::PACKET_SIZE] {
    let pkt = SensorPacket {
        device_id: 7,
        sequence,
        sensor_type: sensor_wire::SENSOR_CONTACT,
        quality,
        zone_id: 1,
        value: 0, // closed — door alerts stay out of the way
    };
    let mut buf = [0u8; sensor_wire::PACKET_SIZE];
    sensor_wire::encode_packet(&pkt, &mut buf);
    buf
}

fn wait_for_stale(rx: &Receiver<String>, deadline: Duration) -> bool {
    let end = Instant::now() + deadline;
    while Instant::now() < end {
        if let Ok(line) = rx.recv_timeout(Duration::from_millis(200))
            && line.contains("sensor_stale")
            && line.contains("\"contact\":7")
        {
            return true;
        }
    }
    false
}

/// The planted stale sensor: one good reading, then silence while the
/// hub's own ticks continue. The lease (2 s) must expire and emit
/// sensor_stale naming contact 7. stdin stays open — the fallback must
/// come from the lease clock, not from EOF.
// rivet: verifies SWREQ-DIAG-002
#[test]
fn stale_sensor_fallback_fires_on_silence() {
    let (mut child, mut stdin, rx, dir) = spawn_hub("silence");

    stdin
        .write_all(&contact_packet(1, sensor_wire::QUALITY_GOOD))
        .unwrap();
    stdin.flush().unwrap();

    let saw = wait_for_stale(&rx, Duration::from_secs(20));

    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        saw,
        "a leased contact that went silent never produced sensor_stale \
         (SWREQ-DIAG-002: stale evidence must activate the fallback)"
    );
}

/// Traffic is not evidence: a sensor that keeps sending packets with a
/// non-GOOD quality byte is still stale. Without the quality gate this
/// test's steady ERROR stream would keep the lease fresh forever.
// rivet: verifies SWREQ-DIAG-002
#[test]
fn stale_sensor_fallback_fires_despite_bad_quality_traffic() {
    let (mut child, mut stdin, rx, dir) = spawn_hub("badq");

    stdin
        .write_all(&contact_packet(1, sensor_wire::QUALITY_GOOD))
        .unwrap();
    stdin.flush().unwrap();

    // Feed ERROR-quality packets continuously from a writer thread while
    // the main thread watches for the stale alert.
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let writer = std::thread::spawn(move || {
        let mut seq: u16 = 2;
        while stop_rx.try_recv().is_err() {
            if stdin
                .write_all(&contact_packet(seq, sensor_wire::QUALITY_ERROR))
                .is_err()
            {
                break;
            }
            let _ = stdin.flush();
            seq = seq.wrapping_add(1);
            std::thread::sleep(Duration::from_millis(100));
        }
        // stdin drops here, after the watcher finished.
    });

    let saw = wait_for_stale(&rx, Duration::from_secs(20));

    let _ = stop_tx.send(());
    let _ = writer.join();
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        saw,
        "a leased contact sending only ERROR-quality packets never \
         produced sensor_stale (quality byte must gate lease evidence)"
    );
}
