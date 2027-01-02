//! `srmctl run`: wait for a lease, run the command, give the lease back by exiting.

use crate::job::{self, Job};
use anyhow::Result;
use srm_proto::client::Client;
use srm_proto::config::Config;
use srm_proto::wire::{Request, Response};
use srm_proto::{now_ms, Lease, LeaseRequest, Millis, DEFAULT_POOL};
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::oneshot;

const REPORT_INTERVAL: Duration = Duration::from_secs(2);
const RECONNECT_INTERVAL: Duration = Duration::from_secs(2);
const FINAL_REPORT_TIMEOUT: Duration = Duration::from_secs(1);
/// Longer than `RECONNECT_INTERVAL`, so running work gets back in first.
const REJOIN_DELAY: Duration = Duration::from_secs(3);
/// Agent harnesses kill a command after 2 hours. Giving up first means the agent hears
/// why, and the daemon keeps the place in line for the rerun.
pub const AGENT_MAX_WAIT: Duration = Duration::from_secs(110 * 60);
/// `EX_TEMPFAIL`: still queued, nothing ran, try again.
const STILL_QUEUED: i32 = 75;

pub struct Options {
    pub request: LeaseRequest,
    pub command: Vec<String>,
    pub max_wait: Option<Duration>,
}

struct Grant {
    amount: u32,
    requested_at: Millis,
    granted_at: Millis,
}

struct Held {
    client: Client,
    /// What was granted: a claim bigger than the pool is cut to fit.
    amount: u32,
    requested_at: Millis,
    granted_at: Millis,
}

fn describe_wait(amount: u32, pool: &str, free: u32, capacity: u32, holders: &[Lease]) -> String {
    let mut text = format!("srmctl: waiting for {amount} {pool} ({free} of {capacity} free)");
    for holder in holders {
        let age = holder
            .granted_at
            .map(|at| (now_ms() - at) / 1000)
            .unwrap_or(0);
        text.push_str(&format!(
            "\n  held by pid {}  \"{}\"  ({}, {age}s)",
            holder.pid, holder.label, holder.amount
        ));
    }
    text
}

/// Stops a task when dropped, so a timer can't outlive the wait it belongs to.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The machine's own advice for a long wait (`[hints] long_wait`), printed once when the
/// wait reaches `long_wait_mins`.
fn long_wait_hint() -> Option<AbortOnDrop> {
    let config = match Config::load() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("srmctl: {e:#}");
            return None;
        }
    };
    let text = config.hints.long_wait?;
    let after = Duration::from_secs(config.hints.long_wait_mins * 60);
    Some(AbortOnDrop(tokio::spawn(async move {
        tokio::time::sleep(after).await;
        eprintln!("srmctl: still waiting after {}. {text}", describe(after));
    })))
}

/// Wait for a lease, keeping our place in line across a daemon restart.
///
/// Losing the connection while queued is not the same as having no broker. Treating it
/// that way would run every queued command the moment the daemon restarts, which is the
/// exact pile-up this exists to stop.
async fn acquire(request: &LeaseRequest) -> Result<Held> {
    let requested_at = now_ms();
    let request = &LeaseRequest {
        queued_since: Some(requested_at),
        ..request.clone()
    };
    let _hint = long_wait_hint();
    let mut rejoining = false;
    loop {
        let mut client = Client::connect_or_spawn().await?;
        if rejoining {
            // Work that was already running is on its way back. Let it be counted first,
            // or this would see an empty pool and start on top of it.
            tokio::time::sleep(REJOIN_DELAY).await;
        }
        if let Some(held) = wait_in_line(&mut client, request, requested_at).await? {
            return Ok(Held {
                client,
                amount: held.amount,
                requested_at: held.requested_at,
                granted_at: held.granted_at,
            });
        }
        eprintln!("srmctl: lost srmd while queued; rejoining the queue");
        rejoining = true;
    }
}

/// `None` means the connection dropped before a grant.
async fn wait_in_line(
    client: &mut Client,
    request: &LeaseRequest,
    requested_at: Millis,
) -> Result<Option<Grant>> {
    if client
        .send(&Request::Acquire(request.clone()))
        .await
        .is_err()
    {
        return Ok(None);
    }
    loop {
        match client.recv().await {
            Ok(Some(Response::Queued {
                amount,
                free,
                capacity,
                holders,
                ..
            })) => {
                eprintln!(
                    "{}",
                    describe_wait(amount, &request.pool, free, capacity, &holders)
                );
            }
            Ok(Some(Response::Granted {
                amount,
                capacity,
                waited_ms,
                granted_at,
                ..
            })) => {
                if waited_ms > 1000 {
                    eprintln!(
                        "srmctl: acquired {amount}/{capacity} after {}s",
                        waited_ms / 1000
                    );
                }
                return Ok(Some(Grant {
                    amount,
                    requested_at,
                    granted_at,
                }));
            }
            Ok(Some(Response::Error { message })) => anyhow::bail!("{message}"),
            Ok(Some(other)) => anyhow::bail!("unexpected reply: {other:?}"),
            Ok(None) | Err(_) => return Ok(None),
        }
    }
}

fn describe(limit: Duration) -> String {
    match limit.as_secs() {
        secs if secs % 3600 == 0 => format!("{}h", secs / 3600),
        secs if secs % 60 == 0 => format!("{}m", secs / 60),
        secs => format!("{secs}s"),
    }
}

async fn report(client: &mut Client, job: &Option<Arc<Job>>) -> std::io::Result<()> {
    if let Some(usage) = job.as_ref().and_then(|job| job.usage()) {
        client
            .send(&Request::Report {
                pids: usage.pids,
                cpu_seconds: usage.cpu_seconds,
            })
            .await?;
    }
    Ok(())
}

/// Keep the lease for the life of the child.
///
/// The connection is the lease, so a daemon that restarts mid-build would otherwise
/// forget this build is running. The child carries on regardless; this just puts it
/// back in the count as soon as there's a daemon to count it.
async fn hold(
    mut held: Held,
    request: LeaseRequest,
    job: Option<Arc<Job>>,
    mut finished: oneshot::Receiver<()>,
) {
    loop {
        tokio::select! {
            _ = &mut finished => {
                // The tail of a run would otherwise go unmeasured, and a run shorter
                // than the interval would never be measured at all.
                let _ = report(&mut held.client, &job).await;
                return;
            }
            _ = tokio::time::sleep(REPORT_INTERVAL) => {
                if report(&mut held.client, &job).await.is_ok() {
                    continue;
                }
            }
            message = held.client.recv() => {
                if matches!(message, Ok(Some(_))) {
                    continue;
                }
            }
        }
        eprintln!("srmctl: lost srmd; the command keeps running");
        held.client = loop {
            tokio::time::sleep(RECONNECT_INTERVAL).await;
            // Only ever connect. Starting one here would undo `srmctl daemon stop`.
            let Ok(mut client) = Client::connect().await else {
                continue;
            };
            let adopt = Request::Adopt {
                request: request.clone(),
                requested_at: held.requested_at,
                granted_at: held.granted_at,
            };
            if matches!(client.call(&adopt).await, Ok(Response::Granted { .. })) {
                eprintln!("srmctl: back in the budget");
                break client;
            }
        };
    }
}

/// Find what to run. `Command` only looks for `.exe` on `PATH`, but npm and bun
/// install `.cmd` launchers, and those are what most of these commands are.
fn program(command: &[String]) -> Command {
    let mut resolved = match which::which(&command[0]) {
        Ok(path) => Command::new(path),
        // A shell built-in, or a typo that the shell will report better than we can.
        Err(_) if cfg!(windows) => {
            let mut shell = Command::new("cmd.exe");
            shell.args(["/d", "/c", &command[0]]);
            shell
        }
        Err(_) => Command::new(&command[0]),
    };
    resolved.args(&command[1..]);
    resolved
}

pub async fn run(options: Options) -> Result<i32> {
    let Options {
        request,
        command,
        max_wait,
    } = options;

    let acquired = match max_wait {
        None => acquire(&request).await,
        Some(limit) => match tokio::time::timeout(limit, acquire(&request)).await {
            Ok(acquired) => acquired,
            Err(_) => {
                eprintln!(
                    "srmctl: still queued after {}, so giving up before a time limit kills \
                     this; nothing ran. Run the same command again within 15 minutes to keep \
                     this place in line.",
                    describe(limit)
                );
                return Ok(STILL_QUEUED);
            }
        },
    };
    let held = match acquired {
        Ok(held) => Some(held),
        Err(e) => {
            // A courtesy layer must never be the reason a repo can't build.
            eprintln!("srmctl: no broker ({e:#}); running unbudgeted");
            None
        }
    };

    // Only the CPU pool is counted in cores.
    let cores = (request.pool == DEFAULT_POOL).then(|| {
        held.as_ref()
            .map_or(request.amount, |held| held.amount)
            .max(1)
    });
    let (mut child, job) = job::spawn(&mut program(&command), request.low, cores)?;
    let job = job.map(Arc::new);
    let (finished, on_finish) = oneshot::channel();
    let holder = held.map(|held| tokio::spawn(hold(held, request, job.clone(), on_finish)));

    // The console delivers Ctrl-C to the child too, so the right response is to stay
    // around for its exit code rather than to die first and orphan it.
    let status = loop {
        tokio::select! {
            status = child.wait() => break status?,
            _ = tokio::signal::ctrl_c() => {}
        }
    };
    if let (Some(job), Some(_)) = (&job, cores) {
        job.uncap();
    }
    if let Some(holder) = holder {
        let _ = finished.send(());
        // Bounded, because a daemon stuck on the far side of the pipe must not hold
        // up the exit of a command that has already finished.
        let _ = tokio::time::timeout(FINAL_REPORT_TIMEOUT, holder).await;
    }
    Ok(job::exit_code(status))
}
