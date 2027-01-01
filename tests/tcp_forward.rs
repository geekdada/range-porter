mod common;

use common::{
    available_dual_port, echo_once, localhost, spawn_echo_target, start_app, start_app_with,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Duration, sleep, timeout};

#[tokio::test]
async fn forwards_tcp_streams_to_the_target() {
    let target_listener = TcpListener::bind(localhost(0))
        .await
        .expect("bind target tcp listener");
    let target_addr = target_listener.local_addr().expect("read target addr");

    let echo_task = tokio::spawn(async move {
        let (mut stream, _) = target_listener.accept().await.expect("accept target TCP");
        let mut buffer = [0_u8; 256];
        let bytes_read = stream.read(&mut buffer).await.expect("read target stream");
        stream
            .write_all(&buffer[..bytes_read])
            .await
            .expect("write target stream");
    });

    let listen_port = available_dual_port();
    let app = start_app(listen_port, target_addr).await;

    let mut client = TcpStream::connect(localhost(listen_port))
        .await
        .expect("connect to forwarder");
    client
        .write_all(b"hello over tcp")
        .await
        .expect("write client payload");
    client.shutdown().await.expect("shutdown client write half");

    let mut echoed = Vec::new();
    timeout(Duration::from_secs(2), client.read_to_end(&mut echoed))
        .await
        .expect("tcp read timed out")
        .expect("read echoed payload");

    assert_eq!(echoed, b"hello over tcp");
    echo_task.await.expect("tcp echo task");

    let snapshot = app.snapshot();
    assert_eq!(snapshot.totals.tcp_accepted, 1);
    assert_eq!(snapshot.totals.tcp_closed, 1);
    assert_eq!(snapshot.totals.tcp_in_bytes, 14);
    assert_eq!(snapshot.totals.tcp_out_bytes, 14);

    app.shutdown().await.expect("shutdown range-porter");
}

#[tokio::test]
async fn shutdown_completes_with_active_tcp_connection() {
    let target_listener = TcpListener::bind(localhost(0))
        .await
        .expect("bind target tcp listener");
    let target_addr = target_listener.local_addr().expect("read target addr");
    let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();

    let target_task = tokio::spawn(async move {
        let (stream, _) = target_listener.accept().await.expect("accept target TCP");
        let _ = accepted_tx.send(());
        std::future::pending::<()>().await;
        drop(stream);
    });

    let listen_port = available_dual_port();
    let app = start_app(listen_port, target_addr).await;
    let _client = TcpStream::connect(localhost(listen_port))
        .await
        .expect("connect to forwarder");

    timeout(Duration::from_secs(2), accepted_rx)
        .await
        .expect("target accept timed out")
        .expect("target task exited before accepting");

    timeout(Duration::from_secs(2), app.shutdown())
        .await
        .expect("shutdown timed out")
        .expect("shutdown range-porter");

    target_task.abort();
    let _ = target_task.await;
}

#[tokio::test]
async fn tcp_connection_cap_blocks_excess_accepts() {
    // Spawn an upstream that accepts and parks every connection so each
    // forwarder permit stays held for the full duration of the test.
    let target_listener = TcpListener::bind(localhost(0))
        .await
        .expect("bind target tcp listener");
    let target_addr = target_listener.local_addr().expect("read target addr");

    let target_task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = target_listener.accept().await {
            tokio::spawn(async move {
                // Drain the connection until the client closes its write
                // half; that lets the forwarder's bidirectional copy
                // terminate and release the cap permit.
                let mut buf = [0u8; 1024];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            });
        }
    });

    let listen_port = available_dual_port();
    let app = start_app_with(vec![listen_port], target_addr, |config| {
        config.max_tcp_connections = 2;
    })
    .await;

    // Wait for forwarder to fully bind before connecting.
    sleep(Duration::from_millis(50)).await;

    let mut c1 = TcpStream::connect(localhost(listen_port))
        .await
        .expect("connect c1");
    let c2 = TcpStream::connect(localhost(listen_port))
        .await
        .expect("connect c2");

    // Allow the forwarder time to record both accepts.
    for _ in 0..50 {
        if app.snapshot().totals.tcp_active == 2 {
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(app.snapshot().totals.tcp_active, 2);

    // Third connection: the forwarder may accept it but must not forward it
    // until a permit frees up. Verify tcp_active stays at 2 for a meaningful
    // window.
    let _c3_task = tokio::spawn(async move {
        let _ = TcpStream::connect(localhost(listen_port)).await;
    });
    sleep(Duration::from_millis(200)).await;
    assert_eq!(
        app.snapshot().totals.tcp_active,
        2,
        "third connection should not have been forwarded while cap is full"
    );

    // Free a slot by closing c1; the third connection should be forwarded.
    c1.shutdown().await.expect("shutdown c1");
    drop(c1);
    for _ in 0..100 {
        let active = app.snapshot().totals.tcp_active;
        if active >= 2 {
            // c2 still active + c3 newly accepted ⇒ active back to 2.
            // We just need to confirm tcp_accepted advanced beyond 2.
            if app.snapshot().totals.tcp_accepted >= 3 {
                break;
            }
        }
        sleep(Duration::from_millis(20)).await;
    }
    assert!(
        app.snapshot().totals.tcp_accepted >= 3,
        "third connection should have been forwarded after cap freed; got {}",
        app.snapshot().totals.tcp_accepted
    );

    let mut c2 = c2;
    c2.shutdown().await.ok();
    drop(c2);
    timeout(Duration::from_secs(2), app.shutdown())
        .await
        .expect("shutdown timed out")
        .expect("shutdown range-porter");

    target_task.abort();
    let _ = target_task.await;
}

#[tokio::test]
async fn idle_listeners_do_not_consume_the_tcp_cap() {
    let target_addr = spawn_echo_target().await;
    let first_port = available_dual_port();
    let second_port = loop {
        let port = available_dual_port();
        if port != first_port {
            break port;
        }
    };
    let app = start_app_with(vec![first_port, second_port], target_addr, |config| {
        config.max_tcp_connections = 1;
    })
    .await;

    // Repeating a port matters. A permit parked on the other idle listener
    // would otherwise be handed back in time by strict alternation.
    for port in [first_port, first_port, second_port, second_port] {
        echo_once(port)
            .await
            .unwrap_or_else(|error| panic!("port {port} did not serve a client: {error}"));
    }

    app.shutdown().await.expect("shutdown range-porter");
}

#[tokio::test]
async fn tcp_idle_timeout_closes_quiet_connections() {
    let target_addr = spawn_echo_target().await;
    let listen_port = available_dual_port();
    let app = start_app_with(vec![listen_port], target_addr, |config| {
        config.tcp_idle_timeout = Duration::from_secs(1);
    })
    .await;

    let mut client = TcpStream::connect(localhost(listen_port))
        .await
        .expect("connect to forwarder");
    client.write_all(b"ping").await.expect("write payload");
    let mut received = Vec::new();
    timeout(Duration::from_secs(5), client.read_to_end(&mut received))
        .await
        .expect("idle connection was never closed")
        .expect("read until the forwarder closes");
    assert_eq!(received, b"ping");

    let totals = app.snapshot().totals;
    assert_eq!(totals.tcp_in_bytes, 4);
    assert_eq!(totals.tcp_out_bytes, 4);
    app.shutdown().await.expect("shutdown range-porter");
}

#[tokio::test]
async fn tcp_idle_timeout_spares_one_way_transfers() {
    const CHUNKS: usize = 10;
    let target_listener = TcpListener::bind(localhost(0))
        .await
        .expect("bind target tcp listener");
    let target_addr = target_listener.local_addr().expect("read target addr");
    tokio::spawn(async move {
        let (mut stream, _) = target_listener.accept().await.expect("accept target TCP");
        for _ in 0..CHUNKS {
            sleep(Duration::from_millis(250)).await;
            stream.write_all(b"x").await.expect("write chunk");
        }
    });

    let listen_port = available_dual_port();
    let app = start_app_with(vec![listen_port], target_addr, |config| {
        config.tcp_idle_timeout = Duration::from_secs(1);
    })
    .await;

    let mut client = TcpStream::connect(localhost(listen_port))
        .await
        .expect("connect to forwarder");
    let mut received = vec![0_u8; CHUNKS];
    timeout(Duration::from_secs(10), client.read_exact(&mut received))
        .await
        .expect("download timed out")
        .expect("an active download must not be cut");

    app.shutdown().await.expect("shutdown range-porter");
}

#[tokio::test]
async fn slow_client_receives_every_byte() {
    let payload: Vec<u8> = (0..16 * 1024 * 1024_u32)
        .map(|index| (index / 251) as u8)
        .collect();
    let target_listener = TcpListener::bind(localhost(0))
        .await
        .expect("bind target tcp listener");
    let target_addr = target_listener.local_addr().expect("read target addr");
    let sent = payload.clone();
    tokio::spawn(async move {
        let (mut stream, _) = target_listener.accept().await.expect("accept target TCP");
        stream.write_all(&sent).await.expect("write payload");
    });

    let listen_port = available_dual_port();
    let app = start_app(listen_port, target_addr).await;
    let mut client = TcpStream::connect(localhost(listen_port))
        .await
        .expect("connect to forwarder");

    // Lets every socket buffer fill up, so the forwarder cannot write on.
    sleep(Duration::from_millis(500)).await;
    let mut received = Vec::new();
    timeout(Duration::from_secs(10), client.read_to_end(&mut received))
        .await
        .expect("download timed out")
        .expect("read payload");

    assert!(received == payload, "payload was corrupted or truncated");
    app.shutdown().await.expect("shutdown range-porter");
}
