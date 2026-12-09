//! Automatic functional + performance test for k3dev itself.
//!
//! Drives the real compiled binary (`k3dev bench`) and asserts every measured
//! startup phase stays within budget. This is the "how fast does it load /
//! display pods" gate — including the end-to-end time until pods become
//! visible after opening k3dev.
//!
//! Trigger (simple):
//!   K3DEV_PERF=1 cargo test --test perf -- --nocapture
//!   ./test/perf.sh
//!
//! Behavior:
//! - Skips (passes) unless `K3DEV_PERF=1`, so the normal `cargo test` suite
//!   stays fast and cluster-independent.
//! - Skips (passes) gracefully when no cluster is running — there is nothing
//!   to measure, not a failure.
//! - Fails when a phase is over budget, printing the full report so the slow
//!   phase is obvious. Budgets are tunable via `K3DEV_BENCH_<PHASE>_MS`.

use std::process::Command;

#[test]
fn startup_performance_within_budget() {
    if std::env::var("K3DEV_PERF").as_deref() != Ok("1") {
        eprintln!("skipping perf test (set K3DEV_PERF=1 to run, or use test/perf.sh)");
        return;
    }

    let bin = env!("CARGO_BIN_EXE_k3dev");
    let output = Command::new(bin)
        .arg("bench")
        .output()
        .expect("failed to run `k3dev bench`");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    // Always surface the report so a regression points at the slow phase.
    eprintln!("{}", stdout);
    if !stderr.trim().is_empty() {
        eprintln!("--- stderr ---\n{}", stderr);
    }

    if stdout.contains("Cluster not running") {
        eprintln!("cluster not running — cluster-dependent phases skipped (not a failure)");
        return;
    }

    assert!(
        output.status.success(),
        "k3dev bench reported a phase over budget / failed (exit {:?}). \
         See the report above; tune budgets with K3DEV_BENCH_<PHASE>_MS.",
        output.status.code()
    );
}
