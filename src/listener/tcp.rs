use crate::forward;
use crate::stats::port::PortStats;
use crate::target::TargetAddr;
use anyhow::Result;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinError, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::warn;

const ACCEPT_BACKOFF: Duration = Duration::from_secs(1);

pub async fn run(
    listener: TcpListener,
    target: Arc<TargetAddr>,
    idle_timeout: Duration,
    stats: Arc<PortStats>,
    semaphore: Arc<Semaphore>,
    shutdown: CancellationToken,
) -> Result<()> {
    let mut connections = JoinSet::new();

    loop {
        let next = next_connection(&listener, &target, &semaphore);
        let admitted = tokio::select! {
            _ = shutdown.cancelled() => break,
            admitted = reap_while_waiting(&mut connections, next) => admitted,
        };
        let Some((stream, peer, permit)) = admitted else {
            break; // semaphore closed → shutdown path
        };

        stats.record_tcp_accept();
        let stats = Arc::clone(&stats);
        let target = Arc::clone(&target);
        let shutdown = shutdown.child_token();
        connections.spawn(async move {
            let _permit = permit;
            forward::tcp::proxy(stream, peer, target, idle_timeout, stats, shutdown).await;
        });
    }

    while let Some(result) = connections.join_next().await {
        log_panic(result);
    }

    Ok(())
}

/// Returns `None` once the semaphore is closed.
///
/// The permit is taken after accepting. An idle listener would otherwise hold
/// a slot of the global cap and starve other ports. At the cap, each listener
/// keeps at most one accepted client waiting and leaves the rest in the kernel
/// backlog.
async fn next_connection(
    listener: &TcpListener,
    target: &TargetAddr,
    semaphore: &Arc<Semaphore>,
) -> Option<(TcpStream, SocketAddr, OwnedSemaphorePermit)> {
    let (stream, peer) = accept(listener, target).await;
    let permit = Arc::clone(semaphore).acquire_owned().await.ok()?;
    Some((stream, peer, permit))
}

async fn accept(listener: &TcpListener, target: &TargetAddr) -> (TcpStream, SocketAddr) {
    loop {
        match listener.accept().await {
            Ok(connection) => return connection,
            Err(error) => {
                warn!(target = %target.display(), ?error, "tcp accept failed");
                // Errors such as EMFILE persist and leave the listener
                // readable. An immediate retry would spin and flood the log.
                if !is_connection_error(&error) {
                    tokio::time::sleep(ACCEPT_BACKOFF).await;
                }
            }
        }
    }
}

/// Errors that concern one incoming client and say nothing about the next.
fn is_connection_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

/// Drives `future` to completion and joins finished connections meanwhile.
/// A `JoinSet` keeps the memory of every finished task until it is joined.
async fn reap_while_waiting<F: Future>(connections: &mut JoinSet<()>, future: F) -> F::Output {
    tokio::pin!(future);
    loop {
        tokio::select! {
            output = &mut future => return output,
            Some(result) = connections.join_next() => log_panic(result),
        }
    }
}

fn log_panic(result: Result<(), JoinError>) {
    if let Err(error) = result {
        warn!(?error, "tcp connection task panicked");
    }
}
