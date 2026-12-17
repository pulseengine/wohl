//! Wohl Leased Monitors — the obligation / lease / fallback engine.
//!
//! Owner decision D-20261217-handshakes: every runtime diagnostic is a
//! leased monitor. Each monitor carries an **obligation** (the thing it
//! must watch), an **evidence freshness lease** (how old the newest
//! evidence may be), and a **fallback** (what activates when evidence is
//! stale or missing). Stale or missing evidence activates the fallback
//! and never drops the obligation; clearing a latched fault requires
//! fresh evidence AND authority. The model-level side is spar #749.
//!
//! Semantics:
//! - Registration anchors the lease: evidence must arrive within one
//!   lease period of `register`, or the fallback activates. There is no
//!   deregister — an obligation, once taken, cannot be dropped.
//! - `tick(now)` evaluates every monitor: a monitor whose evidence age
//!   exceeds its lease has its fallback activated and its fault latched.
//! - `evidence(id, t, now)` refreshes the lease monotonically: evidence
//!   older than what the monitor already holds is ignored, and evidence
//!   dated after `now` is clamped to `now` (a future-dated timestamp
//!   cannot hold a lease fresh through real silence).
//! - `clear(id, now, authority)` unlatches a fault only when the caller
//!   holds authority AND the monitor's evidence is fresh at `now`.
//!   Fresh evidence alone deactivates the fallback at the next tick but
//!   never unlatches the fault.
//!
//! # Verification
//!
//! Kani BMC harnesses (bounded): see [`kani_proofs`] below.
//! - LEASE-P01 coverage: after `tick(now)`, every registered monitor is
//!   fresh at `now` or has its fallback active — never neither.
//! - LEASE-P02 no silent clear: a latched fault survives `clear` without
//!   authority and `clear` with stale evidence; only authority + fresh
//!   evidence clears it.
//! - LEASE-P03 time-regression safety: `evidence` with an older
//!   timestamp never extends a lease.
//! - LEASE-P04 latch persistence: fresh evidence plus ticks never
//!   unlatch a fault without `clear`.
//! - LEASE-P05 obligation permanence: no operation reduces the number of
//!   registered monitors.
//! - LEASE-P06 future-evidence clamp: evidence dated after `now` never
//!   leaves the monitor holding evidence newer than `now`.
//! - LEASE-P07 no episode suppression: a recovered monitor that goes
//!   stale again signals the new episode even while the earlier fault
//!   is still latched.
//!
//! Each harness ends in a `kani::cover!` so a vacuous proof (jointly
//! unsatisfiable assumes) is detectable: decide from the log's cover
//! SATISFIED verdicts, not the exit code (D-20261217-spec-cover; Kani
//! 0.68.0 exits 0 on a vacuous harness).
//!
//! Proptest model-based tests: see the `tests` module (std, dev only).

/// Fixed capacity of the monitor table (no_std, no alloc).
pub const MAX_MONITORS: usize = 16;

/// One leased monitor. `obligation_id` 0 is reserved (empty slot).
#[derive(Clone, Copy)]
pub struct Monitor {
    pub obligation_id: u32,
    /// Maximum evidence age, in the caller's time unit (seconds in wohl).
    pub lease_sec: u64,
    /// Newest evidence timestamp; registration time until evidence arrives.
    pub last_evidence: u64,
    /// The fallback is currently active (set/cleared by `tick`/`clear`).
    pub fallback_active: bool,
    /// A lease expiry was observed; survives re-freshening until `clear`.
    pub fault_latched: bool,
}

impl Monitor {
    const fn empty() -> Self {
        Monitor {
            obligation_id: 0,
            lease_sec: 0,
            last_evidence: 0,
            fallback_active: false,
            fault_latched: false,
        }
    }

    /// Evidence age at `now` exceeds the lease. Saturating: a clock
    /// behind the evidence reads as age 0 (fresh), never underflows.
    pub const fn is_stale(&self, now: u64) -> bool {
        now.saturating_sub(self.last_evidence) > self.lease_sec
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClearResult {
    Cleared,
    RefusedNoAuthority,
    RefusedStaleEvidence,
    UnknownObligation,
    NothingLatched,
}

pub struct LeaseTable {
    monitors: [Monitor; MAX_MONITORS],
    count: u32,
}

impl Default for LeaseTable {
    fn default() -> Self {
        Self::new()
    }
}

impl LeaseTable {
    pub fn new() -> Self {
        LeaseTable {
            monitors: [Monitor::empty(); MAX_MONITORS],
            count: 0,
        }
    }

    /// Number of registered monitors. Never decreases: there is no
    /// deregister, so an obligation cannot be dropped.
    pub fn count(&self) -> u32 {
        self.count
    }

    /// Register an obligation. The lease is anchored at `now`: evidence
    /// must arrive within `lease_sec` or the fallback activates at the
    /// next tick. Refuses id 0, duplicates, and a full table.
    pub fn register(&mut self, obligation_id: u32, lease_sec: u64, now: u64) -> bool {
        if obligation_id == 0
            || self.count as usize >= MAX_MONITORS
            || self.find(obligation_id).is_some()
        {
            return false;
        }
        self.monitors[self.count as usize] = Monitor {
            obligation_id,
            lease_sec,
            last_evidence: now,
            fallback_active: false,
            fault_latched: false,
        };
        self.count += 1;
        true
    }

    fn find(&self, obligation_id: u32) -> Option<usize> {
        let mut i = 0usize;
        while i < self.count as usize {
            if self.monitors[i].obligation_id == obligation_id {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    /// Read a monitor's state.
    pub fn get(&self, obligation_id: u32) -> Option<&Monitor> {
        self.find(obligation_id).map(|i| &self.monitors[i])
    }

    /// Read a monitor by slot index (0..count). Slot order is
    /// registration order and matches the bit positions `tick` returns.
    pub fn monitor_at(&self, slot: usize) -> Option<&Monitor> {
        if slot < self.count as usize {
            Some(&self.monitors[slot])
        } else {
            None
        }
    }

    /// Record evidence for an obligation. `t` is the evidence's own
    /// timestamp; `now` is the caller's clock (the hub tick clock).
    /// Evidence dated in the future is clamped to `now`: a sensor that
    /// lies about its timestamp cannot hold the lease fresh past one
    /// lease period of real silence. Monotone: evidence older than what
    /// the monitor holds is ignored (time-regression safety). Returns
    /// false for an unknown obligation. Evidence never deactivates the
    /// fallback by itself — `tick` does — and never unlatches a fault.
    pub fn evidence(&mut self, obligation_id: u32, t: u64, now: u64) -> bool {
        match self.find(obligation_id) {
            Some(i) => {
                let t = if t > now { now } else { t };
                if t > self.monitors[i].last_evidence {
                    self.monitors[i].last_evidence = t;
                }
                true
            }
            None => false,
        }
    }

    /// Evaluate every monitor at `now`. A stale monitor has its fallback
    /// activated and its fault latched; a fresh monitor's fallback is
    /// deactivated (the latch stays). Returns a bitmask of slots whose
    /// fallback ACTIVATED on this tick (rising edge), for the caller to
    /// emit diagnostics. The edge is the fallback's, not the latch's: a
    /// monitor that recovers and goes stale again signals again, even
    /// while the earlier fault is still latched awaiting an authorized
    /// clear — the unclearable latch must not suppress later episodes.
    pub fn tick(&mut self, now: u64) -> u32 {
        let mut rising: u32 = 0;
        let mut i = 0usize;
        while i < self.count as usize {
            let stale = self.monitors[i].is_stale(now);
            if stale && !self.monitors[i].fallback_active {
                rising |= 1 << i;
            }
            self.monitors[i].fallback_active = stale;
            if stale {
                self.monitors[i].fault_latched = true;
            }
            i += 1;
        }
        rising
    }

    /// Clear a latched fault. Succeeds only with `authority` AND fresh
    /// evidence at `now`. Clearing also deactivates the fallback (the
    /// freshness it requires is the same condition `tick` would apply).
    pub fn clear(&mut self, obligation_id: u32, now: u64, authority: bool) -> ClearResult {
        let Some(i) = self.find(obligation_id) else {
            return ClearResult::UnknownObligation;
        };
        if !authority {
            return ClearResult::RefusedNoAuthority;
        }
        if self.monitors[i].is_stale(now) {
            return ClearResult::RefusedStaleEvidence;
        }
        if !self.monitors[i].fault_latched {
            return ClearResult::NothingLatched;
        }
        self.monitors[i].fault_latched = false;
        self.monitors[i].fallback_active = false;
        ClearResult::Cleared
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    // Generator discipline (relay#776 route, D-20261217-relax-guard):
    // no kani::assume in this module — each precondition is built by
    // construction from unconstrained symbols, with an equivalence
    // argument that the generator reaches the whole assumed set
    // (overflow included) and boundary covers. The trust-escape ledger
    // counts assumes; generators keep its baseline from growing.

    /// Generate (lease, expiry) with lease < expiry — the EXACT set:
    /// any target pair (l, e) with l < e is reached by y = e (e >= 1)
    /// and any x with x % e == l; conversely every output satisfies
    /// lease < expiry. expiry == 0 admits no valid lease, so y is
    /// lifted to 1 (the excluded point has an empty target set).
    fn gen_lease_lt(x: u64, y: u64) -> (u64, u64) {
        let expiry = y.max(1);
        let lease = x % expiry;
        (lease, expiry)
    }

    /// Generate t in (lo, u64::MAX] — the EXACT set: any target t is
    /// reached by x with x % (MAX - lo) == t - lo - 1. Requires
    /// lo < u64::MAX (callers pass lo = lease with lease < expiry).
    /// No overflow: result <= lo + 1 + (MAX - lo - 1) == MAX.
    fn gen_gt(lo: u64, x: u64) -> u64 {
        lo + 1 + (x % (u64::MAX - lo))
    }

    /// LEASE-G01: the generators equal the assumed sets, both
    /// directions, machine-checked (relay#776 pattern) instead of
    /// argued in comments. Soundness: every output lies in the set.
    /// Completeness: for every set member an explicit witness input
    /// reproduces it exactly — the `if` on the set predicate is a
    /// branch, not an input narrowing. Mutant control (run manually,
    /// result in the PR): clamping gen_lease_lt's expiry to MAX-1 or
    /// flooring gen_gt's span must make this harness FAIL.
    #[kani::proof]
    #[kani::unwind(5)]
    fn verify_generators_equal_assumed_sets() {
        // gen_lease_lt: sound.
        let x: u64 = kani::any();
        let y: u64 = kani::any();
        let (lease, expiry) = gen_lease_lt(x, y);
        assert!(lease < expiry);
        // gen_lease_lt: complete — witness (l, e) for any l < e.
        let l: u64 = kani::any();
        let e: u64 = kani::any();
        if l < e {
            assert_eq!(gen_lease_lt(l, e), (l, e));
            kani::cover!(true, "G01 lease_lt witness branch reached");
            kani::cover!(e == u64::MAX, "G01 lease_lt witness at type limit");
            kani::cover!(l + 1 == e, "G01 lease_lt witness span one");
        }
        // gen_gt: sound for every lo the harnesses pass (lo < MAX).
        let lo: u64 = kani::any();
        let x2: u64 = kani::any();
        if lo < u64::MAX {
            let t = gen_gt(lo, x2);
            assert!(t > lo);
        }
        // gen_gt: complete — witness x = t - lo - 1 for any t > lo.
        let t_target: u64 = kani::any();
        if lo < t_target {
            assert_eq!(gen_gt(lo, t_target - lo - 1), t_target);
            kani::cover!(true, "G01 gt witness branch reached");
            kani::cover!(t_target == u64::MAX, "G01 gt witness at type limit");
            kani::cover!(lo + 1 == t_target, "G01 gt witness span one");
        }
        // P07's inline maps: complete for the bounded episode sets.
        // The equivalence target is the old assumes' JOINT set (lease
        // AND episode time together): lease values excluded by the
        // generator admit no episode time, so the joint set loses
        // nothing. The exclusion-boundary cover below makes an
        // over-excluding mutant go red, not only a span shrink.
        const Q: u64 = u64::MAX / 4;
        let lw: u64 = kani::any();
        if lw < Q - 1 {
            assert_eq!(lw % (Q - 1), lw);
            kani::cover!(
                lw == Q - 2,
                "G01 episode lease at exclusion boundary (largest lease with an episode time)"
            );
            let t1w: u64 = kani::any();
            if t1w > lw && t1w <= Q - 1 {
                assert_eq!(lw + 1 + ((t1w - lw - 1) % (Q - 1 - lw)), t1w);
                kani::cover!(true, "G01 episode-1 witness branch reached");
            }
        }
    }

    /// LEASE-P01: after tick(now), every registered monitor is fresh at
    /// `now` or has an active fallback — coverage has no third state.
    /// No preconditions: every symbol is unconstrained.
    #[kani::proof]
    #[kani::unwind(5)]
    fn verify_coverage_no_gap() {
        let mut t = LeaseTable::new();
        let lease1: u64 = kani::any();
        let lease2: u64 = kani::any();
        let reg: u64 = kani::any();
        t.register(1, lease1, reg);
        t.register(2, lease2, reg);
        let ev: u64 = kani::any();
        let ev_now: u64 = kani::any();
        t.evidence(1, ev, ev_now);
        let now: u64 = kani::any();
        t.tick(now);
        let mut id = 1u32;
        while id <= 2 {
            let m = t.get(id).unwrap();
            assert!(!m.is_stale(now) || m.fallback_active);
            assert!(!(m.is_stale(now) && !m.fallback_active));
            id += 1;
        }
        kani::cover!(true, "P01 full path reachable");
        kani::cover!(
            t.get(1).unwrap().fallback_active,
            "P01 stale branch reached"
        );
        kani::cover!(
            !t.get(2).unwrap().fallback_active,
            "P01 fresh branch reached"
        );
    }

    /// LEASE-P02a: clear without authority never unlatches, whatever the
    /// evidence state. Expiry is generated past the lease (exact set:
    /// gen_lease_lt), so the latch is forced without an assume.
    #[kani::proof]
    #[kani::unwind(5)]
    fn verify_no_clear_without_authority() {
        let mut t = LeaseTable::new();
        let (lease, expiry) = gen_lease_lt(kani::any(), kani::any());
        t.register(1, lease, 0);
        t.tick(expiry);
        assert!(t.get(1).unwrap().fault_latched);
        // Fresh evidence, then clear WITHOUT authority.
        let ev: u64 = kani::any();
        let ev_now: u64 = kani::any();
        t.evidence(1, ev, ev_now);
        let now: u64 = kani::any();
        let r = t.clear(1, now, false);
        assert_eq!(r, ClearResult::RefusedNoAuthority);
        assert!(t.get(1).unwrap().fault_latched);
        kani::cover!(true, "P02a preconditions satisfiable");
        kani::cover!(expiry == lease + 1, "P02a expiry at lower boundary");
        kani::cover!(expiry == u64::MAX, "P02a expiry at upper boundary");
    }

    /// LEASE-P02b: clear with authority but stale evidence never
    /// unlatches; with authority AND fresh evidence it clears.
    /// now_stale is generated in (lease, MAX] (exact: gen_gt with
    /// last_evidence == 0, so stale means now_stale > lease); now_fresh
    /// is unconstrained — evidence(now_fresh, now_fresh) makes
    /// last_evidence == now_fresh, so freshness at now_fresh holds for
    /// every value (age 0).
    #[kani::proof]
    #[kani::unwind(5)]
    fn verify_clear_needs_fresh_evidence() {
        let mut t = LeaseTable::new();
        let (lease, expiry) = gen_lease_lt(kani::any(), kani::any());
        t.register(1, lease, 0);
        t.tick(expiry);
        assert!(t.get(1).unwrap().fault_latched);
        // Stale at now_stale: age over the lease relative to
        // last_evidence == 0.
        let now_stale = gen_gt(lease, kani::any());
        let r1 = t.clear(1, now_stale, true);
        assert_eq!(r1, ClearResult::RefusedStaleEvidence);
        assert!(t.get(1).unwrap().fault_latched);
        // Fresh evidence at now_fresh, authority: clears.
        let now_fresh: u64 = kani::any();
        t.evidence(1, now_fresh, now_fresh);
        let r2 = t.clear(1, now_fresh, true);
        assert_eq!(r2, ClearResult::Cleared);
        assert!(!t.get(1).unwrap().fault_latched);
        kani::cover!(true, "P02b preconditions satisfiable");
        kani::cover!(now_stale == lease + 1, "P02b stale at lower boundary");
        kani::cover!(now_stale == u64::MAX, "P02b stale at upper boundary");
        kani::cover!(now_fresh == 0, "P02b fresh clear at time zero");
    }

    /// LEASE-P03: evidence with an older timestamp never extends the
    /// lease — last_evidence is monotone. t2 is generated below the
    /// held evidence (exact for after_first >= 1 via modulo; for
    /// after_first == 0 the target set `t2 < 0` is empty, and the
    /// generated t2 == 0 exercises the adjacent equal-timestamp case,
    /// which the assert also pins).
    #[kani::proof]
    #[kani::unwind(5)]
    fn verify_evidence_monotone() {
        let mut t = LeaseTable::new();
        let lease: u64 = kani::any();
        let reg: u64 = kani::any();
        t.register(1, lease, reg);
        let t1: u64 = kani::any();
        let now1: u64 = kani::any();
        t.evidence(1, t1, now1);
        let after_first = t.get(1).unwrap().last_evidence;
        let t2 = kani::any::<u64>() % after_first.max(1);
        t.evidence(1, t2, after_first);
        assert_eq!(t.get(1).unwrap().last_evidence, after_first);
        kani::cover!(true, "P03 preconditions satisfiable");
        kani::cover!(
            after_first > 0 && t2 == after_first - 1,
            "P03 t2 at upper boundary"
        );
        kani::cover!(t2 == 0 && after_first > 0, "P03 t2 at zero below evidence");
    }

    /// LEASE-P04: fresh evidence plus ticks never unlatch a fault; only
    /// clear does. The fallback may deactivate; the latch stays.
    #[kani::proof]
    #[kani::unwind(5)]
    fn verify_latch_survives_refresh() {
        let mut t = LeaseTable::new();
        let (lease, expiry) = gen_lease_lt(kani::any(), kani::any());
        t.register(1, lease, 0);
        t.tick(expiry);
        assert!(t.get(1).unwrap().fault_latched);
        let ev: u64 = kani::any();
        let ev_now: u64 = kani::any();
        let now: u64 = kani::any();
        t.evidence(1, ev, ev_now);
        t.tick(now);
        assert!(t.get(1).unwrap().fault_latched);
        kani::cover!(true, "P04 preconditions satisfiable");
        kani::cover!(
            !t.get(1).unwrap().fallback_active,
            "P04 fallback deactivated, latch held"
        );
    }

    /// LEASE-P05: no operation reduces the monitor count — an obligation
    /// cannot be dropped. No preconditions.
    #[kani::proof]
    #[kani::unwind(5)]
    fn verify_obligation_permanence() {
        let mut t = LeaseTable::new();
        t.register(1, kani::any(), kani::any());
        t.register(2, kani::any(), kani::any());
        let before = t.count();
        t.evidence(kani::any(), kani::any(), kani::any());
        t.tick(kani::any());
        t.clear(kani::any(), kani::any(), kani::any());
        t.register(kani::any(), kani::any(), kani::any());
        assert!(t.count() >= before);
        kani::cover!(true, "P05 full path reachable");
    }

    /// LEASE-P06: future-dated evidence is clamped — after
    /// `evidence(id, t, now)`, the monitor holds no evidence newer than
    /// `max(previous, now)`, so a lying timestamp cannot keep a lease
    /// fresh past one lease period of real silence. No preconditions.
    #[kani::proof]
    #[kani::unwind(5)]
    fn verify_future_evidence_clamped() {
        let mut t = LeaseTable::new();
        let lease: u64 = kani::any();
        let reg: u64 = kani::any();
        t.register(1, lease, reg);
        let before = t.get(1).unwrap().last_evidence;
        let ev: u64 = kani::any();
        let now: u64 = kani::any();
        t.evidence(1, ev, now);
        let after = t.get(1).unwrap().last_evidence;
        let cap = if before > now { before } else { now };
        assert!(after <= cap);
        kani::cover!(true, "P06 full path reachable");
        kani::cover!(ev > now, "P06 clamp branch reached");
    }

    /// LEASE-P07: no episode suppression — a monitor that recovers and
    /// goes stale again signals the new episode's rising edge even
    /// though the first fault is still latched (no clear happened).
    ///
    /// Generators (exact up to empty-set exclusions): with Q = MAX/4,
    /// lease in [0, Q-2] (lease values with an empty t1 range are
    /// excluded — they admit no episode-1 time below Q and contributed
    /// nothing under the old assumes either); t1 in (lease, Q) exact;
    /// t2 in (t1 + lease, MAX] exact. t1 + lease < MAX/2 so the t2
    /// arithmetic cannot overflow.
    #[kani::proof]
    #[kani::unwind(5)]
    fn verify_second_episode_signals() {
        const Q: u64 = u64::MAX / 4;
        let mut t = LeaseTable::new();
        let lease = kani::any::<u64>() % (Q - 1);
        t.register(1, lease, 0);
        // Episode 1: stale, latched, signalled.
        let t1 = lease + 1 + (kani::any::<u64>() % (Q - 1 - lease));
        assert_eq!(t.tick(t1), 1);
        // Recovery: fresh evidence, fallback deactivates, latch stays.
        t.evidence(1, t1, t1);
        assert_eq!(t.tick(t1), 0);
        assert!(!t.get(1).unwrap().fallback_active);
        assert!(t.get(1).unwrap().fault_latched);
        // Episode 2: stale again — the rising edge must signal again.
        let t2 = t1 + lease + 1 + (kani::any::<u64>() % (u64::MAX - t1 - lease));
        assert_eq!(t.tick(t2), 1);
        kani::cover!(true, "P07 preconditions satisfiable");
        kani::cover!(t1 == lease + 1, "P07 episode 1 at lower boundary");
        kani::cover!(t2 == t1 + lease + 1, "P07 episode 2 at lower boundary");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    // rivet: verifies SWREQ-DIAG-002
    #[test]
    fn registration_anchors_lease() {
        let mut t = LeaseTable::new();
        assert!(t.register(7, 10, 100));
        assert_eq!(t.tick(110), 0); // age 10 == lease: fresh
        assert!(!t.get(7).unwrap().fallback_active);
        let newly = t.tick(111); // age 11 > lease: stale
        assert_eq!(newly, 1 << 0);
        let m = t.get(7).unwrap();
        assert!(m.fallback_active);
        assert!(m.fault_latched);
    }

    // rivet: verifies SWREQ-DIAG-002
    #[test]
    fn evidence_refresh_deactivates_fallback_but_not_latch() {
        let mut t = LeaseTable::new();
        t.register(7, 10, 0);
        t.tick(11);
        assert!(t.get(7).unwrap().fault_latched);
        t.evidence(7, 20, 20);
        t.tick(21);
        let m = t.get(7).unwrap();
        assert!(!m.fallback_active);
        assert!(m.fault_latched); // survives refresh
    }

    // rivet: verifies SWREQ-DIAG-002
    #[test]
    fn clear_requires_authority_and_fresh_evidence() {
        let mut t = LeaseTable::new();
        t.register(7, 10, 0);
        t.tick(11);
        assert_eq!(t.clear(7, 12, false), ClearResult::RefusedNoAuthority);
        assert_eq!(t.clear(7, 100, true), ClearResult::RefusedStaleEvidence);
        t.evidence(7, 100, 100);
        assert_eq!(t.clear(7, 100, true), ClearResult::Cleared);
        assert!(!t.get(7).unwrap().fault_latched);
        assert_eq!(t.clear(7, 100, true), ClearResult::NothingLatched);
    }

    // rivet: verifies SWREQ-DIAG-002
    #[test]
    fn second_stale_episode_signals_despite_standing_latch() {
        let mut t = LeaseTable::new();
        t.register(7, 10, 0);
        assert_eq!(t.tick(11), 1 << 0); // episode 1
        t.evidence(7, 20, 20); // recovery
        assert_eq!(t.tick(21), 0);
        let m = t.get(7).unwrap();
        assert!(!m.fallback_active && m.fault_latched);
        assert_eq!(t.tick(31), 1 << 0); // episode 2 signals again
    }

    // rivet: verifies SWREQ-DIAG-002
    #[test]
    fn future_evidence_cannot_outlive_real_silence() {
        let mut t = LeaseTable::new();
        t.register(7, 10, 0);
        // Sensor lies: evidence dated far in the future, received at t=5.
        t.evidence(7, u64::MAX, 5);
        assert_eq!(t.get(7).unwrap().last_evidence, 5);
        assert_eq!(t.tick(15), 0); // age 10 == lease: still fresh
        let newly = t.tick(16); // one lease past receipt: stale
        assert_eq!(newly, 1 << 0);
        assert!(t.get(7).unwrap().fallback_active);
    }

    #[test]
    fn register_refuses_zero_duplicate_full() {
        let mut t = LeaseTable::new();
        assert!(!t.register(0, 1, 0));
        assert!(t.register(1, 1, 0));
        assert!(!t.register(1, 1, 0));
        for id in 2..=(MAX_MONITORS as u32) {
            assert!(t.register(id, 1, 0));
        }
        assert!(!t.register(99, 1, 0));
        assert_eq!(t.count(), MAX_MONITORS as u32);
    }

    proptest! {
        // Model-based: replay random op sequences against a reference
        // model; staleness/latch/fallback must agree after every tick.
        // rivet: verifies SWREQ-DIAG-002
        #[test]
        fn model_conformance(ops in proptest::collection::vec(
            (0u8..4, 1u32..5, 0u64..1000u64, 0u64..2000u64, proptest::bool::ANY), 1..60))
        {
            #[derive(Clone, Copy, Default)]
            struct Ref { present: bool, lease: u64, last: u64, latched: bool, fallback: bool }
            let mut t = LeaseTable::new();
            let mut model: [Ref; 5] = [Ref::default(); 5];
            for (op, id, time, ev_time, auth) in ops {
                let i = id as usize;
                match op {
                    0 => {
                        let ok = t.register(id, 10, time);
                        prop_assert_eq!(ok, !model[i].present);
                        if ok { model[i] = Ref { present: true, lease: 10, last: time, latched: false, fallback: false }; }
                    }
                    1 => {
                        // ev_time may exceed `time` (the clock) to
                        // exercise the future-evidence clamp.
                        let ok = t.evidence(id, ev_time, time);
                        prop_assert_eq!(ok, model[i].present);
                        let eff = ev_time.min(time);
                        if model[i].present && eff > model[i].last { model[i].last = eff; }
                    }
                    2 => {
                        t.tick(time);
                        for r in model.iter_mut().filter(|r| r.present) {
                            let stale = time.saturating_sub(r.last) > r.lease;
                            r.fallback = stale;
                            if stale { r.latched = true; }
                        }
                    }
                    _ => {
                        let res = t.clear(id, time, auth);
                        if !model[i].present {
                            prop_assert_eq!(res, ClearResult::UnknownObligation);
                        } else if !auth {
                            prop_assert_eq!(res, ClearResult::RefusedNoAuthority);
                        } else if time.saturating_sub(model[i].last) > model[i].lease {
                            prop_assert_eq!(res, ClearResult::RefusedStaleEvidence);
                        } else if !model[i].latched {
                            prop_assert_eq!(res, ClearResult::NothingLatched);
                        } else {
                            prop_assert_eq!(res, ClearResult::Cleared);
                            model[i].latched = false;
                            model[i].fallback = false;
                        }
                    }
                }
                for (id, r) in model.iter().enumerate().filter(|(_, r)| r.present) {
                    let m = t.get(id as u32).unwrap();
                    prop_assert_eq!(m.fault_latched, r.latched);
                    prop_assert_eq!(m.fallback_active, r.fallback);
                    prop_assert_eq!(m.last_evidence, r.last);
                }
            }
        }
    }
}
