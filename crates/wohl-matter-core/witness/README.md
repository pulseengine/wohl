# Witness on the Matter seam: nothing measured (SWV-MATTER-002 C5)

**This fixture gives no MC/DC evidence.** [`witness`](https://github.com/pulseengine/witness)
finds 0 decisions in it, so nothing is measured, and no gate or report may count
it as covered. What wohl does measure is the lease engine, see
[`crates/wohl-lease/witness`](../../wohl-lease/witness/README.md).

`run-witness.sh` in this folder is the entry point that CI and the release call.
It first states that the seam is not measured (and turns red if that ever
changes), then runs the gate on the lease engine, which decides the result.

## What this fixture is

`src/lib.rs` is a standalone `no_std` `wasm32-unknown-unknown` **core module**
(witness cannot yet instrument a wasip2 Component). Its `seam_available`
decision mirrors `wait_available` / `recv_from` in
`crates/wohl-matter-core/compose/src/mcore.rs`: the transport is ready when a
packet is **buffered**, or — short-circuit — when one is **incoming** on the
`on-message-in` seam.

## How to run

`witness`'s `target/` is large and not vendored; build it from
`../../../../witness` (or wherever the witness repo lives), then:

```bash
WT=/path/to/witness/target/release/witness
cargo build --release --target wasm32-unknown-unknown
W=target/wasm32-unknown-unknown/release/wohl_matter_seam_mcdc.wasm
"$WT" instrument "$W" -o i.wasm
"$WT" run i.wasm --invoke-with-args 'available:0' \
                 --invoke-with-args 'available:1' \
                 --invoke-with-args 'available:2' -o r.json
"$WT" report --input r.json --format mcdc
```

## Finding: the seam decision has no branch in the wasm

`seam_available` is a **flat two-condition OR** (`buffered || incoming`). At
`opt-level = 1` on `wasm32-unknown-unknown`, rustc lowers it to a **branchless
bitwise OR**, so `witness` recovers **0 decisions**. There is no
truth table and no branch either, so neither MC/DC nor branch coverage has been
measured. This was confirmed against many spellings of the decision
(`||`, `if/else`, `black_box`, an opaque `#[inline(never)]` poll, the nested
`a || (!a && b)`): all collapse, because the two conditions are simple and
mergeable.

A real
MC/DC truth table only appears for decisions like the ISO leap-year rule
`(y%4==0 && y%100!=0) || (y%400==0)`, where the `&&` over distinct moduli keeps
a `br_if` chain rustc cannot fuse.

If a future seam gets a decision with branches (for example a check of the
commissioning window), this step turns red and the fixture needs vectors and
expected numbers like those of the lease engine.
