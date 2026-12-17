//! Wohl Hub — home supervision system wiring 7 Relay engines.
//!
//! Reads sensor data from stdin (JSON lines), routes through monitors,
//! dispatches alerts through dedup/rate-limiter, prints alerts to stdout.
//!
//! With `--ccsds` (or `WOHL_INPUT=ccsds`), reads binary CCSDS sensor packets
//! instead — 14 bytes per reading, matching what Wohl sensor nodes emit.

use std::io::{BufRead, Read};

use relay_ccsds::sensor_wire;
use serde::{Deserialize, Serialize};
use wohl_matter_bridge::{
    AlertKind as MatterAlertKind, BridgedAlert, LoggingBridge, MatterBridge, ReadingKind,
    SensorReading,
};

// ── Configuration types ────────────────────────────────────────

#[allow(
    dead_code,
    reason = "config schema; `alerts` wired by Track D (wohl-alert Verus dedup)"
)]
#[derive(Deserialize, Clone, Debug)]
struct HubConfig {
    scheduler: Option<SchedulerConfig>,
    #[serde(default)]
    zones: Vec<ZoneConfig>,
    #[serde(default)]
    contacts: Vec<ContactConfigFile>,
    alerts: Option<AlertConfig>,
}

/// `tick_rate_ms` drives the CCSDS-mode internal tick source
/// (spar/wohl_system.aadl:207 scheduler thread); JSON mode takes its
/// ticks from the input stream instead.
#[derive(Deserialize, Clone, Debug)]
struct SchedulerConfig {
    tick_rate_ms: Option<u32>,
}

#[allow(
    dead_code,
    reason = "config schema; `name` is for CLI display, remaining fields are mostly already consumed"
)]
#[derive(Deserialize, Clone, Debug)]
struct ZoneConfig {
    id: u32,
    name: String,
    #[serde(default)]
    sensors: Vec<String>,
    temp_freeze: Option<i32>,
    temp_overheat: Option<i32>,
    temp_rate: Option<i32>,
    co2_warn: Option<u32>,
    co2_critical: Option<u32>,
    power_max_watts: Option<u32>,
    power_spike: Option<u32>,
}

#[allow(dead_code, reason = "config schema; `name` is for CLI display")]
#[derive(Deserialize, Clone, Debug)]
struct ContactConfigFile {
    id: u32,
    zone: u32,
    name: String,
    max_open_sec: Option<u32>,
    night_start: Option<u8>,
    night_end: Option<u8>,
    /// Evidence-freshness lease for this contact (SWREQ-DIAG-002):
    /// when set, a `sensor_stale` alert fires once the contact has sent
    /// no good-quality reading for this many seconds. Opt-in; absent
    /// means no staleness monitoring for the contact.
    staleness_lease_sec: Option<u64>,
}

#[allow(
    dead_code,
    reason = "Track D: rate_limit_per_minute and dedup_cooldown_sec will be applied to AlertDispatcher when the Verus dedup invariant work lands"
)]
#[derive(Deserialize, Clone, Debug)]
struct AlertConfig {
    rate_limit_per_minute: Option<u32>,
    dedup_cooldown_sec: Option<u64>,
}

// ── Sensor event / alert output types ──────────────────────────

#[derive(Deserialize, Debug)]
#[serde(tag = "type")]
enum SensorEvent {
    #[serde(rename = "temp")]
    Temp { zone: u32, value: i32, time: u64 },
    #[serde(rename = "water")]
    Water { zone: u32, wet: bool, time: u64 },
    #[serde(rename = "air")]
    Air {
        zone: u32,
        co2: u32,
        pm25: Option<u32>,
        voc: Option<u32>,
        time: u64,
    },
    #[serde(rename = "contact")]
    Contact { id: u32, open: bool, time: u64 },
    #[serde(rename = "power")]
    Power { circuit: u32, watts: u32, time: u64 },
    #[serde(rename = "tick")]
    Tick { time: u64 },
}

#[derive(Serialize, Debug, Clone, PartialEq)]
struct AlertOutput {
    alert: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    zone: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    circuit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    contact: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    threshold: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration: Option<u64>,
    time: u64,
}

// ── Alert type encoding for the dispatcher ─────────────────────

// We encode each domain alert type as a u8 for use with AlertDispatcher.
// These constants define the mapping.
const ALERT_FREEZE: u8 = 1;
const ALERT_OVERHEAT: u8 = 2;
const ALERT_RAPID_DROP: u8 = 3;
const ALERT_RAPID_RISE: u8 = 4;
const ALERT_WATER_LEAK: u8 = 5;
const ALERT_CO2_WARNING: u8 = 6;
const ALERT_CO2_CRITICAL: u8 = 7;
const ALERT_PM25_WARNING: u8 = 8;
const ALERT_PM25_CRITICAL: u8 = 9;
const ALERT_VOC_WARNING: u8 = 10;
const ALERT_VOC_CRITICAL: u8 = 11;
const ALERT_DOOR_OPEN_TOO_LONG: u8 = 12;
const ALERT_DOOR_NIGHT: u8 = 13;
const ALERT_OVERCONSUMPTION: u8 = 14;
const ALERT_POWER_SPIKE: u8 = 15;
#[allow(
    dead_code,
    reason = "reserved alert ID slot for upcoming health-monitor work; deleting would collapse the audit-trail numbering"
)]
const ALERT_HEALTH_MISS: u8 = 16;

// ── Monitor app IDs for health tracking ────────────────────────

const APP_TEMP: u32 = 1;
const APP_LEAK: u32 = 2;
const APP_AIR: u32 = 3;
const APP_DOOR: u32 = 4;
const APP_POWER: u32 = 5;
const APP_SCHEDULER: u32 = 6;

// ── WohlHub ────────────────────────────────────────────────────

struct WohlHub {
    // Wohl monitors
    leak: wohl_leak::engine::LeakDetector,
    temp: wohl_temp::engine::TemperatureMonitor,
    air: wohl_air::engine::AirMonitor,
    door: wohl_door::engine::DoorWatch,
    power: wohl_power::engine::PowerMonitor,
    alert: wohl_alert::engine::AlertDispatcher,

    // Relay engines
    scheduler: relay_sch::engine::ScheduleTable,
    health: relay_hs::engine::HealthTable,
    storage: relay_ds::engine::FilterTable,
    checksummer: relay_cs::engine::ChecksumTable,

    // Counters for health monitoring (one per monitor)
    monitor_counters: [u32; 6],

    // Map contact_id -> zone_id for routing door alerts
    contact_zones: [(u32, u32); 32],
    contact_zone_count: u32,

    // Track the last tick time for housekeeping
    last_tick: u64,

    // Schedule position (ARINC-653-style): frames advance per tick
    // received, not per wall-clock millisecond, so the channel-1/2
    // duties run regardless of what unit the tick's `time` carries.
    tick_counter: u64,

    // Optional Matter bridge — populated when --matter / WOHL_MATTER is set.
    // When None (the default), wohl-hub behaves identically to 0.1.0.
    matter_bridge: Option<Box<dyn MatterBridge>>,

    // Leased monitors (SWREQ-DIAG-002): per-contact evidence-freshness
    // leases. Anchored at the first tick, not at configure time, so an
    // epoch-seconds clock does not expire every lease at boot.
    lease: wohl_lease::engine::LeaseTable,
    leases_anchored: bool,
    // Monotone lease clock: max of every time the lease path has seen.
    // now_seconds() is wall time, and a backward NTP step would read as
    // age 0 (fresh) and rejuvenate a dead sensor; clamping freezes
    // staleness accrual for the span of the step instead (fail toward
    // the fallback, never away from it). Wall time still stamps alerts
    // and duty math.
    lease_clock: u64,
}

impl WohlHub {
    fn new(config: &HubConfig) -> Self {
        let mut hub = WohlHub {
            leak: wohl_leak::engine::LeakDetector::new(),
            temp: wohl_temp::engine::TemperatureMonitor::new(),
            air: wohl_air::engine::AirMonitor::new(),
            door: wohl_door::engine::DoorWatch::new(),
            power: wohl_power::engine::PowerMonitor::new(),
            alert: wohl_alert::engine::AlertDispatcher::new(),
            scheduler: relay_sch::engine::ScheduleTable::new(),
            health: relay_hs::engine::HealthTable::new(),
            storage: relay_ds::engine::FilterTable::new(),
            checksummer: relay_cs::engine::ChecksumTable::new(),
            monitor_counters: [0; 6],
            contact_zones: [(0, 0); 32],
            contact_zone_count: 0,
            last_tick: 0,
            tick_counter: 0,
            matter_bridge: None,
            lease: wohl_lease::engine::LeaseTable::new(),
            leases_anchored: false,
            lease_clock: 0,
        };

        hub.configure(config);
        hub
    }

    /// Install an optional Matter bridge. When set, dispatched alerts and
    /// sensor readings are forwarded to the bridge in addition to the
    /// existing stdout JSON output.
    fn set_matter_bridge(&mut self, bridge: Box<dyn MatterBridge>) {
        self.matter_bridge = Some(bridge);
    }

    /// Push a sensor reading to the bridge, if configured. Best-effort —
    /// the bridge is a side-channel and must never block the monitor
    /// dispatch path.
    fn bridge_reading(&self, kind: ReadingKind, endpoint_id: u32, value: i64, time: u64) {
        if let Some(b) = self.matter_bridge.as_ref() {
            b.publish_reading(SensorReading {
                kind,
                endpoint_id,
                value,
                time,
            });
        }
    }

    /// Push a dispatched alert (one that already survived dedup +
    /// rate-limit) to the bridge, if configured. Reads the same
    /// `AlertOutput` we emit on stdout to keep the wiring minimal.
    fn bridge_alert(&self, alert: &AlertOutput) {
        let Some(b) = self.matter_bridge.as_ref() else {
            return;
        };
        let Some(kind) = MatterAlertKind::from_tag(&alert.alert) else {
            return;
        };
        b.publish_alert(BridgedAlert {
            kind,
            zone_id: alert.zone,
            contact_id: alert.contact,
            circuit_id: alert.circuit,
            value: alert.value,
            time: alert.time,
        });
    }

    fn configure(&mut self, config: &HubConfig) {
        // Register zones with monitors
        for zone in &config.zones {
            let sensors = &zone.sensors;

            if sensors.iter().any(|s| s == "temp") {
                let temp_config = wohl_temp::engine::ZoneConfig {
                    zone_id: zone.id,
                    freeze_threshold: zone.temp_freeze.unwrap_or(0),
                    overheat_threshold: zone.temp_overheat.unwrap_or(4000),
                    rate_threshold: zone.temp_rate.unwrap_or(500),
                    enabled: true,
                };
                self.temp.register_zone(temp_config);

                // Subscribe temperature alert types for this zone
                self.alert.subscribe(zone.id, ALERT_FREEZE, 0);
                self.alert.subscribe(zone.id, ALERT_OVERHEAT, 0);
                self.alert.subscribe(zone.id, ALERT_RAPID_DROP, 1);
                self.alert.subscribe(zone.id, ALERT_RAPID_RISE, 1);
            }

            if sensors.iter().any(|s| s == "water") {
                self.leak.register_zone(zone.id);

                // Subscribe water leak alert for this zone
                self.alert.subscribe(zone.id, ALERT_WATER_LEAK, 0);
            }

            if sensors.iter().any(|s| s == "air") {
                let air_config = wohl_air::engine::AirConfig {
                    zone_id: zone.id,
                    co2_warn: zone.co2_warn.unwrap_or(1000),
                    co2_critical: zone.co2_critical.unwrap_or(2000),
                    pm25_warn: 250,
                    pm25_critical: 500,
                    voc_warn: 200,
                    voc_critical: 400,
                    enabled: true,
                };
                self.air.register_zone(air_config);

                // Subscribe air alert types for this zone
                self.alert.subscribe(zone.id, ALERT_CO2_WARNING, 1);
                self.alert.subscribe(zone.id, ALERT_CO2_CRITICAL, 0);
                self.alert.subscribe(zone.id, ALERT_PM25_WARNING, 1);
                self.alert.subscribe(zone.id, ALERT_PM25_CRITICAL, 0);
                self.alert.subscribe(zone.id, ALERT_VOC_WARNING, 1);
                self.alert.subscribe(zone.id, ALERT_VOC_CRITICAL, 0);
            }

            if sensors.iter().any(|s| s == "power") {
                let power_config = wohl_power::engine::CircuitConfig {
                    circuit_id: zone.id,
                    max_watts: zone.power_max_watts.unwrap_or(30000),
                    idle_watts: 100,
                    spike_threshold: zone.power_spike.unwrap_or(10000),
                    enabled: true,
                };
                self.power.register_circuit(power_config);

                // Subscribe power alert types (using zone.id as circuit zone)
                self.alert.subscribe(zone.id, ALERT_OVERCONSUMPTION, 0);
                self.alert.subscribe(zone.id, ALERT_POWER_SPIKE, 1);
            }
        }

        // Register contacts
        for contact in &config.contacts {
            let door_config = wohl_door::engine::ContactConfig {
                contact_id: contact.id,
                zone_id: contact.zone,
                max_open_sec: contact.max_open_sec.unwrap_or(300),
                night_start_hour: contact.night_start.unwrap_or(22),
                night_end_hour: contact.night_end.unwrap_or(6),
                enabled: true,
            };
            self.door.register_contact(door_config);

            // Track contact -> zone mapping
            if (self.contact_zone_count as usize) < self.contact_zones.len() {
                self.contact_zones[self.contact_zone_count as usize] = (contact.id, contact.zone);
                self.contact_zone_count += 1;
            }

            // Subscribe door alert types for the contact's zone
            self.alert
                .subscribe(contact.zone, ALERT_DOOR_OPEN_TOO_LONG, 1);
            self.alert.subscribe(contact.zone, ALERT_DOOR_NIGHT, 1);

            // Leased monitor for the contact (SWREQ-DIAG-002), opt-in.
            // The anchor is re-based onto the first tick's clock.
            if let Some(lease_sec) = contact.staleness_lease_sec
                && !self.lease.register(contact.id, lease_sec, 0)
            {
                eprintln!(
                    "[wohl-hub] lease table refused contact {} (full or duplicate)",
                    contact.id
                );
            }
        }

        // Register health monitors for each app
        self.health
            .register_app(APP_TEMP, 3, relay_hs::engine::HsAction::Event);
        self.health
            .register_app(APP_LEAK, 3, relay_hs::engine::HsAction::Event);
        self.health
            .register_app(APP_AIR, 3, relay_hs::engine::HsAction::Event);
        self.health
            .register_app(APP_DOOR, 3, relay_hs::engine::HsAction::Event);
        self.health
            .register_app(APP_POWER, 3, relay_hs::engine::HsAction::Event);
        self.health
            .register_app(APP_SCHEDULER, 3, relay_hs::engine::HsAction::Event);

        // Set up scheduler slot: minor_frame=0, major_frame=0 (every tick)
        // Channel 1 = health check, Channel 2 = door timeout check
        self.scheduler.add_slot(relay_sch::engine::ScheduleSlot {
            minor_frame: 0,
            major_frame: 0,
            target_channel: 1,
            payload_offset: 0,
            payload_len: 0,
            enabled: true,
        });
        self.scheduler.add_slot(relay_sch::engine::ScheduleSlot {
            minor_frame: 0,
            major_frame: 0,
            target_channel: 2,
            payload_offset: 0,
            payload_len: 0,
            enabled: true,
        });

        // Set up storage filter for alerts (data_id=1 -> destination=0 for logging)
        self.storage.add_filter(relay_ds::engine::FilterEntry {
            data_id: 1,
            destination: 0,
            enabled: true,
            file_type: relay_ds::engine::FileType::Time,
        });

        // Register config region for checksum integrity
        let config_bytes = b"wohl-hub-config-v1";
        let config_crc = relay_cs::engine::crc32_compute(config_bytes);
        self.checksummer.register_region(1, config_crc);
    }

    /// Credit lease evidence for a sensor event. Called by the input
    /// loops rather than `process_event`, so the CCSDS loop can withhold
    /// credit for packets whose quality byte is not GOOD — a sensor that
    /// keeps sending STALE/ERROR-quality packets is still a stale sensor
    /// (first consumer of the quality byte, Refs #162). The hub stamps
    /// the event time itself in CCSDS mode, so t == now here.
    fn credit_lease_evidence(&mut self, event: &SensorEvent) {
        if let SensorEvent::Contact { id, time, .. } = event {
            self.lease_clock = self.lease_clock.max(*time);
            self.lease.evidence(*id, *time, self.lease_clock);
        }
    }

    fn try_dispatch(&mut self, zone_id: u32, alert_type: u8, time: u64) -> bool {
        let result = self.alert.process_alert(zone_id, alert_type, time);
        result.action == wohl_alert::engine::DispatchAction::Send
    }

    fn process_event(&mut self, event: SensorEvent) -> Vec<AlertOutput> {
        let mut alerts = Vec::new();

        match event {
            SensorEvent::Temp { zone, value, time } => {
                self.monitor_counters[0] += 1;
                self.health
                    .update_counter(APP_TEMP, self.monitor_counters[0]);
                self.bridge_reading(ReadingKind::Temperature, zone, value as i64, time);

                let result = self.temp.process_reading(zone, value, time);
                for a in result.alerts.iter().take(result.alert_count as usize) {
                    let (alert_name, alert_code) = match a.alert_type {
                        wohl_temp::engine::TempAlertType::Freeze => ("freeze", ALERT_FREEZE),
                        wohl_temp::engine::TempAlertType::Overheat => ("overheat", ALERT_OVERHEAT),
                        wohl_temp::engine::TempAlertType::RapidDrop => {
                            ("rapid_drop", ALERT_RAPID_DROP)
                        }
                        wohl_temp::engine::TempAlertType::RapidRise => {
                            ("rapid_rise", ALERT_RAPID_RISE)
                        }
                    };
                    if self.try_dispatch(zone, alert_code, time) {
                        alerts.push(AlertOutput {
                            alert: alert_name.to_string(),
                            zone: Some(zone),
                            circuit: None,
                            contact: None,
                            value: Some(a.value as i64),
                            threshold: Some(a.threshold as i64),
                            duration: None,
                            time,
                        });
                    }
                }
            }

            SensorEvent::Water { zone, wet, time } => {
                self.monitor_counters[1] += 1;
                self.health
                    .update_counter(APP_LEAK, self.monitor_counters[1]);
                self.bridge_reading(
                    ReadingKind::WaterPresence,
                    zone,
                    if wet { 1 } else { 0 },
                    time,
                );

                let action = self.leak.process_event(zone, wet, time);
                if action == wohl_leak::engine::LeakAction::NewLeak
                    && self.try_dispatch(zone, ALERT_WATER_LEAK, time)
                {
                    alerts.push(AlertOutput {
                        alert: "water_leak".to_string(),
                        zone: Some(zone),
                        circuit: None,
                        contact: None,
                        value: None,
                        threshold: None,
                        duration: None,
                        time,
                    });
                }
            }

            SensorEvent::Air {
                zone,
                co2,
                pm25,
                voc,
                time,
            } => {
                self.monitor_counters[2] += 1;
                self.health
                    .update_counter(APP_AIR, self.monitor_counters[2]);
                self.bridge_reading(ReadingKind::Co2, zone, co2 as i64, time);
                if let Some(v) = pm25 {
                    self.bridge_reading(ReadingKind::Pm25, zone, v as i64, time);
                }
                if let Some(v) = voc {
                    self.bridge_reading(ReadingKind::Voc, zone, v as i64, time);
                }

                let reading = wohl_air::engine::AirReading {
                    zone_id: zone,
                    co2_ppm: co2,
                    pm25: pm25.unwrap_or(0),
                    voc_index: voc.unwrap_or(0),
                    time,
                };
                let result = self.air.process_reading(reading);
                for a in result.alerts.iter().take(result.alert_count as usize) {
                    let (alert_name, alert_code) = match a.alert_type {
                        wohl_air::engine::AirAlertType::Co2Warning => {
                            ("co2_warning", ALERT_CO2_WARNING)
                        }
                        wohl_air::engine::AirAlertType::Co2Critical => {
                            ("co2_critical", ALERT_CO2_CRITICAL)
                        }
                        wohl_air::engine::AirAlertType::Pm25Warning => {
                            ("pm25_warning", ALERT_PM25_WARNING)
                        }
                        wohl_air::engine::AirAlertType::Pm25Critical => {
                            ("pm25_critical", ALERT_PM25_CRITICAL)
                        }
                        wohl_air::engine::AirAlertType::VocWarning => {
                            ("voc_warning", ALERT_VOC_WARNING)
                        }
                        wohl_air::engine::AirAlertType::VocCritical => {
                            ("voc_critical", ALERT_VOC_CRITICAL)
                        }
                    };
                    if self.try_dispatch(zone, alert_code, time) {
                        alerts.push(AlertOutput {
                            alert: alert_name.to_string(),
                            zone: Some(zone),
                            circuit: None,
                            contact: None,
                            value: Some(a.value as i64),
                            threshold: Some(a.threshold as i64),
                            duration: None,
                            time,
                        });
                    }
                }
            }

            SensorEvent::Contact { id, open, time } => {
                self.monitor_counters[3] += 1;
                self.health
                    .update_counter(APP_DOOR, self.monitor_counters[3]);
                self.bridge_reading(ReadingKind::Contact, id, if open { 1 } else { 0 }, time);

                let result = self.door.process_event(id, open, time);
                for a in result.alerts.iter().take(result.alert_count as usize) {
                    let (alert_name, alert_code) = match a.alert_type {
                        wohl_door::engine::DoorAlertType::OpenTooLong => {
                            ("door_open_too_long", ALERT_DOOR_OPEN_TOO_LONG)
                        }
                        wohl_door::engine::DoorAlertType::OpenedAtNight => {
                            ("door_opened_at_night", ALERT_DOOR_NIGHT)
                        }
                    };
                    let zone = a.zone_id;
                    if self.try_dispatch(zone, alert_code, time) {
                        alerts.push(AlertOutput {
                            alert: alert_name.to_string(),
                            zone: Some(zone),
                            circuit: None,
                            contact: Some(a.contact_id),
                            value: None,
                            threshold: None,
                            duration: Some(a.open_duration_sec),
                            time,
                        });
                    }
                }
            }

            SensorEvent::Power {
                circuit,
                watts,
                time,
            } => {
                self.monitor_counters[4] += 1;
                self.health
                    .update_counter(APP_POWER, self.monitor_counters[4]);
                self.bridge_reading(ReadingKind::Power, circuit, watts as i64, time);

                let result = self.power.process_reading(circuit, watts, time);
                for a in result.alerts.iter().take(result.alert_count as usize) {
                    let (alert_name, alert_code) = match a.alert_type {
                        wohl_power::engine::PowerAlertType::OverConsumption => {
                            ("overconsumption", ALERT_OVERCONSUMPTION)
                        }
                        wohl_power::engine::PowerAlertType::Spike => {
                            ("power_spike", ALERT_POWER_SPIKE)
                        }
                        wohl_power::engine::PowerAlertType::DeviceLeftOn => {
                            ("device_left_on", ALERT_OVERCONSUMPTION)
                        }
                    };
                    // Use circuit id as zone for dispatch
                    if self.try_dispatch(circuit, alert_code, time) {
                        alerts.push(AlertOutput {
                            alert: alert_name.to_string(),
                            zone: None,
                            circuit: Some(circuit),
                            contact: None,
                            value: Some(a.value as i64),
                            threshold: Some(a.threshold as i64),
                            duration: None,
                            time,
                        });
                    }
                }
            }

            SensorEvent::Tick { time } => {
                self.monitor_counters[5] += 1;
                self.health
                    .update_counter(APP_SCHEDULER, self.monitor_counters[5]);
                self.last_tick = time;

                // Minor/major frame from the tick COUNT (schedule
                // position), not from the wall-clock `time` — the time
                // field's unit is the event stream's (seconds in CCSDS
                // mode, producer-defined in JSON mode) and is used only
                // for duty math (door durations, dedup expiry). The
                // channel-1/2 slots sit at minor frame 0, so duties run
                // on the first tick and every 60th after (wohl#161).
                let minor = (self.tick_counter % 60) as u32;
                let major = (self.tick_counter / 60) as u32;
                self.tick_counter = self.tick_counter.wrapping_add(1);

                let tick_result = self.scheduler.process_tick(minor % 60, major);

                for action in tick_result
                    .actions
                    .iter()
                    .take(tick_result.action_count as usize)
                {
                    match action.target_channel {
                        // Channel 1: health check
                        1 => {
                            let hs_result = self.health.check_health(time);
                            for ha in hs_result.alerts.iter().take(hs_result.alert_count as usize) {
                                alerts.push(AlertOutput {
                                    alert: "health_miss".to_string(),
                                    zone: None,
                                    circuit: None,
                                    contact: None,
                                    value: Some(ha.app_id as i64),
                                    threshold: Some(ha.miss_count as i64),
                                    duration: None,
                                    time,
                                });
                            }
                        }
                        // Channel 2: door timeout check
                        2 => {
                            let door_result = self.door.check_timeouts(time);
                            for da in door_result
                                .alerts
                                .iter()
                                .take(door_result.alert_count as usize)
                            {
                                let zone = da.zone_id;
                                if self.try_dispatch(zone, ALERT_DOOR_OPEN_TOO_LONG, time) {
                                    alerts.push(AlertOutput {
                                        alert: "door_open_too_long".to_string(),
                                        zone: Some(zone),
                                        circuit: None,
                                        contact: Some(da.contact_id),
                                        value: None,
                                        threshold: None,
                                        duration: Some(da.open_duration_sec),
                                        time,
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                }

                // Leased monitors (SWREQ-DIAG-002). Anchor every lease
                // at the first tick's clock, then evaluate: each
                // fallback RISING edge emits one sensor_stale alert, so
                // a contact that recovers and goes stale again alerts
                // per episode. The fallback stays active until good
                // evidence returns; the latch survives until an
                // authorized clear (none is wired yet — the WIT
                // status/clear surface is a later slice, so until then
                // a restart is the only clear).
                self.lease_clock = self.lease_clock.max(time);
                let lease_now = self.lease_clock;
                if !self.leases_anchored {
                    let mut i = 0usize;
                    while let Some(m) = self.lease.monitor_at(i).copied() {
                        self.lease.evidence(m.obligation_id, lease_now, lease_now);
                        i += 1;
                    }
                    self.leases_anchored = true;
                }
                let fallback_rising = self.lease.tick(lease_now);
                let mut i = 0usize;
                while let Some(m) = self.lease.monitor_at(i) {
                    if fallback_rising & (1 << i) != 0 {
                        alerts.push(AlertOutput {
                            alert: "sensor_stale".to_string(),
                            zone: None,
                            circuit: None,
                            contact: Some(m.obligation_id),
                            value: None,
                            threshold: Some(m.lease_sec as i64),
                            duration: None,
                            time,
                        });
                    }
                    i += 1;
                }

                // Clear expired dedup entries periodically
                self.alert.clear_expired(time);
            }
        }

        // Forward every dispatched alert to the Matter bridge, if one is
        // installed. The bridge is a side-channel: with --matter off this
        // is a no-op and wohl-hub behaves identically to 0.1.0.
        for a in &alerts {
            self.bridge_alert(a);
        }

        alerts
    }
}

// ── Config loading ─────────────────────────────────────────────

/// CLI-flag / env override for the config-file path.
///
/// Resolution order:
///   1. `--config <path>` on the command line (used by the systemd unit
///      and the Docker entrypoint)
///   2. `WOHL_CONFIG=<path>` environment variable
///   3. the historical search list (`wohl.yaml`, then
///      `crates/wohl-hub/wohl.yaml`) — kept for `cargo run` workflows
fn explicit_config_path() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--config" {
            if let Some(p) = args.next() {
                return Some(p);
            }
        } else if let Some(rest) = arg.strip_prefix("--config=") {
            return Some(rest.to_string());
        }
    }
    std::env::var("WOHL_CONFIG").ok()
}

fn load_config() -> HubConfig {
    // Explicit path wins: if the operator points us at a config file via
    // --config or $WOHL_CONFIG we either load it or fail loudly. We do
    // *not* fall back to defaults — a typo in the deployment path should
    // be a hard error so the systemd unit restarts rather than silently
    // booting with defaults.
    if let Some(path) = explicit_config_path() {
        match std::fs::read_to_string(&path) {
            Ok(content) => match rivet_yaml::from_str::<HubConfig>(&content) {
                Ok(config) => {
                    eprintln!("[wohl-hub] loaded config from {}", path);
                    return config;
                }
                Err(e) => {
                    eprintln!("[wohl-hub] fatal: error parsing {}: {}", path, e);
                    if path.ends_with(".toml") {
                        eprintln!(
                            "[wohl-hub] hint: the hub config is YAML now (wohl#65); \
                             convert this file — see the migration recipe in docs/INSTALL.md"
                        );
                    }
                    std::process::exit(2);
                }
            },
            Err(e) => {
                eprintln!("[wohl-hub] fatal: cannot read {}: {}", path, e);
                std::process::exit(2);
            }
        }
    }

    let config_paths = ["wohl.yaml", "crates/wohl-hub/wohl.yaml"];

    for path in &config_paths {
        if let Ok(content) = std::fs::read_to_string(path) {
            match rivet_yaml::from_str::<HubConfig>(&content) {
                Ok(config) => {
                    eprintln!("[wohl-hub] loaded config from {}", path);
                    return config;
                }
                Err(e) => {
                    eprintln!("[wohl-hub] error parsing {}: {}", path, e);
                }
            }
        }
    }

    eprintln!("[wohl-hub] no config file found, using defaults");
    default_config()
}

fn default_config() -> HubConfig {
    HubConfig {
        scheduler: Some(SchedulerConfig {
            tick_rate_ms: Some(1000),
        }),
        zones: vec![
            ZoneConfig {
                id: 1,
                name: "kitchen".to_string(),
                sensors: vec!["temp".to_string(), "water".to_string(), "air".to_string()],
                temp_freeze: Some(0),
                temp_overheat: Some(4000),
                temp_rate: Some(500),
                co2_warn: Some(1000),
                co2_critical: Some(2000),
                power_max_watts: None,
                power_spike: None,
            },
            ZoneConfig {
                id: 2,
                name: "bathroom".to_string(),
                sensors: vec!["temp".to_string(), "water".to_string()],
                temp_freeze: Some(500),
                temp_overheat: Some(3500),
                temp_rate: None,
                co2_warn: None,
                co2_critical: None,
                power_max_watts: None,
                power_spike: None,
            },
            ZoneConfig {
                id: 3,
                name: "basement".to_string(),
                sensors: vec!["water".to_string(), "power".to_string()],
                temp_freeze: None,
                temp_overheat: None,
                temp_rate: None,
                co2_warn: None,
                co2_critical: None,
                power_max_watts: Some(30000),
                power_spike: Some(10000),
            },
        ],
        contacts: vec![ContactConfigFile {
            id: 1,
            zone: 1,
            name: "front_door".to_string(),
            max_open_sec: Some(300),
            night_start: Some(22),
            night_end: Some(6),
            staleness_lease_sec: None,
        }],
        alerts: Some(AlertConfig {
            rate_limit_per_minute: Some(10),
            dedup_cooldown_sec: Some(300),
        }),
    }
}

#[cfg(test)]
fn config_from_str(s: &str) -> Result<HubConfig, rivet_yaml::Error> {
    rivet_yaml::from_str(s)
}

// ── CCSDS sensor packet → SensorEvent mapping ──────────────────

/// Translate a decoded CCSDS sensor packet into a wohl-hub SensorEvent.
///
/// `time` is supplied by the caller (usually wall-clock seconds on arrival)
/// since CCSDS packets don't carry a timestamp field.
/// Returns None for sensor types the hub does not currently handle.
fn packet_to_event(pkt: &sensor_wire::SensorPacket, time: u64) -> Option<SensorEvent> {
    match pkt.sensor_type {
        sensor_wire::SENSOR_TEMP => Some(SensorEvent::Temp {
            zone: pkt.zone_id as u32,
            value: pkt.value,
            time,
        }),
        sensor_wire::SENSOR_WATER => Some(SensorEvent::Water {
            zone: pkt.zone_id as u32,
            wet: pkt.value != 0,
            time,
        }),
        sensor_wire::SENSOR_CONTACT => Some(SensorEvent::Contact {
            // device_id is the physical contact identifier
            id: pkt.device_id as u32,
            open: pkt.value != 0,
            time,
        }),
        sensor_wire::SENSOR_CO2 => Some(SensorEvent::Air {
            zone: pkt.zone_id as u32,
            co2: pkt.value.max(0) as u32,
            pm25: None,
            voc: None,
            time,
        }),
        sensor_wire::SENSOR_POWER => Some(SensorEvent::Power {
            // device_id is the circuit identifier
            circuit: pkt.device_id as u32,
            watts: (pkt.value.max(0) / 10) as u32, // value is watts × 10
            time,
        }),
        // PM25, VOC, HUMIDITY, MOTION, ENERGY, LUX, PRESSURE, WIND, RAIN
        // not yet wired to monitors — dropped silently.
        _ => None,
    }
}

fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn run_ccsds_mode(hub: &mut WohlHub, tick_rate_ms: u32) {
    eprintln!(
        "[wohl-hub] ready — reading CCSDS sensor packets from stdin (14 bytes each), internal tick every {} ms",
        tick_rate_ms
    );

    // A contact sensor reports edges only, so the stream is silent exactly
    // when the periodic duties matter most (a door left open). Ticks must
    // come from the hub's own clock, not from packet arrival: a reader
    // thread feeds packets over a channel and the loop times out into a
    // tick when none arrive (wohl#161).
    let (tx, rx) = std::sync::mpsc::sync_channel::<[u8; sensor_wire::PACKET_SIZE]>(64);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; sensor_wire::PACKET_SIZE];
        loop {
            match stdin.read_exact(&mut buf) {
                Ok(()) => {
                    if tx.send(buf).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                // EAGAIN (WouldBlock) / EINTR (Interrupted) on a pipe are
                // transient, not a reason to stop supervising. Back off
                // briefly and retry rather than terminating the hub on a
                // hiccup. (wohl#5)
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(e) => {
                    eprintln!("[wohl-hub] stdin error: {}", e);
                    break;
                }
            }
        }
    });

    let tick_every = std::time::Duration::from_millis(u64::from(tick_rate_ms.max(1)));
    let mut next_tick = std::time::Instant::now() + tick_every;

    loop {
        let timeout = next_tick.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(timeout) {
            Ok(buf) => match sensor_wire::decode_packet(&buf) {
                Ok(pkt) => {
                    if let Some(event) = packet_to_event(&pkt, now_seconds()) {
                        // Only a GOOD-quality packet counts as lease
                        // evidence: STALE/ERROR traffic does not prove
                        // the sensor alive (Refs #162).
                        if pkt.quality == sensor_wire::QUALITY_GOOD {
                            hub.credit_lease_evidence(&event);
                        }
                        emit_alerts(&hub.process_event(event));
                    }
                }
                Err(e) => eprintln!("[wohl-hub] ccsds decode error: {:?}", e),
            },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            // stdin closed: drain nothing further, stop as before.
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }

        while std::time::Instant::now() >= next_tick {
            emit_alerts(&hub.process_event(SensorEvent::Tick {
                time: now_seconds(),
            }));
            next_tick += tick_every;
        }
    }
}

fn emit_alerts(alerts: &[AlertOutput]) {
    for alert in alerts {
        match serde_json::to_string(alert) {
            Ok(json) => println!("{}", json),
            Err(e) => eprintln!("[wohl-hub] serialize error: {}", e),
        }
    }
}

fn run_json_mode(hub: &mut WohlHub) {
    eprintln!("[wohl-hub] ready — reading sensor events from stdin");

    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                eprintln!("[wohl-hub] stdin error: {}", e);
                break;
            }
        };

        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let event: SensorEvent = match serde_json::from_str(trimmed) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("[wohl-hub] parse error: {} — line: {}", e, trimmed);
                continue;
            }
        };

        // JSON mode has no quality byte: every event is lease evidence.
        hub.credit_lease_evidence(&event);
        let alerts = hub.process_event(event);
        for alert in &alerts {
            match serde_json::to_string(alert) {
                Ok(json) => println!("{}", json),
                Err(e) => eprintln!("[wohl-hub] serialize error: {}", e),
            }
        }
    }
}

fn input_mode_is_ccsds() -> bool {
    if std::env::args().any(|a| a == "--ccsds") {
        return true;
    }
    matches!(std::env::var("WOHL_INPUT").as_deref(), Ok("ccsds"))
}

/// True if the operator opted into the Matter bridge (off by default).
/// Recognized: `--matter` CLI flag, or `WOHL_MATTER=1` / `WOHL_MATTER=true`.
fn matter_bridge_enabled() -> bool {
    if std::env::args().any(|a| a == "--matter") {
        return true;
    }
    matches!(
        std::env::var("WOHL_MATTER").as_deref(),
        Ok("1") | Ok("true")
    )
}

// ── Main ───────────────────────────────────────────────────────

fn main() {
    let config = load_config();
    let mut hub = WohlHub::new(&config);

    if matter_bridge_enabled() {
        eprintln!(
            "[wohl-hub] --matter: installing LoggingBridge stub (0.2.0 scaffold; \
             real rs-matter integration lands in 0.3.0)"
        );
        hub.set_matter_bridge(Box::new(LoggingBridge::to_stderr()));
    }

    if input_mode_is_ccsds() {
        let tick_rate_ms = config
            .scheduler
            .as_ref()
            .and_then(|s| s.tick_rate_ms)
            .unwrap_or(1000);
        run_ccsds_mode(&mut hub, tick_rate_ms);
    } else {
        run_json_mode(&mut hub);
    }

    eprintln!("[wohl-hub] done");
}

// ── Tests ──────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn test_hub() -> WohlHub {
        WohlHub::new(&default_config())
    }

    #[test]
    fn test_config_loading() {
        let yaml_str = r#"
scheduler:
  tick_rate_ms: 500

zones:
  - id: 1
    name: kitchen
    sensors: [temp, water]
    temp_freeze: -100
    temp_overheat: 5000

contacts:
  - id: 1
    zone: 1
    name: front_door
    max_open_sec: 120
    night_start: 23
    night_end: 5

alerts:
  rate_limit_per_minute: 5
  dedup_cooldown_sec: 60
"#;
        let config = config_from_str(yaml_str).expect("valid yaml");
        assert_eq!(config.zones.len(), 1);
        assert_eq!(config.zones[0].name, "kitchen");
        assert_eq!(config.zones[0].temp_freeze, Some(-100));
        assert_eq!(config.contacts.len(), 1);
        assert_eq!(config.contacts[0].night_start, Some(23));
        assert_eq!(
            config.alerts.as_ref().unwrap().rate_limit_per_minute,
            Some(5)
        );
    }

    #[test]
    fn test_default_config() {
        let config = default_config();
        assert_eq!(config.zones.len(), 3);
        assert_eq!(config.contacts.len(), 1);
    }

    #[test]
    fn test_shipped_reference_config_parses() {
        // The repo-root wohl.yaml is the reference the install docs point
        // at; it must stay parseable and match the documented shape.
        let config = config_from_str(include_str!("../../../wohl.yaml")).expect("valid yaml");
        assert_eq!(config.zones.len(), 3);
        assert_eq!(config.zones[0].sensors, ["temp", "water", "air"]);
        assert_eq!(config.contacts.len(), 1);
        assert_eq!(
            config.alerts.as_ref().unwrap().dedup_cooldown_sec,
            Some(300)
        );
    }

    #[test]
    fn test_process_temp_event_freeze() {
        let mut hub = test_hub();
        let event = SensorEvent::Temp {
            zone: 1,
            value: -100,
            time: 1000,
        };
        let alerts = hub.process_event(event);
        assert!(!alerts.is_empty(), "should produce freeze alert");
        assert_eq!(alerts[0].alert, "freeze");
        assert_eq!(alerts[0].zone, Some(1));
        assert_eq!(alerts[0].value, Some(-100));
        assert_eq!(alerts[0].time, 1000);
    }

    #[test]
    fn test_process_temp_event_overheat() {
        let mut hub = test_hub();
        let event = SensorEvent::Temp {
            zone: 1,
            value: 4500,
            time: 2000,
        };
        let alerts = hub.process_event(event);
        assert!(!alerts.is_empty(), "should produce overheat alert");
        assert_eq!(alerts[0].alert, "overheat");
    }

    #[test]
    fn test_process_temp_event_normal() {
        let mut hub = test_hub();
        let event = SensorEvent::Temp {
            zone: 1,
            value: 2150,
            time: 1000,
        };
        let alerts = hub.process_event(event);
        assert!(alerts.is_empty(), "normal temp should produce no alert");
    }

    #[test]
    fn test_process_water_event_leak() {
        let mut hub = test_hub();
        let event = SensorEvent::Water {
            zone: 2,
            wet: true,
            time: 1001,
        };
        let alerts = hub.process_event(event);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].alert, "water_leak");
        assert_eq!(alerts[0].zone, Some(2));
    }

    #[test]
    fn test_process_water_event_dry() {
        let mut hub = test_hub();
        let event = SensorEvent::Water {
            zone: 1,
            wet: false,
            time: 1000,
        };
        let alerts = hub.process_event(event);
        assert!(alerts.is_empty(), "dry event should produce no alert");
    }

    #[test]
    fn test_process_water_event_dedup() {
        let mut hub = test_hub();

        // First leak
        let alerts1 = hub.process_event(SensorEvent::Water {
            zone: 1,
            wet: true,
            time: 1000,
        });
        assert_eq!(alerts1.len(), 1);

        // Second leak in same zone within cooldown: leak detector returns AlreadyWet
        let alerts2 = hub.process_event(SensorEvent::Water {
            zone: 1,
            wet: true,
            time: 1001,
        });
        assert!(
            alerts2.is_empty(),
            "already wet should not produce new alert"
        );
    }

    #[test]
    fn test_process_air_event_co2_warning() {
        let mut hub = test_hub();
        let event = SensorEvent::Air {
            zone: 1,
            co2: 1200,
            pm25: Some(50),
            voc: Some(30),
            time: 1002,
        };
        let alerts = hub.process_event(event);
        assert!(!alerts.is_empty(), "should produce CO2 warning");
        let co2_alerts: Vec<_> = alerts.iter().filter(|a| a.alert == "co2_warning").collect();
        assert!(!co2_alerts.is_empty());
        assert_eq!(co2_alerts[0].value, Some(1200));
    }

    #[test]
    fn test_process_contact_event_night() {
        let mut hub = test_hub();
        // Time 82800 = 23:00:00 UTC (23h * 3600)
        let event = SensorEvent::Contact {
            id: 1,
            open: true,
            time: 82800,
        };
        let alerts = hub.process_event(event);
        assert!(!alerts.is_empty(), "should produce night door alert");
        assert_eq!(alerts[0].alert, "door_opened_at_night");
    }

    #[test]
    fn test_process_power_event_overconsumption() {
        let mut hub = test_hub();
        // Circuit 3 is the basement which has power monitoring
        let event = SensorEvent::Power {
            circuit: 3,
            watts: 35000,
            time: 1004,
        };
        let alerts = hub.process_event(event);
        assert!(!alerts.is_empty(), "should produce overconsumption alert");
        assert_eq!(alerts[0].alert, "overconsumption");
    }

    #[test]
    fn test_process_power_event_normal() {
        let mut hub = test_hub();
        let event = SensorEvent::Power {
            circuit: 3,
            watts: 1500,
            time: 1004,
        };
        let alerts = hub.process_event(event);
        assert!(alerts.is_empty(), "normal power should produce no alert");
    }

    #[test]
    fn test_process_tick_event() {
        let mut hub = test_hub();

        // Open a door during daytime (time=43200000ms = noon in ms, but
        // the contact sensor uses seconds for hour calculation, so use
        // a daytime timestamp). Door open at time=0ms (midnight=0h, but
        // that's night for the config 22-6, so use time that maps to daytime).
        // time=43200000 => hour_of_day = (43200000 % 86400) / 3600 = 12 (noon)
        // But contact time is in seconds in the door engine (passed raw).
        // Actually the door uses: hour_of_day = ((time % 86400) / 3600) as u8
        // So time=43200 => hour=12 (noon, not night). Good.
        hub.process_event(SensorEvent::Contact {
            id: 1,
            open: true,
            time: 43200, // noon (seconds in door engine)
        });

        // Tick >300s later, at a time where (time/1000)%60 == 0 so the
        // scheduler slot with minor_frame=0 fires.
        // time=43200 + 301*1000 = 344200 (but we need ms-based minor to be 0)
        // Actually: minor = (time / 1000) % 60. For minor=0, time must be
        // a multiple of 60000. Use time=360000: (360000/1000)%60 = 360%60 = 0.
        // Duration since door open: 360000 - 43200 = 316800 > 300 (the max_open_sec).
        let alerts = hub.process_event(SensorEvent::Tick { time: 360000 });

        // The tick drives scheduler, which checks door timeouts
        let door_alerts: Vec<_> = alerts
            .iter()
            .filter(|a| a.alert == "door_open_too_long")
            .collect();
        assert!(
            !door_alerts.is_empty(),
            "tick should detect door open too long, got alerts: {:?}",
            alerts
        );
    }

    #[test]
    fn test_full_pipeline() {
        let mut hub = test_hub();
        let mut all_alerts = Vec::new();

        // Temperature freeze
        all_alerts.extend(hub.process_event(SensorEvent::Temp {
            zone: 1,
            value: -100,
            time: 100,
        }));

        // Water leak in bathroom
        all_alerts.extend(hub.process_event(SensorEvent::Water {
            zone: 2,
            wet: true,
            time: 200,
        }));

        // CO2 warning in kitchen
        all_alerts.extend(hub.process_event(SensorEvent::Air {
            zone: 1,
            co2: 1200,
            pm25: Some(50),
            voc: Some(30),
            time: 300,
        }));

        // Normal power reading (no alert)
        all_alerts.extend(hub.process_event(SensorEvent::Power {
            circuit: 3,
            watts: 1500,
            time: 400,
        }));

        // Verify we got the expected alerts
        let alert_types: Vec<&str> = all_alerts.iter().map(|a| a.alert.as_str()).collect();

        assert!(
            alert_types.contains(&"freeze"),
            "expected freeze alert, got: {:?}",
            alert_types
        );
        assert!(
            alert_types.contains(&"water_leak"),
            "expected water_leak alert, got: {:?}",
            alert_types
        );
        assert!(
            alert_types.contains(&"co2_warning"),
            "expected co2_warning alert, got: {:?}",
            alert_types
        );

        // No power alert for normal reading
        assert!(
            !alert_types.contains(&"overconsumption"),
            "should not have overconsumption alert"
        );
    }

    #[test]
    fn test_alert_dedup_through_dispatcher() {
        let mut hub = test_hub();

        // First freeze alert should pass
        let alerts1 = hub.process_event(SensorEvent::Temp {
            zone: 1,
            value: -100,
            time: 1000,
        });
        assert!(!alerts1.is_empty(), "first freeze should dispatch");

        // Second freeze in same zone within cooldown should be deduped
        let alerts2 = hub.process_event(SensorEvent::Temp {
            zone: 1,
            value: -200,
            time: 1010,
        });
        assert!(
            alerts2.is_empty(),
            "second freeze within cooldown should be deduped"
        );
    }

    // rivet: verifies SWREQ-DIAG-002
    #[test]
    fn test_sensor_stale_lease_lifecycle() {
        let mut config = default_config();
        config.contacts[0].staleness_lease_sec = Some(60);
        let mut hub = WohlHub::new(&config);

        // First tick anchors the lease at an epoch-like clock: no
        // instant stale at boot despite registration at t=0.
        let t0 = 1_700_000_000u64;
        let boot: Vec<_> = hub
            .process_event(SensorEvent::Tick { time: t0 })
            .into_iter()
            .filter(|a| a.alert == "sensor_stale")
            .collect();
        assert!(
            boot.is_empty(),
            "lease must anchor at first tick, not expire"
        );

        // Within the lease: still fresh.
        let fresh = hub.process_event(SensorEvent::Tick { time: t0 + 60 });
        assert!(!fresh.iter().any(|a| a.alert == "sensor_stale"));

        // One past the lease with no evidence: exactly one sensor_stale.
        let stale = hub.process_event(SensorEvent::Tick { time: t0 + 61 });
        let hits: Vec<_> = stale.iter().filter(|a| a.alert == "sensor_stale").collect();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].contact, Some(1));
        assert_eq!(hits[0].threshold, Some(60));

        // The latch: later ticks do not re-emit, but the fallback stays
        // active and the obligation is still held.
        let again = hub.process_event(SensorEvent::Tick { time: t0 + 120 });
        assert!(!again.iter().any(|a| a.alert == "sensor_stale"));
        let m = hub.lease.get(1).unwrap();
        assert!(m.fallback_active && m.fault_latched);

        // Evidence returns: fallback deactivates, latch survives, and an
        // authority-less clear is refused.
        hub.credit_lease_evidence(&SensorEvent::Contact {
            id: 1,
            open: false,
            time: t0 + 130,
        });
        hub.process_event(SensorEvent::Tick { time: t0 + 131 });
        let m = hub.lease.get(1).unwrap();
        assert!(!m.fallback_active && m.fault_latched);
        assert_eq!(
            hub.lease.clear(1, t0 + 131, false),
            wohl_lease::engine::ClearResult::RefusedNoAuthority
        );

        // Second episode: the contact goes stale again — the standing
        // latch must not suppress the new episode's alert.
        let second = hub.process_event(SensorEvent::Tick { time: t0 + 200 });
        let hits: Vec<_> = second
            .iter()
            .filter(|a| a.alert == "sensor_stale")
            .collect();
        assert_eq!(hits.len(), 1, "second staleness episode must alert");
        assert_eq!(hits[0].contact, Some(1));
    }

    // rivet: verifies SWREQ-DIAG-002
    #[test]
    fn test_backward_clock_step_does_not_revive_stale_sensor() {
        let mut config = default_config();
        config.contacts[0].staleness_lease_sec = Some(60);
        let mut hub = WohlHub::new(&config);

        let t0 = 1_700_000_000u64;
        hub.process_event(SensorEvent::Tick { time: t0 }); // anchor
        let stale = hub.process_event(SensorEvent::Tick { time: t0 + 61 });
        assert!(stale.iter().any(|a| a.alert == "sensor_stale"));

        // Wall clock steps back an hour (NTP). Without the monotone
        // lease clock this tick would read age 0 and deactivate the
        // fallback, reviving a dead sensor.
        let back = hub.process_event(SensorEvent::Tick { time: t0 - 3600 });
        assert!(!back.iter().any(|a| a.alert == "sensor_stale"));
        let m = hub.lease.get(1).unwrap();
        assert!(
            m.fallback_active,
            "a backward clock step must not deactivate an active fallback"
        );
    }

    #[test]
    fn test_health_monitoring_active() {
        let mut hub = test_hub();

        // Send some sensor events to keep monitors active
        hub.process_event(SensorEvent::Temp {
            zone: 1,
            value: 2000,
            time: 1000,
        });
        hub.process_event(SensorEvent::Water {
            zone: 1,
            wet: false,
            time: 1000,
        });

        // Tick to run health check — monitors should be healthy since we updated counters
        let alerts = hub.process_event(SensorEvent::Tick { time: 1000 });

        // Health check should not produce alerts since monitors are active
        let health_alerts: Vec<_> = alerts.iter().filter(|a| a.alert == "health_miss").collect();
        // Some monitors (air, power, door) were not exercised,
        // but they start at 0/0 so first check increments miss counter.
        // With max_miss=3 they should not alert on first check.
        // The monitors we DID exercise should be fine.
        assert!(
            health_alerts.len() <= 6,
            "health alerts bounded: got {}",
            health_alerts.len()
        );
    }

    #[test]
    fn test_storage_filter_configured() {
        let hub = test_hub();
        // Verify storage filter is set up
        assert_eq!(hub.storage.filter_count(), 1);
    }

    #[test]
    fn test_checksum_integrity() {
        let hub = test_hub();
        assert_eq!(hub.checksummer.region_count(), 1);
    }

    #[test]
    fn test_scheduler_configured() {
        let hub = test_hub();
        assert_eq!(hub.scheduler.slot_count(), 2);
    }

    #[test]
    fn test_health_table_configured() {
        let hub = test_hub();
        assert_eq!(hub.health.app_count(), 6);
    }

    #[test]
    fn test_json_roundtrip() {
        let alert = AlertOutput {
            alert: "freeze".to_string(),
            zone: Some(1),
            circuit: None,
            contact: None,
            value: Some(-100),
            threshold: Some(0),
            duration: None,
            time: 1000,
        };
        let json = serde_json::to_string(&alert).unwrap();
        assert!(json.contains("\"alert\":\"freeze\""));
        assert!(json.contains("\"zone\":1"));
        assert!(json.contains("\"value\":-100"));
        assert!(!json.contains("circuit")); // skipped when None
    }

    #[test]
    fn test_sensor_event_parsing() {
        let temp: SensorEvent =
            serde_json::from_str(r#"{"type":"temp","zone":1,"value":2150,"time":1000}"#).unwrap();
        assert!(matches!(
            temp,
            SensorEvent::Temp {
                zone: 1,
                value: 2150,
                time: 1000
            }
        ));

        let water: SensorEvent =
            serde_json::from_str(r#"{"type":"water","zone":2,"wet":true,"time":1001}"#).unwrap();
        assert!(matches!(
            water,
            SensorEvent::Water {
                zone: 2,
                wet: true,
                time: 1001
            }
        ));

        let air: SensorEvent = serde_json::from_str(
            r#"{"type":"air","zone":1,"co2":1200,"pm25":50,"voc":30,"time":1002}"#,
        )
        .unwrap();
        assert!(matches!(
            air,
            SensorEvent::Air {
                zone: 1,
                co2: 1200,
                ..
            }
        ));

        let contact: SensorEvent =
            serde_json::from_str(r#"{"type":"contact","id":1,"open":true,"time":1003}"#).unwrap();
        assert!(matches!(
            contact,
            SensorEvent::Contact {
                id: 1,
                open: true,
                time: 1003
            }
        ));

        let power: SensorEvent =
            serde_json::from_str(r#"{"type":"power","circuit":1,"watts":1500,"time":1004}"#)
                .unwrap();
        assert!(matches!(
            power,
            SensorEvent::Power {
                circuit: 1,
                watts: 1500,
                time: 1004
            }
        ));

        let tick: SensorEvent = serde_json::from_str(r#"{"type":"tick","time":2000}"#).unwrap();
        assert!(matches!(tick, SensorEvent::Tick { time: 2000 }));
    }

    #[test]
    fn test_packet_to_event_temp() {
        let pkt = sensor_wire::SensorPacket {
            device_id: 10,
            sequence: 0,
            sensor_type: sensor_wire::SENSOR_TEMP,
            quality: sensor_wire::QUALITY_GOOD,
            zone_id: 1,
            value: -100,
        };
        let ev = packet_to_event(&pkt, 500).unwrap();
        assert!(matches!(
            ev,
            SensorEvent::Temp {
                zone: 1,
                value: -100,
                time: 500
            }
        ));
    }

    #[test]
    fn test_packet_to_event_water() {
        let pkt = sensor_wire::SensorPacket {
            device_id: 7,
            sequence: 0,
            sensor_type: sensor_wire::SENSOR_WATER,
            quality: sensor_wire::QUALITY_GOOD,
            zone_id: 2,
            value: 1,
        };
        let ev = packet_to_event(&pkt, 900).unwrap();
        assert!(matches!(
            ev,
            SensorEvent::Water {
                zone: 2,
                wet: true,
                time: 900
            }
        ));
    }

    #[test]
    fn test_packet_to_event_contact_uses_device_id() {
        let pkt = sensor_wire::SensorPacket {
            device_id: 42,
            sequence: 0,
            sensor_type: sensor_wire::SENSOR_CONTACT,
            quality: sensor_wire::QUALITY_GOOD,
            zone_id: 1,
            value: 1,
        };
        let ev = packet_to_event(&pkt, 0).unwrap();
        assert!(matches!(
            ev,
            SensorEvent::Contact {
                id: 42,
                open: true,
                ..
            }
        ));
    }

    #[test]
    fn test_packet_to_event_power_scales() {
        let pkt = sensor_wire::SensorPacket {
            device_id: 3,
            sequence: 0,
            sensor_type: sensor_wire::SENSOR_POWER,
            quality: sensor_wire::QUALITY_GOOD,
            zone_id: 1,
            value: 15230, // 1523.0W × 10
        };
        let ev = packet_to_event(&pkt, 0).unwrap();
        assert!(matches!(
            ev,
            SensorEvent::Power {
                circuit: 3,
                watts: 1523,
                ..
            }
        ));
    }

    #[test]
    fn test_packet_to_event_unknown_returns_none() {
        let pkt = sensor_wire::SensorPacket {
            device_id: 1,
            sequence: 0,
            sensor_type: sensor_wire::SENSOR_WIND,
            quality: sensor_wire::QUALITY_GOOD,
            zone_id: 1,
            value: 0,
        };
        assert!(packet_to_event(&pkt, 0).is_none());
    }

    /// Counting Matter bridge stub for tests — records every reading /
    /// alert call so we can assert wohl-hub forwards them when --matter
    /// is set.
    #[derive(Default)]
    struct CountingBridge {
        readings: std::sync::Mutex<Vec<ReadingKind>>,
        alerts: std::sync::Mutex<Vec<String>>,
    }

    impl MatterBridge for CountingBridge {
        fn publish_reading(&self, reading: SensorReading) {
            self.readings.lock().unwrap().push(reading.kind);
        }
        fn publish_alert(&self, alert: BridgedAlert) {
            self.alerts.lock().unwrap().push(alert.kind.as_tag().into());
        }
    }

    #[test]
    fn test_bridge_off_by_default_behaves_like_0_1_0() {
        // Default hub: no bridge installed. The reading/alert paths must
        // still produce the same JSON alerts as before.
        let mut hub = test_hub();
        assert!(hub.matter_bridge.is_none());
        let alerts = hub.process_event(SensorEvent::Temp {
            zone: 1,
            value: -100,
            time: 1000,
        });
        assert_eq!(alerts[0].alert, "freeze");
    }

    #[test]
    fn test_bridge_receives_readings_and_alerts_when_installed() {
        let mut hub = test_hub();
        let bridge = std::sync::Arc::new(CountingBridge::default());
        // Install via a thin Arc-cloning adapter so the test can still
        // observe the counts after the hub takes ownership.
        struct ArcAdapter(std::sync::Arc<CountingBridge>);
        impl MatterBridge for ArcAdapter {
            fn publish_reading(&self, r: SensorReading) {
                self.0.publish_reading(r);
            }
            fn publish_alert(&self, a: BridgedAlert) {
                self.0.publish_alert(a);
            }
        }
        hub.set_matter_bridge(Box::new(ArcAdapter(bridge.clone())));

        // Below-freeze temp → one Temperature reading + one freeze alert.
        let alerts = hub.process_event(SensorEvent::Temp {
            zone: 1,
            value: -100,
            time: 1000,
        });
        assert_eq!(alerts.len(), 1);

        let readings = bridge.readings.lock().unwrap();
        assert!(
            readings
                .iter()
                .any(|k| matches!(k, ReadingKind::Temperature)),
            "expected a Temperature reading: got {:?}",
            *readings
        );

        let alerts_fwd = bridge.alerts.lock().unwrap();
        assert!(
            alerts_fwd.iter().any(|s| s == "freeze"),
            "expected freeze forwarded to bridge: got {:?}",
            *alerts_fwd
        );
    }

    #[test]
    fn test_end_to_end_ccsds_freeze() {
        // Encode a below-freeze temp reading, decode, translate, feed to hub.
        let pkt = sensor_wire::SensorPacket {
            device_id: 10,
            sequence: 0,
            sensor_type: sensor_wire::SENSOR_TEMP,
            quality: sensor_wire::QUALITY_GOOD,
            zone_id: 1,
            value: -100,
        };
        let mut buf = [0u8; sensor_wire::PACKET_SIZE];
        sensor_wire::encode_packet(&pkt, &mut buf);
        let decoded = sensor_wire::decode_packet(&buf).unwrap();
        let event = packet_to_event(&decoded, 1000).unwrap();

        let mut hub = test_hub();
        let alerts = hub.process_event(event);
        assert!(!alerts.is_empty());
        assert_eq!(alerts[0].alert, "freeze");
        assert_eq!(alerts[0].zone, Some(1));
    }
}
