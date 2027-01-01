// Each test binary compiles this module and uses only a part of it.
#![allow(dead_code)]

use range_porter::RuntimeConfig;
use range_porter::runtime::{self, RunningApp};
use range_porter::target::TargetAddr;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

pub fn localhost(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

pub fn available_dual_port() -> u16 {
    loop {
        let tcp = std::net::TcpListener::bind(localhost(0)).expect("bind ephemeral TCP port");
        let port = tcp.local_addr().expect("read TCP local addr").port();

        match std::net::UdpSocket::bind(localhost(port)) {
            Ok(udp) => {
                drop(udp);
                drop(tcp);
                return port;
            }
            Err(_) => continue,
        }
    }
}

pub async fn start_app(listen_port: u16, target: SocketAddr) -> RunningApp {
    start_app_with(vec![listen_port], target, |_| {}).await
}

pub async fn start_app_with(
    listen_ports: Vec<u16>,
    target: SocketAddr,
    adjust: impl FnOnce(&mut RuntimeConfig),
) -> RunningApp {
    let target_addr = TargetAddr::bind(&target.to_string(), None)
        .await
        .expect("bind target address");

    let mut config = RuntimeConfig::new(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        listen_ports,
        Arc::new(target_addr),
        Duration::ZERO,
        Duration::from_secs(2),
        Some(localhost(0)),
        60,
        Duration::from_secs(0),
        1024,
        1024,
    )
    .expect("build runtime config");
    adjust(&mut config);

    runtime::start(config).await.expect("start range-porter")
}

pub async fn spawn_echo_target() -> SocketAddr {
    let listener = TcpListener::bind(localhost(0))
        .await
        .expect("bind echo target");
    let address = listener.local_addr().expect("read echo target addr");
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut reader, mut writer) = stream.split();
                let _ = tokio::io::copy(&mut reader, &mut writer).await;
            });
        }
    });
    address
}

pub async fn echo_once(listen_port: u16) -> io::Result<()> {
    let exchange = async {
        let mut client = TcpStream::connect(localhost(listen_port)).await?;
        client.write_all(b"ping").await?;
        let mut reply = [0_u8; 4];
        client.read_exact(&mut reply).await?;
        assert_eq!(&reply, b"ping");
        Ok(())
    };
    timeout(Duration::from_secs(2), exchange).await?
}
