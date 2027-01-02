//! The command line for the system resource manager.

mod job;
mod run;
mod show;

use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use srm_proto::client::Client;
use srm_proto::config;
use srm_proto::wire::{Request, Response};
use srm_proto::{LeaseRequest, DEFAULT_POOL};
use std::time::Duration;

/// How long `daemon stop` waits for the daemon to be gone. It exits in milliseconds.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Parser)]
#[command(
    version,
    about = "Keep heavy work inside the machine's budget, and see what's using it"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Wait for a lease, then run a command inside it
    Run {
        /// How much of the pool to claim. Match what the command really spends: on Windows,
        /// a claim on the CPU pool is also the most cores it can use
        #[arg(long, default_value_t = 1)]
        slots: u32,
        /// Which pool to claim from
        #[arg(long, default_value = DEFAULT_POOL)]
        pool: String,
        #[arg(long)]
        label: Option<String>,
        /// Run below normal priority, so it yields to anything interactive
        #[arg(long)]
        low: bool,
        /// Give up if still queued after this long (`90s`, `110m`, `2h`; a bare number is
        /// minutes; `0` waits for ever), exiting 75 having run nothing. Defaults to 110m in
        /// an agent session, before the harness's 2-hour limit kills it
        #[arg(long, value_name = "DURATION", value_parser = parse_wait)]
        max_wait: Option<Duration>,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Show what's running and queued
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Keep showing what's running and queued
    Watch,
    /// Compare what work claimed with what it spent
    History {
        #[arg(long, default_value_t = 50)]
        limit: u32,
        #[arg(long)]
        json: bool,
    },
    /// Control the daemon
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
}

#[derive(Subcommand)]
enum DaemonAction {
    /// Start it, if it isn't already running
    Start,
    /// Stop it. Running work carries on and rejoins when a daemon returns.
    Stop,
    /// Re-read the config
    Reload,
    /// Say whether it's running
    Status,
}

fn parse_wait(text: &str) -> Result<Duration, String> {
    let (number, unit) = match text.find(|c: char| !c.is_ascii_digit()) {
        Some(at) => text.split_at(at),
        None => (text, "m"),
    };
    let n: u64 = number
        .parse()
        .map_err(|_| format!("{text:?} isn't a duration like 90s, 110m or 2h"))?;
    let secs = match unit {
        "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        _ => return Err(format!("{text:?}: the unit must be s, m or h")),
    };
    Ok(Duration::from_secs(secs))
}

/// `None` waits for ever.
fn max_wait(asked: Option<Duration>) -> Option<Duration> {
    match asked {
        Some(limit) if limit.is_zero() => None,
        Some(limit) => Some(limit),
        None => std::env::var_os("CLAUDE_CODE_SESSION_ID").map(|_| run::AGENT_MAX_WAIT),
    }
}

fn lease_request(
    slots: u32,
    pool: String,
    label: Option<String>,
    low: bool,
    command: &[String],
) -> LeaseRequest {
    LeaseRequest {
        pool,
        amount: slots,
        label: label.unwrap_or_else(|| command.join(" ").chars().take(60).collect()),
        pid: std::process::id(),
        cwd: std::env::current_dir()
            .ok()
            .map(|dir| dir.to_string_lossy().into_owned()),
        session: std::env::var("CLAUDE_CODE_SESSION_ID").ok(),
        low,
        queued_since: None,
        contention: false,
    }
}

async fn call(request: &Request) -> Result<Response> {
    let mut client = Client::connect_or_spawn().await?;
    match client.call(request).await? {
        Response::Error { message } => Err(anyhow!(message)),
        response => Ok(response),
    }
}

async fn status(json: bool) -> Result<()> {
    match call(&Request::Status).await? {
        Response::Snapshot { fleet } if json => println!("{}", serde_json::to_string(&fleet)?),
        Response::Snapshot { fleet } => print!("{}", show::fleet(&fleet)),
        other => return Err(anyhow!("unexpected reply: {other:?}")),
    }
    Ok(())
}

async fn watch() -> Result<()> {
    let mut client = Client::connect_or_spawn().await?;
    client.send(&Request::Subscribe).await?;
    while let Some(response) = client.recv().await? {
        if let Response::Snapshot { fleet } = response {
            print!("\x1b[2J\x1b[H{}", show::fleet(&fleet));
        }
    }
    Ok(())
}

async fn history(limit: u32, json: bool) -> Result<()> {
    let request = Request::History { limit: Some(limit) };
    match call(&request).await? {
        Response::History { rows } if json => println!("{}", serde_json::to_string(&rows)?),
        Response::History { rows } => print!("{}", show::history(&rows)),
        other => return Err(anyhow!("unexpected reply: {other:?}")),
    }
    Ok(())
}

async fn daemon(action: DaemonAction) -> Result<()> {
    match action {
        DaemonAction::Start => {
            Client::connect_or_spawn().await?;
            println!("srmd is running at {}", config::endpoint());
        }
        DaemonAction::Stop => {
            match Client::connect().await {
                Ok(mut client) => {
                    client.call(&Request::Shutdown).await?;
                    // The reply comes before the daemon has gone, and a client connecting in
                    // between reaches one on its way out and is cut off. This connection
                    // closes only once the daemon has dropped its listener and exited.
                    let closed = async { while let Ok(Some(_)) = client.recv().await {} };
                    tokio::time::timeout(STOP_TIMEOUT, closed)
                    .await
                    .map_err(|_| {
                        anyhow!("srmd said it would stop but is still running after {STOP_TIMEOUT:?}")
                    })?;
                    println!("srmd stopped");
                }
                Err(_) => println!("srmd wasn't running"),
            }
        }
        DaemonAction::Reload => {
            call(&Request::Reload).await?;
            println!("config reloaded");
        }
        DaemonAction::Status => match Client::connect().await {
            Ok(_) => println!("running at {}", config::endpoint()),
            Err(_) => println!("not running"),
        },
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let code = match Cli::parse().command {
        Command::Run {
            slots,
            pool,
            label,
            low,
            max_wait: asked,
            command,
        } => {
            let request = lease_request(slots, pool, label, low, &command);
            run::run(run::Options {
                request,
                command,
                max_wait: max_wait(asked),
            })
            .await?
        }
        Command::Status { json } => status(json).await.map(|()| 0)?,
        Command::Watch => watch().await.map(|()| 0)?,
        Command::History { limit, json } => history(limit, json).await.map(|()| 0)?,
        Command::Daemon { action } => daemon(action).await.map(|()| 0)?,
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_read_with_units_and_bare_numbers_are_minutes() {
        assert_eq!(parse_wait("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_wait("110m"), Ok(Duration::from_secs(110 * 60)));
        assert_eq!(parse_wait("2h"), Ok(Duration::from_secs(7200)));
        assert_eq!(parse_wait("30"), Ok(Duration::from_secs(1800)));
        assert!(parse_wait("2d").is_err());
        assert!(parse_wait("soon").is_err());
    }

    #[test]
    fn zero_waits_for_ever() {
        assert_eq!(max_wait(Some(Duration::ZERO)), None);
        assert_eq!(
            max_wait(Some(Duration::from_secs(5))),
            Some(Duration::from_secs(5))
        );
    }
}
