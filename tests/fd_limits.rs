#![cfg(unix)]

mod common;

use common::{available_dual_port, echo_once, localhost, spawn_echo_target};
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpStream;
use tokio::time::{Duration, Instant, sleep};

const FD_LIMIT: usize = 64;

// A child briefly inherits every open socket between fork and exec. It must not
// inherit one that probes for a free port, or that port stays taken.
static PORT_PROBE: Mutex<()> = Mutex::new(());

struct Forwarder {
    child: Child,
    listen_port: u16,
    accept_failures: Arc<AtomicUsize>,
}

impl Forwarder {
    /// `ulimit_flags` selects which limits are lowered: `-S` for the soft
    /// limit alone, or nothing for both.
    fn spawn(target: SocketAddr, ulimit_flags: &str) -> Self {
        let probe_guard = PORT_PROBE.lock().unwrap_or_else(|error| error.into_inner());
        let listen_port = available_dual_port();
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(format!(
                "ulimit {ulimit_flags} -n {FD_LIMIT} && exec \"$0\" \"$@\""
            ))
            .arg(env!("CARGO_BIN_EXE_range-porter"))
            .args(["--listen-host", "127.0.0.1", "--udp-idle-timeout", "3s"])
            .args(["--listen-ports", &listen_port.to_string()])
            .args(["--target", &target.to_string()])
            .env("RUST_LOG", "warn")
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn range-porter with a low fd limit");
        drop(probe_guard);

        let accept_failures = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accept_failures);
        let stdout = BufReader::new(child.stdout.take().expect("capture stdout"));
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if line.contains("tcp accept failed") {
                    counter.fetch_add(1, Ordering::Relaxed);
                }
            }
        });

        Self {
            child,
            listen_port,
            accept_failures,
        }
    }
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn wait_until_serving(listen_port: u16, limit: Duration) {
    let deadline = Instant::now() + limit;
    while let Err(error) = echo_once(listen_port).await {
        assert!(Instant::now() < deadline, "not serving clients: {error}");
        sleep(Duration::from_millis(50)).await;
    }
}

fn open_udp_sessions(listen_port: u16, count: usize) {
    for _ in 0..count {
        let socket = std::net::UdpSocket::bind(localhost(0)).expect("bind udp client");
        socket
            .send_to(b"x", localhost(listen_port))
            .expect("send udp datagram");
    }
}

#[tokio::test]
async fn raises_the_soft_fd_limit_at_startup() {
    let target_addr = spawn_echo_target().await;
    let forwarder = Forwarder::spawn(target_addr, "-S");
    let listen_port = forwarder.listen_port;
    wait_until_serving(listen_port, Duration::from_secs(5)).await;

    open_udp_sessions(listen_port, FD_LIMIT);
    sleep(Duration::from_millis(300)).await;

    echo_once(listen_port)
        .await
        .expect("serve a client beyond the inherited soft limit");
    assert_eq!(forwarder.accept_failures.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn accept_backs_off_and_recovers() {
    let target_addr = spawn_echo_target().await;
    let forwarder = Forwarder::spawn(target_addr, "");
    let listen_port = forwarder.listen_port;
    wait_until_serving(listen_port, Duration::from_secs(5)).await;

    // Each UDP session costs exactly one fd, so this uses up every last
    // one. TCP connections cost two and could leave a spare.
    open_udp_sessions(listen_port, FD_LIMIT);
    sleep(Duration::from_millis(300)).await;

    // Linux keeps a client queued when accept fails, while macOS appears to
    // drop it. Several clients expose a missing backoff on both.
    let mut pending_clients = Vec::new();
    for _ in 0..20 {
        let client = TcpStream::connect(localhost(listen_port))
            .await
            .expect("connect while fds are exhausted");
        pending_clients.push(client);
    }
    sleep(Duration::from_secs(1)).await;

    let failures = forwarder.accept_failures.load(Ordering::Relaxed);
    assert!(
        (1..=3).contains(&failures),
        "expected a few spaced-out accept failures, got {failures}"
    );

    // Idle eviction returns the fds.
    wait_until_serving(listen_port, Duration::from_secs(15)).await;
}
