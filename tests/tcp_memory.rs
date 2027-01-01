mod common;

use common::{available_dual_port, localhost, start_app};
use range_porter::runtime::RunningApp;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Duration, sleep, timeout};

// The counter is process-wide, so this file must hold a single test.
struct CountingAllocator;

static LIVE_BYTES: AtomicIsize = AtomicIsize::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE_BYTES.fetch_add(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

async fn run_connections(app: &RunningApp, listen_port: u16, count: usize) {
    for _ in 0..count {
        let mut client = TcpStream::connect(localhost(listen_port))
            .await
            .expect("connect to forwarder");
        let mut received = Vec::new();
        client
            .read_to_end(&mut received)
            .await
            .expect("read until target closes");
    }

    while app.snapshot().totals.tcp_active > 0 {
        sleep(Duration::from_millis(10)).await;
    }
    sleep(Duration::from_millis(100)).await;
}

#[tokio::test]
async fn finished_tcp_connections_release_their_memory() {
    const WARMUP: usize = 100;
    const CONNECTIONS: usize = 1000;
    const MAX_BYTES_PER_CONNECTION: isize = 200;

    let target = TcpListener::bind(localhost(0)).await.expect("bind target");
    let target_addr = target.local_addr().expect("read target addr");
    let target_task = tokio::spawn(async move { while target.accept().await.is_ok() {} });

    let listen_port = available_dual_port();
    let app = start_app(listen_port, target_addr).await;

    timeout(Duration::from_secs(30), async {
        run_connections(&app, listen_port, WARMUP).await;
        let before = LIVE_BYTES.load(Ordering::Relaxed);
        run_connections(&app, listen_port, CONNECTIONS).await;
        let growth = LIVE_BYTES.load(Ordering::Relaxed) - before;

        let per_connection = growth / CONNECTIONS as isize;
        assert!(
            per_connection < MAX_BYTES_PER_CONNECTION,
            "each finished connection retained {per_connection} bytes"
        );
    })
    .await
    .expect("connections timed out");

    target_task.abort();
    app.shutdown().await.expect("shutdown range-porter");
}
