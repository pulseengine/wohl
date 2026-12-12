//! Wohl OTA Core — dual-bank firmware update state machine.
//!
//! Design-before-hardware: this crate proves the OTA state machine in
//! software *before* any board-specific glue. The AADL model in
//! `spar/wohl_firmware.aadl` (NodeBootloader, OTAManager, OTAManagerProcess)
//! declares the threads and ports — this crate is the verified core that
//! those threads will eventually call.
//!
//! ## Model
//!
//! Two firmware slots: `A` and `B`. At rest, one is `Active` (running) and
//! the other is `Standby` (free to be overwritten). Updates are streamed
//! into the standby slot, verified, then atomically swapped to become the
//! new active slot. Rollback reverts the swap.
//!
//! ## Safety invariants (Kani-verified)
//!
//! - **OTA-P01** — downloads never target the active slot
//! - **OTA-P02** — only `Ready` → `Swapping` transitions are accepted
//! - **OTA-P03** — `bytes_received` never exceeds `total_bytes`
//! - **OTA-P04** — no panics for any sequence of public API calls
//! - **OTA-P05** — `Ready` is reachable only if the supplied image digest
//!   matches `manifest.sha256` (and the signature verifies)
//! - **OTA-P06** — `rollback` only reverts a slot a prior `swap` recorded,
//!   and a second `rollback` with no intervening swap fails cleanly
//! - **OTA-P07** — an unknown signature-algorithm id never reaches `Ready`,
//!   for any manifest, digest and verifier verdict (SWREQ-OTA-002)
//! - **OTA-P08** — a manifest whose `version` is at or below the device's
//!   version floor never reaches `Ready`, even correctly signed — a
//!   replayed old signed manifest cannot downgrade firmware
//!   (SWREQ-OTA-003)
//! - **OTA-P09** — a manifest for a different hardware target never
//!   reaches `Ready`, even correctly signed (SWREQ-OTA-003)
//! - **OTA-P10** — while a swap is unconfirmed, no new download can start,
//!   so the slot a `rollback` would activate is never overwritten and
//!   swaps cannot chain past the floor (SWREQ-OTA-003)
//!
//! Signature verification is abstracted via [`SignatureVerifier`]. The
//! real Ed25519 backend is [`crate::ed25519::Ed25519Verifier`] (feature
//! `ed25519`); the [`AlwaysAccept`] and [`AlwaysReject`] stubs in this
//! module exist only for tests and bounded model-checking and must never
//! be wired into a shipping path.
//!
//! The image-content hash (SHA-256) is computed *outside* the core — by the
//! HAL/caller over the received bytes — and passed into [`OtaCore::verify`].
//! The core stays crypto-free: it performs only the fixed-size byte-for-byte
//! `[u8; 32]` equality against `manifest.sha256`. This mirrors the
//! delegation pattern already used for [`SignatureVerifier`].

#![allow(clippy::needless_return)]

/// Maximum manifest payload size we are willing to consider, in bytes.
/// Bounds Kani's search space and reflects the per-image budget on Gale
/// nodes (≤ 1 MiB of usable flash per slot on ESP32-class hardware).
pub const MAX_IMAGE_BYTES: u32 = 1_048_576;

/// Maximum bytes accepted in a single `write_chunk` call. Keeps Kani
/// loops small and matches CFDP file-data PDU sizing (≈ 1 KiB).
pub const MAX_CHUNK_BYTES: u32 = 1024;

// ── Slot model ──────────────────────────────────────────────────────────

/// Identifier of a firmware slot. The hardware has exactly two banks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Slot {
    A,
    B,
}

impl Slot {
    /// The opposite bank — used to compute the standby of an active slot.
    pub const fn other(self) -> Slot {
        match self {
            Slot::A => Slot::B,
            Slot::B => Slot::A,
        }
    }
}

// ── Signature algorithm registry (SWREQ-OTA-002, decision pqc-ota-agile) ─

/// Largest signature the manifest can carry, in bytes. Sized for
/// post-quantum agility: it clears ML-DSA-65 (3309 B), a hybrid
/// Ed25519 + ML-DSA-65 (64 + 3309 = 3373 B), SLH-DSA-SHA2-128s (7856 B)
/// and its Ed25519 hybrid (7920 B). Larger SLH-DSA parameter sets would
/// need this bound raised — a const bump, not a wire-format break, since
/// the wire carries the declared `sig_len`.
pub const MAX_SIG_BYTES: usize = 8192;

/// Domain-separation prefix of the signed header: 8 ASCII bytes naming
/// the protocol plus one format-version byte. A signature over a wohl
/// OTA manifest can never be confused with a signature the same key made
/// over any other message type (SWREQ-OTA-003).
pub const MANIFEST_MAGIC: [u8; 9] = *b"WOHL-OTA\x01";

/// Length of the manifest's canonical signed header: magic (9) +
/// version (4) + size_bytes (4) + sha256 (32) + hw class (2) +
/// hw rev (2) + sig_alg (2) + sig_len (2), integers little-endian. The
/// signature is computed over exactly these bytes.
pub const MANIFEST_HEADER_BYTES: usize = 57;

/// Upper bound on a serialized manifest: the fixed signed header plus the
/// largest admissible signature.
pub const MAX_MANIFEST_BYTES: usize = MANIFEST_HEADER_BYTES + MAX_SIG_BYTES;

/// Signature-algorithm identifier carried in the manifest. Kept as a raw
/// id (not an enum) so an *unknown* id is representable — and refusable —
/// rather than unparseable.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SigAlgId(pub u16);

/// v1's single accepted algorithm: Ed25519, 64-byte signature.
pub const SIG_ALG_ED25519: SigAlgId = SigAlgId(1);

/// Expected signature length for a known algorithm id; `None` means the
/// id is unknown and the manifest must be refused (SWREQ-OTA-002). A
/// later ML-DSA / SLH-DSA / hybrid key is a new arm here, not a format
/// change.
pub const fn sig_len_for(alg: SigAlgId) -> Option<usize> {
    match alg.0 {
        1 => Some(64), // Ed25519
        _ => None,
    }
}

// ── Hardware target binding (SWREQ-OTA-003) ─────────────────────────────

/// Identifies which hardware a firmware image is for: node class (e.g.
/// door-contact vs hub) and hardware revision. The device's own target is
/// compiled into the bootloader; a signed manifest for any other target
/// is refused, so an image signed for one node class can never be
/// replayed onto another.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct HwTarget {
    pub class: u16,
    pub rev: u16,
}

/// Fixed hardware target used by tests and Kani harnesses.
#[cfg(any(test, kani))]
pub const TEST_TARGET: HwTarget = HwTarget { class: 1, rev: 1 };

// ── Manifest ────────────────────────────────────────────────────────────

/// Update manifest streamed by the hub OTA manager. The wire format is a
/// fixed [`MANIFEST_HEADER_BYTES`]-byte little-endian header followed by
/// exactly `sig_len` signature bytes, so the on-node bootloader can parse
/// it without any serialization library; in memory the signature lives in
/// a fixed [`MAX_SIG_BYTES`] buffer of which the first `sig_len` bytes
/// are meaningful.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct OtaManifest {
    /// Firmware version; must be strictly greater than the device's
    /// version floor (anti-rollback, SWREQ-OTA-003).
    pub version: u32,
    pub size_bytes: u32,
    pub sha256: [u8; 32],
    /// Hardware target this image is built and signed for.
    pub target: HwTarget,
    /// Signature algorithm id; v1 accepts only [`SIG_ALG_ED25519`].
    pub sig_alg: SigAlgId,
    /// Number of meaningful bytes in `signature`.
    pub sig_len: u16,
    /// Signature bytes; only `signature[..sig_len as usize]` is used.
    pub signature: [u8; MAX_SIG_BYTES],
}

impl OtaManifest {
    /// Cheap structural sanity check applied *before* signature
    /// verification — catches obviously-malformed manifests so we don't
    /// waste a slot allocating space for an impossible image. Algorithm
    /// *knowledge* is deliberately not checked here: an unknown id is a
    /// distinct refusal in [`OtaCore::verify`], not a malformed manifest.
    pub fn is_well_formed(&self) -> bool {
        self.size_bytes > 0
            && self.size_bytes <= MAX_IMAGE_BYTES
            && self.sig_len as usize <= MAX_SIG_BYTES
    }

    /// The canonical bytes a manifest signature is computed over: the
    /// domain-separation magic, then the fixed header little-endian,
    /// excluding the signature itself. Crypto-free byte packing — the
    /// core never hashes or verifies.
    pub fn signed_bytes(&self) -> [u8; MANIFEST_HEADER_BYTES] {
        let mut out = [0u8; MANIFEST_HEADER_BYTES];
        out[0..9].copy_from_slice(&MANIFEST_MAGIC);
        out[9..13].copy_from_slice(&self.version.to_le_bytes());
        out[13..17].copy_from_slice(&self.size_bytes.to_le_bytes());
        out[17..49].copy_from_slice(&self.sha256);
        out[49..51].copy_from_slice(&self.target.class.to_le_bytes());
        out[51..53].copy_from_slice(&self.target.rev.to_le_bytes());
        out[53..55].copy_from_slice(&self.sig_alg.0.to_le_bytes());
        out[55..57].copy_from_slice(&self.sig_len.to_le_bytes());
        out
    }
}

// ── Signature verification (trait abstraction) ─────────────────────────

/// Pluggable signature verifier. The real Ed25519 backend is
/// [`crate::ed25519::Ed25519Verifier`]; this trait keeps the
/// state-machine core crypto-free and easy to verify.
pub trait SignatureVerifier {
    /// Returns `true` iff `signature` is a valid signature over
    /// [`OtaManifest::signed_bytes`]. The core calls this only after the
    /// algorithm id is known and `signature.len()` equals the algorithm's
    /// expected length. Implementations must be pure and panic-free.
    fn verify(&self, manifest: &OtaManifest, signature: &[u8]) -> bool;
}

/// Stub verifier that always succeeds — used in happy-path tests and to
/// prove progress-related invariants under Kani. Never wire this into a
/// shipping path (SWREQ-OTA-002).
#[derive(Clone, Copy, Debug)]
pub struct AlwaysAccept;

impl SignatureVerifier for AlwaysAccept {
    fn verify(&self, _manifest: &OtaManifest, _signature: &[u8]) -> bool {
        true
    }
}

/// Stub verifier that always rejects — used to prove that the state
/// machine never promotes an unverified image.
#[derive(Clone, Copy, Debug)]
pub struct AlwaysReject;

impl SignatureVerifier for AlwaysReject {
    fn verify(&self, _manifest: &OtaManifest, _signature: &[u8]) -> bool {
        false
    }
}

// ── State machine ──────────────────────────────────────────────────────

/// Top-level OTA state.
///
/// Invariants enforced by transition functions (see Kani harnesses for
/// machine-checkable statements):
///
/// 1. The slot referenced by `Downloading` / `Verifying` / `Ready` is the
///    *standby* slot — i.e. **never** equal to `active`.
/// 2. `bytes_received <= total_bytes` in `Downloading`.
/// 3. Transitions to `Swapping` are only legal from `Ready`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OtaState {
    /// Nothing in progress. The active slot is the only one with valid code.
    Idle,
    /// Image being streamed into `slot` (standby).
    Downloading {
        slot: Slot,
        bytes_received: u32,
        total_bytes: u32,
    },
    /// Download complete; checking manifest signature.
    Verifying { slot: Slot },
    /// Verified — a swap call will promote this slot.
    Ready { slot: Slot },
    /// Transient — the bootloader is rewriting the boot pointer.
    Swapping,
}

/// Errors that the public API can return. All variants are recoverable;
/// the caller is expected to either retry, rollback, or abort.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OtaError {
    /// API called from a state that doesn't accept it.
    WrongState,
    /// Manifest's `size_bytes` is zero or exceeds `MAX_IMAGE_BYTES`.
    BadManifest,
    /// Chunk would overrun the declared `total_bytes`.
    ChunkOverflow,
    /// Chunk size exceeds `MAX_CHUNK_BYTES`.
    ChunkTooLarge,
    /// Manifest names a signature-algorithm id this firmware does not
    /// know. Refused without consulting the verifier (SWREQ-OTA-002).
    UnknownSigAlg,
    /// Signature verification failed, or the declared `sig_len` does not
    /// match the algorithm's expected length.
    BadSignature,
    /// Manifest is signed for a different hardware target
    /// (SWREQ-OTA-003).
    WrongTarget,
    /// Manifest's `version` is at or below the device's version floor —
    /// a correctly signed old manifest must not downgrade firmware
    /// (SWREQ-OTA-003).
    StaleVersion,
    /// The computed image digest does not match `manifest.sha256`.
    BadImageDigest,
    /// `finish_download` called before all bytes were received.
    Incomplete,
    /// `rollback` called with no swap to revert (no unconfirmed swap recorded).
    NothingToRollback,
    /// `start_download` called while a swap awaits confirmation: the
    /// standby slot is the rollback slot during that window, so writing
    /// into it would make `rollback` activate unverified flash, and a
    /// chained swap would skip the floor advance. Resolve with
    /// `confirm_swap` or `rollback` first (OTA-P10, SWREQ-OTA-003).
    UnconfirmedSwap,
    /// `confirm_swap` called with no unconfirmed swap — the caller has
    /// lost track of the confirm window (e.g. a reset without restoring
    /// the persisted swap state), which would silently drop a floor
    /// advance (SWREQ-OTA-003).
    NothingToConfirm,
}

/// The OTA core. Holds the current active slot, the in-flight state, the
/// device's hardware target and its anti-rollback version floor.
#[derive(Clone, Copy, Debug)]
pub struct OtaCore {
    active: Slot,
    state: OtaState,
    /// Manifest of the in-flight update (None outside of a download).
    pending: Option<OtaManifest>,
    /// The most recent swap while it has not been confirmed or rolled
    /// back: the slot that was `active` before it, and the version it
    /// promoted (which becomes the floor on `confirm_swap`). `Some` means
    /// a rollback is available — and, to keep that rollback sound, no new
    /// download may start (OTA-P10). The caller persists this across
    /// resets and feeds it back into [`OtaCore::new`]: losing it would
    /// silently drop the pending floor advance (fail-open).
    unconfirmed: Option<(Slot, u32)>,
    /// The hardware this device is; manifests for any other target are
    /// refused (SWREQ-OTA-003).
    target: HwTarget,
    /// Anti-rollback floor: a manifest must carry `version` strictly
    /// greater than this. Advanced only by `confirm_swap`, so an
    /// unconfirmed update can still be rolled back (SWREQ-OTA-003). The
    /// caller persists it in monotonic, tamper-resistant storage and
    /// feeds it back into [`OtaCore::new`] on boot.
    min_version: u32,
}

impl OtaCore {
    /// Construct an OTA core with `active` as the currently-running bank,
    /// `target` as this device's compiled-in hardware identity,
    /// `min_version` as the anti-rollback floor read from monotonic
    /// storage, and `unconfirmed` as the persisted not-yet-confirmed swap
    /// (from [`unconfirmed_swap`](Self::unconfirmed_swap)), if a reset
    /// interrupted the confirm window (SWREQ-OTA-003). Passing `None`
    /// when a swap was pending silently drops the floor advance that
    /// `confirm_swap` would have made — the caller owns that persistence.
    pub const fn new(
        active: Slot,
        target: HwTarget,
        min_version: u32,
        unconfirmed: Option<(Slot, u32)>,
    ) -> Self {
        Self {
            active,
            state: OtaState::Idle,
            pending: None,
            unconfirmed,
            target,
            min_version,
        }
    }

    /// The slot currently executing code.
    pub fn active_slot(&self) -> Slot {
        self.active
    }

    /// The slot that updates would write into (always `active.other()`).
    pub fn standby_slot(&self) -> Slot {
        self.active.other()
    }

    pub fn state(&self) -> OtaState {
        self.state
    }

    pub fn pending_manifest(&self) -> Option<OtaManifest> {
        self.pending
    }

    /// The slot a `rollback` would currently revert to, if any. `Some`
    /// after a `swap` and before a `confirm_swap`/`rollback`; `None`
    /// otherwise (fresh boot, or once the swap has been confirmed).
    pub fn rollback_target(&self) -> Option<Slot> {
        self.unconfirmed.map(|(slot, _)| slot)
    }

    /// The not-yet-confirmed swap (previous slot, promoted version), for
    /// the caller to persist across resets and feed back into
    /// [`OtaCore::new`] (SWREQ-OTA-003).
    pub fn unconfirmed_swap(&self) -> Option<(Slot, u32)> {
        self.unconfirmed
    }

    /// The current anti-rollback floor. The caller persists this to
    /// monotonic storage after [`confirm_swap`](Self::confirm_swap).
    pub fn min_version(&self) -> u32 {
        self.min_version
    }

    /// Begin a download for the given manifest into the standby slot.
    ///
    /// Only legal from `Idle`, and only while no swap is awaiting
    /// confirmation: the standby slot *is* the rollback slot during that
    /// window, so writing into it would let a later `rollback` activate
    /// unverified flash, and chaining a second swap would skip the floor
    /// advance (OTA-P10, SWREQ-OTA-003). Resolve the window with
    /// [`confirm_swap`](Self::confirm_swap) or
    /// [`rollback`](Self::rollback) first. The destination is **always**
    /// the standby slot — callers cannot pick — which is what guarantees
    /// OTA-P01.
    pub fn start_download(&mut self, manifest: OtaManifest) -> Result<(), OtaError> {
        if !matches!(self.state, OtaState::Idle) {
            return Err(OtaError::WrongState);
        }
        if self.unconfirmed.is_some() {
            return Err(OtaError::UnconfirmedSwap);
        }
        if !manifest.is_well_formed() {
            return Err(OtaError::BadManifest);
        }
        self.state = OtaState::Downloading {
            slot: self.active.other(),
            bytes_received: 0,
            total_bytes: manifest.size_bytes,
        };
        self.pending = Some(manifest);
        Ok(())
    }

    /// Account for `chunk_len` bytes of payload written into the standby
    /// slot. The actual flash write happens in the caller (HAL); this core
    /// only tracks the byte counter and bounds-checks against `total_bytes`.
    pub fn write_chunk(&mut self, chunk_len: u32) -> Result<(), OtaError> {
        if chunk_len > MAX_CHUNK_BYTES {
            return Err(OtaError::ChunkTooLarge);
        }
        match self.state {
            OtaState::Downloading {
                slot,
                bytes_received,
                total_bytes,
            } => {
                // Saturating + explicit check — even if `chunk_len` is
                // huge we cannot wrap, because `MAX_CHUNK_BYTES` is small.
                let new = bytes_received.saturating_add(chunk_len);
                if new > total_bytes {
                    return Err(OtaError::ChunkOverflow);
                }
                self.state = OtaState::Downloading {
                    slot,
                    bytes_received: new,
                    total_bytes,
                };
                Ok(())
            }
            _ => Err(OtaError::WrongState),
        }
    }

    /// Mark the download as complete and move into `Verifying`.
    /// Fails if not all declared bytes have been received.
    pub fn finish_download(&mut self) -> Result<(), OtaError> {
        match self.state {
            OtaState::Downloading {
                slot,
                bytes_received,
                total_bytes,
            } => {
                if bytes_received != total_bytes {
                    return Err(OtaError::Incomplete);
                }
                self.state = OtaState::Verifying { slot };
                Ok(())
            }
            _ => Err(OtaError::WrongState),
        }
    }

    /// Verify the pending update and, on success, transition to `Ready`.
    ///
    /// Reaching `Ready` requires **all of**:
    ///
    /// 1. the manifest's `sig_alg` is a known algorithm id and `sig_len`
    ///    equals that algorithm's expected signature length — an unknown
    ///    id is refused with [`OtaError::UnknownSigAlg`] *before* the
    ///    verifier is consulted (OTA-P07, SWREQ-OTA-002),
    /// 2. the manifest's `target` equals this device's compiled-in
    ///    hardware target — a mismatch is [`OtaError::WrongTarget`]
    ///    (OTA-P09, SWREQ-OTA-003),
    /// 3. `verifier` accepts the manifest signature,
    /// 4. the manifest's `version` is strictly greater than the device's
    ///    anti-rollback floor — checked *after* the signature so the
    ///    refusal is of a proven-authentic-but-stale manifest
    ///    ([`OtaError::StaleVersion`], OTA-P08, SWREQ-OTA-003), **and**
    /// 5. `image_digest` — the SHA-256 the caller/HAL computed over the
    ///    bytes actually streamed into the standby slot — equals
    ///    `manifest.sha256` byte-for-byte.
    ///
    /// The core stays crypto-free: the hash *computation* is delegated to
    /// the caller (same pattern as [`SignatureVerifier`]); the core only
    /// performs the fixed-size `[u8; 32]` equality. If either check fails
    /// the machine aborts back to `Idle` and clears the pending manifest —
    /// an unverified image can never become `Ready`.
    pub fn verify<V: SignatureVerifier>(
        &mut self,
        verifier: &V,
        image_digest: &[u8; 32],
    ) -> Result<(), OtaError> {
        match self.state {
            OtaState::Verifying { slot } => {
                // pending is always Some in Verifying — set in start_download
                // and never cleared until Idle is reached again.
                let m = match self.pending {
                    Some(m) => m,
                    None => {
                        // Defensive: should be unreachable. Reset to Idle
                        // rather than panic.
                        self.state = OtaState::Idle;
                        return Err(OtaError::WrongState);
                    }
                };
                // (a) The algorithm id must be one this firmware knows,
                // and the declared length must match it. Refused before
                // the verifier is consulted (OTA-P07).
                let expected_len = match sig_len_for(m.sig_alg) {
                    Some(len) => len,
                    None => {
                        self.state = OtaState::Idle;
                        self.pending = None;
                        return Err(OtaError::UnknownSigAlg);
                    }
                };
                if m.sig_len as usize != expected_len {
                    self.state = OtaState::Idle;
                    self.pending = None;
                    return Err(OtaError::BadSignature);
                }
                // (b) The image must be signed for *this* hardware
                // (OTA-P09). The target is part of the signed header, so
                // a forged target cannot verify either.
                if m.target != self.target {
                    self.state = OtaState::Idle;
                    self.pending = None;
                    return Err(OtaError::WrongTarget);
                }
                // (c) Manifest signature must verify. `expected_len` is a
                // registry constant <= MAX_SIG_BYTES, so the slice cannot
                // panic.
                if !verifier.verify(&m, &m.signature[..expected_len]) {
                    self.state = OtaState::Idle;
                    self.pending = None;
                    return Err(OtaError::BadSignature);
                }
                // (d) Anti-rollback (OTA-P08): a correctly signed old
                // manifest must not downgrade the firmware.
                if m.version <= self.min_version {
                    self.state = OtaState::Idle;
                    self.pending = None;
                    return Err(OtaError::StaleVersion);
                }
                // (e) The downloaded image must match the manifest hash.
                // Crypto-free: a plain fixed-size byte comparison.
                if *image_digest != m.sha256 {
                    self.state = OtaState::Idle;
                    self.pending = None;
                    return Err(OtaError::BadImageDigest);
                }
                self.state = OtaState::Ready { slot };
                Ok(())
            }
            _ => Err(OtaError::WrongState),
        }
    }

    /// Swap the standby slot in — promoting it to active. Only legal from
    /// `Ready`. After a successful swap the previous active becomes the
    /// new standby (still holds the prior image for rollback).
    ///
    /// The pre-swap active slot and the promoted version are recorded in
    /// `unconfirmed`, opening the
    /// post-swap rollback window. The window is closed by either
    /// [`confirm_swap`](Self::confirm_swap) or [`rollback`](Self::rollback).
    pub fn swap(&mut self) -> Result<(), OtaError> {
        match self.state {
            OtaState::Ready { slot } => {
                // The standby slot must match the active's other half —
                // this is structural, but assert via match for clarity.
                self.state = OtaState::Swapping;
                // Commit the swap immediately. In real hardware
                // `Swapping` would briefly straddle a reset; here we
                // model it as instantaneous from the state-machine view.
                //
                // Record the slot we are leaving so a subsequent
                // `rollback` has a concrete, verified slot to revert to,
                // and the promoted image's version so `confirm_swap` can
                // advance the anti-rollback floor (SWREQ-OTA-003).
                // `pending` is always Some in Ready; the defensive 0
                // makes a (unreachable) missing manifest a no-op floor
                // advance rather than a panic.
                let promoted = match self.pending {
                    Some(m) => m.version,
                    None => 0,
                };
                self.unconfirmed = Some((self.active, promoted));
                self.active = slot;
                self.state = OtaState::Idle;
                self.pending = None;
                Ok(())
            }
            _ => Err(OtaError::WrongState),
        }
    }

    /// Confirm (commit) the most recent swap, making the new firmware
    /// permanent. Closes the rollback window so a later `rollback` cannot
    /// revert to a slot whose image may since have been overwritten, and
    /// advances the anti-rollback floor to the confirmed image's version
    /// — only here, so an unconfirmed update can still be rolled back
    /// (SWREQ-OTA-003). The caller persists the new floor to monotonic
    /// storage.
    ///
    /// With no unconfirmed swap this returns
    /// [`OtaError::NothingToConfirm`] rather than a silent `Ok`: a caller
    /// that confirms twice, or confirms after a reset without restoring
    /// the persisted swap, has lost track of the floor advance and must
    /// hear about it. Only legal from `Idle` — refusing during a
    /// download/verify keeps the rollback window and the in-flight update
    /// from interleaving.
    pub fn confirm_swap(&mut self) -> Result<(), OtaError> {
        match self.state {
            OtaState::Idle => match self.unconfirmed {
                Some((_, v)) => {
                    // The floor never moves backwards, even if a caller
                    // somehow confirmed an older image.
                    if v > self.min_version {
                        self.min_version = v;
                    }
                    self.unconfirmed = None;
                    Ok(())
                }
                None => Err(OtaError::NothingToConfirm),
            },
            _ => Err(OtaError::WrongState),
        }
    }

    /// Revert the most recent, as-yet-unconfirmed swap.
    ///
    /// Succeeds **only** when an unconfirmed swap is recorded — i.e. a `swap` has
    /// happened and has not yet been confirmed (or already rolled back).
    /// On success it restores `active` to the recorded pre-swap slot and
    /// clears it, so a second `rollback` with no intervening
    /// `swap` fails cleanly with [`OtaError::NothingToRollback`] — it
    /// never promotes a slot that no swap ever produced.
    ///
    /// Legal only from `Idle`: we refuse to rollback mid-update to avoid
    /// losing the in-progress image, and a fresh boot (no swap) is
    /// rejected because nothing is recorded.
    pub fn rollback(&mut self) -> Result<(), OtaError> {
        match self.state {
            OtaState::Idle => match self.unconfirmed {
                Some((prev, _)) => {
                    // The unconfirmed image's version never becomes the
                    // floor: the floor stays where the last *confirmed*
                    // image put it (SWREQ-OTA-003).
                    self.active = prev;
                    self.unconfirmed = None;
                    Ok(())
                }
                None => Err(OtaError::NothingToRollback),
            },
            _ => Err(OtaError::WrongState),
        }
    }

    /// Abort an in-flight update and return to `Idle`. Always safe.
    pub fn abort(&mut self) {
        self.state = OtaState::Idle;
        self.pending = None;
    }

    // ── Inspector helpers (used by both tests and Kani proofs) ───────

    /// Returns the slot currently being written, if any.
    pub fn target_slot(&self) -> Option<Slot> {
        match self.state {
            OtaState::Downloading { slot, .. }
            | OtaState::Verifying { slot }
            | OtaState::Ready { slot } => Some(slot),
            OtaState::Idle | OtaState::Swapping => None,
        }
    }
}

// ── Plain Rust tests ────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// Distinctive non-zero digest so digest-mismatch tests are meaningful.
    const GOOD_DIGEST: [u8; 32] = [0xABu8; 32];

    fn manifest(size: u32) -> OtaManifest {
        OtaManifest {
            version: 1,
            size_bytes: size,
            sha256: GOOD_DIGEST,
            target: TEST_TARGET,
            sig_alg: SIG_ALG_ED25519,
            sig_len: 64,
            signature: [0u8; MAX_SIG_BYTES],
        }
    }

    /// Verifier that counts how often it is consulted — proves the core
    /// refuses an unknown algorithm id *before* any crypto runs.
    struct CountingAccept(core::cell::Cell<u32>);

    impl SignatureVerifier for CountingAccept {
        fn verify(&self, _m: &OtaManifest, _sig: &[u8]) -> bool {
            self.0.set(self.0.get() + 1);
            true
        }
    }

    /// Drive a core to `Verifying` with the given manifest.
    fn to_verifying(m: OtaManifest) -> OtaCore {
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        core.start_download(m).unwrap();
        let mut left = m.size_bytes;
        while left > 0 {
            let n = left.min(MAX_CHUNK_BYTES);
            core.write_chunk(n).unwrap();
            left -= n;
        }
        core.finish_download().unwrap();
        core
    }

    // rivet: verifies SWREQ-OTA-002
    #[test]
    fn unknown_sig_alg_refused_before_verifier() {
        for raw in [0u16, 2, 7, u16::MAX] {
            let mut m = manifest(64);
            m.sig_alg = SigAlgId(raw);
            let mut core = to_verifying(m);
            let v = CountingAccept(core::cell::Cell::new(0));
            // Even with a matching digest and an accepting verifier, an
            // unknown id must be refused — and without consulting the
            // verifier at all.
            assert_eq!(core.verify(&v, &GOOD_DIGEST), Err(OtaError::UnknownSigAlg));
            assert_eq!(v.0.get(), 0, "verifier consulted for unknown alg");
            assert_eq!(core.state(), OtaState::Idle);
            assert!(core.pending_manifest().is_none());
            assert_eq!(core.swap(), Err(OtaError::WrongState));
        }
    }

    // rivet: verifies SWREQ-OTA-002
    #[test]
    fn hybrid_and_slhdsa_signature_sizes_fit() {
        // ML-DSA-65 alone, hybrid Ed25519 + ML-DSA-65, and
        // SLH-DSA-SHA2-128s (plus its hybrid) must fit the buffer.
        const ML_DSA_65: usize = 3309;
        const HYBRID_ED25519_ML_DSA_65: usize = 64 + ML_DSA_65;
        const SLH_DSA_SHA2_128S: usize = 7856;
        // Compile-time: shrinking MAX_SIG_BYTES below any of these is a
        // build error, not a runtime surprise.
        const {
            assert!(ML_DSA_65 <= MAX_SIG_BYTES);
            assert!(HYBRID_ED25519_ML_DSA_65 <= MAX_SIG_BYTES);
            assert!(SLH_DSA_SHA2_128S <= MAX_SIG_BYTES);
            assert!(64 + SLH_DSA_SHA2_128S <= MAX_SIG_BYTES);
            assert!(MAX_MANIFEST_BYTES == MANIFEST_HEADER_BYTES + MAX_SIG_BYTES);
        }

        // A manifest *declaring* a hybrid-size signature is structurally
        // well-formed (the id itself stays refused until registered).
        let mut m = manifest(64);
        m.sig_len = HYBRID_ED25519_ML_DSA_65 as u16;
        assert!(m.is_well_formed());

        // A declared length over the bound is malformed and never starts.
        let mut over = manifest(64);
        over.sig_len = (MAX_SIG_BYTES + 1) as u16;
        assert!(!over.is_well_formed());
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        assert_eq!(core.start_download(over), Err(OtaError::BadManifest));
    }

    // rivet: verifies SWREQ-OTA-002
    #[test]
    fn wrong_sig_len_for_known_alg_refused() {
        for bad_len in [0u16, 63, 65, 3373] {
            let mut m = manifest(64);
            m.sig_len = bad_len; // alg stays Ed25519 (expects 64)
            let mut core = to_verifying(m);
            let v = CountingAccept(core::cell::Cell::new(0));
            assert_eq!(core.verify(&v, &GOOD_DIGEST), Err(OtaError::BadSignature));
            assert_eq!(v.0.get(), 0, "verifier consulted for bad length");
            assert_eq!(core.state(), OtaState::Idle);
        }
    }

    #[test]
    fn signed_bytes_is_canonical_le_header() {
        let m = manifest(0x0102_0304);
        let b = m.signed_bytes();
        assert_eq!(b.len(), MANIFEST_HEADER_BYTES);
        assert_eq!(&b[0..9], b"WOHL-OTA\x01"); // domain separation
        assert_eq!(&b[9..13], &1u32.to_le_bytes()); // version
        assert_eq!(&b[13..17], &0x0102_0304u32.to_le_bytes()); // size
        assert_eq!(&b[17..49], &GOOD_DIGEST);
        assert_eq!(&b[49..51], &1u16.to_le_bytes()); // hw class
        assert_eq!(&b[51..53], &1u16.to_le_bytes()); // hw rev
        assert_eq!(&b[53..55], &1u16.to_le_bytes()); // alg id
        assert_eq!(&b[55..57], &64u16.to_le_bytes()); // sig_len
    }

    // rivet: verifies SWREQ-OTA-003
    #[test]
    fn wrong_target_refused_before_verifier() {
        for (class, rev) in [(2u16, 1u16), (1, 2), (0, 0), (u16::MAX, u16::MAX)] {
            let mut m = manifest(64);
            m.target = HwTarget { class, rev };
            let mut core = to_verifying(m);
            let v = CountingAccept(core::cell::Cell::new(0));
            assert_eq!(core.verify(&v, &GOOD_DIGEST), Err(OtaError::WrongTarget));
            assert_eq!(v.0.get(), 0, "verifier consulted for wrong target");
            assert_eq!(core.state(), OtaState::Idle);
            assert_eq!(core.swap(), Err(OtaError::WrongState));
        }
    }

    // rivet: verifies SWREQ-OTA-003
    #[test]
    fn stale_version_refused_even_signed() {
        // Floor 5: versions 0..=5 are refused after the signature check,
        // 6 passes.
        for stale in [0u32, 1, 4, 5] {
            let mut m = manifest(64);
            m.version = stale;
            let mut core = OtaCore::new(Slot::A, TEST_TARGET, 5, None);
            core.start_download(m).unwrap();
            core.write_chunk(64).unwrap();
            core.finish_download().unwrap();
            assert_eq!(
                core.verify(&AlwaysAccept, &GOOD_DIGEST),
                Err(OtaError::StaleVersion)
            );
            assert_eq!(core.state(), OtaState::Idle);
            assert_eq!(core.min_version(), 5);
        }
        let mut m = manifest(64);
        m.version = 6;
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 5, None);
        core.start_download(m).unwrap();
        core.write_chunk(64).unwrap();
        core.finish_download().unwrap();
        core.verify(&AlwaysAccept, &GOOD_DIGEST).unwrap();
    }

    // rivet: verifies SWREQ-OTA-003
    #[test]
    fn floor_advances_only_on_confirm() {
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        let mut m = manifest(64);
        m.version = 7;
        core.start_download(m).unwrap();
        core.write_chunk(64).unwrap();
        core.finish_download().unwrap();
        core.verify(&AlwaysAccept, &GOOD_DIGEST).unwrap();
        core.swap().unwrap();
        // Swapped but unconfirmed: the floor has not moved, so a
        // legitimate rollback is still possible.
        assert_eq!(core.min_version(), 0);
        core.confirm_swap().unwrap();
        assert_eq!(core.min_version(), 7);
        // The confirmed version itself is now refused (replay).
        let mut replay = manifest(64);
        replay.version = 7;
        core.start_download(replay).unwrap();
        core.write_chunk(64).unwrap();
        core.finish_download().unwrap();
        assert_eq!(
            core.verify(&AlwaysAccept, &GOOD_DIGEST),
            Err(OtaError::StaleVersion)
        );
    }

    // rivet: verifies SWREQ-OTA-003
    #[test]
    fn rollback_keeps_floor() {
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 3, None);
        let mut m = manifest(64);
        m.version = 9;
        core.start_download(m).unwrap();
        core.write_chunk(64).unwrap();
        core.finish_download().unwrap();
        core.verify(&AlwaysAccept, &GOOD_DIGEST).unwrap();
        core.swap().unwrap();
        core.rollback().unwrap();
        // The rolled-back image's version never became the floor...
        assert_eq!(core.min_version(), 3);
        // ...and a later confirm has nothing to smuggle it in with.
        assert_eq!(core.confirm_swap(), Err(OtaError::NothingToConfirm));
        assert_eq!(core.min_version(), 3);
    }

    // rivet: verifies SWREQ-OTA-003
    #[test]
    fn download_refused_during_rollback_window() {
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        do_swap(&mut core);
        // Swapped but unconfirmed: the standby slot IS the rollback slot,
        // so no new download may start (it would let a later rollback
        // activate unverified flash, or chain a second swap past the
        // floor).
        let mut next = manifest(64);
        next.version = 2;
        assert_eq!(core.start_download(next), Err(OtaError::UnconfirmedSwap));
        assert_eq!(core.state(), OtaState::Idle);
        assert_eq!(core.rollback_target(), Some(Slot::A));
        // Rollback is still sound — the slot was never written.
        core.rollback().unwrap();
        assert_eq!(core.active_slot(), Slot::A);
        // With the window resolved, downloads are allowed again.
        core.start_download(next).unwrap();
        core.abort();

        // Same via confirm: window closes, downloads allowed.
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        do_swap(&mut core);
        core.confirm_swap().unwrap();
        core.start_download(next).unwrap();
    }

    // rivet: verifies SWREQ-OTA-003
    #[test]
    fn unconfirmed_swap_survives_reset_via_persistence() {
        // swap, then "reset": rebuild the core from persisted state.
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        let mut m = manifest(64);
        m.version = 7;
        core.start_download(m).unwrap();
        core.write_chunk(64).unwrap();
        core.finish_download().unwrap();
        core.verify(&AlwaysAccept, &GOOD_DIGEST).unwrap();
        core.swap().unwrap();
        let persisted = core.unconfirmed_swap();
        assert_eq!(persisted, Some((Slot::A, 7)));

        // Rebooted core, state restored: confirm advances the floor.
        let mut rebooted = OtaCore::new(Slot::B, TEST_TARGET, 0, persisted);
        assert_eq!(rebooted.rollback_target(), Some(Slot::A));
        rebooted.confirm_swap().unwrap();
        assert_eq!(rebooted.min_version(), 7);

        // Rebooted core, state restored: rollback still works and the
        // floor stays put.
        let mut rebooted = OtaCore::new(Slot::B, TEST_TARGET, 0, persisted);
        rebooted.rollback().unwrap();
        assert_eq!(rebooted.active_slot(), Slot::A);
        assert_eq!(rebooted.min_version(), 0);

        // Rebooted WITHOUT restoring: confirm says so instead of a
        // silent Ok that would hide the lost floor advance.
        let mut amnesiac = OtaCore::new(Slot::B, TEST_TARGET, 0, None);
        assert_eq!(amnesiac.confirm_swap(), Err(OtaError::NothingToConfirm));
    }

    #[test]
    fn happy_path_swaps_active() {
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        assert_eq!(core.active_slot(), Slot::A);
        core.start_download(manifest(2048)).unwrap();
        assert_eq!(core.target_slot(), Some(Slot::B));
        core.write_chunk(1024).unwrap();
        core.write_chunk(1024).unwrap();
        core.finish_download().unwrap();
        core.verify(&AlwaysAccept, &GOOD_DIGEST).unwrap();
        core.swap().unwrap();
        assert_eq!(core.active_slot(), Slot::B);
        assert_eq!(core.state(), OtaState::Idle);
    }

    #[test]
    fn target_slot_is_never_active() {
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        core.start_download(manifest(64)).unwrap();
        assert_ne!(core.target_slot().unwrap(), core.active_slot());
        core.abort();

        let mut core = OtaCore::new(Slot::B, TEST_TARGET, 0, None);
        core.start_download(manifest(64)).unwrap();
        assert_ne!(core.target_slot().unwrap(), core.active_slot());
    }

    #[test]
    fn write_chunk_rejects_overflow() {
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        core.start_download(manifest(1024)).unwrap();
        core.write_chunk(1024).unwrap();
        assert_eq!(core.write_chunk(1), Err(OtaError::ChunkOverflow));
    }

    #[test]
    fn write_chunk_rejects_too_large() {
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        core.start_download(manifest(2 * MAX_CHUNK_BYTES)).unwrap();
        assert_eq!(
            core.write_chunk(MAX_CHUNK_BYTES + 1),
            Err(OtaError::ChunkTooLarge)
        );
    }

    #[test]
    fn finish_requires_full_image() {
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        core.start_download(manifest(1024)).unwrap();
        core.write_chunk(512).unwrap();
        assert_eq!(core.finish_download(), Err(OtaError::Incomplete));
    }

    #[test]
    fn bad_manifest_rejected() {
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        assert_eq!(core.start_download(manifest(0)), Err(OtaError::BadManifest));
        assert_eq!(
            core.start_download(manifest(MAX_IMAGE_BYTES + 1)),
            Err(OtaError::BadManifest)
        );
    }

    #[test]
    fn bad_signature_resets_to_idle() {
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        core.start_download(manifest(64)).unwrap();
        core.write_chunk(64).unwrap();
        core.finish_download().unwrap();
        assert_eq!(
            core.verify(&AlwaysReject, &GOOD_DIGEST),
            Err(OtaError::BadSignature)
        );
        assert_eq!(core.state(), OtaState::Idle);
        assert_eq!(core.active_slot(), Slot::A); // unchanged
        assert!(core.pending_manifest().is_none());
    }

    #[test]
    fn wrong_digest_never_reaches_ready() {
        // Correctly-signed manifest paired with a payload whose hash does
        // not match `manifest.sha256` must NOT promote to Ready.
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        core.start_download(manifest(64)).unwrap();
        core.write_chunk(64).unwrap();
        core.finish_download().unwrap();
        let wrong_digest = [0x11u8; 32]; // != GOOD_DIGEST
        assert_eq!(
            core.verify(&AlwaysAccept, &wrong_digest),
            Err(OtaError::BadImageDigest)
        );
        assert_eq!(core.state(), OtaState::Idle);
        assert_eq!(core.active_slot(), Slot::A); // unchanged
        assert!(core.pending_manifest().is_none());
        // And a swap cannot follow.
        assert_eq!(core.swap(), Err(OtaError::WrongState));
    }

    #[test]
    fn swap_only_from_ready() {
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        assert_eq!(core.swap(), Err(OtaError::WrongState));
        core.start_download(manifest(64)).unwrap();
        assert_eq!(core.swap(), Err(OtaError::WrongState));
        core.write_chunk(64).unwrap();
        assert_eq!(core.swap(), Err(OtaError::WrongState));
        core.finish_download().unwrap();
        assert_eq!(core.swap(), Err(OtaError::WrongState));
        core.verify(&AlwaysAccept, &GOOD_DIGEST).unwrap();
        // Now Ready — swap should succeed.
        assert!(core.swap().is_ok());
    }

    #[test]
    fn rollback_rejected_during_update() {
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        core.start_download(manifest(64)).unwrap();
        assert_eq!(core.rollback(), Err(OtaError::WrongState));
        core.abort();
    }

    #[test]
    fn rollback_fails_on_fresh_boot() {
        // No swap has happened — rollback must NOT flip the active slot.
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        assert_eq!(core.rollback_target(), None);
        assert_eq!(core.rollback(), Err(OtaError::NothingToRollback));
        assert_eq!(core.active_slot(), Slot::A); // unchanged
    }

    /// Drive a full verified update so the core is `Idle` on `to` slot.
    fn do_swap(core: &mut OtaCore) {
        core.start_download(manifest(64)).unwrap();
        core.write_chunk(64).unwrap();
        core.finish_download().unwrap();
        core.verify(&AlwaysAccept, &GOOD_DIGEST).unwrap();
        core.swap().unwrap();
    }

    #[test]
    fn rollback_reverts_recorded_swap_then_fails() {
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        do_swap(&mut core);
        assert_eq!(core.active_slot(), Slot::B);
        assert_eq!(core.rollback_target(), Some(Slot::A));

        // First rollback reverts to the recorded pre-swap slot.
        assert!(core.rollback().is_ok());
        assert_eq!(core.active_slot(), Slot::A);
        assert_eq!(core.rollback_target(), None);

        // Second rollback, no intervening swap: fails cleanly, no flip.
        assert_eq!(core.rollback(), Err(OtaError::NothingToRollback));
        assert_eq!(core.active_slot(), Slot::A);
    }

    #[test]
    fn confirm_swap_closes_rollback_window() {
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        do_swap(&mut core);
        assert_eq!(core.rollback_target(), Some(Slot::A));
        core.confirm_swap().unwrap();
        assert_eq!(core.rollback_target(), None);
        // After confirm the new firmware is permanent — rollback refused.
        assert_eq!(core.rollback(), Err(OtaError::NothingToRollback));
        assert_eq!(core.active_slot(), Slot::B);
        // A second confirm has nothing to commit and says so.
        assert_eq!(core.confirm_swap(), Err(OtaError::NothingToConfirm));
    }

    #[test]
    fn abort_is_always_safe() {
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        core.abort(); // from Idle
        core.start_download(manifest(64)).unwrap();
        core.abort();
        assert_eq!(core.state(), OtaState::Idle);
        // Active slot must not change due to an abort.
        assert_eq!(core.active_slot(), Slot::A);
    }

    #[test]
    fn slot_other_is_involutive() {
        assert_eq!(Slot::A.other().other(), Slot::A);
        assert_eq!(Slot::B.other().other(), Slot::B);
        assert_ne!(Slot::A.other(), Slot::A);
    }
}

// ── proptest property tests ─────────────────────────────────────────────

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    fn manifest_strategy() -> impl Strategy<Value = OtaManifest> {
        // version starts at 1: the test cores run with a floor of 0, and
        // version 0 is (correctly) refused as StaleVersion.
        (1u32..=MAX_IMAGE_BYTES, 1u32.., any::<[u8; 32]>()).prop_map(|(size, version, sha256)| {
            OtaManifest {
                version,
                size_bytes: size,
                sha256,
                target: TEST_TARGET,
                sig_alg: SIG_ALG_ED25519,
                sig_len: 64,
                signature: [0u8; MAX_SIG_BYTES],
            }
        })
    }

    proptest! {
        /// Target slot is always the other one of active, throughout the
        /// download phase.
        #[test]
        fn target_never_equals_active(
            initial in prop_oneof![Just(Slot::A), Just(Slot::B)],
            m in manifest_strategy(),
        ) {
            let mut core = OtaCore::new(initial, TEST_TARGET, 0, None);
            core.start_download(m).unwrap();
            prop_assert_ne!(core.target_slot().unwrap(), core.active_slot());
        }

        /// `bytes_received` never exceeds `total_bytes` after any sequence
        /// of (possibly over-large) chunks.
        #[test]
        fn bytes_received_bounded(
            m in manifest_strategy(),
            chunks in proptest::collection::vec(0u32..=MAX_CHUNK_BYTES * 2, 0..32),
        ) {
            let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
            core.start_download(m).unwrap();
            for c in chunks {
                let _ = core.write_chunk(c);
                if let OtaState::Downloading { bytes_received, total_bytes, .. } = core.state() {
                    prop_assert!(bytes_received <= total_bytes);
                }
            }
        }

        /// Rejected signature always returns to Idle with unchanged active.
        #[test]
        fn bad_signature_is_idempotent(
            initial in prop_oneof![Just(Slot::A), Just(Slot::B)],
            m in manifest_strategy(),
        ) {
            let mut core = OtaCore::new(initial, TEST_TARGET, 0, None);
            core.start_download(m).unwrap();
            // Pump bytes to completion.
            let mut left = m.size_bytes;
            while left > 0 {
                let n = left.min(MAX_CHUNK_BYTES);
                core.write_chunk(n).unwrap();
                left -= n;
            }
            core.finish_download().unwrap();
            // Even with the *correct* digest, a rejected signature aborts.
            let _ = core.verify(&AlwaysReject, &m.sha256);
            prop_assert_eq!(core.state(), OtaState::Idle);
            prop_assert_eq!(core.active_slot(), initial);
        }

        /// Successful swap toggles the active slot and clears pending.
        #[test]
        fn swap_toggles_active(
            initial in prop_oneof![Just(Slot::A), Just(Slot::B)],
            size in 1u32..=4 * MAX_CHUNK_BYTES,
            digest in any::<[u8; 32]>(),
        ) {
            let m = OtaManifest {
                version: 1,
                size_bytes: size,
                sha256: digest,
                target: TEST_TARGET,
                sig_alg: SIG_ALG_ED25519,
                sig_len: 64,
                signature: [0u8; MAX_SIG_BYTES],
            };
            let mut core = OtaCore::new(initial, TEST_TARGET, 0, None);
            core.start_download(m).unwrap();
            let mut left = size;
            while left > 0 {
                let n = left.min(MAX_CHUNK_BYTES);
                core.write_chunk(n).unwrap();
                left -= n;
            }
            core.finish_download().unwrap();
            // Matching digest + accepting verifier → Ready → swap.
            core.verify(&AlwaysAccept, &digest).unwrap();
            core.swap().unwrap();
            prop_assert_eq!(core.active_slot(), initial.other());
            prop_assert_eq!(core.state(), OtaState::Idle);
            prop_assert!(core.pending_manifest().is_none());
        }

        /// Image-digest binding: even with an accepting verifier, `Ready`
        /// is reached **iff** the supplied digest equals `manifest.sha256`.
        #[test]
        fn ready_requires_matching_digest(
            m in manifest_strategy(),
            supplied in any::<[u8; 32]>(),
        ) {
            let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
            core.start_download(m).unwrap();
            let mut left = m.size_bytes;
            while left > 0 {
                let n = left.min(MAX_CHUNK_BYTES);
                core.write_chunk(n).unwrap();
                left -= n;
            }
            core.finish_download().unwrap();
            let res = core.verify(&AlwaysAccept, &supplied);
            if supplied == m.sha256 {
                prop_assert_eq!(res, Ok(()));
                prop_assert_eq!(core.state(), OtaState::Ready { slot: Slot::B });
            } else {
                prop_assert_eq!(res, Err(OtaError::BadImageDigest));
                prop_assert_eq!(core.state(), OtaState::Idle);
            }
        }

        /// Rollback guard: a `rollback` reverts the active slot only when a
        /// prior `swap` recorded one, and is then refused until the next
        /// swap. A fresh boot is never rolled back.
        #[test]
        fn rollback_guarded_by_prior_swap(
            initial in prop_oneof![Just(Slot::A), Just(Slot::B)],
            do_first_swap in any::<bool>(),
            digest in any::<[u8; 32]>(),
        ) {
            let mut core = OtaCore::new(initial, TEST_TARGET, 0, None);
            if do_first_swap {
                let m = OtaManifest {
                    version: 1, size_bytes: 64, sha256: digest,
                    target: TEST_TARGET,
                    sig_alg: SIG_ALG_ED25519, sig_len: 64,
                    signature: [0u8; MAX_SIG_BYTES],
                };
                core.start_download(m).unwrap();
                core.write_chunk(64).unwrap();
                core.finish_download().unwrap();
                core.verify(&AlwaysAccept, &digest).unwrap();
                core.swap().unwrap();
                prop_assert_eq!(core.active_slot(), initial.other());
                // Exactly one rollback succeeds, reverting to `initial`.
                prop_assert_eq!(core.rollback(), Ok(()));
                prop_assert_eq!(core.active_slot(), initial);
            }
            // With no (further) recorded swap, rollback fails cleanly and
            // leaves the active slot untouched.
            let before = core.active_slot();
            prop_assert_eq!(core.rollback(), Err(OtaError::NothingToRollback));
            prop_assert_eq!(core.active_slot(), before);
        }
    }
}

// ── Kani bounded model checking harnesses ───────────────────────────────

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Build a manifest with a bounded size — keeps Kani's search small.
    /// `sha256` is fully nondeterministic so digest-binding proofs cover
    /// every possible manifest hash. Signature fields are the valid v1
    /// Ed25519 shape; proofs that need them nondeterministic use
    /// [`any_manifest_nondet_sig`].
    fn any_small_manifest(max_size: u32) -> OtaManifest {
        let size: u32 = kani::any();
        kani::assume(size > 0 && size <= max_size);
        let version: u32 = kani::any();
        // The harness cores run with a floor of 0; version 0 is
        // (correctly) refused as StaleVersion and proofs that need a
        // successful verify assume past it.
        kani::assume(version > 0);
        OtaManifest {
            version,
            size_bytes: size,
            sha256: kani::any(),
            target: TEST_TARGET,
            sig_alg: SIG_ALG_ED25519,
            sig_len: 64,
            signature: [0u8; MAX_SIG_BYTES],
        }
    }

    /// Like [`any_small_manifest`] but with nondeterministic `sig_alg`,
    /// `sig_len`, `version` and `target`, so no-panic and refusal proofs
    /// cover unknown ids, arbitrary declared lengths, stale versions and
    /// foreign hardware targets (the signature *bytes* stay concrete —
    /// the core never reads them beyond slicing).
    fn any_manifest_nondet_sig(max_size: u32) -> OtaManifest {
        let mut m = any_small_manifest(max_size);
        m.sig_alg = SigAlgId(kani::any());
        m.sig_len = kani::any();
        m.version = kani::any();
        m.target = HwTarget {
            class: kani::any(),
            rev: kani::any(),
        };
        m
    }

    /// OTA-P01 — the slot targeted by any in-flight transfer is **never**
    /// the active slot, no matter the initial active or the manifest.
    #[kani::proof]
    fn ota_p01_target_never_active() {
        let initial: bool = kani::any();
        let init_slot = if initial { Slot::A } else { Slot::B };
        let mut core = OtaCore::new(init_slot, TEST_TARGET, 0, None);
        let m = any_small_manifest(MAX_IMAGE_BYTES);
        core.start_download(m).unwrap();
        let t = core.target_slot().unwrap();
        assert!(t != core.active_slot());
        // Also during Verifying and Ready.
        let chunk: u32 = kani::any();
        // We cannot fully fill in pure Kani without unbounded loops, but
        // we can still inspect the Downloading invariant for one chunk.
        let _ = core.write_chunk(chunk);
        if let Some(t2) = core.target_slot() {
            assert!(t2 != core.active_slot());
        }
    }

    /// OTA-P02 — `swap` succeeds only from `Ready`. We test the negative
    /// half (all other states return `WrongState`) exhaustively over the
    /// states reachable in a short prefix.
    #[kani::proof]
    fn ota_p02_swap_requires_ready() {
        let initial: bool = kani::any();
        let init_slot = if initial { Slot::A } else { Slot::B };
        let mut core = OtaCore::new(init_slot, TEST_TARGET, 0, None);

        // From Idle: must fail.
        assert!(core.swap() == Err(OtaError::WrongState));

        // From Downloading: must fail.
        let m = OtaManifest {
            version: 1,
            size_bytes: 8,
            sha256: kani::any(),
            target: TEST_TARGET,
            sig_alg: SIG_ALG_ED25519,
            sig_len: 64,
            signature: [0u8; MAX_SIG_BYTES],
        };
        core.start_download(m).unwrap();
        assert!(core.swap() == Err(OtaError::WrongState));

        // After partial chunk: still Downloading, still fails.
        core.write_chunk(4).unwrap();
        assert!(core.swap() == Err(OtaError::WrongState));

        // Fill, finish → Verifying: must fail.
        core.write_chunk(4).unwrap();
        core.finish_download().unwrap();
        assert!(core.swap() == Err(OtaError::WrongState));

        // Reject signature → back to Idle: must still fail. Digest is
        // irrelevant — a rejected signature aborts before it is checked.
        let pre_active = core.active_slot();
        let digest: [u8; 32] = kani::any();
        let _ = core.verify(&AlwaysReject, &digest);
        assert!(core.state() == OtaState::Idle);
        assert!(core.active_slot() == pre_active);
        assert!(core.swap() == Err(OtaError::WrongState));
    }

    /// OTA-P03 — `bytes_received` never exceeds `total_bytes`. Property
    /// holds after any single `write_chunk` call, including nondeterministic
    /// chunk sizes (in or out of range).
    #[kani::proof]
    fn ota_p03_bytes_bounded() {
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        let m = any_small_manifest(64);
        let total = m.size_bytes;
        core.start_download(m).unwrap();

        let chunk: u32 = kani::any();
        let _ = core.write_chunk(chunk);
        match core.state() {
            OtaState::Downloading {
                bytes_received,
                total_bytes,
                ..
            } => {
                assert!(bytes_received <= total_bytes);
                assert!(total_bytes == total);
            }
            // If the chunk was rejected we may still be in Downloading
            // with bytes_received = 0, which trivially satisfies the bound.
            _ => {}
        }
    }

    /// OTA-P04 — no panic for any nondeterministic sequence of API calls.
    /// We pick one of the 8 public operations on each of 4 steps and
    /// execute it; Kani must show that none can ever panic.
    ///
    /// The unwind bound is `33`: the outer op loop runs 4 times (needs 5),
    /// but `verify`'s `[u8; 32]` digest comparison lowers to a 32-byte
    /// `memcmp` whose internal loop needs `33` to unwind fully.
    #[kani::proof]
    #[kani::unwind(33)]
    fn ota_p04_no_panic_any_sequence() {
        let initial: bool = kani::any();
        let init_slot = if initial { Slot::A } else { Slot::B };
        // Nondet restored unconfirmed-swap state: no-panic (and the
        // closing invariants) must hold for any persisted value too.
        let unconfirmed: Option<(Slot, u32)> = if kani::any() {
            let prev: bool = kani::any();
            Some((if prev { Slot::A } else { Slot::B }, kani::any()))
        } else {
            None
        };
        let floor: u32 = kani::any();
        let mut core = OtaCore::new(init_slot, TEST_TARGET, floor, unconfirmed);

        for _ in 0..4 {
            let op: u8 = kani::any();
            kani::assume(op < 8);
            match op {
                0 => {
                    // Nondet sig_alg/sig_len: no-panic must hold for
                    // unknown ids and arbitrary declared lengths too.
                    let m = any_manifest_nondet_sig(16);
                    let _ = core.start_download(m);
                }
                1 => {
                    let n: u32 = kani::any();
                    kani::assume(n <= 16);
                    let _ = core.write_chunk(n);
                }
                2 => {
                    let _ = core.finish_download();
                }
                3 => {
                    let digest: [u8; 32] = kani::any();
                    let _ = core.verify(&AlwaysAccept, &digest);
                }
                4 => {
                    let digest: [u8; 32] = kani::any();
                    let _ = core.verify(&AlwaysReject, &digest);
                }
                5 => {
                    let _ = core.swap();
                }
                6 => {
                    let _ = core.rollback();
                }
                7 => {
                    let _ = core.confirm_swap();
                }
                _ => unreachable!(),
            }
        }
        // Sanity: structural invariants still hold.
        if let Some(t) = core.target_slot() {
            assert!(t != core.active_slot());
            // An update can only be in flight while no swap awaits
            // confirmation (OTA-P10): the rollback slot is never the
            // download destination.
            assert!(core.rollback_target().is_none());
        }
    }

    /// OTA-P05 — image-digest binding. For *any* manifest and *any*
    /// supplied digest, the machine reaches `Ready` **iff** the supplied
    /// digest equals `manifest.sha256` (the verifier here always accepts,
    /// so the digest is the sole gate). The single `write_chunk` of the
    /// full image keeps the proof loop-free.
    #[kani::proof]
    fn ota_p05_ready_requires_matching_digest() {
        let initial: bool = kani::any();
        let init_slot = if initial { Slot::A } else { Slot::B };
        let mut core = OtaCore::new(init_slot, TEST_TARGET, 0, None);

        // Size bounded to one chunk so the download finishes in one write.
        let m = any_small_manifest(MAX_CHUNK_BYTES);
        let manifest_hash = m.sha256;
        core.start_download(m).unwrap();
        core.write_chunk(m.size_bytes).unwrap();
        core.finish_download().unwrap();

        let supplied: [u8; 32] = kani::any();
        let res = core.verify(&AlwaysAccept, &supplied);

        if supplied == manifest_hash {
            // Matching digest: must reach Ready on the standby slot.
            assert!(res == Ok(()));
            let ready = OtaState::Ready {
                slot: init_slot.other(),
            };
            assert!(core.state() == ready);
        } else {
            // Any mismatch: must NOT be Ready — aborted to Idle.
            assert!(res == Err(OtaError::BadImageDigest));
            assert!(core.state() == OtaState::Idle);
        }
        // The contrapositive, stated directly: Ready implies a digest match.
        if let OtaState::Ready { .. } = core.state() {
            assert!(supplied == manifest_hash);
        }
    }

    /// OTA-P06 — rollback guard. `rollback` reverts the active slot only
    /// when a prior `swap` recorded one; a second `rollback` with no
    /// intervening swap fails cleanly (no panic, no slot change). We also
    /// check the fresh-boot case where no swap ever happened.
    #[kani::proof]
    fn ota_p06_rollback_guarded() {
        let initial: bool = kani::any();
        let init_slot = if initial { Slot::A } else { Slot::B };
        let do_swap_first: bool = kani::any();
        let mut core = OtaCore::new(init_slot, TEST_TARGET, 0, None);

        // Fresh boot: no swap recorded → rollback must refuse, no flip.
        if !do_swap_first {
            assert!(core.rollback_target().is_none());
            assert!(core.rollback() == Err(OtaError::NothingToRollback));
            assert!(core.active_slot() == init_slot);
            // Idempotent-safe: a second call also fails cleanly.
            assert!(core.rollback() == Err(OtaError::NothingToRollback));
            assert!(core.active_slot() == init_slot);
            return;
        }

        // Perform a full verified update + swap.
        let m = any_small_manifest(MAX_CHUNK_BYTES);
        let digest = m.sha256;
        core.start_download(m).unwrap();
        core.write_chunk(m.size_bytes).unwrap();
        core.finish_download().unwrap();
        core.verify(&AlwaysAccept, &digest).unwrap();
        core.swap().unwrap();
        assert!(core.active_slot() == init_slot.other());
        assert!(core.rollback_target() == Some(init_slot));

        // First rollback: succeeds, reverts to exactly the recorded slot.
        assert!(core.rollback() == Ok(()));
        assert!(core.active_slot() == init_slot);
        assert!(core.rollback_target().is_none());

        // Second rollback, no intervening swap: fails cleanly, no flip.
        assert!(core.rollback() == Err(OtaError::NothingToRollback));
        assert!(core.active_slot() == init_slot);
    }

    /// OTA-P07 — crypto agility refusal (SWREQ-OTA-002). For *any*
    /// manifest whose `sig_alg` is not a registered id, `verify` returns
    /// `UnknownSigAlg` and the machine never reaches `Ready` — even with
    /// an always-accepting verifier and a perfectly matching image
    /// digest. The single `write_chunk` keeps the proof loop-free.
    #[kani::proof]
    fn ota_p07_unknown_alg_never_ready() {
        let initial: bool = kani::any();
        let init_slot = if initial { Slot::A } else { Slot::B };
        let mut core = OtaCore::new(init_slot, TEST_TARGET, 0, None);

        let mut m = any_small_manifest(MAX_CHUNK_BYTES);
        m.sig_alg = SigAlgId(kani::any());
        m.sig_len = kani::any();
        kani::assume(sig_len_for(m.sig_alg).is_none()); // unknown id
        kani::assume((m.sig_len as usize) <= MAX_SIG_BYTES); // well-formed

        let digest = m.sha256; // matching digest — still refused
        core.start_download(m).unwrap();
        core.write_chunk(m.size_bytes).unwrap();
        core.finish_download().unwrap();

        let res = core.verify(&AlwaysAccept, &digest);
        assert!(res == Err(OtaError::UnknownSigAlg));
        assert!(core.state() == OtaState::Idle);
        assert!(core.pending_manifest().is_none());
        assert!(core.swap() == Err(OtaError::WrongState));
    }

    /// OTA-P08 — anti-rollback (SWREQ-OTA-003). For *any* floor and *any*
    /// manifest version, with an accepting verifier and a matching
    /// digest, `verify` reaches `Ready` **iff** the version is strictly
    /// above the floor; at or below, the refusal is `StaleVersion`, the
    /// machine returns to `Idle`, and the floor itself is unchanged.
    #[kani::proof]
    fn ota_p08_stale_version_never_ready() {
        let initial: bool = kani::any();
        let init_slot = if initial { Slot::A } else { Slot::B };
        let floor: u32 = kani::any();
        let mut core = OtaCore::new(init_slot, TEST_TARGET, floor, None);

        let mut m = any_small_manifest(MAX_CHUNK_BYTES);
        m.version = kani::any();
        let digest = m.sha256;
        core.start_download(m).unwrap();
        core.write_chunk(m.size_bytes).unwrap();
        core.finish_download().unwrap();

        let res = core.verify(&AlwaysAccept, &digest);
        if m.version <= floor {
            assert!(res == Err(OtaError::StaleVersion));
            assert!(core.state() == OtaState::Idle);
            assert!(core.swap() == Err(OtaError::WrongState));
        } else {
            assert!(res == Ok(()));
        }
        assert!(core.min_version() == floor); // verify never moves the floor
    }

    /// OTA-P09 — hardware-target binding (SWREQ-OTA-003). For *any*
    /// manifest target different from the device's, `verify` refuses with
    /// `WrongTarget` and the machine never reaches `Ready`, even with an
    /// accepting verifier and a matching digest.
    #[kani::proof]
    fn ota_p09_wrong_target_never_ready() {
        let initial: bool = kani::any();
        let init_slot = if initial { Slot::A } else { Slot::B };
        let mut core = OtaCore::new(init_slot, TEST_TARGET, 0, None);

        let mut m = any_small_manifest(MAX_CHUNK_BYTES);
        m.target = HwTarget {
            class: kani::any(),
            rev: kani::any(),
        };
        kani::assume(m.target != TEST_TARGET);
        let digest = m.sha256;
        core.start_download(m).unwrap();
        core.write_chunk(m.size_bytes).unwrap();
        core.finish_download().unwrap();

        let res = core.verify(&AlwaysAccept, &digest);
        assert!(res == Err(OtaError::WrongTarget));
        assert!(core.state() == OtaState::Idle);
        assert!(core.pending_manifest().is_none());
        assert!(core.swap() == Err(OtaError::WrongState));
    }

    /// OTA-P10 — rollback-window closure (SWREQ-OTA-003). After any
    /// successful swap, while it is unconfirmed, *no* manifest can start
    /// a download (so the rollback slot is never overwritten and swaps
    /// cannot chain); resolving the window by either `confirm_swap` or
    /// `rollback` re-admits downloads. Also: `confirm_swap` advances the
    /// floor to exactly the promoted version when it is above the old
    /// floor, and `rollback` leaves the floor untouched.
    #[kani::proof]
    fn ota_p10_no_download_during_rollback_window() {
        let initial: bool = kani::any();
        let init_slot = if initial { Slot::A } else { Slot::B };
        let floor: u32 = kani::any();
        let mut core = OtaCore::new(init_slot, TEST_TARGET, floor, None);

        // A full verified update + swap, any manifest above the floor.
        let mut m = any_small_manifest(MAX_CHUNK_BYTES);
        m.version = kani::any();
        kani::assume(m.version > floor);
        let digest = m.sha256;
        core.start_download(m).unwrap();
        core.write_chunk(m.size_bytes).unwrap();
        core.finish_download().unwrap();
        core.verify(&AlwaysAccept, &digest).unwrap();
        core.swap().unwrap();

        // Window open: any manifest, however valid, is refused.
        let next = any_manifest_nondet_sig(MAX_CHUNK_BYTES);
        let pre_state = core.state();
        let pre_active = core.active_slot();
        assert!(core.start_download(next) == Err(OtaError::UnconfirmedSwap));
        assert!(core.state() == pre_state);
        assert!(core.active_slot() == pre_active);

        // Resolve the window either way; downloads are admitted again
        // (up to the manifest's own validity) and the floor moves only
        // on confirm.
        let resolve_by_confirm: bool = kani::any();
        if resolve_by_confirm {
            core.confirm_swap().unwrap();
            // m.version > floor was assumed, so it becomes the floor.
            assert!(core.min_version() == m.version);
        } else {
            core.rollback().unwrap();
            assert!(core.min_version() == floor);
        }
        assert!(core.rollback_target().is_none());
        let again = any_small_manifest(MAX_CHUNK_BYTES);
        assert!(core.start_download(again) == Ok(()));
    }
}

/// Unit tests pinning behaviors a cargo-mutants pass reported untested.
#[cfg(test)]
mod mutation_tests {
    use super::*;

    // pending_manifest: must return the stored manifest (vs always None)
    #[test]
    fn pending_manifest_visible_during_update() {
        let m = OtaManifest {
            version: 7,
            size_bytes: 64,
            sha256: [0x5Au8; 32],
            target: TEST_TARGET,
            sig_alg: SIG_ALG_ED25519,
            sig_len: 64,
            signature: [0u8; MAX_SIG_BYTES],
        };
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        assert_eq!(core.pending_manifest(), None);
        core.start_download(m).unwrap();
        assert_eq!(core.pending_manifest(), Some(m));
        core.write_chunk(64).unwrap();
        core.finish_download().unwrap();
        assert_eq!(core.pending_manifest(), Some(m));
        core.verify(&AlwaysAccept, &[0x5Au8; 32]).unwrap();
        assert_eq!(core.pending_manifest(), Some(m));
        core.swap().unwrap();
        assert_eq!(core.pending_manifest(), None);
    }
}
