//! Reading packet headers off the pods' veths.
//!
//! One AF_PACKET socket sees every interface of the node; a filter in the
//! kernel drops what the watcher doesn't use before it is copied. What passes
//! (headers only) lands in a ring shared with this process, which wakes up a
//! few times a second instead of once per packet.

use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::conntrack::{Proto, Tuple};
use crate::netlink::index_of;

/// Bytes kept of each packet: the largest IPv4 header and TCP's fixed part
const SNAPLEN: u32 = 96;
const BLOCK_SIZE: usize = 256 * 1024;
const BLOCKS: usize = 16;
/// A block is handed over when full or after this long
const BLOCK_TIMEOUT_MS: u32 = 100;

pub const FIN: u8 = 0x01;
pub const SYN: u8 = 0x02;
pub const RST: u8 = 0x04;
pub const ACK: u8 = 0x10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet {
    /// Unix nanoseconds
    pub time: u64,
    pub tuple: Tuple,
    /// TCP flags; 0 for UDP
    pub flags: u8,
    /// Carries data, not just an acknowledgement
    pub payload: bool,
    /// Size on the wire, headers included
    pub bytes: u16,
    /// On its way into a pod, after Service translation. Otherwise it just
    /// left one, before it.
    pub to_pod: bool,
}

pub struct Tap {
    fd: OwnedFd,
    ring: *mut u8,
    block: usize,
}

fn check(result: libc::c_int) -> io::Result<()> {
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

fn set_option<T>(fd: &OwnedFd, level: i32, name: i32, value: &T) -> io::Result<()> {
    // SAFETY: the pointer and length describe `value`
    check(unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            level,
            name,
            (value as *const T).cast(),
            std::mem::size_of::<T>() as libc::socklen_t,
        )
    })
}

impl Tap {
    pub fn open() -> io::Result<Self> {
        // Only a socket for every protocol sees outgoing packets; the filter
        // picks IPv4
        let protocol = (libc::ETH_P_ALL as u16).to_be();
        // Protocol 0 receives nothing until bind, so no packet slips in
        // before the filter
        // SAFETY: plain socket call; the result is checked before it is owned
        let fd = unsafe { libc::socket(libc::AF_PACKET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a fresh descriptor nothing else owns
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };

        let mut program = filter(index_of("lo")?, index_of("eth0")?);
        let program = libc::sock_fprog {
            len: program.len() as u16,
            filter: program.as_mut_ptr(),
        };
        set_option(&fd, libc::SOL_SOCKET, libc::SO_ATTACH_FILTER, &program)?;
        let version = libc::tpacket_versions::TPACKET_V3 as libc::c_int;
        set_option(&fd, libc::SOL_PACKET, libc::PACKET_VERSION, &version)?;
        let ring = libc::tpacket_req3 {
            tp_block_size: BLOCK_SIZE as u32,
            tp_block_nr: BLOCKS as u32,
            tp_frame_size: 2048,
            tp_frame_nr: (BLOCK_SIZE / 2048 * BLOCKS) as u32,
            tp_retire_blk_tov: BLOCK_TIMEOUT_MS,
            tp_sizeof_priv: 0,
            tp_feature_req_word: 0,
        };
        set_option(&fd, libc::SOL_PACKET, libc::PACKET_RX_RING, &ring)?;
        // SAFETY: maps the ring just set up on this socket, at its exact size
        let ring = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                BLOCK_SIZE * BLOCKS,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ring == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: sockaddr_ll is plain data, valid when zeroed
        let mut addr: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
        addr.sll_family = libc::AF_PACKET as u16;
        addr.sll_protocol = protocol;
        // SAFETY: the pointer and length describe `addr`
        check(unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&addr as *const libc::sockaddr_ll).cast(),
                std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
            )
        })?;
        Ok(Self {
            fd,
            ring: ring.cast(),
            block: 0,
        })
    }

    /// Wait up to `timeout_ms` for packets and hand over those that arrived
    pub fn read(&mut self, timeout_ms: i32, mut each: impl FnMut(Packet)) -> io::Result<()> {
        let mut poll = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if !self.ready() {
            // SAFETY: one valid pollfd
            if unsafe { libc::poll(&mut poll, 1, timeout_ms) } < 0 {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
        // At most one lap, so a flood can't keep the caller from its tick
        for _ in 0..BLOCKS {
            if !self.ready() {
                break;
            }
            // SAFETY: the kernel handed this block over (`ready`) and doesn't
            // touch it until the status is set back
            let block = unsafe {
                std::slice::from_raw_parts(self.ring.add(self.block * BLOCK_SIZE), BLOCK_SIZE)
            };
            walk_block(block, &mut each);
            self.status()
                .store(libc::TP_STATUS_KERNEL, Ordering::Release);
            self.block = (self.block + 1) % BLOCKS;
        }
        Ok(())
    }

    /// The current block's owner. `tpacket_block_desc`: version, offset to
    /// private data, then the header starting with the status.
    fn status(&self) -> &AtomicU32 {
        // SAFETY: inside the ring, aligned, and shared with the kernel through
        // atomic access only
        unsafe {
            &*self
                .ring
                .add(self.block * BLOCK_SIZE + 8)
                .cast::<AtomicU32>()
        }
    }

    fn ready(&self) -> bool {
        self.status().load(Ordering::Acquire) & libc::TP_STATUS_USER != 0
    }

    /// Packets the kernel dropped since the last call because the ring was full
    pub fn lost(&self) -> u32 {
        // tpacket_stats_v3: packets, drops, queue freezes
        let mut stats = [0u32; 3];
        let mut len = std::mem::size_of_val(&stats) as libc::socklen_t;
        // SAFETY: the pointers describe `stats` and its length
        let result = unsafe {
            libc::getsockopt(
                self.fd.as_raw_fd(),
                libc::SOL_PACKET,
                libc::PACKET_STATISTICS,
                stats.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if result == 0 {
            stats[1]
        } else {
            0
        }
    }
}

fn u32_at(data: &[u8], at: usize) -> Option<usize> {
    let bytes = data.get(at..at + 4)?;
    Some(u32::from_ne_bytes(bytes.try_into().ok()?) as usize)
}

/// Go through one block of `tpacket3_hdr` records, each followed by a
/// `sockaddr_ll` and the packet.
fn walk_block(block: &[u8], each: &mut impl FnMut(Packet)) {
    let (Some(count), Some(mut at)) = (u32_at(block, 12), u32_at(block, 16)) else {
        return;
    };
    for _ in 0..count {
        let Some(record) = block.get(at..) else {
            return;
        };
        if let Some(packet) = read_record(record) {
            each(packet);
        }
        match u32_at(record, 0) {
            Some(next) if next > 0 => at += next,
            _ => return,
        }
    }
}

fn read_record(record: &[u8]) -> Option<Packet> {
    let (sec, nsec) = (u32_at(record, 4)?, u32_at(record, 8)?);
    let captured = u32_at(record, 12)?;
    let net = u16::from_ne_bytes(record.get(26..28)?.try_into().ok()?) as usize;
    let link = std::mem::size_of::<libc::tpacket3_hdr>().next_multiple_of(16);
    let kind = *record.get(link + std::mem::offset_of!(libc::sockaddr_ll, sll_pkttype))?;
    let (tuple, flags, payload, bytes) = parse_ip(record.get(net..net + captured)?)?;
    Some(Packet {
        time: sec as u64 * 1_000_000_000 + nsec as u64,
        tuple,
        flags,
        payload,
        bytes,
        to_pod: kind == libc::PACKET_OUTGOING,
    })
}

/// Addresses, TCP flags, whether there is data, and the packet's size
fn parse_ip(ip: &[u8]) -> Option<(Tuple, u8, bool, u16)> {
    let header = usize::from(ip.first()? & 0x0f) * 4;
    let total = u16::from_be_bytes([*ip.get(2)?, *ip.get(3)?]);
    let proto = Proto::from_number(*ip.get(9)?)?;
    let addr = |at: usize| {
        Some(Ipv4Addr::from(
            <[u8; 4]>::try_from(ip.get(at..at + 4)?).ok()?,
        ))
    };
    let l4 = ip.get(header..)?;
    let port = |at: usize| Some(u16::from_be_bytes([*l4.get(at)?, *l4.get(at + 1)?]));
    let tuple = Tuple {
        proto,
        src: (addr(12)?, port(0)?),
        dst: (addr(16)?, port(2)?),
    };
    Some(match proto {
        Proto::Udp => (tuple, 0, true, total),
        Proto::Tcp => {
            let tcp = usize::from(l4.get(12)? >> 4) * 4;
            {
                let data = usize::from(total) > header + tcp;
                (tuple, *l4.get(13)?, data, total)
            }
        }
    })
}

/// Pass IPv4's unfragmented UDP, and its TCP that opens, closes or carries
/// data, on any interface but the two that aren't pods'. Bare acknowledgements, about half
/// of all TCP packets, never leave the kernel.
fn filter(lo: u32, eth0: u32) -> Vec<libc::sock_filter> {
    use libc::{
        BPF_ABS, BPF_ADD, BPF_ALU, BPF_AND, BPF_B, BPF_H, BPF_IND, BPF_JEQ, BPF_JGT, BPF_JMP,
        BPF_JSET, BPF_K, BPF_LD, BPF_LDX, BPF_MISC, BPF_MSH, BPF_RET, BPF_RSH, BPF_TAX, BPF_W,
        BPF_X,
    };
    const PASS: usize = 20;
    const DROP: usize = 21;
    let interface = (libc::SKF_AD_OFF + libc::SKF_AD_IFINDEX) as u32;
    let protocol = (libc::SKF_AD_OFF + libc::SKF_AD_PROTOCOL) as u32;
    let op = |code: u32, k: u32| (code, k, None);
    // Jump targets are written as positions and turned into offsets below
    let jump = |code: u32, k: u32, yes: usize, no: usize| (code, k, Some((yes, no)));
    let program = [
        op(BPF_LD | BPF_W | BPF_ABS, protocol),
        jump(BPF_JMP | BPF_JEQ | BPF_K, libc::ETH_P_IP as u32, 2, DROP),
        op(BPF_LD | BPF_W | BPF_ABS, interface),
        jump(BPF_JMP | BPF_JEQ | BPF_K, lo, DROP, 4),
        jump(BPF_JMP | BPF_JEQ | BPF_K, eth0, DROP, 5),
        // A later fragment has no ports
        op(BPF_LD | BPF_H | BPF_ABS, 6),
        jump(BPF_JMP | BPF_JSET | BPF_K, 0x1fff, DROP, 7),
        op(BPF_LD | BPF_B | BPF_ABS, 9),
        jump(BPF_JMP | BPF_JEQ | BPF_K, libc::IPPROTO_UDP as u32, PASS, 9),
        jump(
            BPF_JMP | BPF_JEQ | BPF_K,
            libc::IPPROTO_TCP as u32,
            10,
            DROP,
        ),
        // X = IP header length
        op(BPF_LDX | BPF_B | BPF_MSH, 0),
        op(BPF_LD | BPF_B | BPF_IND, 13),
        jump(
            BPF_JMP | BPF_JSET | BPF_K,
            u32::from(FIN | SYN | RST),
            PASS,
            13,
        ),
        // X = both headers; data follows if the packet is longer
        op(BPF_LD | BPF_B | BPF_IND, 12),
        op(BPF_ALU | BPF_AND | BPF_K, 0xf0),
        op(BPF_ALU | BPF_RSH | BPF_K, 2),
        op(BPF_ALU | BPF_ADD | BPF_X, 0),
        op(BPF_MISC | BPF_TAX, 0),
        op(BPF_LD | BPF_H | BPF_ABS, 2),
        jump(BPF_JMP | BPF_JGT | BPF_X, 0, PASS, DROP),
        op(BPF_RET | BPF_K, SNAPLEN),
        op(BPF_RET | BPF_K, 0),
    ];
    program
        .iter()
        .enumerate()
        .map(|(at, (code, k, targets))| {
            let (jt, jf) = targets.map_or((0, 0), |(yes, no)| {
                ((yes - at - 1) as u8, (no - at - 1) as u8)
            });
            libc::sock_filter {
                code: *code as u16,
                jt,
                jf,
                k: *k,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An IPv4 packet with `data` bytes after its TCP or UDP header
    fn ip_packet(proto: u8, flags: u8, data: usize) -> Vec<u8> {
        let l4 = if proto == 6 { 32 } else { 8 };
        let mut p = vec![0u8; 20 + l4];
        p[0] = 0x45;
        p[2..4].copy_from_slice(&((20 + l4 + data) as u16).to_be_bytes());
        p[9] = proto;
        p[12..16].copy_from_slice(&[10, 42, 0, 5]);
        p[16..20].copy_from_slice(&[10, 42, 0, 7]);
        p[20..22].copy_from_slice(&40000u16.to_be_bytes());
        p[22..24].copy_from_slice(&80u16.to_be_bytes());
        if proto == 6 {
            p[32] = 8 << 4;
            p[33] = flags;
        }
        p
    }

    #[test]
    fn tells_data_from_bare_acknowledgements() {
        let (tuple, flags, payload, bytes) = parse_ip(&ip_packet(6, SYN, 0)).unwrap();
        assert_eq!(tuple.src, (Ipv4Addr::new(10, 42, 0, 5), 40000));
        assert_eq!(tuple.dst, (Ipv4Addr::new(10, 42, 0, 7), 80));
        assert_eq!((flags, payload, bytes), (SYN, false, 52));
        assert!(parse_ip(&ip_packet(6, ACK, 5)).unwrap().2);
        assert!(!parse_ip(&ip_packet(6, ACK, 0)).unwrap().2);
        assert!(parse_ip(&ip_packet(17, 0, 5)).unwrap().2);
        assert!(parse_ip(&ip_packet(1, 0, 5)).is_none());
        assert!(parse_ip(&[0x45, 0]).is_none());
    }

    /// Run the filter the way the kernel does, for the instructions it uses
    fn passes(program: &[libc::sock_filter], interface: u32, packet: &[u8]) -> bool {
        let protocol = if packet[0] >> 4 == 4 { 0x0800 } else { 0x86dd };
        let (mut a, mut x, mut pc) = (0u32, 0u32, 0usize);
        let byte = |at: usize| u32::from(packet[at]);
        let half = |at: usize| byte(at) << 8 | byte(at + 1);
        loop {
            let i = program[pc];
            pc += 1;
            let k = i.k;
            let mut branch = |yes: bool| pc += usize::from(if yes { i.jt } else { i.jf });
            match i.code {
                0x20 if k == (libc::SKF_AD_OFF + libc::SKF_AD_IFINDEX) as u32 => a = interface,
                0x20 => a = protocol,
                0x28 => a = half(k as usize),
                0x30 => a = byte(k as usize),
                0x50 => a = byte((x + k) as usize),
                0xb1 => x = (byte(k as usize) & 0xf) * 4,
                0x54 => a &= k,
                0x74 => a >>= k,
                0x0c => a += x,
                0x07 => x = a,
                0x15 => branch(a == k),
                0x45 => branch(a & k != 0),
                0x2d => branch(a > x),
                0x06 => return k > 0,
                other => panic!("instruction {:#x}", other),
            }
        }
    }

    #[test]
    fn the_filter_keeps_what_the_watcher_uses() {
        let f = filter(1, 2);
        assert!(passes(&f, 7, &ip_packet(6, SYN, 0)));
        assert!(passes(&f, 7, &ip_packet(6, SYN | ACK, 0)));
        assert!(passes(&f, 7, &ip_packet(6, FIN | ACK, 0)));
        assert!(passes(&f, 7, &ip_packet(6, ACK, 1)));
        assert!(passes(&f, 7, &ip_packet(17, 0, 30)));
        assert!(!passes(&f, 7, &ip_packet(6, ACK, 0)));
        assert!(!passes(&f, 7, &ip_packet(1, 0, 30)));
        let mut v6 = ip_packet(6, SYN, 0);
        v6[0] = 0x65;
        assert!(!passes(&f, 7, &v6));
        assert!(!passes(&f, 1, &ip_packet(6, SYN, 0)));
        assert!(!passes(&f, 2, &ip_packet(6, SYN, 0)));
        let mut fragment = ip_packet(17, 0, 30);
        fragment[7] = 100;
        assert!(!passes(&f, 7, &fragment));
    }

    #[test]
    fn reads_the_layout_the_kernel_writes() {
        assert_eq!(std::mem::size_of::<libc::tpacket3_hdr>(), 48);
        assert_eq!(std::mem::offset_of!(libc::tpacket3_hdr, tp_sec), 4);
        assert_eq!(std::mem::offset_of!(libc::tpacket3_hdr, tp_snaplen), 12);
        assert_eq!(std::mem::offset_of!(libc::tpacket3_hdr, tp_net), 26);
    }
}
