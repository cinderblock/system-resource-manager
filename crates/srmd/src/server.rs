//! One task per client connection.

use crate::broker::Grant;
use crate::state::{Claim, Shared};
use srm_proto::config::Config;
use srm_proto::wire::{write_message, Request, Response};
use srm_proto::{Contention, Fleet, LeaseId};
use std::future::pending;
use std::sync::Arc;
use tokio::io::{split, AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader};
use tokio::sync::{oneshot, watch};

const HISTORY_DEFAULT_LIMIT: u32 = 50;

fn granted(grant: Grant) -> Response {
    Response::Granted {
        lease: grant.lease,
        amount: grant.amount,
        capacity: grant.capacity,
        waited_ms: grant.waited_ms,
        granted_at: grant.granted_at,
    }
}

async fn next_grant(waiting: &mut Option<oneshot::Receiver<Grant>>) -> Option<Grant> {
    match waiting {
        Some(receiver) => {
            let grant = receiver.await.ok();
            *waiting = None;
            grant
        }
        None => pending().await,
    }
}

async fn next_contention(notices: &mut Option<watch::Receiver<Contention>>) -> Contention {
    match notices {
        Some(receiver) => match receiver.changed().await {
            Ok(()) => *receiver.borrow_and_update(),
            Err(_) => {
                *notices = None;
                pending().await
            }
        },
        None => pending().await,
    }
}

/// What a connection has asked for, beyond its lease.
#[derive(Default)]
struct Session {
    lease: Option<LeaseId>,
    waiting: Option<oneshot::Receiver<Grant>>,
    subscription: Option<watch::Receiver<Arc<Fleet>>>,
    /// The pool to hear contention in once the lease is held, if the client asked.
    wants_contention: Option<String>,
    notices: Option<watch::Receiver<Contention>>,
}

impl Session {
    fn held(&mut self, shared: &Shared) {
        if let Some(pool) = self.wants_contention.take() {
            self.notices = Some(shared.contention(&pool));
        }
    }
}

async fn next_snapshot(
    subscription: &mut Option<watch::Receiver<Arc<Fleet>>>,
) -> Option<Arc<Fleet>> {
    match subscription {
        Some(receiver) => receiver
            .changed()
            .await
            .ok()
            .map(|()| receiver.borrow_and_update().clone()),
        None => pending().await,
    }
}

pub async fn serve<S>(stream: S, shared: Arc<Shared>)
where
    S: AsyncRead + AsyncWrite,
{
    let (reader, mut writer) = split(stream);
    let mut lines = BufReader::new(reader).lines();
    let mut session = Session::default();

    loop {
        let response = tokio::select! {
            line = lines.next_line() => {
                let line = match line {
                    Ok(Some(line)) => line,
                    // End of stream or a broken pipe: either way the client has gone,
                    // and that is what ends a lease.
                    Ok(None) | Err(_) => break,
                };
                let request = match serde_json::from_str::<Request>(&line) {
                    Ok(request) => request,
                    Err(e) => {
                        let message = format!("bad request: {e}");
                        let _ = write_message(&mut writer, &Response::Error { message }).await;
                        continue;
                    }
                };
                match handle(request, &shared, &mut session).await {
                    Some(response) => response,
                    None => continue,
                }
            }
            grant = next_grant(&mut session.waiting) => match grant {
                Some(grant) => {
                    session.held(&shared);
                    granted(grant)
                }
                None => continue,
            },
            contention = next_contention(&mut session.notices) => Response::Contention(contention),
            fleet = next_snapshot(&mut session.subscription) => match fleet {
                Some(fleet) => Response::Snapshot { fleet: Box::new((*fleet).clone()) },
                None => break,
            },
        };
        if write_message(&mut writer, &response).await.is_err() {
            break;
        }
    }

    if let Some(lease) = session.lease {
        shared.finish(lease);
    }
}

async fn handle(request: Request, shared: &Arc<Shared>, session: &mut Session) -> Option<Response> {
    const ONE_LEASE: &str = "a connection holds one lease; open another";
    Some(match request {
        Request::Acquire(_) | Request::Adopt { .. } if session.lease.is_some() => Response::Error {
            message: ONE_LEASE.into(),
        },
        Request::Acquire(request) => {
            let pool = request.contention.then(|| request.pool.clone());
            match shared.acquire(request) {
                Err(message) => Response::Error { message },
                Ok(Claim::Granted(grant)) => {
                    session.lease = Some(grant.lease);
                    session.wants_contention = pool;
                    session.held(shared);
                    granted(grant)
                }
                Ok(Claim::Queued {
                    lease: id,
                    amount,
                    position,
                    free,
                    capacity,
                    holders,
                    grant,
                }) => {
                    session.lease = Some(id);
                    session.waiting = Some(grant);
                    session.wants_contention = pool;
                    Response::Queued {
                        lease: id,
                        amount,
                        position,
                        free,
                        capacity,
                        holders,
                    }
                }
            }
        }
        Request::Adopt {
            request,
            requested_at,
            granted_at,
        } => {
            let pool = request.contention.then(|| request.pool.clone());
            match shared.adopt(request, requested_at, granted_at) {
                Err(message) => Response::Error { message },
                Ok(grant) => {
                    session.lease = Some(grant.lease);
                    session.wants_contention = pool;
                    session.held(shared);
                    granted(grant)
                }
            }
        }
        Request::Report { pids, cpu_seconds } => {
            if let Some(lease) = session.lease {
                shared.report(lease, pids, cpu_seconds);
            }
            return None;
        }
        Request::Status => Response::Snapshot {
            fleet: Box::new(shared.fleet_now()),
        },
        Request::Subscribe => {
            let mut receiver = shared.fleet.subscribe();
            receiver.mark_changed();
            session.subscription = Some(receiver);
            shared.activity.notify_one();
            shared.watcher_arrived.notify_waiters();
            return None;
        }
        Request::History { limit } => {
            let limit = limit.unwrap_or(HISTORY_DEFAULT_LIMIT);
            let shared = shared.clone();
            let rows = tokio::task::spawn_blocking(move || shared.history.summary(limit)).await;
            match rows {
                Ok(Ok(rows)) => Response::History { rows },
                Ok(Err(e)) => Response::Error {
                    message: format!("{e:#}"),
                },
                Err(e) => Response::Error {
                    message: e.to_string(),
                },
            }
        }
        Request::Reload => match Config::load() {
            Ok(config) => {
                shared.reconfigure(&config);
                Response::Ok
            }
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Request::Shutdown => {
            shared.shutdown.notify_one();
            Response::Ok
        }
    })
}
