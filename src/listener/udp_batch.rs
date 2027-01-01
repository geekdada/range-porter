//! Batched UDP I/O.
//!
//! QUIC senders emit long runs of equally sized datagrams. Linux can pass such
//! a run through the stack as one unit (`UDP_GRO` on receive, `UDP_SEGMENT` on
//! send), which costs far less than handling every datagram on its own.

use std::cell::RefCell;
use std::io;
use std::net::SocketAddr;
use tokio::net::UdpSocket;

/// Trains handled per syscall.
const BATCH_SIZE: usize = 32;

/// Holds any legal UDP payload (RFC 768) and any run merged by `UDP_GRO`.
const SLOT_SIZE: usize = 65_535;

thread_local! {
    // Shared by all sockets served on this thread. Port hopping touches
    // thousands of ports and sessions, and a buffer for each would add up.
    static RECV_BATCH: RefCell<RecvBatch> = RefCell::new(RecvBatch::new());
}

/// Gives `handle` the receive buffer of this thread. Calls must not nest.
pub fn with_recv_batch<R>(handle: impl FnOnce(&mut RecvBatch) -> R) -> R {
    RECV_BATCH.with_borrow_mut(handle)
}

/// Datagrams with one source and destination, stored back to back. All have
/// `segment_size` bytes except the last, which may be shorter.
#[derive(Debug, Clone, Copy)]
pub struct Train<'a> {
    payload: &'a [u8],
    segment_size: usize,
}

impl<'a> Train<'a> {
    pub fn datagram_count(&self) -> u64 {
        self.payload.len().div_ceil(self.segment_size) as u64
    }

    fn is_single(&self) -> bool {
        self.payload.len() <= self.segment_size
    }

    fn skip_bytes(&self, offset: usize) -> Self {
        Self {
            payload: &self.payload[offset..],
            segment_size: self.segment_size,
        }
    }

    fn first_datagram(&self) -> Self {
        let length = self.segment_size.min(self.payload.len());
        Self {
            payload: &self.payload[..length],
            segment_size: self.segment_size,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Slot {
    length: usize,
    segment_size: usize,
    source: Option<SocketAddr>,
}

pub struct RecvBatch {
    data: Box<[u8]>,
    slots: [Slot; BATCH_SIZE],
    filled: usize,
}

impl RecvBatch {
    fn new() -> Self {
        Self {
            data: vec![0; BATCH_SIZE * SLOT_SIZE].into_boxed_slice(),
            slots: [Slot::default(); BATCH_SIZE],
            filled: 0,
        }
    }

    /// Replaces the contents with whatever is queued on `socket`.
    pub fn try_recv(&mut self, socket: &UdpSocket) -> io::Result<()> {
        self.filled = 0;
        self.filled = sys::recv(socket, &mut self.data, &mut self.slots)?;
        Ok(())
    }

    /// Received trains grouped into runs from the same source, in order.
    pub fn runs(&self) -> Vec<(SocketAddr, Vec<Train<'_>>)> {
        let mut runs: Vec<(SocketAddr, Vec<Train<'_>>)> = Vec::new();
        let filled = self.slots[..self.filled].iter();
        for (slot, data) in filled.zip(self.data.chunks(SLOT_SIZE)) {
            let Some(source) = slot.source.filter(|_| slot.length > 0) else {
                continue;
            };
            let train = Train {
                payload: &data[..slot.length],
                segment_size: slot.segment_size,
            };
            match runs.last_mut() {
                Some((previous, trains)) if *previous == source => trains.push(train),
                _ => runs.push((source, vec![train])),
            }
        }
        runs
    }
}

/// Asks the kernel to merge runs of datagrams on receive. Kernels without
/// support keep delivering them one by one.
pub fn enable_receive_offload(socket: &UdpSocket) {
    sys::enable_receive_offload(socket);
}

#[derive(Debug, Default)]
pub struct SendReport {
    pub sent_bytes: u64,
    pub dropped_datagrams: u64,
    pub last_error: Option<io::Error>,
}

/// Trains copied out of the receive buffer because the socket was full.
pub struct PendingTrains {
    destination: Option<SocketAddr>,
    trains: Vec<(Vec<u8>, usize)>,
}

impl PendingTrains {
    /// Waits for room in the socket buffer until every train is sent.
    pub async fn send(self, socket: &UdpSocket) -> io::Result<SendReport> {
        let trains: Vec<_> = self
            .trains
            .iter()
            .map(|(payload, segment_size)| Train {
                payload,
                segment_size: *segment_size,
            })
            .collect();
        let mut sender = Sender::new(socket, self.destination, &trains);
        while !sender.send_until_blocked() {
            socket.writable().await?;
        }
        Ok(sender.report)
    }
}

/// Sends without waiting. `destination` is `None` for connected sockets. The
/// second value holds what did not fit into the socket buffer.
pub fn send_now(
    socket: &UdpSocket,
    destination: Option<SocketAddr>,
    trains: &[Train<'_>],
) -> (SendReport, Option<PendingTrains>) {
    let mut sender = Sender::new(socket, destination, trains);
    let pending = (!sender.send_until_blocked()).then(|| sender.copy_remaining());
    (sender.report, pending)
}

struct Sender<'a> {
    socket: &'a UdpSocket,
    destination: Option<SocketAddr>,
    trains: &'a [Train<'a>],
    /// Bytes of the first train that are already dealt with. Non-zero only
    /// while that train is being sent datagram by datagram.
    offset: usize,
    report: SendReport,
}

impl<'a> Sender<'a> {
    fn new(
        socket: &'a UdpSocket,
        destination: Option<SocketAddr>,
        trains: &'a [Train<'a>],
    ) -> Self {
        Self {
            socket,
            destination,
            trains,
            offset: 0,
            report: SendReport::default(),
        }
    }

    /// Returns `false` when the socket buffer is full.
    fn send_until_blocked(&mut self) -> bool {
        while let Some(&first) = self.trains.first() {
            let result = if self.offset == 0 {
                self.send_whole_trains(first)
            } else {
                self.send_one_datagram(first)
            };
            if result.is_err() {
                return false;
            }
        }
        true
    }

    /// `Err` means that the socket buffer is full.
    fn send_whole_trains(&mut self, first: Train<'_>) -> Result<(), ()> {
        match sys::send(self.socket, self.destination, self.trains) {
            Ok(count) => {
                let (sent, rest) = self.trains.split_at(count);
                self.report.sent_bytes += sent.iter().map(|t| t.payload.len() as u64).sum::<u64>();
                self.trains = rest;
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Err(()),
            // Segmentation offload fails for some routes, for example when a
            // datagram exceeds the MTU and has to be fragmented. One rejected
            // train must not take the rest of the batch with it either.
            Err(_) => self.send_one_datagram(first),
        }
    }

    fn send_one_datagram(&mut self, first: Train<'_>) -> Result<(), ()> {
        let datagram = first.skip_bytes(self.offset).first_datagram();
        match sys::send(self.socket, self.destination, &[datagram]) {
            Ok(_) => self.report.sent_bytes += datagram.payload.len() as u64,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Err(()),
            Err(error) => {
                self.report.dropped_datagrams += 1;
                self.report.last_error = Some(error);
            }
        }

        self.offset += datagram.payload.len();
        if self.offset == first.payload.len() {
            self.trains = &self.trains[1..];
            self.offset = 0;
        }
        Ok(())
    }

    fn copy_remaining(&self) -> PendingTrains {
        let mut offset = self.offset;
        let trains = self
            .trains
            .iter()
            .map(|train| {
                let rest = train.skip_bytes(std::mem::take(&mut offset));
                (rest.payload.to_vec(), rest.segment_size)
            })
            .collect();
        PendingTrains {
            destination: self.destination,
            trains,
        }
    }
}

#[cfg(target_os = "linux")]
mod sys {
    use super::{BATCH_SIZE, SLOT_SIZE, Slot, Train};
    use socket2::{SockAddr, SockAddrStorage};
    use std::io;
    use std::mem;
    use std::net::SocketAddr;
    use std::os::fd::AsRawFd;
    use std::ptr;
    use tokio::io::Interest;
    use tokio::net::UdpSocket;

    /// Room for one control message with an integer, aligned for `cmsghdr`.
    type ControlBuffer = [u64; 4];

    pub fn enable_receive_offload(socket: &UdpSocket) {
        let enabled: libc::c_int = 1;
        // Failure is fine. Datagrams then arrive one by one.
        unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_UDP,
                libc::UDP_GRO,
                ptr::from_ref(&enabled).cast(),
                mem::size_of_val(&enabled) as libc::socklen_t,
            );
        }
    }

    pub fn recv(
        socket: &UdpSocket,
        data: &mut [u8],
        slots: &mut [Slot; BATCH_SIZE],
    ) -> io::Result<usize> {
        let mut iovecs: [libc::iovec; BATCH_SIZE] = unsafe { mem::zeroed() };
        let mut messages: [libc::mmsghdr; BATCH_SIZE] = unsafe { mem::zeroed() };
        let mut names: [SockAddrStorage; BATCH_SIZE] =
            std::array::from_fn(|_| SockAddrStorage::zeroed());
        let mut controls: [ControlBuffer; BATCH_SIZE] = Default::default();

        for (index, buffer) in data.chunks_exact_mut(SLOT_SIZE).enumerate() {
            iovecs[index] = libc::iovec {
                iov_base: buffer.as_mut_ptr().cast(),
                iov_len: buffer.len(),
            };
            let header = &mut messages[index].msg_hdr;
            header.msg_iov = &mut iovecs[index];
            header.msg_iovlen = 1;
            header.msg_name = ptr::from_mut(&mut names[index]).cast();
            header.msg_namelen = names[index].size_of();
            header.msg_control = controls[index].as_mut_ptr().cast();
            header.msg_controllen = mem::size_of::<ControlBuffer>() as _;
        }

        let received = socket.try_io(Interest::READABLE, || {
            check(unsafe {
                libc::recvmmsg(
                    socket.as_raw_fd(),
                    messages.as_mut_ptr(),
                    BATCH_SIZE as libc::c_uint,
                    libc::MSG_DONTWAIT as _,
                    ptr::null_mut(),
                )
            })
        })?;

        for (index, name) in names.into_iter().take(received).enumerate() {
            let header = &messages[index].msg_hdr;
            let length = messages[index].msg_len as usize;
            slots[index] = Slot {
                length,
                segment_size: unsafe { gro_segment_size(header) }.unwrap_or(length),
                source: unsafe { SockAddr::new(name, header.msg_namelen) }.as_socket(),
            };
        }
        Ok(received)
    }

    /// # Safety
    /// `header` must have been filled in by a successful `recvmmsg` and its
    /// control buffer must still be alive.
    unsafe fn gro_segment_size(header: &libc::msghdr) -> Option<usize> {
        unsafe {
            let mut control = libc::CMSG_FIRSTHDR(header);
            while let Some(message) = control.as_ref() {
                if message.cmsg_level == libc::SOL_UDP && message.cmsg_type == libc::UDP_GRO {
                    let size: libc::c_int = ptr::read_unaligned(libc::CMSG_DATA(control).cast());
                    return usize::try_from(size).ok().filter(|size| *size > 0);
                }
                control = libc::CMSG_NXTHDR(header, control);
            }
        }
        None
    }

    /// Returns how many trains the kernel accepted, which is at least one.
    pub fn send(
        socket: &UdpSocket,
        destination: Option<SocketAddr>,
        trains: &[Train<'_>],
    ) -> io::Result<usize> {
        let destination = destination.map(SockAddr::from);
        let mut iovecs: [libc::iovec; BATCH_SIZE] = unsafe { mem::zeroed() };
        let mut messages: [libc::mmsghdr; BATCH_SIZE] = unsafe { mem::zeroed() };
        let mut controls: [ControlBuffer; BATCH_SIZE] = Default::default();
        let count = trains.len().min(BATCH_SIZE);

        for (index, train) in trains[..count].iter().enumerate() {
            iovecs[index] = libc::iovec {
                iov_base: train.payload.as_ptr().cast_mut().cast(),
                iov_len: train.payload.len(),
            };
            let header = &mut messages[index].msg_hdr;
            header.msg_iov = &mut iovecs[index];
            header.msg_iovlen = 1;
            if let Some(address) = &destination {
                header.msg_name = address.as_ptr().cast_mut().cast();
                header.msg_namelen = address.len();
            }
            if !train.is_single() {
                unsafe { set_gso_segment_size(header, &mut controls[index], train.segment_size) };
            }
        }

        socket.try_io(Interest::WRITABLE, || {
            check(unsafe {
                libc::sendmmsg(
                    socket.as_raw_fd(),
                    messages.as_mut_ptr(),
                    count as libc::c_uint,
                    libc::MSG_DONTWAIT as _,
                )
            })
        })
    }

    /// # Safety
    /// `control` must outlive every use of `header`.
    unsafe fn set_gso_segment_size(
        header: &mut libc::msghdr,
        control: &mut ControlBuffer,
        segment_size: usize,
    ) {
        const VALUE_SIZE: libc::c_uint = mem::size_of::<u16>() as libc::c_uint;
        header.msg_control = control.as_mut_ptr().cast();
        unsafe {
            header.msg_controllen = libc::CMSG_SPACE(VALUE_SIZE) as _;
            let message = libc::CMSG_FIRSTHDR(header);
            (*message).cmsg_level = libc::SOL_UDP;
            (*message).cmsg_type = libc::UDP_SEGMENT;
            (*message).cmsg_len = libc::CMSG_LEN(VALUE_SIZE) as _;
            ptr::write_unaligned(libc::CMSG_DATA(message).cast(), segment_size as u16);
        }
    }

    fn check(result: libc::c_int) -> io::Result<usize> {
        usize::try_from(result).map_err(|_| io::Error::last_os_error())
    }
}

/// Portable fallback that handles one datagram per call.
#[cfg(not(target_os = "linux"))]
mod sys {
    use super::{BATCH_SIZE, SLOT_SIZE, Slot, Train};
    use std::io;
    use std::net::SocketAddr;
    use tokio::net::UdpSocket;

    pub fn enable_receive_offload(_socket: &UdpSocket) {}

    pub fn recv(
        socket: &UdpSocket,
        data: &mut [u8],
        slots: &mut [Slot; BATCH_SIZE],
    ) -> io::Result<usize> {
        let (length, source) = socket.try_recv_from(&mut data[..SLOT_SIZE])?;
        slots[0] = Slot {
            length,
            segment_size: length,
            source: Some(source),
        };
        Ok(1)
    }

    pub fn send(
        socket: &UdpSocket,
        destination: Option<SocketAddr>,
        trains: &[Train<'_>],
    ) -> io::Result<usize> {
        let train = trains[0];
        if !train.is_single() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        match destination {
            Some(address) => socket.try_send_to(train.payload, address)?,
            None => socket.try_send(train.payload)?,
        };
        Ok(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::socket::bind_udp_socket;
    use std::net::Ipv4Addr;
    use std::time::Duration;

    // The default receive buffer on Linux cannot hold 200 queued datagrams.
    async fn bind() -> UdpSocket {
        bind_udp_socket((Ipv4Addr::LOCALHOST, 0).into()).expect("bind udp socket")
    }

    #[tokio::test]
    async fn train_rejected_by_the_kernel_is_sent_datagram_by_datagram() {
        // More segments than any kernel accepts in one offloaded send.
        const DATAGRAMS: usize = 200;
        let payload: Vec<u8> = (0..DATAGRAMS * 10 - 3).map(|i| (i / 10) as u8).collect();
        let (sender, receiver) = (bind().await, bind().await);
        let train = Train {
            payload: &payload,
            segment_size: 10,
        };
        sender.writable().await.expect("sender writable");

        let destination = receiver.local_addr().expect("read receiver addr");
        let (mut report, pending) = send_now(&sender, Some(destination), &[train]);
        if let Some(pending) = pending {
            let rest = pending.send(&sender).await.expect("send pending trains");
            report.sent_bytes += rest.sent_bytes;
            report.dropped_datagrams += rest.dropped_datagrams;
        }
        assert_eq!(report.sent_bytes, payload.len() as u64);
        assert_eq!(report.dropped_datagrams, 0);

        for expected in payload.chunks(10) {
            let mut buffer = [0; 64];
            let length = tokio::time::timeout(Duration::from_secs(2), receiver.recv(&mut buffer))
                .await
                .expect("datagram missing")
                .expect("receive datagram");
            assert_eq!(&buffer[..length], expected);
        }
    }

    #[tokio::test]
    async fn failed_datagram_does_not_drop_the_rest_of_the_batch() {
        let (sender, receiver) = (bind().await, bind().await);
        let oversized = vec![0; 65_535];
        let trains = [&oversized[..], b"survivor"].map(|payload| Train {
            payload,
            segment_size: payload.len(),
        });
        sender.writable().await.expect("sender writable");

        let destination = receiver.local_addr().expect("read receiver addr");
        let (report, pending) = send_now(&sender, Some(destination), &trains);
        assert!(pending.is_none());
        assert_eq!(report.dropped_datagrams, 1);
        assert!(report.last_error.is_some());

        let mut buffer = [0; 64];
        let length = tokio::time::timeout(Duration::from_secs(2), receiver.recv(&mut buffer))
            .await
            .expect("datagram missing")
            .expect("receive datagram");
        assert_eq!(&buffer[..length], b"survivor");
    }
}
