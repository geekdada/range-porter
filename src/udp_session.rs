use crate::forward::udp::forward_to_target;
use crate::listener::udp_batch::{self, BatchBuf, ReplyPacket, SESSION_BATCH_SIZE, SESSION_SLOT_SIZE};
use crate::socket::new_connected_udp_socket;
use crate::stats::port::PortStats;
use crate::target::TargetAddr;
use crate::util::ActivityClock;
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

const MIN_CLEANUP_INTERVAL: Duration = Duration::from_secs(1);
const MAX_CLEANUP_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct UdpSession {
    id: u64,
    source: SocketAddr,
    upstream: Arc<UdpSocket>,
    activity: ActivityClock,
    closed: AtomicBool,
    shutdown: CancellationToken,
    _permit: OwnedSemaphorePermit,
}

#[derive(Debug)]
pub struct UdpSessionTable {
    target: Arc<TargetAddr>,
    idle_timeout: Duration,
    stats: Arc<PortStats>,
    semaphore: Arc<Semaphore>,
    shutdown: CancellationToken,
    reply_tx: mpsc::Sender<ReplyPacket>,
    next_session_id: AtomicU64,
    sessions: DashMap<SocketAddr, Arc<UdpSession>>,
}

impl UdpSession {
    fn new(
        id: u64,
        source: SocketAddr,
        upstream: Arc<UdpSocket>,
        permit: OwnedSemaphorePermit,
    ) -> Self {
        Self {
            id,
            source,
            upstream,
            activity: ActivityClock::new(),
            closed: AtomicBool::new(false),
            shutdown: CancellationToken::new(),
            _permit: permit,
        }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn source(&self) -> SocketAddr {
        self.source
    }

    pub fn upstream(&self) -> &UdpSocket {
        self.upstream.as_ref()
    }

    pub fn touch(&self) {
        self.activity.touch();
    }

    pub fn idle_for(&self) -> Duration {
        self.activity.idle_for()
    }

    pub fn cancel(&self) {
        self.shutdown.cancel();
    }

    pub fn shutdown_token(&self) -> &CancellationToken {
        &self.shutdown
    }

    pub fn mark_closed(&self) -> bool {
        !self.closed.swap(true, Ordering::Relaxed)
    }
}

impl UdpSessionTable {
    pub fn new(
        target: Arc<TargetAddr>,
        idle_timeout: Duration,
        stats: Arc<PortStats>,
        semaphore: Arc<Semaphore>,
        shutdown: CancellationToken,
        reply_tx: mpsc::Sender<ReplyPacket>,
    ) -> Arc<Self> {
        Arc::new(Self {
            target,
            idle_timeout,
            stats,
            semaphore,
            shutdown,
            reply_tx,
            next_session_id: AtomicU64::new(1),
            sessions: DashMap::new(),
        })
    }

    /// Returns `None` when a new session would exceed the global cap.
    pub fn get_or_create(
        self: &Arc<Self>,
        source: SocketAddr,
    ) -> io::Result<Option<Arc<UdpSession>>> {
        if let Some(session) = self
            .sessions
            .get(&source)
            .map(|entry| entry.value().clone())
        {
            session.touch();
            return Ok(Some(session));
        }

        let Ok(permit) = Arc::clone(&self.semaphore).try_acquire_owned() else {
            return Ok(None);
        };

        let upstream = Arc::new(new_connected_udp_socket(self.target.current())?);
        let session = Arc::new(UdpSession::new(
            self.next_session_id.fetch_add(1, Ordering::Relaxed),
            source,
            upstream,
            permit,
        ));

        match self.sessions.entry(source) {
            Entry::Occupied(entry) => {
                let existing = entry.get().clone();
                existing.touch();
                Ok(Some(existing))
            }
            Entry::Vacant(entry) => {
                entry.insert(session.clone());
                self.stats.record_udp_flow_open();
                self.spawn_reply_task(session.clone());
                Ok(Some(session))
            }
        }
    }

    pub fn remove_session(&self, source: SocketAddr, session_id: u64) {
        if let Some((_, session)) = self
            .sessions
            .remove_if(&source, |_, current| current.id() == session_id)
        {
            session.cancel();
            if session.mark_closed() {
                self.stats.record_udp_flow_close();
            }
        }
    }

    pub fn shutdown_all(&self) {
        let sessions: Vec<_> = self
            .sessions
            .iter()
            .map(|entry| (*entry.key(), entry.value().id()))
            .collect();

        for (source, session_id) in sessions {
            self.remove_session(source, session_id);
        }
    }

    pub async fn cleanup_loop(self: Arc<Self>) {
        let mut interval = tokio::time::interval(
            self.idle_timeout
                .clamp(MIN_CLEANUP_INTERVAL, MAX_CLEANUP_INTERVAL),
        );

        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => break,
                _ = interval.tick() => {
                    let stale_sessions: Vec<_> = self.sessions
                        .iter()
                        .filter_map(|entry| {
                            let session = entry.value();
                            (session.idle_for() >= self.idle_timeout).then_some((*entry.key(), session.id()))
                        })
                        .collect();

                    for (source, session_id) in stale_sessions {
                        self.remove_session(source, session_id);
                    }
                }
            }
        }
    }

    fn spawn_reply_task(self: &Arc<Self>, session: Arc<UdpSession>) {
        let table = Arc::clone(self);
        tokio::spawn(async move {
            table.reply_loop(session).await;
        });
    }

    async fn reply_loop(self: Arc<Self>, session: Arc<UdpSession>) {
        let mut batch = BatchBuf::new(SESSION_BATCH_SIZE, SESSION_SLOT_SIZE);

        'outer: loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => break 'outer,
                _ = session.shutdown_token().cancelled() => break 'outer,
                result = udp_batch::recv_batch_connected(session.upstream(), &mut batch) => {
                    match result {
                        Ok(count) => {
                            for i in 0..count {
                                let payload = batch.slot(i);
                                if payload.is_empty() {
                                    continue;
                                }

                                let bytes = payload.len();
                                let packet = ReplyPacket {
                                    dst: session.source(),
                                    payload: payload.to_vec(),
                                    bytes,
                                };

                                match self.reply_tx.try_send(packet) {
                                    Ok(()) => {
                                        // Stats `add_udp_out` accounted by the
                                        // sender task on send-success.
                                        session.touch();
                                    }
                                    Err(mpsc::error::TrySendError::Full(_)) => {
                                        self.stats.record_udp_drop();
                                        debug!(
                                            source = %session.source(),
                                            "udp reply queue full; datagram dropped",
                                        );
                                    }
                                    Err(mpsc::error::TrySendError::Closed(_)) => {
                                        // Sender task exited (shutdown) — bail.
                                        break 'outer;
                                    }
                                }
                            }
                        }
                        Err(error) => match error.kind() {
                            io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::HostUnreachable
                            | io::ErrorKind::NetworkUnreachable => {
                                // Transient ICMP error queued on a connected
                                // UDP socket — next datagram typically arrives
                                // fine. Keep the QUIC session alive.
                            }
                            _ => {
                                warn!(source = %session.source(), ?error, "udp session receive loop ended with an error");
                                break 'outer;
                            }
                        },
                    }
                }
            }
        }

        self.remove_session(session.source(), session.id());
    }

    pub async fn forward_client_packet(
        &self,
        session: &UdpSession,
        payload: &[u8],
    ) -> io::Result<()> {
        // A single send failure must not destroy a long-lived QUIC session:
        // hysteria clients maintain a persistent connection, and tearing
        // down the session on a transient ICMP error (e.g. ECONNREFUSED
        // queued from a dropped upstream packet) would force an unnecessary
        // QUIC path validation or reconnection. Caller logs the error;
        // idle timeout reclaims the session if traffic truly stops.
        forward_to_target(session.upstream(), payload).await?;
        session.touch();
        self.stats.add_udp_in(payload.len() as u64);
        Ok(())
    }
}


