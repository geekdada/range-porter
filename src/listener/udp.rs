use crate::listener::udp_batch::{PendingTrains, with_recv_batch};
use crate::stats::port::PortStats;
use crate::target::TargetAddr;
use crate::udp_session::{UdpSession, UdpSessionTable};
use anyhow::Result;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::Semaphore;
use tokio::task::coop::consume_budget;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

pub async fn run(
    socket: UdpSocket,
    target: Arc<TargetAddr>,
    idle_timeout: Duration,
    stats: Arc<PortStats>,
    semaphore: Arc<Semaphore>,
    shutdown: CancellationToken,
) -> Result<()> {
    let socket = Arc::new(socket);
    let sessions = UdpSessionTable::new(
        Arc::clone(&socket),
        Arc::clone(&target),
        idle_timeout,
        Arc::clone(&stats),
        semaphore,
        shutdown.clone(),
    );
    let cleanup_task = tokio::spawn(Arc::clone(&sessions).cleanup_loop());

    tokio::select! {
        _ = shutdown.cancelled() => {}
        _ = forward_clients(&socket, &target, &sessions, &stats) => {}
    }

    sessions.shutdown_all();

    if let Err(error) = cleanup_task.await {
        warn!(?error, "udp cleanup task panicked");
    }

    Ok(())
}

async fn forward_clients(
    socket: &UdpSocket,
    target: &TargetAddr,
    sessions: &Arc<UdpSessionTable>,
    stats: &PortStats,
) {
    loop {
        // `readable` never yields while data keeps arriving.
        consume_budget().await;
        let received = match socket.readable().await {
            Ok(()) => receive_and_forward(socket, target, sessions, stats),
            Err(error) => Err(error),
        };
        match received {
            Ok(blocked) => {
                for (session, pending) in blocked {
                    sessions.forward_pending(&session, pending).await;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => {
                warn!(target = %target.display(), ?error, "udp receive loop failed");
            }
        }
    }
}

/// Returns the sessions whose upstream socket was full.
fn receive_and_forward(
    socket: &UdpSocket,
    target: &TargetAddr,
    sessions: &Arc<UdpSessionTable>,
    stats: &PortStats,
) -> io::Result<Vec<(Arc<UdpSession>, PendingTrains)>> {
    with_recv_batch(|batch| {
        batch.try_recv(socket)?;
        let mut blocked = Vec::new();
        for (source, trains) in batch.runs() {
            match sessions.get_or_create(source) {
                Ok(Some(session)) => {
                    if let Some(pending) = sessions.forward_client_trains(&session, &trains) {
                        blocked.push((session, pending));
                    }
                }
                Ok(None) => {
                    stats.record_udp_drops(trains.iter().map(|t| t.datagram_count()).sum());
                    debug!(%source, "udp session cap reached; datagrams dropped");
                }
                Err(error) => {
                    warn!(%source, target = %target.display(), ?error, "failed to create UDP session");
                }
            }
        }
        Ok(blocked)
    })
}
