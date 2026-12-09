//! Cilium's conntrack table, as `cilium-dbg bpf ct list global` prints it.
//!
//! Each connection has entries for the lookups the datapath made (`IN` at the
//! receiving endpoint, `OUT` at the sending one, `SVC` for the Service address
//! a client dialled). With `bpf.ctAccounting` on, `Packets=`/`Bytes=` count
//! both directions of the connection. `RevNAT=` is the id of the Service a
//! connection went through, on its `SVC` entry and on the client's `OUT` one.

use super::hubble::{Addr, Proto};

/// Printed after each full listing, so a reader knows one snapshot ended.
pub(super) const END_MARKER: &str = "__k3dev_ct_end__";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CtDir {
    In,
    Out,
    /// Client → Service address (before the backend was picked)
    Svc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CtEntry {
    pub proto: Proto,
    pub dir: CtDir,
    /// The side that opened the connection
    pub src: Addr,
    pub dst: Addr,
    pub bytes: u64,
    /// Service id, 0 for connections that didn't go through a Service
    pub rev_nat: u16,
}

/// Parse one line of the listing. Lines for ICMP, IPv6 or anything else
/// unrecognised give `None`.
pub fn parse_line(line: &str) -> Option<CtEntry> {
    let mut words = line.split_whitespace();
    let proto = match words.next()? {
        "TCP" => Proto::Tcp,
        "UDP" => Proto::Udp,
        _ => return None,
    };
    let dir = match words.next()? {
        "IN" => CtDir::In,
        "OUT" => CtDir::Out,
        "SVC" => CtDir::Svc,
        _ => return None,
    };
    let src = parse_addr(words.next()?)?;
    if words.next()? != "->" {
        return None;
    }
    let dst = parse_addr(words.next()?)?;
    let (mut bytes, mut rev_nat) = (0, 0);
    for w in words {
        if let Some(b) = w.strip_prefix("Bytes=") {
            bytes = b.parse().unwrap_or(0);
        } else if let Some(r) = w.strip_prefix("RevNAT=") {
            rev_nat = r.parse().unwrap_or(0);
        }
    }
    Some(CtEntry {
        proto,
        dir,
        src,
        dst,
        bytes,
        rev_nat,
    })
}

fn parse_addr(s: &str) -> Option<Addr> {
    let (ip, port) = s.rsplit_once(':')?;
    Some(Addr {
        ip: ip.parse().ok()?,
        port: port.parse().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn parses_entries_of_each_kind() {
        let tcp = parse_line("TCP IN 10.48.0.69:42788 -> 10.48.0.12:80 expires=153 Packets=13 Bytes=1288 RxFlagsSeen=0x1b LastRxReport=143 TxFlagsSeen=0x1b LastTxReport=143 Flags=0x0013 [ RxClosing TxClosing SeenNonSyn ] RevNAT=0 SourceSecurityID=37808 BackendID=0 NatPort=0").unwrap();
        assert_eq!(tcp.proto, Proto::Tcp);
        assert_eq!(tcp.dir, CtDir::In);
        assert_eq!(tcp.src.ip, Ipv4Addr::new(10, 48, 0, 69));
        assert_eq!(tcp.src.port, 42788);
        assert_eq!(tcp.dst.port, 80);
        assert_eq!(tcp.bytes, 1288);

        let svc = parse_line("UDP SVC 10.48.0.69:46272 -> 10.49.0.10:53 expires=364 Packets=2 Bytes=204 RxFlagsSeen=0x00 LastRxReport=0 TxFlagsSeen=0x00 LastTxReport=304 Flags=0x0000 [ ] RevNAT=4").unwrap();
        assert_eq!(svc.proto, Proto::Udp);
        assert_eq!(svc.dir, CtDir::Svc);
        assert_eq!(svc.dst.ip, Ipv4Addr::new(10, 49, 0, 10));
        assert_eq!(svc.rev_nat, 4);
        assert_eq!(tcp.rev_nat, 0);

        // The trimmed form the listing loop prints
        let short =
            parse_line("TCP OUT 10.48.0.126:33220 -> 10.48.0.148:80 Bytes=5120 RevNAT=10").unwrap();
        assert_eq!((short.bytes, short.rev_nat), (5120, 10));
    }

    #[test]
    fn ignores_what_the_map_does_not_use() {
        assert!(parse_line("ICMP IN 10.48.0.51:0 -> 10.48.0.79:0 related expires=1").is_none());
        assert!(parse_line("TCP IN [fd00::1]:80 -> [fd00::2]:81 Bytes=1").is_none());
        assert!(parse_line(END_MARKER).is_none());
        assert!(parse_line("").is_none());
        // Accounting off: the field reads zero (or is missing)
        let off =
            parse_line("TCP OUT 10.0.0.1:1 -> 10.0.0.2:2 expires=1 Packets=0 Bytes=0").unwrap();
        assert_eq!(off.bytes, 0);
    }
}
