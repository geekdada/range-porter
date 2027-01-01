# range-porter

`range-porter` is a single-binary Rust forwarder for operators who need one process to listen on a port set like `80,443,20000-50000` and forward both TCP and UDP traffic to a single target address.

It is built for server-side deployment, with a deliberately small feature set:

- shared TCP + UDP listen ports
- one target address per process
- lightweight in-memory minute buckets
- read-only JSON stats over HTTP

It does **not** do encryption, authentication, persistent storage, hot reload, or multi-target routing.

## Why it exists

This project is meant to be a pragmatic userspace forwarder. It is useful when you want:

- a generic port-range forwarder, not a Hysteria-specific wrapper
- simple traffic and connection visibility
- a single Rust binary you can audit and run under `systemd`

It is **not** a replacement for kernel NAT or `iptables`/`nftables` performance. Packets are still processed in userspace.

## Install

Linux and macOS, latest release:

```bash
curl -fsSL https://308.li/range-porter | bash
```

Pin a version, or pick the glibc build on Linux:

```bash
curl -fsSL https://308.li/range-porter \
  | bash -s -- --version v0.1.0 --variant gnu
```

Uninstall:

```bash
curl -fsSL https://308.li/range-porter \
  | bash -s -- uninstall
```

The script downloads the matching `.tar.gz` from [GitHub Releases](https://github.com/geekdada/range-porter/releases),
verifies it against `SHA256SUMS`, and installs into `/usr/local/bin` by default
(override with `--install-dir`). Supported targets: `x86_64`/`aarch64` for Linux
(musl or gnu) and macOS.

## Usage

```bash
cargo run -- \
  --listen-host 0.0.0.0 \
  --listen-ports 20000-50000 \
  --target 127.0.0.1:443 \
  --udp-idle-timeout 60s \
  --stats-bind 127.0.0.1:9090
```

Flags:

- `--listen-host`: host/IP to bind on
- `--listen-ports`: comma-separated ports and ranges
- `--target`: shared TCP/UDP target address
- `--tcp-idle-timeout`: close TCP connections that move no data in either direction for this long, default `0s` (disabled)
- `--udp-idle-timeout`: inactivity timeout for UDP session entries, default `120s`
- `--stats-bind`: bind address for the JSON stats endpoint; omit to disable (default)
- `--stats-window`: number of minute buckets to keep in memory
- `--summary-interval`: periodic log summary interval; use `0s` to disable
- `--max-tcp-connections`: concurrent TCP connections across all ports, default `65536`; new connections wait once reached
- `--max-udp-sessions`: concurrent UDP sessions across all ports, default `16384`; datagrams from new sources are dropped and counted in `udp_dropped` once reached

## Forwarding hysteria and anytls

hysteria (QUIC over UDP):

- On Linux, runs of QUIC packets are received and sent as one unit (`UDP_GRO` and `UDP_SEGMENT`). Kernels or routes without support fall back to single packets.
- UDP sockets ask for 4 MiB buffers. A process with `CAP_NET_ADMIN`, such as a systemd service running as root, gets them directly. Otherwise raise `net.core.rmem_max` and `net.core.wmem_max`.
- Each port hop opens a new UDP session, and the old one stays until `--udp-idle-timeout`. With the default 30s hop interval and 120s timeout, one client holds about 5 sessions. hysteria gives up on a silent connection after 30s by default, so `--udp-idle-timeout 60s` is safe and halves that.

anytls (TLS over TCP):

- Clients keep a pool of idle connections (5 by default). Idle connections hold no copy buffer in the forwarder.
- If you set `--tcp-idle-timeout`, use several minutes, so that pooled connections are not closed too early.
- The forwarder terminates TCP, so its own congestion control governs the path to the client. On long or lossy paths, consider `sysctl net.ipv4.tcp_congestion_control=bbr`.

## Stats endpoint

`range-porter` can expose a read-only HTTP endpoint on `GET /stats`. It is
disabled by default; pass `--stats-bind HOST:PORT` to enable it.

Example:

```bash
curl http://127.0.0.1:9090/stats
```

The response includes:

- aggregate TCP/UDP totals
- per-port current counters
- recent minute buckets for throughput and connection peaks

## Benchmarks

The repository includes Criterion microbenchmarks for deterministic hot paths such as
port-set parsing and stats aggregation.

Run the current benchmark suite with:

```bash
cargo bench --bench core
```

## Caveats

- UDP forwarding is session-based. Idle sessions are evicted after `--udp-idle-timeout`.
- TCP keepalive runs on both sides of every forwarded connection: probes start after 60s of silence and repeat every 10s. After 6 unanswered probes the connection is closed, so a client that disappears without closing is released after about 2 minutes. Keepalive does not affect a peer that is alive but silent. Use `--tcp-idle-timeout` to close those, and keep it above the quiet periods of long-lived protocols such as SSH or WebSocket.
- The UDP target sees the forwarder's upstream socket as the packet source, not the original client address.
- Large port ranges create one TCP listener and one UDP socket per port.
- Each listen port uses two file descriptors, each TCP connection two, and each UDP session one. The soft limit is raised to the hard limit at startup (at most 10240 on macOS). The systemd unit written by `range-porter-manager` sets `LimitNOFILE=524288`.
- This tool competes with other userspace forwarders on ergonomics and observability, not with kernel data-plane throughput.
