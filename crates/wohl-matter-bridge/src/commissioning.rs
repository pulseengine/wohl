//! Matter commissioning loop on the wohl hub.
//!
//! Adapts the canonical `examples/src/bin/onoff_light.rs` from rs-matter
//! upstream, stripping the application clusters (we only need the root
//! endpoint for commissioning — the Matter Bridge device type and
//! cluster fan-out is the next slice's work).
//!
//! Lifecycle:
//!
//! 1. [`start`] spawns a dedicated OS thread with a ≥550 KB stack (the
//!    `onoff_light` example's empirically-found minimum for rs-matter
//!    running at `opt-level = 3`; at lower opt levels the figure can be
//!    several MB). The thread takes ownership of the BSS-allocated
//!    `Matter` instance and runs the rs-matter futures via
//!    `futures_lite::future::block_on`.
//!
//! 2. The thread function [`run_matter`] constructs the Matter device
//!    (`Matter::init`), loads any persisted fabric via `load_persist`,
//!    binds the IPv6 UDP socket, opens a basic commissioning window if
//!    not commissioned, and `select`s over the transport future, mDNS
//!    future, responder future, and data-model background job.
//!
//! 3. The thread runs until any of those futures resolves with an error
//!    (or forever, in the steady-state case where commissioning
//!    succeeded and the hub is responding to controllers).
//!
//! Single-instance constraint: `Matter`, IM buffers, subscriptions, and
//! the KV scratch buffer live in `static_cell::StaticCell` statics —
//! only ONE [`start`] call per process succeeds; subsequent calls panic
//! on the `init_with` re-entry. This matches how rs-matter is designed
//! to be embedded; running multiple Matter devices in one process is
//! out of scope for the wohl bridge.
//!
//! Platform: Linux + macOS via the rs-matter `builtin` mDNS responder
//! (no D-Bus / Avahi / Bonjour dependency). The responder enumerates
//! interfaces with `if-addrs` and joins IPv6 + IPv4 multicast groups
//! via `socket2`.

use std::net::UdpSocket;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::thread::{Builder as ThreadBuilder, JoinHandle};

use embassy_futures::select::select4;
use log::{debug, error, info, warn};

use rs_matter::crypto::{Crypto, Rng};
use rs_matter::dm::clusters::app::on_off::{self, NoLevelControl, OnOffHooks};
use rs_matter::dm::clusters::basic_info::BasicInfoConfig;
use rs_matter::dm::clusters::decl::boolean_state;
use rs_matter::dm::clusters::desc::{self, ClusterHandler as _};
use rs_matter::dm::endpoints;
use rs_matter::dm::networks::SysNetifs;
use rs_matter::dm::{Async, Cluster, DataModel, Dataver, DeviceType, Endpoint, Node, ReadContext};
use rs_matter::error::Error;
use rs_matter::im::{InteractionModel, InteractionModelState};
use rs_matter::persist::DirKvBlobStore;
use rs_matter::persist::VENDOR_KEYS_START;
use rs_matter::respond::DefaultResponder;
use rs_matter::sc::pase::{
    MAX_COMM_WINDOW_TIMEOUT_SECS, Spake2pVerifierPassword, Spake2pVerifierPasswordRef,
};
use rs_matter::transport::MATTER_SOCKET_BIND_ADDR;
use rs_matter::transport::exchange::MatterBuffers;
use rs_matter::utils::init::InitMaybeUninit;
use rs_matter::utils::select::Coalesce;
use rs_matter::{
    BasicCommData, MATTER_PORT, Matter, clusters, crypto::default_crypto, devices, root_endpoint,
    with,
};

use static_cell::StaticCell;

use crate::cache::{AttributeCache, AttributeKey, AttributeValue};
use crate::cluster::MatterCluster;
use crate::dev_att::{DAC_PRIVKEY, WOHL_DEV_ATT};
use crate::presence::{HttpActuator, PresenceConfig};
use crate::provisioning::CommissioningData;

/// The wohl hub's Basic Information. VID/PID stay at the CSA test
/// allocation (0xFFF1/0x8001) because the shipped attestation chain
/// (the test-DAC exception, [`crate::dev_att`]) is issued for exactly
/// that pair; an attestation chain naming one identity while Basic
/// Information claims another would fail device attestation outright.
/// Everything else is wohl's own.
const WOHL_DEV_DET: BasicInfoConfig = BasicInfoConfig {
    vid: 0xFFF1,
    pid: 0x8001,
    hw_ver: 1,
    hw_ver_str: "1",
    sw_ver: 1,
    sw_ver_str: "1",
    serial_no: "wohl-hub-dev",
    manufacturing_date: "20261001",
    product_name: "wohl hub",
    vendor_name: "pulseengine",
    device_name: "Wohl",
    ..BasicInfoConfig::new()
};

/// Matter Device Type Library id for a Water Leak Detector
/// (Matter 1.2+, DTL `0x0043`). This rs-matter revision does not
/// ship the sensor device-type constants, so we define the ones we
/// need here. The mandatory server cluster for this device type is
/// BooleanState (`0x0045`) — see DESIGN.md §2.
const DEV_TYPE_WATER_LEAK_DETECTOR: DeviceType = DeviceType {
    dtype: 0x0043,
    drev: 1,
};

/// The Matter endpoint id of the single demonstration water-leak
/// endpoint this slice registers. Endpoint 0 is the root node;
/// this slice uses endpoint 1 for the water-leak detector. The
/// general wohl-zone → Matter-endpoint allocation policy is the
/// next slice (DESIGN.md §7.1).
const WATER_LEAK_ENDPOINT: u16 = 1;

/// Matter Device Type Library id for an On/Off Plug-in Unit (DTL
/// `0x010A`). This rs-matter revision ships no plug constant, so we
/// define it like `DEV_TYPE_WATER_LEAK_DETECTOR` above. The mandatory
/// server cluster is OnOff — the presence lane's controllable
/// endpoint (SWARCH-WOHL-010, SWREQ-MATTER-006).
const DEV_TYPE_ON_OFF_PLUG_IN_UNIT: DeviceType = DeviceType {
    dtype: 0x010A,
    drev: 3,
};

/// The Matter endpoint id of the presence lane's controllable
/// endpoint (endpoint 0 is the root node, 1 the water-leak sensor).
const PRESENCE_ENDPOINT: u16 = 2;

// BSS-allocated static singletons — see `onoff_light.rs` for the
// rationale. Each is initialized exactly once via the
// `StaticCell::uninit().init_with(...)` pattern; a second call would
// panic. This crate exposes a single `start_commissioning()` entry on
// `RsMatterBridge` that calls into this module — calling it twice on
// the same process is undefined behavior beyond a clean panic.
static MATTER: StaticCell<Matter> = StaticCell::new();
static BUFFERS: StaticCell<MatterBuffers> = StaticCell::new();
static IM_STATE: StaticCell<InteractionModelState> = StaticCell::new();

/// Spawn the Matter commissioning thread.
///
/// `state_dir` is where the rs-matter `DirKvBlobStore` keeps fabric
/// data; SWREQ-MATTER-004 requires fsync-durable persistence at this
/// path. The directory does not need to exist yet — `DirKvBlobStore`
/// creates it lazily on first write.
///
/// Returns a `JoinHandle` for the dedicated thread; today nothing
/// joins it — the thread runs for the lifetime of the process. A
/// future slice may add a shutdown signal.
///
/// Returns `Ok(None)` without starting anything when no per-device
/// commissioning credentials are provisioned
/// ([`CommissioningData::default_path`]): the Matter lane fails
/// closed rather than running on well-known test credentials.
pub fn start(
    state_dir: PathBuf,
    cache: Arc<AttributeCache>,
) -> std::io::Result<Option<JoinHandle<Result<(), Error>>>> {
    let comm_path = CommissioningData::default_path();
    let comm = match CommissioningData::load(&comm_path) {
        Ok(Some(c)) => c,
        Ok(None) => {
            error!(
                "[wohl-matter] no commissioning credentials at {comm_path:?}; \
                 Matter lane NOT started. Provision per-device `passcode` and \
                 `discriminator` there (or set WOHL_COMMISSIONING_CONFIG)."
            );
            return Ok(None);
        }
        Err(e) => {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, e));
        }
    };
    info!(
        "[wohl-matter] spawning commissioning thread (state_dir={:?})",
        state_dir
    );
    // Stack-size budget per the upstream example. Increase if rs-matter's
    // future tree gets larger or if lower opt-levels are used.
    ThreadBuilder::new()
        .name("wohl-matter".into())
        .stack_size(550 * 1024)
        .spawn(move || run_matter(state_dir, cache, comm))
        .map(Some)
}

/// The thread body: initialize the rs-matter stack and run forever.
///
/// Mirrors `examples/src/bin/onoff_light.rs::run` minus the application
/// clusters. Returns only on a transport / mDNS / responder / data-model
/// error — steady state is "block forever, serving controllers".
fn run_matter(
    state_dir: PathBuf,
    cache: Arc<AttributeCache>,
    comm: CommissioningData,
) -> Result<(), Error> {
    info!("[wohl-matter] commissioning thread up; initializing Matter device");
    info!(
        "[wohl-matter] memory: Matter (BSS)={}B, IM Buffers (BSS)={}B, IM State (BSS)={}B",
        core::mem::size_of::<Matter>(),
        core::mem::size_of::<MatterBuffers>(),
        core::mem::size_of::<InteractionModelState>()
    );

    // ── Step 1: Build the Matter instance. Basic Information and the
    // attestation chain are wohl's own (the chain is the documented
    // test-DAC exception, `crate::dev_att`); the PASE passcode and
    // discriminator are the owner-provisioned per-device values —
    // never a compiled-in constant (SWREQ-MATTER-009).
    let comm_data = BasicCommData {
        password: Spake2pVerifierPassword::new_from_ref(Spake2pVerifierPasswordRef::new(
            &comm.passcode.to_le_bytes(),
        )),
        discriminator: comm.discriminator,
    };
    let matter = MATTER.uninit().init_with(Matter::init(
        &WOHL_DEV_DET,
        comm_data,
        &WOHL_DEV_ATT,
        MATTER_PORT,
    ));

    // ── Step 2: Persistence. The DirKvBlobStore at the configured path
    // satisfies SWREQ-MATTER-004 (fsync-durable fabric storage). The KV
    // scratch buffer now lives inside `Matter`; `matter.startup` replays
    // the persisted fabric set before any LAN socket is bound.
    let store = DirKvBlobStore::new(state_dir.clone());
    let kv = matter.kv(store);
    matter.startup(&kv)?;
    info!(
        "[wohl-matter] persistence loaded; commissioned={}",
        matter.has_fabrics()
    );

    // ── Step 3: Construct the transport buffers & the Interaction Model
    // state (subscription table + events queue).
    let buffers = BUFFERS.init(MatterBuffers::new());
    let state = IM_STATE.init(InteractionModelState::new());

    // ── Step 4: Crypto. The PRNG is per-thread (we're on our own thread
    // here). DAC_PRIVKEY is the test-vendor private key — replace with
    // a real one when attestation certs ship.
    let crypto = default_crypto(rand::rng(), DAC_PRIVKEY);

    // ── Step 5: Presence lane (SWARCH-WOHL-010). Load the
    // owner-provisioned runtime config; with one, spawn the worker
    // that applies the off-delay hold + heartbeat and drives the
    // downstream HTTP actuator. Without one the endpoint still exists
    // and tracks state — only the downstream drive is absent. A
    // present-but-broken config is loud but never fatal: the bridge's
    // sensor endpoints must survive a provisioning typo.
    let (presence_tx, presence_rx) = std::sync::mpsc::channel::<bool>();
    match PresenceConfig::load(&PresenceConfig::default_path()) {
        Ok(Some(cfg)) => {
            let actuator = Box::new(HttpActuator::new(cfg.clone()));
            crate::presence::spawn_worker(cfg, actuator, presence_rx)?;
        }
        Ok(None) => info!("[wohl-presence] no runtime config; downstream actuator disabled"),
        Err(e) => error!("[wohl-presence] config invalid, downstream actuator DISABLED: {e}"),
    }

    // ── Step 6: Build the Interaction Model over the data-model handler.
    // The root endpoint carries the commissioning clusters; the
    // water-leak endpoint exposes BooleanState served from the cache;
    // the presence endpoint serves OnOff through the handler below.
    let mut rand = crypto.rand()?;
    let presence_logic =
        PresenceOnOffLogic::new(presence_tx, Arc::clone(&cache), PRESENCE_ENDPOINT as u32);
    let on_off_handler = on_off::OnOffHandler::<_, NoLevelControl>::new_standalone(
        Dataver::new_rand(&mut rand),
        PRESENCE_ENDPOINT,
        VENDOR_KEYS_START,
        presence_logic,
    );
    let im = InteractionModel::new(
        matter,
        &crypto,
        buffers,
        bridge_handler(rand, cache, &on_off_handler),
        &kv,
        state,
    );

    // Re-hydrate the data model's persisted state and deliver the
    // `Startup` lifecycle op to all cluster handlers.
    futures_lite::future::block_on(im.startup())?;

    let responder = DefaultResponder::new(&im);
    let mut respond = pin!(responder.run::<4, 4>());
    let mut dm_job = pin!(im.run());

    // ── Step 7: UDP transport bound to MATTER_SOCKET_BIND_ADDR
    //         (the IPv6 ANY address on the IANA-assigned Matter port).
    let socket = async_io::Async::<UdpSocket>::bind(MATTER_SOCKET_BIND_ADDR)?;

    let mut mdns = pin!(run_builtin_mdns(matter, &crypto));
    let mut transport = pin!(matter.run(&crypto, &socket, &socket, &socket));

    // ── Step 8: The commissioning window opens only when the OWNER
    // asked for it (SWREQ-MATTER-009): a single-use trigger file in the
    // state dir, consumed before the window opens so a restart does not
    // reopen it. The trigger is consumed on EVERY boot, commissioned or
    // not — a leftover request must not survive to fire after a later
    // decommissioning. Without the trigger an uncommissioned hub runs
    // unpairable — it never auto-opens a window on boot. The window
    // itself is capped by rs-matter at the Matter spec maximum of
    // 15 minutes and closes on expiry. No QR or manual pairing code is
    // printed: either would put the pairing secret into the journal,
    // and the owner already holds the provisioned passcode.
    let window_requested = consume_window_trigger(&state_dir);
    if !matter.has_fabrics() {
        if window_requested {
            warn!(
                "[wohl-matter] owner-opened commissioning window ({} s max); \
                 pair with the provisioned passcode and discriminator",
                MAX_COMM_WINDOW_TIMEOUT_SECS
            );
            matter.open_basic_comm_window(MAX_COMM_WINDOW_TIMEOUT_SECS, &crypto, &())?;
        } else {
            warn!(
                "[wohl-matter] no commissioned fabric and no open-window request; \
                 running unpairable. To commission: create {:?} and restart the hub.",
                window_trigger_path(&state_dir)
            );
        }
    } else {
        if window_requested {
            warn!(
                "[wohl-matter] open-window request discarded: a fabric is already \
                 commissioned (decommission first, then request a window again)"
            );
        }
        info!("[wohl-matter] fabric already commissioned — ready to serve controllers");
    }

    // ── Step 9: Run all four futures concurrently until one returns.
    // `coalesce()` turns the `Either4` result into the inner `Result`.
    let all = select4(&mut transport, &mut mdns, &mut respond, &mut dm_job).coalesce();
    info!("[wohl-matter] entering matter event loop");
    futures_lite::future::block_on(all)
}

/// A cache-backed BooleanState cluster handler.
///
/// Implements the rs-matter generated `boolean_state::ClusterHandler`
/// trait. When a commissioned controller reads
/// `BooleanState::StateValue` on the water-leak endpoint, rs-matter
/// calls [`Self::state_value`], which reads the latest value the
/// dispatcher pushed into the [`AttributeCache`]. This is the pull
/// side of the push/pull mediation (see `cache.rs` doc).
struct CacheBooleanState {
    dataver: Dataver,
    cache: Arc<AttributeCache>,
    /// The wohl-side endpoint id whose BooleanState this handler
    /// serves. The cache is keyed by the wohl id; the controller
    /// reads by Matter endpoint id; this field bridges the two.
    wohl_endpoint_id: u32,
}

impl CacheBooleanState {
    fn new(dataver: Dataver, cache: Arc<AttributeCache>, wohl_endpoint_id: u32) -> Self {
        Self {
            dataver,
            cache,
            wohl_endpoint_id,
        }
    }

    fn adapt(self) -> boolean_state::HandlerAdaptor<Self> {
        boolean_state::HandlerAdaptor(self)
    }

    /// Pull the latest pushed value from the cache. If nothing has
    /// been published yet (no sensor event since boot), report
    /// `false` — for a WaterLeakDetector device type, false means
    /// "no leak detected", the safe default.
    ///
    /// Pure (no `ReadContext`) so it's unit-testable without the
    /// rs-matter stack.
    fn current_state(&self) -> bool {
        let key = AttributeKey::new(
            self.wohl_endpoint_id,
            MatterCluster::BooleanState.cluster_id(),
            0x0000,
        );
        matches!(self.cache.get(key), Some(AttributeValue::Bool(true)))
    }
}

impl boolean_state::ClusterHandler for CacheBooleanState {
    const CLUSTER: Cluster<'static> = boolean_state::FULL_CLUSTER;

    fn dataver(&self) -> u32 {
        self.dataver.get()
    }

    fn dataver_changed(&self) {
        self.dataver.changed();
    }

    fn state_value(&self, _ctx: impl ReadContext) -> Result<bool, Error> {
        Ok(self.current_state())
    }
}

/// Device-side logic for the presence lane's On/Off Plug-in Unit
/// endpoint (SWREQ-MATTER-006). rs-matter's `OnOffHandler` owns the
/// OnOff attribute, command decoding and persistence; this hook is
/// called with the final boolean (on startup restore and on every
/// accepted On/Off/Toggle). It mirrors the state into the attribute
/// cache (observability) and hands it to the presence worker, which
/// applies the off-delay hold and drives the downstream actuator.
struct PresenceOnOffLogic {
    /// Channel to the presence worker. `mpsc::Sender` is `!Sync` and
    /// `OnOffHooks` requires `Sync`, hence the mutex.
    tx: std::sync::Mutex<std::sync::mpsc::Sender<bool>>,
    cache: Arc<AttributeCache>,
    wohl_endpoint_id: u32,
    /// Whether the startup-restore call has been consumed. rs-matter's
    /// `OnOffHandler` contract: "On startup, it calls this method with
    /// the restored state" — exactly once, before any controller
    /// command. That restored value is stale by definition (a power
    /// cut is the canonical case), and stale or unknown presence must
    /// never assert away (SWREQ-MATTER-008): the restore is mirrored
    /// into the attribute cache but NOT forwarded to the presence
    /// worker, which starts unknown and therefore targets present.
    restore_consumed: std::sync::atomic::AtomicBool,
}

impl PresenceOnOffLogic {
    fn new(
        tx: std::sync::mpsc::Sender<bool>,
        cache: Arc<AttributeCache>,
        wohl_endpoint_id: u32,
    ) -> Self {
        Self {
            tx: std::sync::Mutex::new(tx),
            cache,
            wohl_endpoint_id,
            restore_consumed: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl OnOffHooks for PresenceOnOffLogic {
    /// Base OnOff cluster, no Lighting feature: the On/Off Plug-in
    /// Unit device type mandates only the OnOff attribute and the
    /// Off/On/Toggle commands.
    const CLUSTER: Cluster<'static> = on_off::FULL_CLUSTER
        .with_revision(6)
        .with_attrs(with!(required; on_off::AttributeId::OnOff))
        .with_cmds(with!(
            on_off::CommandId::Off | on_off::CommandId::On | on_off::CommandId::Toggle
        ));

    fn set_on_off(&self, on: bool) {
        // Mirror into the cache (cluster OnOff 0x0006, attribute
        // OnOff 0x0000) so tests and future publishers can observe it.
        self.cache.set(
            AttributeKey::new(self.wohl_endpoint_id, 0x0006, 0x0000),
            AttributeValue::Bool(on),
        );
        if !self
            .restore_consumed
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            info!(
                "[wohl-presence] startup restore ({}) mirrored, not forwarded: \
                 boot presence is unknown and unknown targets present (SWREQ-MATTER-008)",
                if on { "On" } else { "Off" }
            );
            return;
        }
        info!(
            "[wohl-presence] endpoint commanded {}",
            if on { "On" } else { "Off" }
        );
        match self.tx.lock() {
            Ok(tx) => {
                if tx.send(on).is_err() {
                    // No worker (no runtime config): the endpoint still
                    // tracks state; only the downstream drive is absent.
                    debug!("[wohl-presence] no presence worker; command not forwarded");
                }
            }
            Err(_) => error!("[wohl-presence] command channel mutex poisoned"),
        }
    }

    async fn handle_off_with_effect(&self, _effect: on_off::EffectVariantEnum) {
        // No off-effect on a plug-style endpoint.
    }
}

/// The Node descriptor: the root endpoint (for commissioning) plus a
/// single Water Leak Detector device-type endpoint exposing
/// BooleanState. This slice proves the cache → handler → controller
/// read path end-to-end for one endpoint.
///
/// Next slice: the full Matter Bridge topology (aggregator +
/// dynamically-registered bridged endpoints, one per wohl
/// zone/contact/circuit) driven by the cluster mapping in
/// `cluster.rs` and the endpoint-id allocation policy (DESIGN.md §7.1).
const NODE: Node<'static> = Node {
    endpoints: &[
        root_endpoint!(eth),
        Endpoint::new(
            WATER_LEAK_ENDPOINT,
            devices!(DEV_TYPE_WATER_LEAK_DETECTOR),
            clusters!(desc::DescHandler::CLUSTER, boolean_state::FULL_CLUSTER),
        ),
        Endpoint::new(
            PRESENCE_ENDPOINT,
            devices!(DEV_TYPE_ON_OFF_PLUG_IN_UNIT),
            clusters!(desc::DescHandler::CLUSTER, PresenceOnOffLogic::CLUSTER),
        ),
    ],
};

fn bridge_handler<'a>(
    mut rand: impl Rng + Copy,
    cache: Arc<AttributeCache>,
    on_off_handler: &'a on_off::OnOffHandler<'a, PresenceOnOffLogic, NoLevelControl>,
) -> impl DataModel + 'a {
    (
        NODE,
        endpoints::EthSysHandlerBuilder::new()
            .netif_diag(&SysNetifs)
            .build(rand)
            // The water-leak endpoint's descriptor cluster.
            .chain(
                |e, c| e == WATER_LEAK_ENDPOINT && c == desc::DescHandler::CLUSTER.id,
                Async(desc::DescHandler::new(Dataver::new_rand(&mut rand)).adapt()),
            )
            // The water-leak endpoint's BooleanState, served from the
            // attribute cache. wohl endpoint id == Matter endpoint id
            // for this single-endpoint demonstration.
            .chain(
                |e, c| e == WATER_LEAK_ENDPOINT && c == boolean_state::FULL_CLUSTER.id,
                Async(
                    CacheBooleanState::new(
                        Dataver::new_rand(&mut rand),
                        cache,
                        WATER_LEAK_ENDPOINT as u32,
                    )
                    .adapt(),
                ),
            )
            // The presence endpoint's descriptor cluster.
            .chain(
                |e, c| e == PRESENCE_ENDPOINT && c == desc::DescHandler::CLUSTER.id,
                Async(desc::DescHandler::new(Dataver::new_rand(&mut rand)).adapt()),
            )
            // The presence endpoint's OnOff server, backed by the
            // rs-matter OnOffHandler built in `run_matter` (it needs
            // to outlive the chain, hence the reference).
            .chain(
                |e, c| e == PRESENCE_ENDPOINT && c == PresenceOnOffLogic::CLUSTER.id,
                Async(on_off::HandlerAdaptor(on_off_handler)),
            ),
    )
}

// ── Built-in mDNS responder ────────────────────────────────────────────
//
// Verbatim from the upstream `examples/src/common/mdns.rs` modulo
// formatting; we ship a built-in responder rather than D-Bus / Bonjour
// because the hub is a self-contained Linux service that shouldn't
// depend on the host's mDNS daemon.

async fn run_builtin_mdns<C: rs_matter::crypto::Crypto>(
    matter: &Matter<'_>,
    crypto: C,
) -> Result<(), Error> {
    use rs_matter::transport::network::Ipv6Addr;
    use rs_matter::transport::network::mdns::builtin::{BuiltinMdns, Host};
    use rs_matter::transport::network::mdns::{
        MDNS_IPV4_BROADCAST_ADDR, MDNS_IPV6_BROADCAST_ADDR, MDNS_SOCKET_DEFAULT_BIND_ADDR,
    };
    use socket2::{Domain, Protocol, Socket, Type};

    let (ipv4_addr, ipv6_addrs, interface) = pick_network_interface()?;
    info!(
        "[wohl-matter] mDNS using interface {ipv4_addr} ({} IPv6 addr(s), index {interface})",
        ipv6_addrs.len()
    );

    // IPv6 dual-stack UDP socket with multicast joining.
    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.set_only_v6(false)?;
    socket.bind(&MDNS_SOCKET_DEFAULT_BIND_ADDR.into())?;
    let socket = async_io::Async::<UdpSocket>::new_nonblocking(socket.into())?;
    socket
        .get_ref()
        .join_multicast_v6(&MDNS_IPV6_BROADCAST_ADDR, interface)?;
    socket
        .get_ref()
        .join_multicast_v4(&MDNS_IPV4_BROADCAST_ADDR, &ipv4_addr)?;

    let ipv6: Vec<Ipv6Addr> = ipv6_addrs
        .iter()
        .map(|a| Ipv6Addr::from(a.octets()))
        .collect();

    BuiltinMdns::new()
        .run(
            &socket,
            &socket,
            &Host {
                // The hostname is the operational MAC-like
                // identifier — rs-matter's tests use the hex form.
                // The hub's real serial / MAC plumbing is a later
                // slice's concern.
                hostname: "001122334455",
                ip: rs_matter::transport::network::Ipv4Addr::from(ipv4_addr.octets()),
                ipv6: &ipv6,
            },
            Some(ipv4_addr),
            Some(interface),
            matter,
            crypto,
        )
        .await
}

// Wired-first ordering, but no hard name allowlist: runners and hubs name
// their primary interface eth0, eno1, ens5, enp3s0 or wlan0 depending on
// image and kernel (#81 — a CI image with neither IPv6 nor an eth*/eno*
// name made startup fail here).
fn fallback_interface_rank(name: &str) -> u8 {
    match name {
        n if n.starts_with("eth") || n.starts_with("en") => 0,
        n if n.starts_with("wl") => 1,
        _ => 2,
    }
}

#[inline(never)]
fn pick_network_interface() -> Result<(std::net::Ipv4Addr, Vec<std::net::Ipv6Addr>, u32), Error> {
    use rs_matter::error::ErrorCode;

    let all = if_addrs::get_if_addrs().map_err(|_| ErrorCode::StdIoError)?;
    debug!("[wohl-matter] interfaces: {:?}", all);

    let find_ipv6_candidate = |ipv6_filter: fn(std::net::Ipv6Addr) -> bool| {
        all.iter()
            .filter(|ia| !ia.is_loopback())
            .filter_map(|ia| match ia.addr {
                if_addrs::IfAddr::V6(ref v6) if ipv6_filter(v6.ip) => {
                    Some((ia.name.clone(), v6.ip, ia.index.unwrap_or(0)))
                }
                _ => None,
            })
            .find_map(|(iname, ipv6, index)| {
                all.iter()
                    .filter(|ia2| ia2.name == iname)
                    .find_map(|ia2| match ia2.addr {
                        if_addrs::IfAddr::V4(ref v4) => Some((iname.clone(), v4.ip, ipv6, index)),
                        _ => None,
                    })
            })
    };

    let fallback_rank = fallback_interface_rank;
    let find_fallback_candidate = || {
        all.iter()
            .filter(|ia| !ia.is_loopback())
            .min_by_key(|ia| {
                // Prefer an IPv4 address row; this branch is only reached
                // when no IPv6 candidate exists.
                let v6_penalty = matches!(ia.addr, if_addrs::IfAddr::V6(_)) as u8;
                (
                    fallback_rank(&ia.name),
                    v6_penalty,
                    ia.index.unwrap_or(u32::MAX),
                )
            })
            .map(|ia| match ia.addr {
                if_addrs::IfAddr::V4(ref v4) => (
                    ia.name.clone(),
                    v4.ip,
                    std::net::Ipv6Addr::UNSPECIFIED,
                    ia.index.unwrap_or(0),
                ),
                if_addrs::IfAddr::V6(ref v6) => (
                    ia.name.clone(),
                    std::net::Ipv4Addr::UNSPECIFIED,
                    v6.ip,
                    ia.index.unwrap_or(0),
                ),
            })
    };

    let candidate = find_ipv6_candidate(|ip| ip.is_unicast_link_local())
        .or_else(|| find_ipv6_candidate(|_| true))
        .or_else(|| {
            warn!("[wohl-matter] no IPv6 interface; falling back to any non-loopback interface, wired-first");
            find_fallback_candidate()
        })
        .ok_or_else(|| {
            error!("[wohl-matter] no network interface suitable for Matter mDNS broadcasting");
            ErrorCode::StdIoError
        })?;

    let (iname, ip, _ipv6, index) = candidate;
    // The responder's `Host` carries every IPv6 address of the chosen
    // interface (the upstream example does the same), so collect them all
    // rather than only the one that selected the interface.
    let ipv6s: Vec<std::net::Ipv6Addr> = all
        .iter()
        .filter(|ia| ia.name == iname)
        .filter_map(|ia| match ia.addr {
            if_addrs::IfAddr::V6(ref v6) => Some(v6.ip),
            _ => None,
        })
        .collect();
    Ok((ip, ipv6s, index))
}

/// Where the owner requests a commissioning window: a file they create
/// next to the fabric store. Its presence is the request; it is
/// removed (single-use) before the window opens.
fn window_trigger_path(state_dir: &std::path::Path) -> PathBuf {
    state_dir.join("open-commissioning")
}

/// Consume the owner's open-window request: true exactly when the
/// trigger file existed, was trustworthy, and was removed. Removing it
/// FIRST means a restart never reopens a window the owner asked for
/// once; if the remove fails the window does not open (fail closed)
/// rather than opening on every future boot.
///
/// Whoever can create the trigger can open pairing, so a trigger is
/// honored only when it is a regular file (never a symlink), owned by
/// root or by the hub's own uid, and writable by nobody else. An
/// untrusted trigger is still removed — the request is spent — but
/// refused.
fn consume_window_trigger(state_dir: &std::path::Path) -> bool {
    let path = window_trigger_path(state_dir);
    let trusted = match std::fs::symlink_metadata(&path) {
        Ok(meta) => match trigger_trust_error(state_dir, &meta) {
            None => true,
            Some(why) => {
                error!(
                    "[wohl-matter] window trigger {path:?} refused ({why}); \
                     removing it and NOT opening a commissioning window"
                );
                false
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        Err(e) => {
            error!("[wohl-matter] cannot inspect window trigger {path:?} ({e}); refusing");
            false
        }
    };
    match std::fs::remove_file(&path) {
        Ok(()) => trusted,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            error!(
                "[wohl-matter] cannot consume window trigger {path:?} ({e}); \
                 NOT opening a commissioning window"
            );
            false
        }
    }
}

/// How old an open-window request may be and still be honored. The
/// owner creates the trigger and restarts the hub right away; a
/// trigger from a forgotten earlier attempt must not open a window
/// weeks later when the hub finally reboots.
const WINDOW_TRIGGER_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(3600);

/// Why a trigger file's metadata is not trustworthy, or `None` when it
/// is: a regular file, owned by root or by the owner of the fabric
/// store itself (the hub user, by construction), with no group or
/// world write bit, created within [`WINDOW_TRIGGER_MAX_AGE`].
#[cfg(unix)]
fn trigger_trust_error(
    state_dir: &std::path::Path,
    meta: &std::fs::Metadata,
) -> Option<&'static str> {
    use std::os::unix::fs::MetadataExt;
    if !meta.is_file() {
        return Some("not a regular file");
    }
    let Ok(dir_meta) = std::fs::metadata(state_dir) else {
        return Some("fabric store unreadable, cannot establish the owner");
    };
    if meta.uid() != 0 && meta.uid() != dir_meta.uid() {
        return Some("not owned by root or the fabric store's owner");
    }
    if meta.mode() & 0o022 != 0 {
        return Some("group- or world-writable");
    }
    match meta.modified().map(|t| t.elapsed()) {
        Ok(Ok(age)) if age <= WINDOW_TRIGGER_MAX_AGE => None,
        // A clock that says the file is from the future is a clock
        // problem, not an attack; honor the request.
        Ok(Err(_)) => None,
        Ok(Ok(_)) => Some("older than the one-hour request window"),
        Err(_) => Some("modification time unreadable"),
    }
}

/// Non-Unix builds cannot check ownership, so they fail closed.
#[cfg(not(unix))]
fn trigger_trust_error(
    _state_dir: &std::path::Path,
    _meta: &std::fs::Metadata,
) -> Option<&'static str> {
    Some("ownership checks unsupported on this platform")
}

#[cfg(test)]
mod tests {
    use super::*;

    // rivet: verifies SWREQ-MATTER-009
    #[cfg(unix)]
    #[test]
    fn window_trigger_is_single_use() {
        let dir = std::env::temp_dir().join(format!("wohl-trigger-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!consume_window_trigger(&dir), "no trigger file, no window");
        std::fs::write(window_trigger_path(&dir), b"").unwrap();
        set_trigger_mode(&dir, 0o600);
        assert!(consume_window_trigger(&dir), "trigger file opens once");
        assert!(
            !consume_window_trigger(&dir),
            "consumed: a restart must not reopen"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    fn set_trigger_mode(dir: &std::path::Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            window_trigger_path(dir),
            std::fs::Permissions::from_mode(mode),
        )
        .unwrap();
    }

    // rivet: verifies SWREQ-MATTER-009
    // Planted: a trigger anyone else could have written must be refused
    // AND spent — never honored, never left to retry on the next boot.
    #[cfg(unix)]
    #[test]
    fn untrusted_window_trigger_is_refused_and_spent() {
        for mode in [0o666u32, 0o622, 0o620] {
            let dir = std::env::temp_dir()
                .join(format!("wohl-trigger-perm-{mode:o}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(window_trigger_path(&dir), b"").unwrap();
            set_trigger_mode(&dir, mode);
            assert!(
                !consume_window_trigger(&dir),
                "mode {mode:o} trigger must be refused"
            );
            assert!(
                !window_trigger_path(&dir).exists(),
                "refused trigger must still be consumed"
            );
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    // rivet: verifies SWREQ-MATTER-009
    // Planted: a request from a forgotten earlier attempt (older than
    // the one-hour request window) must be refused and spent.
    #[cfg(unix)]
    #[test]
    fn stale_window_trigger_is_refused_and_spent() {
        let dir = std::env::temp_dir().join(format!("wohl-trigger-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(window_trigger_path(&dir), b"").unwrap();
        set_trigger_mode(&dir, 0o600);
        let old = std::time::SystemTime::now() - (WINDOW_TRIGGER_MAX_AGE * 2);
        std::fs::File::options()
            .write(true)
            .open(window_trigger_path(&dir))
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(
            !consume_window_trigger(&dir),
            "stale trigger must be refused"
        );
        assert!(
            !window_trigger_path(&dir).exists(),
            "stale trigger must still be consumed"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // rivet: verifies SWREQ-MATTER-009
    // Planted: a symlink is not a trigger — honoring one would let a
    // link into an attacker-writable place satisfy the ownership check.
    #[cfg(unix)]
    #[test]
    fn symlink_window_trigger_is_refused() {
        let dir = std::env::temp_dir().join(format!("wohl-trigger-sym-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("elsewhere");
        std::fs::write(&target, b"").unwrap();
        std::os::unix::fs::symlink(&target, window_trigger_path(&dir)).unwrap();
        assert!(
            !consume_window_trigger(&dir),
            "symlink trigger must be refused"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn handler(cache: Arc<AttributeCache>, wohl_endpoint_id: u32) -> CacheBooleanState {
        CacheBooleanState::new(Dataver::new(1), cache, wohl_endpoint_id)
    }

    // rivet: verifies SWREQ-MATTER-008
    #[test]
    fn startup_restore_is_mirrored_but_never_commands_the_worker() {
        let cache = Arc::new(AttributeCache::new());
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        let logic = PresenceOnOffLogic::new(tx, Arc::clone(&cache), 7);

        // First call = rs-matter's startup restore (here: a stale Off).
        logic.set_on_off(false);
        assert_eq!(
            cache.get(AttributeKey::new(7, 0x0006, 0x0000)),
            Some(AttributeValue::Bool(false)),
            "restore is mirrored into the cache"
        );
        assert!(
            rx.try_recv().is_err(),
            "the restore must not reach the presence worker: boot presence \
             is unknown and unknown targets present"
        );

        // Second call = a real controller command; it must forward.
        logic.set_on_off(true);
        assert_eq!(rx.try_recv(), Ok(true), "a real command forwards");
    }

    #[test]
    fn fallback_rank_prefers_wired_then_wireless_then_anything() {
        // #81: ens5/enp3s0 (cloud/PCIe naming) must rank with eth0/eno1,
        // ahead of wlan0, and nothing may be excluded outright.
        for wired in ["eth0", "eno1", "ens5", "enp3s0"] {
            assert_eq!(fallback_interface_rank(wired), 0, "{wired}");
        }
        assert_eq!(fallback_interface_rank("wlan0"), 1);
        assert_eq!(fallback_interface_rank("wlp2s0"), 1);
        for other in ["podman0", "docker0", "tailscale0", "utun3"] {
            assert_eq!(fallback_interface_rank(other), 2, "{other}");
        }
    }

    #[test]
    fn current_state_false_when_cache_empty() {
        let cache = Arc::new(AttributeCache::new());
        let h = handler(cache, 1);
        assert!(
            !h.current_state(),
            "no published value → BooleanState false (no leak)"
        );
    }

    #[test]
    fn current_state_true_after_leak_published() {
        let cache = Arc::new(AttributeCache::new());
        // Simulate the publish path writing a leak=true into the cache
        // at wohl endpoint 1, BooleanState cluster, StateValue attr.
        cache.set(
            AttributeKey::new(1, MatterCluster::BooleanState.cluster_id(), 0x0000),
            AttributeValue::Bool(true),
        );
        let h = handler(cache, 1);
        assert!(h.current_state(), "leak published → BooleanState true");
    }

    #[test]
    fn current_state_reads_its_own_endpoint_only() {
        let cache = Arc::new(AttributeCache::new());
        // Leak published at endpoint 2, but this handler serves
        // endpoint 1 — it must NOT report the other endpoint's state.
        cache.set(
            AttributeKey::new(2, MatterCluster::BooleanState.cluster_id(), 0x0000),
            AttributeValue::Bool(true),
        );
        let h = handler(cache, 1);
        assert!(
            !h.current_state(),
            "handler for ep1 must not leak ep2's state"
        );
    }

    #[test]
    fn dev_type_water_leak_detector_is_0x0043() {
        assert_eq!(DEV_TYPE_WATER_LEAK_DETECTOR.dtype, 0x0043);
    }
}
