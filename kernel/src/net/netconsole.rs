//! Optional UDP export of the existing kernel log ring. No logging fast-path
//! hooks, allocations or timers are needed when the boot option is absent.
use alloc::{vec, vec::Vec};
use smoltcp::iface::{SocketHandle, SocketSet};
use smoltcp::socket::udp;
use smoltcp::wire::{IpEndpoint, Ipv4Address};

/// Poll the existing ring at 50 Hz even when the NIC is otherwise idle.
pub const INTERVAL_NS: u64 = 20_000_000;
const PAYLOAD: usize = 1200;
const PACKETS: usize = 64;

pub struct Netconsole {
    handle: SocketHandle,
    destination: IpEndpoint,
    cursor: u64,
}

fn destination(value: &str) -> Option<IpEndpoint> {
    let (host, port) = match value.split_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().ok()?),
        None => (value, 6666),
    };
    let address: Ipv4Address = host.parse().ok()?;
    if port == 0 || address.is_unspecified() || address.octets()[0] == 127 {
        return None;
    }
    Some(IpEndpoint::new(address.into(), port))
}

impl Netconsole {
    pub fn new(cmdline: &str, set: &mut SocketSet<'static>, source_port: u16) -> Option<Self> {
        let value = cmdline.split_ascii_whitespace().find_map(|arg| arg.strip_prefix("netconsole="))?;
        let Some(destination) = destination(value) else {
            crate::println!("netconsole: invalid IPv4 destination");
            return None;
        };
        let rx = udp::PacketBuffer::new(Vec::new(), Vec::new());
        let tx = udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; PACKETS], vec![0; PACKETS * PAYLOAD]);
        let mut sock = udp::Socket::new(rx, tx);
        sock.bind(source_port).ok()?;
        let handle = set.add(sock);
        crate::println!("netconsole: sending kernel log to {}", destination);
        Some(Self { handle, destination, cursor: 0 })
    }

    /// Queue bounded batches of complete log lines. Advance only after the
    /// socket accepts a packet, so unresolved ARP or a full TX ring cannot
    /// silently consume unread lines.
    pub fn fill(&mut self, set: &mut SocketSet<'_>) {
        let sock = set.get_mut::<udp::Socket>(self.handle);
        let mut data = [0; PAYLOAD];
        for _ in 0..PACKETS {
            if !sock.can_send() { break }
            let Some((next, len)) = crate::console::kmsg_line(self.cursor, &mut data) else { break };
            if sock.send_slice(&data[..len], self.destination).is_err() { break }
            self.cursor = next;
        }
    }

    pub fn queued(&self, set: &SocketSet<'_>) -> usize {
        set.get::<udp::Socket>(self.handle).send_queue()
    }
}
