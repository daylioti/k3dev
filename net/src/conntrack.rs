//! The kernel's connection table, read over netlink.
//!
//! Every connection a pod makes or accepts is in it, with the address the
//! client dialled and the one that answered, so it says which Service a
//! connection went through and which pod got it. Entries outlive their
//! connection by up to two minutes: a watcher that just started already sees
//! who talked to whom.

use std::collections::HashMap;
use std::io;
use std::net::Ipv4Addr;

use crate::addr::PodRange;
use crate::netlink::{attrs, Request, Socket};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Proto {
    Tcp,
    Udp,
}

impl Proto {
    pub fn from_number(n: u8) -> Option<Self> {
        match i32::from(n) {
            libc::IPPROTO_TCP => Some(Proto::Tcp),
            libc::IPPROTO_UDP => Some(Proto::Udp),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Proto::Tcp => "tcp",
            Proto::Udp => "udp",
        }
    }
}

pub type Addr = (Ipv4Addr, u16);

/// Source and destination of a packet
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Tuple {
    pub proto: Proto,
    pub src: Addr,
    pub dst: Addr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// As the client sent it: `dst` may be a Service address
    pub orig: Tuple,
    /// As answers leave the server: `src` is the pod that got the connection
    pub reply: Tuple,
    /// The other side answered
    pub answered: bool,
}

const GET: u16 = ((libc::NFNL_SUBSYS_CTNETLINK as u16) << 8) | 1;

const TUPLE_ORIG: u16 = 1;
const TUPLE_REPLY: u16 = 2;
const STATUS: u16 = 3;
const STATUS_SEEN_REPLY: u32 = 1 << 1;

/// One listing of the table, with the lookups the watcher makes
#[derive(Default)]
pub struct Table {
    pub entries: Vec<Entry>,
    by_orig: HashMap<Tuple, usize>,
    by_reply: HashMap<Tuple, usize>,
}

impl Table {
    /// List the TCP and UDP connections with a pod at either end
    pub fn read(socket: &Socket, pods: PodRange) -> io::Result<Self> {
        let mut table = Self::default();
        let request = Request::new(GET, libc::NLM_F_DUMP, &[libc::AF_INET as u8, 0, 0, 0]);
        socket.dump(request, |payload| {
            let entry = payload.get(4..).and_then(parse);
            if let Some(entry) =
                entry.filter(|e| pods.is_pod(e.orig.src.0) || pods.is_pod(e.reply.src.0))
            {
                table.add(entry);
            }
        })?;
        Ok(table)
    }

    pub fn add(&mut self, entry: Entry) {
        self.by_orig.insert(entry.orig, self.entries.len());
        self.by_reply.insert(entry.reply, self.entries.len());
        self.entries.push(entry);
    }

    /// The connection whose client sends `t`
    pub fn sent_as(&self, t: &Tuple) -> Option<&Entry> {
        self.by_orig.get(t).map(|i| &self.entries[*i])
    }

    /// The connection whose server answers with `t`
    pub fn answered_as(&self, t: &Tuple) -> Option<&Entry> {
        self.by_reply.get(t).map(|i| &self.entries[*i])
    }
}

fn parse(data: &[u8]) -> Option<Entry> {
    let (mut orig, mut reply) = (None, None);
    let mut answered = false;
    for (kind, value) in attrs(data) {
        match kind {
            TUPLE_ORIG => orig = tuple(value),
            TUPLE_REPLY => reply = tuple(value),
            STATUS => {
                answered = u32::from_be_bytes(value.try_into().ok()?) & STATUS_SEEN_REPLY != 0
            }
            _ => {}
        }
    }
    Some(Entry {
        orig: orig?,
        reply: reply?,
        answered,
    })
}

fn tuple(data: &[u8]) -> Option<Tuple> {
    let (mut src, mut dst, mut proto, mut sport, mut dport) = (None, None, None, None, None);
    let ip = |v: &[u8]| Some(Ipv4Addr::from(<[u8; 4]>::try_from(v).ok()?));
    let port = |v: &[u8]| Some(u16::from_be_bytes(v.try_into().ok()?));
    for (kind, value) in attrs(data) {
        for (field, value) in attrs(value) {
            match (kind, field) {
                (1, 1) => src = ip(value),
                (1, 2) => dst = ip(value),
                (2, 1) => proto = value.first().and_then(|n| Proto::from_number(*n)),
                (2, 2) => sport = port(value),
                (2, 3) => dport = port(value),
                _ => {}
            }
        }
    }
    Some(Tuple {
        proto: proto?,
        src: (src?, sport?),
        dst: (dst?, dport?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attr(kind: u16, value: &[u8]) -> Vec<u8> {
        let mut v = ((4 + value.len()) as u16).to_ne_bytes().to_vec();
        v.extend(kind.to_ne_bytes());
        v.extend(value);
        v.resize(v.len().next_multiple_of(4), 0);
        v
    }

    fn tuple_attr(kind: u16, src: [u8; 4], sport: u16, dst: [u8; 4], dport: u16) -> Vec<u8> {
        let ips = [attr(1, &src), attr(2, &dst)].concat();
        let ports = [
            attr(1, &[6]),
            attr(2, &sport.to_be_bytes()),
            attr(3, &dport.to_be_bytes()),
        ]
        .concat();
        // The kernel marks nested attributes
        attr(
            kind | 0x8000,
            &[attr(1 | 0x8000, &ips), attr(2 | 0x8000, &ports)].concat(),
        )
    }

    #[test]
    fn reads_a_connection_through_a_service() {
        let data = [
            tuple_attr(1, [10, 42, 0, 5], 40000, [10, 43, 0, 9], 80),
            tuple_attr(2, [10, 42, 0, 7], 8080, [10, 42, 0, 5], 40000),
            attr(3, &0x18e_u32.to_be_bytes()),
        ]
        .concat();
        let e = parse(&data).unwrap();
        assert_eq!(e.orig.dst, (Ipv4Addr::new(10, 43, 0, 9), 80));
        assert_eq!(e.reply.src, (Ipv4Addr::new(10, 42, 0, 7), 8080));
        assert!(e.answered);

        let mut table = Table::default();
        table.add(e);
        assert_eq!(table.sent_as(&e.orig), Some(&e));
        assert_eq!(table.answered_as(&e.reply), Some(&e));
        assert_eq!(table.sent_as(&e.reply), None);
    }

    #[test]
    fn skips_what_it_cannot_read() {
        assert!(parse(&[]).is_none());
        assert!(parse(&tuple_attr(1, [1; 4], 1, [2; 4], 2)).is_none());
    }
}
