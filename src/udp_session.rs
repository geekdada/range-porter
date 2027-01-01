use crate::listener::udp_batch::{PendingTrains, SendReport, Train, send_now, with_recv_batch};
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
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::coop::consume_budget;
use tokio_util::sync::CancellationToken;
use tracing::warn;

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
    listener: Arc<UdpSocket>,
    target: Arc<TargetAddr>,
    idle_timeout: Duration,
    stats: Arc<PortStats>,
    semaphore: Arc<Semaphore>,
    shutdown: CancellationToken,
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
        listener: Arc<UdpSocket>,
        target: Arc<TargetAddr>,
        idle_timeout: Duration,
        stats: Arc<PortStats>,
        semaphore: Arc<Semaphore>,
        shutdown: CancellationToken,
    ) -> Arc<Self> {
        Arc::new(Self {
            listener,
            target,
            idle_timeout,
            stats,
            semaphore,
            shutdown,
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
        tokio::select! {
            _ = self.shutdown.cancelled() => {}
            _ = session.shutdown_token().cancelled() => {}
            error = self.relay_replies(&session) => {
                warn!(source = %session.source(), ?error, "udp session receive loop ended with an error");
            }
        }

        self.remove_session(session.source(), session.id());
    }

    async fn relay_replies(&self, session: &UdpSession) -> io::Error {
        loop {
            // `readable` never yields while data keeps arriving.
            consume_budget().await;
            if let Err(error) = session.upstream().readable().await {
                return error;
            }
            match self.relay_ready_replies(session) {
                Ok(None) => {}
                Ok(Some(pending)) => match pending.send(&self.listener).await {
                    Ok(report) => self.record_replies(session, report),
                    Err(error) => return error,
                },
                Err(error) => match error.kind() {
                    // ICMP errors queued on a connected UDP socket are
                    // transient. The QUIC session must survive them.
                    io::ErrorKind::WouldBlock
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::HostUnreachable
                    | io::ErrorKind::NetworkUnreachable => {}
                    _ => return error,
                },
            }
        }
    }

    fn relay_ready_replies(&self, session: &UdpSession) -> io::Result<Option<PendingTrains>> {
        with_recv_batch(|batch| {
            batch.try_recv(session.upstream())?;
            // A connected socket has one peer, so there is at most one run.
            let Some((_, trains)) = batch.runs().pop() else {
                return Ok(None);
            };
            let (report, pending) = send_now(&self.listener, Some(session.source()), &trains);
            self.record_replies(session, report);
            Ok(pending)
        })
    }

    fn record_replies(&self, session: &UdpSession, report: SendReport) {
        session.touch();
        self.stats.add_udp_out(report.sent_bytes);
        self.stats.record_udp_drops(report.dropped_datagrams);
        if let Some(error) = report.last_error {
            warn!(source = %session.source(), ?error, "failed to send UDP reply to client");
        }
    }

    /// Returns what did not fit into the upstream socket buffer.
    pub fn forward_client_trains(
        &self,
        session: &UdpSession,
        trains: &[Train<'_>],
    ) -> Option<PendingTrains> {
        let (report, pending) = send_now(session.upstream(), None, trains);
        self.record_forwarded(session, report);
        pending
    }

    pub async fn forward_pending(&self, session: &UdpSession, pending: PendingTrains) {
        match pending.send(session.upstream()).await {
            Ok(report) => self.record_forwarded(session, report),
            Err(error) => self.warn_forward_failure(session, &error),
        }
    }

    /// A failed send must not end the session. Clients such as hysteria keep
    /// one long-lived QUIC connection, and a transient ICMP error would force
    /// them to reconnect. The idle timeout reclaims sessions that really died.
    fn record_forwarded(&self, session: &UdpSession, report: SendReport) {
        session.touch();
        self.stats.add_udp_in(report.sent_bytes);
        self.stats.record_udp_drops(report.dropped_datagrams);
        if let Some(error) = report.last_error {
            self.warn_forward_failure(session, &error);
        }
    }

    fn warn_forward_failure(&self, session: &UdpSession, error: &io::Error) {
        warn!(
            source = %session.source(),
            target = %self.target.display(),
            ?error,
            "failed to forward UDP datagram to target"
        );
    }
}
