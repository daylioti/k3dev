//! Turning packets and the connection table into numbers per pair of
//! endpoints.
//!
//! A connection between pods crosses the node twice, once out of each pod's
//! veth. It is measured at the server's, where addresses are already the real
//! ones; the client's side only counts for connections that never reach
//! another pod.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::Ipv4Addr;

use crate::addr::PodRange;
use crate::conntrack::{Addr, Entry, Proto, Table, Tuple};
use crate::packet::{Packet, ACK, FIN, RST, SYN};

const SEC: u64 = 1_000_000_000;
/// A SYN without an answer for this long counts as unanswered
const NO_ANSWER: u64 = 3 * SEC;
/// A UDP answer slower than this is an unrelated packet
const UDP_MAX_ANSWER: u64 = 5 * SEC;
const CONN_IDLE: u64 = 120 * SEC;
const CONN_CLOSED: u64 = 5 * SEC;
const MAX_CONNS: usize = 50_000;
/// Timings kept per pair and tick; beyond that, a random pick of them
const MAX_SAMPLES: usize = 64;
/// Ticks a connection waits to show up in the table before it is reported
/// with the addresses on its packets
const RESOLVE_TICKS: u8 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum End {
    /// "namespace/pod"
    Pod(String),
    /// The node: kubelet, API server, host-network pods
    Node,
    /// A pod address nobody holds
    Gone(Ipv4Addr),
    /// Anything else: outside the cluster, or a Service nobody serves
    Other(Ipv4Addr),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PairKey {
    pub client: End,
    pub server: End,
    pub port: u16,
    pub proto: Proto,
}

/// What happened between two endpoints since the last report
#[derive(Debug, Default)]
pub struct Pair {
    /// Service addresses the client dialled
    pub dialled: BTreeSet<Addr>,
    pub opened: u32,
    pub requests: u32,
    pub resets: u32,
    pub unanswered: u32,
    pub bytes: u64,
    /// Nanoseconds from SYN to SYN-ACK
    pub connect: Samples,
    /// Nanoseconds from a request to the first packet of its answer
    pub response: Samples,
}

#[derive(Debug, Default)]
pub struct Samples {
    pub values: Vec<u64>,
    seen: u64,
}

impl Samples {
    /// Reservoir sampling: every value has the same chance to be kept
    fn add(&mut self, value: u64) {
        self.seen += 1;
        if self.values.len() < MAX_SAMPLES {
            self.values.push(value);
            return;
        }
        // splitmix64 of the count: spread out, and needs no random source
        let mut z = self.seen.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        let slot = ((z ^ (z >> 31)) % self.seen) as usize;
        if let Some(kept) = self.values.get_mut(slot) {
            *kept = value;
        }
    }
}

/// A connection as one pod's veth sees it
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ConnKey {
    proto: Proto,
    pod: Addr,
    remote: Addr,
}

struct Conn {
    /// The pod accepted the connection, rather than opened it
    pod_serves: bool,
    last: u64,
    closed: Option<u64>,
    syn: Option<u64>,
    answered: bool,
    /// The server answered a request, so the connection did its job
    served: bool,
    /// When the request now waiting for an answer was sent
    request: Option<u64>,
    waited: u8,
    /// Measured at the other pod's veth
    ignored: bool,
    news: News,
}

/// What happened on a connection since the last report
#[derive(Default)]
struct News {
    opened: u32,
    requests: u32,
    resets: u32,
    unanswered: u32,
    bytes: u64,
    connect: Vec<u64>,
    response: Vec<u64>,
}

impl News {
    fn is_empty(&self) -> bool {
        self.opened + self.requests + self.resets + self.unanswered == 0
            && self.bytes == 0
            && self.connect.is_empty()
            && self.response.is_empty()
    }
}

impl Conn {
    fn new(pod_serves: bool, now: u64) -> Self {
        Self {
            pod_serves,
            last: now,
            closed: None,
            syn: None,
            answered: false,
            served: false,
            request: None,
            waited: 0,
            ignored: false,
            news: News::default(),
        }
    }
}

/// Where a connection with news belongs
enum Place {
    Pair(End, End, u16),
    /// Not in the table yet
    Wait,
    /// The other pod's veth reports it
    Elsewhere,
}

pub struct Flows {
    pods: PodRange,
    node: HashSet<Ipv4Addr>,
    /// Every pod seen, also after it is gone: its connections stay listed
    names: HashMap<Ipv4Addr, String>,
    leased: HashSet<Ipv4Addr>,
    conns: HashMap<ConnKey, Conn>,
    table: Table,
    /// Service addresses dialled per pair, from the last listing; `None`
    /// before the first
    dialled: Option<HashMap<PairKey, BTreeSet<Addr>>>,
    pairs: BTreeMap<PairKey, Pair>,
}

impl Flows {
    /// `node` is every address of the node itself
    pub fn new(pods: PodRange, node: HashSet<Ipv4Addr>) -> Self {
        Self {
            pods,
            node,
            names: HashMap::new(),
            leased: HashSet::new(),
            conns: HashMap::new(),
            table: Table::default(),
            dialled: None,
            pairs: BTreeMap::new(),
        }
    }

    /// The pods holding an address now
    pub fn set_pods(&mut self, pods: impl Iterator<Item = (Ipv4Addr, String)>) {
        self.leased.clear();
        for (ip, name) in pods {
            self.leased.insert(ip);
            self.names.insert(ip, name);
        }
    }

    pub fn packet(&mut self, p: &Packet) {
        let (pod, remote) = if p.to_pod {
            (p.tuple.dst, p.tuple.src)
        } else {
            (p.tuple.src, p.tuple.dst)
        };
        if !self.pods.is_pod(pod.0) || remote.0.is_multicast() || remote.0.is_broadcast() {
            return;
        }
        let key = ConnKey {
            proto: p.tuple.proto,
            pod,
            remote,
        };
        let opening = p.tuple.proto == Proto::Tcp && p.flags & (SYN | ACK) == SYN;
        let accepting = p.tuple.proto == Proto::Tcp && p.flags & (SYN | ACK) == SYN | ACK;

        let known = self
            .conns
            .get(&key)
            .is_some_and(|c| !(opening && c.closed.is_some()));
        if !known {
            let pod_serves = if opening {
                p.to_pod
            } else if accepting {
                !p.to_pod
            } else {
                let as_server = Tuple {
                    proto: key.proto,
                    src: pod,
                    dst: remote,
                };
                if self.table.answered_as(&as_server).is_some() {
                    true
                } else if self.table.sent_as(&as_server).is_some() || !p.to_pod {
                    // A TCP connection met half-way and not listed yet: the
                    // next listing says who opened it
                    if key.proto == Proto::Tcp && self.table.sent_as(&as_server).is_none() {
                        return;
                    }
                    false
                } else if key.proto == Proto::Udp {
                    true
                } else {
                    return;
                }
            };
            let mut conn = Conn::new(pod_serves, p.time);
            if let Some(before) = self.conns.remove(&key) {
                // A busy client reuses a port within a second, before the
                // last connection on it was reported
                conn.news = before.news;
            }
            self.conns.insert(key, conn);
        }
        let Some(conn) = self.conns.get_mut(&key) else {
            return;
        };
        conn.last = p.time;
        if conn.ignored {
            if p.flags & (FIN | RST) != 0 {
                conn.closed.get_or_insert(p.time);
            }
            return;
        }
        conn.news.bytes += u64::from(p.bytes);
        let from_client = p.to_pod == conn.pod_serves;

        if opening && conn.syn.is_none() {
            conn.syn = Some(p.time);
            conn.news.opened += 1;
        }
        if !from_client && !conn.answered {
            conn.answered = true;
            if let (true, Some(syn)) = (accepting, conn.syn) {
                conn.news.connect.push(p.time.saturating_sub(syn));
            }
        }
        if p.payload && p.flags & SYN == 0 {
            if from_client {
                if conn.request.is_none() {
                    conn.request = Some(p.time);
                    conn.news.requests += 1;
                    if key.proto == Proto::Udp && conn.news.requests == 1 && conn.syn.is_none() {
                        // UDP has no SYN: a client port's first packet opens
                        conn.syn = Some(p.time);
                        conn.news.opened += 1;
                    }
                } else if key.proto == Proto::Udp {
                    // The last one got no answer; time this one instead
                    conn.request = Some(p.time);
                    conn.news.requests += 1;
                }
            } else if let Some(asked) = conn.request.take() {
                conn.served = true;
                let took = p.time.saturating_sub(asked);
                if key.proto == Proto::Tcp || took <= UDP_MAX_ANSWER {
                    conn.news.response.push(took);
                }
            }
        }
        // Some clients hang up with a reset once they have their answer
        let cut_off = !conn.served || conn.request.is_some();
        if p.flags & RST != 0 && conn.closed.is_none() && cut_off {
            conn.news.resets += 1;
        }
        if p.flags & (FIN | RST) != 0 {
            conn.closed.get_or_insert(p.time);
        }
    }

    /// Take in a new listing of the connection table. The first one brings up
    /// every pair the kernel remembers, before any packet of theirs is seen.
    pub fn set_table(&mut self, table: Table) {
        let mut dialled: HashMap<PairKey, BTreeSet<Addr>> = HashMap::new();
        for e in table.entries.iter().filter(|e| e.answered) {
            if let Some(key) = self.listed_pair(e) {
                let services = dialled.entry(key).or_default();
                if e.orig.dst != e.reply.src {
                    services.insert(e.orig.dst);
                }
            }
        }
        if self.dialled.is_none() {
            for key in dialled.keys() {
                self.pairs.entry(key.clone()).or_default();
            }
        }
        self.dialled = Some(dialled);
        self.table = table;
    }

    /// The pair of a listed connection, unless a pod nobody remembers was in it
    fn listed_pair(&self, e: &Entry) -> Option<PairKey> {
        let (client, server) = (self.end(e.orig.src.0), self.end(e.reply.src.0));
        if matches!(client, End::Gone(_)) || matches!(server, End::Gone(_)) {
            return None;
        }
        Some(PairKey {
            client,
            server,
            port: e.reply.src.1,
            proto: e.orig.proto,
        })
    }

    fn end(&self, ip: Ipv4Addr) -> End {
        if self.pods.is_pod(ip) {
            return match self.names.get(&ip) {
                Some(name) => End::Pod(name.clone()),
                None => End::Gone(ip),
            };
        }
        if self.node.contains(&ip) || ip.is_loopback() {
            return End::Node;
        }
        End::Other(ip)
    }

    fn place(&self, key: &ConnKey, conn: &Conn) -> Place {
        let tuple = Tuple {
            proto: key.proto,
            src: key.pod,
            dst: key.remote,
        };
        let patient = conn.waited < RESOLVE_TICKS;
        if conn.pod_serves {
            // A client outside the pod network may be hidden behind the
            // node's address
            let client = if self.pods.is_pod(key.remote.0) {
                key.remote.0
            } else {
                match self.table.answered_as(&tuple) {
                    Some(e) => e.orig.src.0,
                    None if patient => return Place::Wait,
                    None => key.remote.0,
                }
            };
            return Place::Pair(self.end(client), self.end(key.pod.0), key.pod.1);
        }
        if self.leased.contains(&key.remote.0) {
            return Place::Elsewhere;
        }
        // A Service address, or one really outside
        let server = match self.table.sent_as(&tuple) {
            Some(e) => e.reply.src,
            None if patient && conn.news.unanswered == 0 => return Place::Wait,
            None => key.remote,
        };
        if self.leased.contains(&server.0) {
            return Place::Elsewhere;
        }
        Place::Pair(self.end(key.pod.0), self.end(server.0), server.1)
    }

    /// Everything since the last call, per pair. Call after `set_table`, so
    /// new connections can be looked up in it.
    pub fn report(&mut self, now: u64) -> BTreeMap<PairKey, Pair> {
        let mut conns = std::mem::take(&mut self.conns);
        for (key, conn) in &mut conns {
            let unanswered = conn
                .syn
                .is_some_and(|syn| now.saturating_sub(syn) >= NO_ANSWER);
            if key.proto == Proto::Tcp && unanswered && !conn.answered && conn.closed.is_none() {
                conn.news.unanswered += 1;
                conn.closed = Some(now);
            }
            if conn.ignored || conn.news.is_empty() {
                continue;
            }
            let (client, server, port) = match self.place(key, conn) {
                Place::Pair(client, server, port) => (client, server, port),
                Place::Wait => {
                    conn.waited += 1;
                    continue;
                }
                Place::Elsewhere => {
                    conn.ignored = true;
                    continue;
                }
            };
            let pair = self
                .pairs
                .entry(PairKey {
                    client,
                    server,
                    port,
                    proto: key.proto,
                })
                .or_default();
            let news = std::mem::take(&mut conn.news);
            pair.opened += news.opened;
            pair.requests += news.requests;
            pair.resets += news.resets;
            pair.unanswered += news.unanswered;
            pair.bytes += news.bytes;
            news.connect.iter().for_each(|took| pair.connect.add(*took));
            news.response
                .iter()
                .for_each(|took| pair.response.add(*took));
        }
        conns.retain(|_, c| match c.closed {
            Some(at) => now.saturating_sub(at) <= CONN_CLOSED,
            None => now.saturating_sub(c.last) <= CONN_IDLE,
        });
        if conns.len() > MAX_CONNS {
            let mut ages: Vec<u64> = conns.values().map(|c| c.last).collect();
            ages.sort_unstable();
            let cutoff = ages[ages.len() - MAX_CONNS];
            conns.retain(|_, c| c.last >= cutoff);
        }
        self.conns = conns;
        let mut pairs = std::mem::take(&mut self.pairs);
        for (key, pair) in &mut pairs {
            if let Some(services) = self.dialled.as_ref().and_then(|d| d.get(key)) {
                pair.dialled.clone_from(services);
            }
        }
        pairs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT: Addr = (Ipv4Addr::new(10, 42, 0, 5), 40000);
    const SERVER: Addr = (Ipv4Addr::new(10, 42, 0, 7), 8080);
    const VIP: Addr = (Ipv4Addr::new(10, 43, 0, 9), 80);
    const NODE: Ipv4Addr = Ipv4Addr::new(172, 18, 0, 2);
    const OUTSIDE: Addr = (Ipv4Addr::new(1, 2, 3, 4), 443);
    const MS: u64 = 1_000_000;

    fn flows() -> Flows {
        let pods: PodRange = "10.42.0.0/24".parse().unwrap();
        let mut f = Flows::new(pods, HashSet::from([NODE, pods.gateway()]));
        f.set_pods(
            [
                (CLIENT.0, "demo/probe".into()),
                (SERVER.0, "demo/web".into()),
            ]
            .into_iter(),
        );
        f
    }

    fn pod(name: &str) -> End {
        End::Pod(name.into())
    }

    fn tuple(proto: Proto, src: Addr, dst: Addr) -> Tuple {
        Tuple { proto, src, dst }
    }

    fn packet(time: u64, src: Addr, dst: Addr, flags: u8, payload: bool, to_pod: bool) -> Packet {
        Packet {
            time,
            tuple: tuple(Proto::Tcp, src, dst),
            flags,
            payload,
            bytes: 100,
            to_pod,
        }
    }

    fn listed(client: Addr, dialled: Addr, server: Addr, seen_as: Addr) -> Entry {
        Entry {
            orig: tuple(Proto::Tcp, client, dialled),
            reply: tuple(Proto::Tcp, server, seen_as),
            answered: true,
        }
    }

    fn table(entries: &[Entry]) -> Table {
        let mut t = Table::default();
        entries.iter().for_each(|e| t.add(*e));
        t
    }

    /// Both veths' view of one packet from the client through the Service
    fn request(f: &mut Flows, time: u64, flags: u8, payload: bool) {
        f.packet(&packet(time, CLIENT, VIP, flags, payload, false));
        f.packet(&packet(time + 1000, CLIENT, SERVER, flags, payload, true));
    }

    fn answer(f: &mut Flows, time: u64, flags: u8, payload: bool) {
        f.packet(&packet(time, SERVER, CLIENT, flags, payload, false));
        f.packet(&packet(time + 1000, VIP, CLIENT, flags, payload, true));
    }

    #[test]
    fn measures_a_service_connection_once_and_every_request_on_it() {
        let mut f = flows();
        f.set_table(Table::default());
        request(&mut f, MS, SYN, false);
        answer(&mut f, 2 * MS, SYN | ACK, false);
        for i in 0..3 {
            request(&mut f, (10 + i * 20) * MS, ACK, true);
            // A request in two packets is one request
            request(&mut f, (11 + i * 20) * MS, ACK, true);
            answer(&mut f, (15 + i * 20) * MS, ACK, true);
            answer(&mut f, (16 + i * 20) * MS, ACK, true);
        }
        f.set_table(table(&[listed(CLIENT, VIP, SERVER, CLIENT)]));
        let pairs = f.report(100 * MS);
        assert_eq!(pairs.len(), 1, "{:?}", pairs);
        let (key, pair) = pairs.first_key_value().unwrap();
        assert_eq!(
            (&key.client, &key.server),
            (&pod("demo/probe"), &pod("demo/web"))
        );
        assert_eq!(key.port, 8080);
        assert_eq!((pair.opened, pair.requests), (1, 3));
        assert_eq!(pair.connect.values, vec![MS - 1000]);
        assert_eq!(pair.response.values, vec![5 * MS - 1000; 3]);
        // Two packets of handshake, twelve of data
        assert_eq!(pair.bytes, 1400);
        assert_eq!(pair.dialled, BTreeSet::from([VIP]));

        // Nothing new, nothing reported
        assert!(f.report(200 * MS).is_empty());
    }

    #[test]
    fn the_first_listing_shows_pairs_but_no_traffic() {
        let mut f = flows();
        f.set_table(table(&[listed(CLIENT, VIP, SERVER, CLIENT)]));
        let pairs = f.report(MS);
        let pair = pairs.values().next().unwrap();
        assert_eq!((pairs.len(), pair.bytes, pair.opened), (1, 0, 0));

        f.set_table(table(&[listed(CLIENT, VIP, SERVER, CLIENT)]));
        assert!(f.report(2 * MS).is_empty());
    }

    #[test]
    fn times_a_connection_that_was_open_before_it_started() {
        let mut f = flows();
        // Not listed yet: which side is the client is unknown
        f.packet(&packet(MS, CLIENT, SERVER, ACK, true, true));
        assert!(f.report(MS).is_empty());
        f.set_table(table(&[listed(CLIENT, VIP, SERVER, CLIENT)]));
        f.report(MS);
        f.packet(&packet(2 * MS, CLIENT, SERVER, ACK, true, true));
        f.packet(&packet(5 * MS, SERVER, CLIENT, ACK, true, false));
        let pairs = f.report(6 * MS);
        let pair = pairs.values().next().unwrap();
        assert_eq!((pair.opened, pair.requests), (0, 1));
        assert_eq!(pair.response.values, vec![3 * MS]);
    }

    #[test]
    fn finds_the_client_behind_the_nodes_address() {
        let mut f = flows();
        let outside = (Ipv4Addr::new(172, 18, 0, 1), 50000);
        let hidden = (Ipv4Addr::new(10, 42, 0, 1), 61000);
        f.packet(&packet(MS, hidden, SERVER, SYN, false, true));
        // Waits for the listing instead of blaming the node
        assert!(f.report(2 * MS).is_empty());
        let mut entry = listed(outside, (NODE, 80), SERVER, hidden);
        entry.answered = false;
        f.set_table(table(&[entry]));
        let pairs = f.report(3 * MS);
        assert_eq!(pairs.keys().next().unwrap().client, End::Other(outside.0));
    }

    #[test]
    fn a_probe_from_the_node_is_the_nodes() {
        let mut f = flows();
        let kubelet = (Ipv4Addr::new(10, 42, 0, 1), 50000);
        f.packet(&packet(MS, kubelet, SERVER, SYN, false, true));
        f.set_table(table(&[listed(kubelet, SERVER, SERVER, kubelet)]));
        let pairs = f.report(MS);
        assert_eq!(pairs.keys().next().unwrap().client, End::Node);
    }

    #[test]
    fn reports_connections_that_leave_the_cluster() {
        let mut f = flows();
        f.packet(&packet(MS, CLIENT, OUTSIDE, SYN, false, false));
        f.packet(&packet(9 * MS, OUTSIDE, CLIENT, SYN | ACK, false, true));
        f.set_table(table(&[listed(CLIENT, OUTSIDE, OUTSIDE, (NODE, 40000))]));
        let pairs = f.report(10 * MS);
        let (key, pair) = pairs.first_key_value().unwrap();
        assert_eq!((&key.server, key.port), (&End::Other(OUTSIDE.0), 443));
        assert_eq!(pair.connect.values, vec![8 * MS]);
    }

    #[test]
    fn counts_refused_and_unanswered_connections() {
        let mut f = flows();
        f.packet(&packet(MS, CLIENT, SERVER, SYN, false, true));
        f.packet(&packet(2 * MS, SERVER, CLIENT, RST | ACK, false, false));
        // A Service without pods: the node rejects it, nothing is listed
        f.packet(&packet(MS, CLIENT, VIP, SYN, false, false));
        let pairs = f.report(3 * MS);
        assert_eq!(
            pairs.values().map(|p| p.resets).collect::<Vec<_>>(),
            vec![1]
        );
        let pairs = f.report(4 * SEC);
        let (key, pair) = pairs.first_key_value().unwrap();
        assert_eq!((&key.server, key.port), (&End::Other(VIP.0), VIP.1));
        assert_eq!((pair.opened, pair.unanswered), (1, 1));
        // Once, not on every report
        assert!(f.report(5 * SEC).is_empty());
    }

    #[test]
    fn hanging_up_after_the_answer_is_no_error() {
        let mut f = flows();
        let mut talk = |hang_up_early: bool, port: u16| {
            let client = (CLIENT.0, port);
            f.packet(&packet(MS, client, SERVER, SYN, false, true));
            f.packet(&packet(2 * MS, SERVER, client, SYN | ACK, false, false));
            f.packet(&packet(3 * MS, client, SERVER, ACK, true, true));
            if !hang_up_early {
                f.packet(&packet(4 * MS, SERVER, client, ACK, true, false));
            }
            f.packet(&packet(5 * MS, client, SERVER, RST, false, true));
            f.report(6 * MS).values().next().unwrap().resets
        };
        assert_eq!(talk(false, 1000), 0);
        assert_eq!(talk(true, 1001), 1);
    }

    #[test]
    fn times_dns_lookups() {
        let mut f = flows();
        let mut ask = packet(MS, CLIENT, SERVER, 0, true, true);
        ask.tuple.proto = Proto::Udp;
        let mut reply = packet(3 * MS, SERVER, CLIENT, 0, true, false);
        reply.tuple.proto = Proto::Udp;
        f.packet(&ask);
        f.packet(&reply);
        let pairs = f.report(4 * MS);
        let pair = pairs.values().next().unwrap();
        assert_eq!((pair.opened, pair.requests), (1, 1));
        assert_eq!(pair.response.values, vec![2 * MS]);
    }

    #[test]
    fn a_reused_port_is_a_new_connection() {
        let mut f = flows();
        f.packet(&packet(MS, CLIENT, SERVER, SYN, false, true));
        f.packet(&packet(2 * MS, SERVER, CLIENT, SYN | ACK, false, false));
        f.packet(&packet(3 * MS, CLIENT, SERVER, FIN | ACK, false, true));
        assert_eq!(f.report(4 * MS).values().next().unwrap().opened, 1);
        // Twice before the next report
        for t in [5, 7] {
            f.packet(&packet(t * MS, CLIENT, SERVER, SYN, false, true));
            f.packet(&packet(
                (t + 1) * MS,
                SERVER,
                CLIENT,
                FIN | ACK,
                false,
                false,
            ));
        }
        assert_eq!(f.report(9 * MS).values().next().unwrap().opened, 2);
    }

    #[test]
    fn keeps_a_bounded_sample_of_the_timings() {
        let mut s = Samples::default();
        (0..10_000).for_each(|i| s.add(i));
        assert_eq!(s.values.len(), MAX_SAMPLES);
        let mean = s.values.iter().sum::<u64>() / MAX_SAMPLES as u64;
        assert!((3_000..7_000).contains(&mean), "mean {}", mean);
    }
}
