//! Plain-text views for the terminal.

use srm_proto::{Fleet, HistoryRow, Lease, NodeSnapshot, PeerState, Pool};
use std::fmt::Write;

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

fn bytes(n: u64) -> String {
    let gib = n as f64 / GIB;
    if gib >= 1.0 {
        format!("{gib:.1} GiB")
    } else {
        format!("{:.0} MiB", gib * 1024.0)
    }
}

fn duration(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, secs / 60 % 60),
    }
}

/// Holding this long before a low average is worth pointing out.
const IDLE_AFTER_MS: i64 = 10 * 60 * 1000;
/// Below this share of its claim, on average, a holder is mostly waiting, not working.
const IDLE_SHARE: f64 = 0.25;
/// A hold this long, while someone has waited `LONG_WAIT_MS`, should be leasing per unit
/// of work instead.
const LONG_HOLD_MS: i64 = 60 * 60 * 1000;
const LONG_WAIT_MS: i64 = 30 * 60 * 1000;

/// Average cores since the grant. The live figure is a 2 s reading, which says little
/// about a run that alternates bursts and pauses (a benchmark, a test suite's setup).
fn average_cores(lease: &Lease, now: i64) -> Option<f64> {
    let usage = lease.usage.as_ref()?;
    let held_ms = now - lease.granted_at?;
    (held_ms >= 1000).then_some(usage.cpu_seconds * 1000.0 / held_ms as f64)
}

/// A holder that has averaged well under its claim for a while, with others waiting.
fn idles_while_others_wait(lease: &Lease, waiting: usize, now: i64) -> bool {
    let held_ms = lease.granted_at.map_or(0, |at| now - at);
    waiting > 0
        && held_ms >= IDLE_AFTER_MS
        && average_cores(lease, now).is_some_and(|avg| avg < lease.amount as f64 * IDLE_SHARE)
}

/// How long the longest waiter has waited, for a holder held long enough to matter.
fn long_hold(lease: &Lease, waiters: &[Lease], now: i64) -> Option<i64> {
    let held_ms = now - lease.granted_at?;
    let longest = now - waiters.iter().map(|w| w.requested_at).min()?;
    (held_ms >= LONG_HOLD_MS && longest >= LONG_WAIT_MS).then_some(longest)
}

fn lease_line(out: &mut String, lease: &Lease, now: i64, waiters: &[Lease]) {
    let waiting = waiters.len();
    let since = lease.granted_at.unwrap_or(lease.requested_at);
    let _ = write!(
        out,
        "    {:>2}  {}  pid {}  {}",
        lease.amount,
        lease.label,
        lease.pid,
        duration(now - since)
    );
    if let Some(repo) = &lease.repo {
        let _ = write!(out, "  [{repo}]");
    }
    let _ = writeln!(out);
    if let Some(longest) = long_hold(lease, waiters, now) {
        let _ = writeln!(
            out,
            "        ! held {} while {waiting} wait (longest {})",
            duration(now - since),
            duration(longest)
        );
    }
    if let Some(usage) = &lease.usage {
        let _ = write!(out, "        using {:.1} cores", usage.cores);
        if let Some(avg) = average_cores(lease, now) {
            let _ = write!(out, " ({avg:.1} average, peak {:.1})", usage.peak_cores);
        } else {
            let _ = write!(out, " (peak {:.1})", usage.peak_cores);
        }
        let _ = writeln!(
            out,
            ", {}, {} processes",
            bytes(usage.rss_bytes),
            usage.processes
        );
        // The tray app's rule. Worse than not claiming at all: the broker is handing out
        // slots that are already spent.
        if f64::from(usage.cores) > f64::from(lease.amount) * 1.25 {
            let _ = writeln!(out, "        ! using more than its {} slots", lease.amount);
        }
        if idles_while_others_wait(lease, waiting, now) {
            let _ = writeln!(
                out,
                "        ! averaging under a quarter of its {} slots while {waiting} wait",
                lease.amount
            );
        }
        for process in usage.top.iter().filter(|p| p.cores >= 0.05).take(3) {
            let _ = writeln!(out, "          {:>4.1}  {}", process.cores, process.name);
        }
    }
}

fn pool(out: &mut String, pool: &Pool, now: i64) {
    let _ = writeln!(
        out,
        "  {}: {}/{} in use",
        pool.name, pool.used, pool.capacity
    );
    for lease in &pool.holders {
        lease_line(out, lease, now, &pool.waiters);
    }
    if !pool.waiters.is_empty() {
        let _ = writeln!(out, "  queued:");
        for lease in &pool.waiters {
            lease_line(out, lease, now, &[]);
        }
    }
}

fn node(out: &mut String, snapshot: &NodeSnapshot) {
    let system = &snapshot.system;
    let _ = writeln!(
        out,
        "{}: CPU {:.0}% of {} cores, {} of {} memory",
        snapshot.node.name,
        system.cpu_percent,
        system.cores_logical,
        bytes(system.mem_used_bytes),
        bytes(system.mem_total_bytes),
    );
    let now = snapshot.taken_at;
    for entry in &snapshot.pools {
        pool(out, entry, now);
    }
    let outside = outside_the_budget(snapshot);
    if outside >= 0.5 || !snapshot.unbrokered.is_empty() {
        // The total is what the machine is doing beyond every lease. The groups below it
        // are only the parts that could be named: short-lived processes (a test runner's
        // children, a simulator per test) finish between samples and never show up there.
        let _ = writeln!(out, "  outside the budget: {outside:.1} cores");
        for group in &snapshot.unbrokered {
            let _ = writeln!(
                out,
                "    {:.1} cores  {}  pid {}, {} processes, {}",
                group.cores,
                group.name,
                group.root_pid,
                group.processes,
                bytes(group.rss_bytes)
            );
        }
    }
}

/// Logical cores busy beyond what every lease is using.
fn outside_the_budget(snapshot: &NodeSnapshot) -> f64 {
    let busy =
        f64::from(snapshot.system.cpu_percent) / 100.0 * f64::from(snapshot.system.cores_logical);
    let leased: f64 = snapshot
        .pools
        .iter()
        .flat_map(|pool| &pool.holders)
        .filter_map(|lease| lease.usage.as_ref())
        .map(|usage| f64::from(usage.cores))
        .sum();
    (busy - leased).max(0.0)
}

pub fn fleet(fleet: &Fleet) -> String {
    let mut out = String::new();
    node(&mut out, &fleet.local);
    for peer in &fleet.peers {
        match (peer.state, &peer.snapshot) {
            (PeerState::Online, Some(snapshot)) => {
                out.push('\n');
                node(&mut out, snapshot);
            }
            _ => {
                let _ = writeln!(out, "\n{}: {:?}", peer.url, peer.state);
                if let Some(error) = &peer.error {
                    let _ = writeln!(out, "  {error}");
                }
            }
        }
    }
    if !fleet.assets.is_empty() {
        let _ = writeln!(out, "\nassets:");
        for asset in &fleet.assets {
            let _ = write!(out, "  {:?}  {}", asset.health, asset.name);
            if let Some(latency) = asset.latency_ms {
                let _ = write!(out, "  {latency:.0} ms");
            }
            if let Some(detail) = &asset.detail {
                let _ = write!(out, "  {detail}");
            }
            let _ = writeln!(out, "  (from {})", asset.observer);
        }
    }
    out
}

pub fn history(rows: &[HistoryRow]) -> String {
    let mut out = String::from("claimed  used  peak  runs  avg held  avg wait  label\n");
    for row in rows {
        let _ = writeln!(
            out,
            "{:>7.1}  {:>4.1}  {:>4.1}  {:>4}  {:>8}  {:>8}  {}{}",
            row.avg_amount,
            row.avg_cores,
            row.peak_cores,
            row.runs,
            duration(row.avg_held_ms as i64),
            duration(row.avg_wait_ms as i64),
            row.label,
            if row.pool == srm_proto::DEFAULT_POOL {
                String::new()
            } else {
                format!("  ({})", row.pool)
            },
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use srm_proto::{SystemStats, Usage};

    const MIN: i64 = 60 * 1000;

    /// Granted at zero, so `now` is how long it has been held.
    fn holder(amount: u32, cpu_seconds: f64, cores: f32) -> Lease {
        Lease {
            id: 1,
            pool: "cpu".into(),
            amount,
            label: "bench".into(),
            pid: 7,
            cwd: None,
            repo: None,
            session: None,
            low: false,
            requested_at: 0,
            granted_at: Some(0),
            usage: Some(Usage {
                cores,
                cpu_seconds,
                ..Usage::default()
            }),
        }
    }

    fn snapshot(cpu_percent: f32, holders: Vec<Lease>, waiters: Vec<Lease>) -> NodeSnapshot {
        NodeSnapshot {
            taken_at: 60 * MIN,
            system: SystemStats {
                cpu_percent,
                cores_logical: 12,
                ..SystemStats::default()
            },
            pools: vec![Pool {
                name: "cpu".into(),
                capacity: 4,
                used: holders.iter().map(|l| l.amount).sum(),
                holders,
                waiters,
            }],
            ..NodeSnapshot::default()
        }
    }

    #[test]
    fn the_average_is_cpu_time_over_time_held() {
        let lease = holder(4, 3600.0 * 3.0, 0.4);
        assert_eq!(average_cores(&lease, 60 * MIN), Some(3.0));
    }

    #[test]
    fn a_busy_holder_between_bursts_isnt_flagged() {
        // Reads 0.4 cores right now, but has averaged 3 of its 4.
        let lease = holder(4, 3600.0 * 3.0, 0.4);
        assert!(!idles_while_others_wait(&lease, 5, 60 * MIN));
    }

    #[test]
    fn a_mostly_idle_holder_is_flagged_only_while_others_wait() {
        let lease = holder(2, 3600.0 * 0.1, 0.0);
        assert!(idles_while_others_wait(&lease, 3, 60 * MIN));
        assert!(!idles_while_others_wait(&lease, 0, 60 * MIN));
    }

    #[test]
    fn a_new_holder_isnt_flagged_yet() {
        let lease = holder(2, 0.0, 0.0);
        assert!(!idles_while_others_wait(&lease, 3, 5 * MIN));
    }

    #[test]
    fn outside_the_budget_is_the_machine_minus_every_lease() {
        // 97% of 12 cores is 11.64; the lease spends 4.34 of it.
        let s = snapshot(97.0, vec![holder(4, 0.0, 4.34)], Vec::new());
        assert!((outside_the_budget(&s) - 7.3).abs() < 1e-3);
        let mut text = String::new();
        node(&mut text, &s);
        assert!(text.contains("outside the budget: 7.3 cores"), "{text}");
    }

    #[test]
    fn a_quiet_machine_says_nothing_about_outside_work() {
        let s = snapshot(2.0, Vec::new(), Vec::new());
        let mut text = String::new();
        node(&mut text, &s);
        assert!(!text.contains("outside the budget"), "{text}");
    }

    #[test]
    fn status_points_at_a_holder_spending_more_than_it_claimed() {
        let over = snapshot(100.0, vec![holder(4, 0.0, 9.1)], Vec::new());
        let fair = snapshot(100.0, vec![holder(4, 0.0, 4.9)], Vec::new());
        let (mut a, mut b) = (String::new(), String::new());
        node(&mut a, &over);
        node(&mut b, &fair);
        assert!(a.contains("! using more than its 4 slots"), "{a}");
        assert!(!b.contains("! using more"), "{b}");
    }

    #[test]
    fn status_points_at_an_idle_holder() {
        let waiter = Lease {
            granted_at: None,
            usage: None,
            ..holder(1, 0.0, 0.0)
        };
        let s = snapshot(10.0, vec![holder(2, 3600.0 * 0.1, 0.0)], vec![waiter]);
        let mut text = String::new();
        node(&mut text, &s);
        assert!(
            text.contains("! averaging under a quarter of its 2 slots while 1 wait"),
            "{text}"
        );
    }

    #[test]
    fn status_points_at_an_hour_long_hold_while_someone_has_waited_half_an_hour() {
        let waiter_since = |at| Lease {
            requested_at: at,
            granted_at: None,
            usage: None,
            ..holder(1, 0.0, 0.0)
        };
        // Busy, so only the length of the hold is in question.
        let long = snapshot(
            90.0,
            vec![holder(4, 3600.0 * 4.0, 4.0)],
            vec![waiter_since(20 * MIN)],
        );
        let short = snapshot(
            90.0,
            vec![holder(4, 3600.0 * 4.0, 4.0)],
            vec![waiter_since(45 * MIN)],
        );
        let (mut a, mut b) = (String::new(), String::new());
        node(&mut a, &long);
        node(&mut b, &short);
        assert!(
            a.contains("! held 1h00m while 1 wait (longest 40m00s)"),
            "{a}"
        );
        assert!(!b.contains("! held"), "{b}");
    }
}
