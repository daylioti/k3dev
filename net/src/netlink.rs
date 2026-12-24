//! The bit of netlink this binary needs: building requests, reading replies.

use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

const HEADER: usize = 16;
/// Flags in an attribute's type (nested, byte order) that aren't its number
const TYPE_MASK: u16 = 0x3fff;

/// A request: a netlink header, a fixed struct, then attributes.
pub struct Request {
    buf: Vec<u8>,
}

impl Request {
    /// `body` is the family's fixed struct, in host byte order
    pub fn new(kind: u16, flags: i32, body: &[u8]) -> Self {
        let mut buf = vec![0; HEADER];
        buf[4..6].copy_from_slice(&kind.to_ne_bytes());
        let flags = flags as u16 | libc::NLM_F_REQUEST as u16;
        buf[6..8].copy_from_slice(&flags.to_ne_bytes());
        buf.extend_from_slice(body);
        Self { buf }
    }

    pub fn attr(mut self, kind: u16, value: &[u8]) -> Self {
        self.push(kind, value);
        self
    }

    fn push(&mut self, kind: u16, value: &[u8]) {
        let len = (4 + value.len()) as u16;
        self.buf.extend_from_slice(&len.to_ne_bytes());
        self.buf.extend_from_slice(&kind.to_ne_bytes());
        self.buf.extend_from_slice(value);
        self.pad();
    }

    fn pad(&mut self) {
        self.buf.resize(self.buf.len().next_multiple_of(4), 0);
    }

    /// An attribute whose value is `fixed` followed by more attributes
    pub fn nest(mut self, kind: u16, fixed: &[u8], inner: impl FnOnce(Request) -> Request) -> Self {
        let start = self.buf.len();
        self.push(kind, fixed);
        let mut nested = inner(self);
        let len = (nested.buf.len() - start) as u16;
        nested.buf[start..start + 2].copy_from_slice(&len.to_ne_bytes());
        nested
    }

    fn finish(mut self) -> Vec<u8> {
        let len = self.buf.len() as u32;
        self.buf[..4].copy_from_slice(&len.to_ne_bytes());
        self.buf
    }
}

pub struct Socket {
    fd: OwnedFd,
}

impl Socket {
    /// A socket in the calling thread's current network namespace
    pub fn open(protocol: i32) -> io::Result<Self> {
        // SAFETY: plain socket call; the result is checked before it is owned
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                protocol,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a fresh descriptor nothing else owns
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Self { fd })
    }

    /// Send a request and wait for the kernel to accept or refuse it
    pub fn call(&self, request: Request) -> io::Result<()> {
        let mut request = request.finish();
        request[6] |= libc::NLM_F_ACK as u8;
        self.exchange(&request, |_| {})
    }

    /// Send a dump request; `each` gets every message's payload
    pub fn dump(&self, request: Request, each: impl FnMut(&[u8])) -> io::Result<()> {
        self.exchange(&request.finish(), each)
    }

    fn exchange(&self, request: &[u8], mut each: impl FnMut(&[u8])) -> io::Result<()> {
        // SAFETY: the pointer and length describe `request`
        let sent = unsafe {
            libc::send(
                self.fd.as_raw_fd(),
                request.as_ptr().cast(),
                request.len(),
                0,
            )
        };
        if sent < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            // SAFETY: the pointer and length describe `buf`
            let n =
                unsafe { libc::recv(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let mut rest = &buf[..n as usize];
            while rest.len() >= HEADER {
                let len = u32::from_ne_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
                if len < HEADER || len > rest.len() {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                let payload = &rest[HEADER..len];
                match i32::from(u16::from_ne_bytes([rest[4], rest[5]])) {
                    // Also the acknowledgement, with error 0
                    libc::NLMSG_ERROR => {
                        let code = payload
                            .get(..4)
                            .map_or(0, |b| i32::from_ne_bytes([b[0], b[1], b[2], b[3]]));
                        return match code {
                            0 => Ok(()),
                            code => Err(io::Error::from_raw_os_error(-code)),
                        };
                    }
                    libc::NLMSG_DONE => return Ok(()),
                    _ => each(payload),
                }
                rest = &rest[len.next_multiple_of(4).min(rest.len())..];
            }
        }
    }
}

/// The attributes in `data`, as (type, value)
pub fn attrs(mut data: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        if data.len() < 4 {
            return None;
        }
        let len = u16::from_ne_bytes([data[0], data[1]]) as usize;
        let kind = u16::from_ne_bytes([data[2], data[3]]) & TYPE_MASK;
        if len < 4 || len > data.len() {
            return None;
        }
        let value = &data[4..len];
        data = &data[len.next_multiple_of(4).min(data.len())..];
        Some((kind, value))
    })
}

// rtnetlink's fixed structs, laid out by hand

fn ifinfomsg(index: u32, up: bool) -> [u8; 16] {
    let mut m = [0; 16];
    m[4..8].copy_from_slice(&index.to_ne_bytes());
    let flags = if up { libc::IFF_UP as u32 } else { 0 };
    m[8..12].copy_from_slice(&flags.to_ne_bytes());
    m[12..16].copy_from_slice(&flags.to_ne_bytes());
    m
}

const VETH_INFO_PEER: u16 = 1;

fn name_attr(name: &str) -> Vec<u8> {
    let mut v = name.as_bytes().to_vec();
    v.push(0);
    v
}

/// Create a veth pair: `host` here, `peer` inside the namespace `netns`
/// refers to.
pub fn add_veth(
    s: &Socket,
    host: &str,
    peer: &str,
    netns: &impl AsRawFd,
    mtu: u32,
) -> io::Result<()> {
    let mtu = mtu.to_ne_bytes();
    s.call(
        Request::new(
            libc::RTM_NEWLINK,
            libc::NLM_F_CREATE | libc::NLM_F_EXCL,
            &ifinfomsg(0, false),
        )
        .attr(libc::IFLA_IFNAME, &name_attr(host))
        .attr(libc::IFLA_MTU, &mtu)
        .nest(libc::IFLA_LINKINFO, &[], |r| {
            r.attr(libc::IFLA_INFO_KIND, b"veth")
                .nest(libc::IFLA_INFO_DATA, &[], |r| {
                    r.nest(VETH_INFO_PEER, &ifinfomsg(0, false), |r| {
                        r.attr(libc::IFLA_IFNAME, &name_attr(peer))
                            .attr(libc::IFLA_MTU, &mtu)
                            .attr(libc::IFLA_NET_NS_FD, &netns.as_raw_fd().to_ne_bytes())
                    })
                })
        }),
    )
}

/// Delete an interface; one that is already gone is fine.
pub fn delete_link(s: &Socket, name: &str) -> io::Result<()> {
    let request = Request::new(libc::RTM_DELLINK, 0, &ifinfomsg(0, false))
        .attr(libc::IFLA_IFNAME, &name_attr(name));
    match s.call(request) {
        Err(e) if e.raw_os_error() == Some(libc::ENODEV) => Ok(()),
        result => result,
    }
}

pub fn set_up(s: &Socket, index: u32) -> io::Result<()> {
    s.call(Request::new(libc::RTM_NEWLINK, 0, &ifinfomsg(index, true)))
}

/// Add `ip`/32 to an interface
pub fn add_address(s: &Socket, index: u32, ip: Ipv4Addr) -> io::Result<()> {
    let mut m = [0u8; 8]; // ifaddrmsg
    m[0] = libc::AF_INET as u8;
    m[1] = 32;
    m[4..8].copy_from_slice(&index.to_ne_bytes());
    let flags = libc::NLM_F_CREATE | libc::NLM_F_REPLACE;
    s.call(
        Request::new(libc::RTM_NEWADDR, flags, &m)
            .attr(libc::IFA_LOCAL, &ip.octets())
            .attr(libc::IFA_ADDRESS, &ip.octets()),
    )
}

/// Where a route's packets go
pub enum Hop {
    /// Straight onto the interface, preferring this source address if given
    Direct(Option<Ipv4Addr>),
    Via(Ipv4Addr),
}

/// Route `to`/32, or everything when `to` is `None`, out of an interface
pub fn add_route(s: &Socket, index: u32, to: Option<Ipv4Addr>, hop: Hop) -> io::Result<()> {
    let mut m = [0u8; 12]; // rtmsg
    m[0] = libc::AF_INET as u8;
    m[1] = if to.is_some() { 32 } else { 0 };
    m[4] = libc::RT_TABLE_MAIN;
    m[5] = libc::RTPROT_STATIC;
    m[6] = match hop {
        Hop::Direct(_) => libc::RT_SCOPE_LINK,
        Hop::Via(_) => libc::RT_SCOPE_UNIVERSE,
    };
    m[7] = libc::RTN_UNICAST;
    let flags = libc::NLM_F_CREATE | libc::NLM_F_REPLACE;
    let mut r =
        Request::new(libc::RTM_NEWROUTE, flags, &m).attr(libc::RTA_OIF, &index.to_ne_bytes());
    if let Some(to) = to {
        r = r.attr(libc::RTA_DST, &to.octets());
    }
    r = match hop {
        Hop::Direct(None) => r,
        Hop::Direct(Some(src)) => r.attr(libc::RTA_PREFSRC, &src.octets()),
        Hop::Via(gateway) => r.attr(libc::RTA_GATEWAY, &gateway.octets()),
    };
    s.call(r)
}

/// Index of an interface in the current network namespace
pub fn index_of(name: &str) -> io::Result<u32> {
    let c = std::ffi::CString::new(name)?;
    // SAFETY: `c` is a valid C string for the duration of the call
    match unsafe { libc::if_nametoindex(c.as_ptr()) } {
        0 => Err(io::Error::last_os_error()),
        index => Ok(index),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_attributes_read_back() {
        let bytes = Request::new(16, libc::NLM_F_CREATE, &[7; 4])
            .attr(3, b"abc\0")
            .nest(18, &[], |r| r.attr(1, b"veth").attr(2, &[9; 5]))
            .attr(4, &[1])
            .finish();
        assert_eq!(bytes.len() % 4, 0);
        assert_eq!(bytes[..4], (bytes.len() as u32).to_ne_bytes());
        let top: Vec<_> = attrs(&bytes[HEADER + 4..]).collect();
        assert_eq!(top.len(), 3);
        assert_eq!(top[0], (3, &b"abc\0"[..]));
        assert_eq!(top[2], (4, &[1u8][..]));
        let inner: Vec<_> = attrs(top[1].1).collect();
        assert_eq!(inner, vec![(1, &b"veth"[..]), (2, &[9u8; 5][..])]);
    }

    #[test]
    fn stops_at_malformed_attributes() {
        assert_eq!(attrs(&[2, 0, 1, 0]).count(), 0);
        assert_eq!(attrs(&[200, 0, 1, 0, 5]).count(), 0);
        assert_eq!(attrs(&[]).count(), 0);
    }
}
