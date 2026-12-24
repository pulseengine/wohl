# Witness MC/DC on the wohl-lease engine

What [`witness`](https://github.com/pulseengine/witness) measures here, and what
it does not. This is the MC/DC gate of wohl and the report in the release
evidence bundle. MC/DC (modified condition/decision coverage) asks for every
condition: is there a pair of tests in which it alone changes the outcome?
witness cannot fully answer that. It shows which branches of the module the
calls took, measured on an instrumented copy.

```bash
WITNESS=/path/to/witness crates/wohl-lease/witness/run-witness.sh
```

| File | What it is |
|---|---|
| `src/lib.rs` | one wasm export per operation of the shipped engine; each checks its result |
| `vectors.txt` | the calls, in order, with the result each must have |
| `justified.txt` | every condition witness does not show, with the reason |
| `run-witness.sh` | build, measure, judge; then remove each vector once and expect red (not those marked `check:`) |
| `check-mcdc.sh` | the judge |
| `test-check-mcdc.sh` | the controls of the judge |

## What was measured, and what it is worth

Measured: the unchanged source of the lease engine, which notices a sensor that
has gone silent. Nothing else in wohl is measured this way. witness finds 7
groups of decisions with 30 conditions:

| | Conditions |
|---|---|
| reported as shown by witness | 13 |
| not shown, each with its reason in `justified.txt` | 17 |

**The 13 are not evidence that these conditions are covered.** witness cannot
tell whether every condition in the source was shown: that has to be measured in
the compiler, before it merges conditions. The numbers come from witness 0.46.2,
and CI uses 0.46.0. Both can also call a decision "full" or a condition "proved"
when it is not; see "Known fault" on the witness release pages and
[witness#358](https://github.com/pulseengine/witness/issues/358). The numbers are
a warning when something gets worse: this gate shows only that the measurement
has not changed and that every call returns the expected result.

## How to read the result

- witness sees branches in the wasm, not conditions in the source. The harness
  is therefore built with `opt-level = 0`. From `opt-level = 1` on, rustc turns
  some conditions into code without a branch, and witness cannot see those. So
  the result is about this build without optimisation, not about the source or an
  optimised binary.
- A "decision" of witness is a group: all branches of one function that lie at
  most 10 lines apart. Several `if`s can be one group.
- The outcome of a row is the return value of the function. A condition that
  only changes stored state cannot be shown this way. The vectors check it.
- A single branch on its own is not listed by witness. In the engine that is
  only the index check in `get` and the `Option` handling around it.
- "Shown" is the verdict of witness on its rows. It is not a proof. For a loop
  condition, a row is one pass, so a pair can come from two different calls.
- Decisions of Rust's `core` library (text of panic messages) are linked in for
  the index checks. They are never run and are not counted.

## When the gate turns red

- Another number of decisions or conditions: the engine, rustc or witness has
  changed. Look at the new groups, then change the numbers in `run-witness.sh`.
- Another number of vectors: one was lost or added. Change `EXPECTED_VECTORS`
  only when that was meant.
- A condition not shown and not justified: add a vector. Only if no vector can
  do it, add a line with the reason to `justified.txt`.
- A justified condition that is shown now: remove its line.
