//! What `k3dev-net watch` prints: one sample a line (see `net/src/watch.rs`).

use std::net::Ipv4Addr;

use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Proto {
    Tcp,
    Udp,
}

impl Proto {
    pub fn as_str(self) -> &'static str {
        match self {
            Proto::Tcp => "TCP",
            Proto::Udp => "UDP",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Addr {
    pub ip: Ipv4Addr,
    pub port: u16,
}

impl<'de> Deserialize<'de> for Addr {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let addr = std::net::SocketAddrV4::deserialize(d)?;
        Ok(Self {
            ip: *addr.ip(),
            port: addr.port(),
        })
    }
}

/// One side of a pair
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    Pod {
        namespace: String,
        name: String,
    },
    /// The node: kubelet, API server, host-network pods
    Node,
    /// A pod address nobody holds
    Gone,
    /// Outside the cluster, or a Service nobody serves
    Ip(Ipv4Addr),
}

impl<'de> Deserialize<'de> for End {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "lowercase")]
        enum Raw {
            Pod(String),
            Node(serde::de::IgnoredAny),
            Gone(serde::de::IgnoredAny),
            Ip(Ipv4Addr),
        }
        Ok(match Raw::deserialize(d)? {
            Raw::Pod(pod) => {
                let (namespace, name) = pod
                    .split_once('/')
                    .ok_or_else(|| serde::de::Error::custom("a pod without a namespace"))?;
                End::Pod {
                    namespace: namespace.into(),
                    name: name.into(),
                }
            }
            Raw::Node(_) => End::Node,
            Raw::Gone(_) => End::Gone,
            Raw::Ip(ip) => End::Ip(ip),
        })
    }
}

/// Traffic between two ends since the previous sample
#[derive(Debug, Clone, Deserialize)]
pub struct Pair {
    /// The side that opened the connections
    pub from: End,
    pub to: End,
    /// Where `to` listens
    pub port: u16,
    pub proto: Proto,
    /// Service addresses the client dialled
    pub dialled: Vec<Addr>,
    pub opened: u64,
    pub requests: u64,
    pub resets: u64,
    pub unanswered: u64,
    /// Both directions
    pub bytes: u64,
    /// Nanoseconds from SYN to SYN-ACK
    pub connect: Vec<u64>,
    /// Nanoseconds from a request to its answer
    pub response: Vec<u64>,
}

impl Pair {
    /// Anything new, as opposed to a connection the kernel still remembers
    pub fn has_traffic(&self) -> bool {
        self.opened + self.requests + self.resets + self.unanswered + self.bytes > 0
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Sample {
    /// Unix nanoseconds, from the node's clock
    pub t: i64,
    /// Packets that came too fast to be looked at
    pub lost: u64,
    pub pairs: Vec<Pair>,
}

pub fn parse(line: &str) -> Result<Sample> {
    serde_json::from_str(line).with_context(|| format!("Unexpected watcher output: {:.200}", line))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_sample() {
        let s = parse(
            r#"{"lost":0,"t":1798000000000000000,"pairs":[
                {"bytes":5120,"connect":[21000],"dialled":["10.43.0.9:80"],"from":{"pod":"demo/probe"},
                 "opened":1,"port":8080,"proto":"tcp","requests":7,"resets":0,"response":[95000,1000],
                 "to":{"pod":"demo/web-1"},"unanswered":0},
                {"bytes":0,"connect":[],"dialled":[],"from":{"node":true},"opened":0,"port":53,
                 "proto":"udp","requests":0,"resets":0,"response":[],"to":{"ip":"1.1.1.1"},"unanswered":0},
                {"bytes":0,"connect":[],"dialled":[],"from":{"gone":"10.42.0.9"},"opened":0,"port":53,
                 "proto":"udp","requests":0,"resets":0,"response":[],"to":{"ip":"1.1.1.1"},"unanswered":0}
            ]}"#,
        )
        .unwrap();
        let web = &s.pairs[0];
        assert_eq!(
            web.to,
            End::Pod {
                namespace: "demo".into(),
                name: "web-1".into()
            }
        );
        assert_eq!(web.dialled[0].ip, Ipv4Addr::new(10, 43, 0, 9));
        assert_eq!(web.dialled[0].port, 80);
        assert_eq!(web.proto, Proto::Tcp);
        assert!(web.has_traffic());
        assert_eq!(s.pairs[1].from, End::Node);
        assert_eq!(s.pairs[1].to, End::Ip(Ipv4Addr::new(1, 1, 1, 1)));
        assert!(!s.pairs[1].has_traffic());
        assert_eq!(s.pairs[2].from, End::Gone);
    }

    #[test]
    fn quotes_what_it_cannot_parse() {
        let e = parse("k3dev-net: no such device").unwrap_err();
        assert!(format!("{:#}", e).contains("no such device"));
    }
}
