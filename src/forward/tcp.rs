use crate::socket::configure_tcp_stream;
use crate::stats::port::PortStats;
use crate::target::TargetAddr;
use crate::util::ActivityClock;
use std::cell::RefCell;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::net::tcp::{ReadHalf, WriteHalf};
use tokio::task::coop::consume_budget;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

const COPY_BUFFER_BYTES: usize = 64 * 1024;

thread_local! {
    // Shared by all connections served on this thread. Protocols with a
    // session pool, such as anytls, keep many idle connections open, and those
    // should not hold any buffer.
    static COPY_BUFFER: RefCell<Box<[u8]>> =
        RefCell::new(vec![0; COPY_BUFFER_BYTES].into_boxed_slice());
}

pub async fn proxy(
    downstream: TcpStream,
    peer: SocketAddr,
    target: Arc<TargetAddr>,
    idle_timeout: Duration,
    stats: Arc<PortStats>,
    shutdown: CancellationToken,
) {
    let target_addr = target.current();
    if let Err(error) = configure_tcp_stream(&downstream) {
        warn!(%peer, ?error, "failed to set tcp options on downstream socket");
    }

    let activity = ActivityClock::new();
    tokio::select! {
        _ = shutdown.cancelled() => {}
        _ = wait_until_idle(&activity, idle_timeout), if !idle_timeout.is_zero() => {
            debug!(%peer, target = %target_addr, "tcp connection idle; closing");
        }
        result = forward(downstream, target_addr, &stats, &activity) => {
            if let Err(error) = result {
                warn!(%peer, target = %target_addr, ?error, "tcp forwarding task ended with an error");
            }
        }
    }

    stats.record_tcp_close();
}

async fn forward(
    mut downstream: TcpStream,
    target_addr: SocketAddr,
    stats: &PortStats,
    activity: &ActivityClock,
) -> io::Result<()> {
    let mut upstream = TcpStream::connect(target_addr).await?;
    if let Err(error) = configure_tcp_stream(&upstream) {
        warn!(target = %target_addr, ?error, "failed to set tcp options on upstream socket");
    }

    let (client_reader, client_writer) = downstream.split();
    let (target_reader, target_writer) = upstream.split();
    // Both directions touch the same clock, so a one-way transfer stays active.
    tokio::try_join!(
        copy(client_reader, target_writer, |bytes| {
            activity.touch();
            stats.add_tcp_bytes(bytes, 0);
        }),
        copy(target_reader, client_writer, |bytes| {
            activity.touch();
            stats.add_tcp_bytes(0, bytes);
        }),
    )?;
    Ok(())
}

/// Copies until EOF and then closes the write half. Memory is allocated only
/// while `writer` cannot keep up.
async fn copy(
    reader: ReadHalf<'_>,
    mut writer: WriteHalf<'_>,
    on_write: impl Fn(u64),
) -> io::Result<()> {
    loop {
        // `readable` never yields while data keeps arriving.
        consume_budget().await;
        reader.readable().await?;
        match copy_ready(&reader, &writer, &on_write) {
            Ok(Progress::Eof) => return writer.shutdown().await,
            Ok(Progress::Copied) => {}
            Ok(Progress::Blocked(rest)) => {
                let mut rest = &rest[..];
                while !rest.is_empty() {
                    let written = writer.write(rest).await?;
                    on_write(written as u64);
                    rest = &rest[written..];
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
    }
}

enum Progress {
    Eof,
    Copied,
    /// Bytes that were read but not accepted by the writer.
    Blocked(Vec<u8>),
}

fn copy_ready(
    reader: &ReadHalf<'_>,
    writer: &WriteHalf<'_>,
    on_write: impl Fn(u64),
) -> io::Result<Progress> {
    COPY_BUFFER.with_borrow_mut(|buffer| {
        let length = reader.try_read(buffer)?;
        if length == 0 {
            return Ok(Progress::Eof);
        }
        let written = match writer.try_write(&buffer[..length]) {
            Ok(written) => written,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => 0,
            Err(error) => return Err(error),
        };
        on_write(written as u64);
        if written == length {
            return Ok(Progress::Copied);
        }
        Ok(Progress::Blocked(buffer[written..length].to_vec()))
    })
}

async fn wait_until_idle(activity: &ActivityClock, timeout: Duration) {
    loop {
        let remaining = timeout.saturating_sub(activity.idle_for());
        if remaining.is_zero() {
            return;
        }
        tokio::time::sleep(remaining).await;
    }
}
