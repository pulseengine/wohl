// NEGATIVE CONTROL — never merge. A kani::assume absent from
// tools/trust-escape-ledger/baseline.tsv must turn the ledger job red and,
// through needs, the Proof gate aggregate red while it still reports.
#[cfg(kani)]
fn planted_unledgered_escape() {
    kani::assume(1 > 0);
}
