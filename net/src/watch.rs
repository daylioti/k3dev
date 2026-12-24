//! `k3dev-net watch`: who talks to whom, one JSON line a second.
//!
//! ```text
//! {"t":<unix ns>,"lost":0,"pairs":[
//!   {"from":{"pod":"demo/probe"},"to":{"pod":"demo/web-5d5b"},
//!    "port":80,"proto":"tcp","dialled":["10.43.0.9:80"],
//!    "opened":2,"requests":7,"resets":0,"unanswered":0,"bytes":5120,
//!    "connect":[<ns>,…],"response":[<ns>,…]},…]}
//! ```
//!
//! `from` opened the connections. An end is `{"pod":"namespace/name"}`,
//! `{"node":true}`, `{"gone":"ip"}` (a pod address nobody holds) or
//! `{"ip":"…"}`. Counts cover the time since the previous line; pairs
//! without news are left out. The first line lists every connection the
//! kernel still remembers, with zero counts. `lost` counts packets that came
//! too fast to be looked at.
//!
//! Ends when stdin does: Docker closes an exec's stdin once its client is
//! gone, but leaves the process running.

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::net::Ipv4Addr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::addr::PodRange;
use crate::conntrack::Table;
use crate::flows::{End, Flows, Pair, PairKey};
use crate::lease::Leases;
use crate::netlink::Socket;
use crate::packet::Tap;

const TICK: Duration = Duration::from_secs(1);
/// Listing a big connection table takes a while; pausing this many times as
/// long in between keeps it to a few percent of one CPU
const LISTING_SHARE: u32 = 50;

pub fn run(pods: PodRange) -> Result<(), String> {
    std::thread::spawn(|| {
        let mut sink = [0; 64];
        while matches!(std::io::stdin().read(&mut sink), Ok(n) if n > 0) {}
        std::process::exit(0);
    });

    let mut node = local_addresses().map_err(|e| format!("reading the node's addresses: {}", e))?;
    node.insert(pods.gateway());
    let conntrack = Socket::open(libc::NETLINK_NETFILTER)
        .map_err(|e| format!("opening the connection table: {}", e))?;
    let leases = Leases::open();
    let mut flows = Flows::new(pods, node);
    // Listening before the first listing, so nothing falls in between
    let mut tap = Tap::open().map_err(|e| format!("listening to packets: {}", e))?;

    let mut next_listing = Instant::now();
    let mut stdout = std::io::stdout().lock();
    loop {
        let started = Instant::now();
        let held = leases
            .read()
            .map_err(|e| format!("reading pod addresses: {}", e))?;
        flows.set_pods(held.into_iter().map(|(ip, (_, pod))| (ip, pod)));
        if started >= next_listing {
            let table = Table::read(&conntrack, pods)
                .map_err(|e| format!("listing the connection table: {}", e))?;
            flows.set_table(table);
            next_listing = started + (started.elapsed() * LISTING_SHARE).max(TICK / 2);
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        let line = render(now, tap.lost(), &flows.report(now));
        // The reader is gone
        if writeln!(stdout, "{}", line)
            .and_then(|()| stdout.flush())
            .is_err()
        {
            return Ok(());
        }

        let next = started + TICK;
        while let Some(left) = next.checked_duration_since(Instant::now()) {
            tap.read(left.as_millis() as i32 + 1, |p| flows.packet(&p))
                .map_err(|e| format!("reading packets: {}", e))?;
        }
    }
}

fn render(now: u64, lost: u32, pairs: &BTreeMap<PairKey, Pair>) -> Value {
    let end = |e: &End| match e {
        End::Pod(name) => json!({"pod": name}),
        End::Node => json!({"node": true}),
        End::Gone(ip) => json!({"gone": ip.to_string()}),
        End::Other(ip) => json!({"ip": ip.to_string()}),
    };
    let pairs: Vec<Value> = pairs
        .iter()
        .map(|(key, p)| {
            let dialled: Vec<String> = p
                .dialled
                .iter()
                .map(|(ip, port)| format!("{}:{}", ip, port))
                .collect();
            json!({
                "from": end(&key.client),
                "to": end(&key.server),
                "port": key.port,
                "proto": key.proto.as_str(),
                "dialled": dialled,
                "opened": p.opened,
                "requests": p.requests,
                "resets": p.resets,
                "unanswered": p.unanswered,
                "bytes": p.bytes,
                "connect": p.connect.values,
                "response": p.response.values,
            })
        })
        .collect();
    json!({"t": now, "lost": lost, "pairs": pairs})
}

/// Every IPv4 address of this network namespace
fn local_addresses() -> std::io::Result<HashSet<Ipv4Addr>> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list`, which is freed below
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut out = HashSet::new();
    let mut at = list;
    // SAFETY: walks the list getifaddrs returned; an address is only read as
    // sockaddr_in when its family says so
    unsafe {
        while let Some(entry) = at.as_ref() {
            if let Some(addr) = entry.ifa_addr.as_ref() {
                if i32::from(addr.sa_family) == libc::AF_INET {
                    let v4 = &*entry.ifa_addr.cast::<libc::sockaddr_in>();
                    out.insert(Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr)));
                }
            }
            at = entry.ifa_next;
        }
        libc::freeifaddrs(list);
    }
    Ok(out)
}
