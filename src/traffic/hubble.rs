//! Hubble flow events, as `hubble observe -o jsonpb` prints them.
//!
//! Only the fields the service map needs are requested (`FIELD_MASK`), which
//! keeps a flow near 450 bytes instead of 1.5 KB.

use std::net::Ipv4Addr;

use serde::Deserialize;

/// Fields asked of Hubble; everything else is left out of each event.
pub(super) const FIELD_MASK: &str = "time,verdict,drop_reason_desc,IP.source,IP.destination,l4,\
    source.identity,source.namespace,source.pod_name,source.workloads,\
    destination.identity,destination.namespace,destination.pod_name,destination.workloads,\
    is_reply";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TcpFlags {
    pub syn: bool,
    pub ack: bool,
    pub psh: bool,
    pub fin: bool,
    pub rst: bool,
}

/// One side of a flow: a pod (with its owning workload when Cilium knows it)
/// or a reserved identity such as the node or the world outside.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Endpoint {
    pub identity: u32,
    pub namespace: String,
    pub pod: String,
    pub workload: Option<(String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Forwarded,
    Dropped,
    Other,
}

#[derive(Debug, Clone)]
pub struct FlowEvent {
    /// Unix nanoseconds, from the node's clock
    pub time_ns: i64,
    pub proto: Proto,
    pub src: Addr,
    pub dst: Addr,
    pub src_ep: Endpoint,
    pub dst_ep: Endpoint,
    pub flags: TcpFlags,
    /// Whether the packet travels server → client. Cilium knows this from
    /// conntrack; an event without the field counts as client → server.
    pub is_reply: bool,
    pub verdict: Verdict,
    pub drop_reason: Option<String>,
}

#[derive(Deserialize)]
struct Line {
    flow: Option<RawFlow>,
}

#[derive(Deserialize)]
struct RawFlow {
    time: Option<String>,
    verdict: Option<String>,
    drop_reason_desc: Option<String>,
    #[serde(rename = "IP")]
    ip: Option<RawIp>,
    l4: Option<RawL4>,
    #[serde(default)]
    source: RawEndpoint,
    #[serde(default)]
    destination: RawEndpoint,
    #[serde(default)]
    is_reply: bool,
}

#[derive(Deserialize)]
struct RawIp {
    #[serde(default)]
    source: String,
    #[serde(default)]
    destination: String,
}

#[derive(Deserialize)]
struct RawL4 {
    #[serde(rename = "TCP")]
    tcp: Option<RawPorts>,
    #[serde(rename = "UDP")]
    udp: Option<RawPorts>,
}

#[derive(Deserialize)]
struct RawPorts {
    #[serde(default)]
    source_port: u16,
    #[serde(default)]
    destination_port: u16,
    #[serde(default)]
    flags: RawFlags,
}

#[derive(Deserialize, Default)]
#[allow(non_snake_case)]
struct RawFlags {
    #[serde(default)]
    SYN: bool,
    #[serde(default)]
    ACK: bool,
    #[serde(default)]
    PSH: bool,
    #[serde(default)]
    FIN: bool,
    #[serde(default)]
    RST: bool,
}

#[derive(Deserialize, Default)]
struct RawEndpoint {
    #[serde(default)]
    identity: u32,
    #[serde(default)]
    namespace: String,
    #[serde(default)]
    pod_name: String,
    #[serde(default)]
    workloads: Vec<RawWorkload>,
}

#[derive(Deserialize)]
struct RawWorkload {
    #[serde(default)]
    name: String,
    #[serde(default)]
    kind: String,
}

impl From<RawEndpoint> for Endpoint {
    fn from(raw: RawEndpoint) -> Self {
        let workload = raw
            .workloads
            .into_iter()
            .find(|w| !w.name.is_empty())
            .map(|w| (w.kind, w.name));
        Endpoint {
            identity: raw.identity,
            namespace: raw.namespace,
            pod: raw.pod_name,
            workload,
        }
    }
}

/// Parse one line of `hubble observe -o jsonpb`. Events the map has no use
/// for (no IPv4 address, not TCP/UDP, unparsable) give `None`.
pub fn parse_line(line: &str) -> Option<FlowEvent> {
    let flow = serde_json::from_str::<Line>(line).ok()?.flow?;
    let ip = flow.ip?;
    let l4 = flow.l4?;
    let (proto, ports) = match (l4.tcp, l4.udp) {
        (Some(p), _) => (Proto::Tcp, p),
        (None, Some(p)) => (Proto::Udp, p),
        (None, None) => return None,
    };
    let time_ns = chrono::DateTime::parse_from_rfc3339(flow.time.as_deref()?)
        .ok()?
        .timestamp_nanos_opt()?;
    let verdict = match flow.verdict.as_deref() {
        Some("FORWARDED") => Verdict::Forwarded,
        Some("DROPPED") => Verdict::Dropped,
        _ => Verdict::Other,
    };
    Some(FlowEvent {
        time_ns,
        proto,
        src: Addr {
            ip: ip.source.parse().ok()?,
            port: ports.source_port,
        },
        dst: Addr {
            ip: ip.destination.parse().ok()?,
            port: ports.destination_port,
        },
        src_ep: flow.source.into(),
        dst_ep: flow.destination.into(),
        flags: TcpFlags {
            syn: ports.flags.SYN,
            ack: ports.flags.ACK,
            psh: ports.flags.PSH,
            fin: ports.flags.FIN,
            rst: ports.flags.RST,
        },
        is_reply: flow.is_reply,
        verdict,
        drop_reason: flow.drop_reason_desc.filter(|r| !r.is_empty()),
    })
}

#[cfg(test)]
pub(super) mod fixtures {
    //! Flows captured from a cluster: a busybox pod resolving `nginx` through
    //! CoreDNS, then fetching `/` from it once.

    pub const DNS_QUERY: &str = r#"{"flow":{"time":"2026-11-26T22:32:35.846675015Z","verdict":"FORWARDED","IP":{"source":"10.48.0.69","destination":"10.48.0.155"},"l4":{"UDP":{"source_port":58559,"destination_port":53}},"source":{"identity":37808,"namespace":"demo","pod_name":"probe"},"destination":{"identity":47484,"namespace":"kube-system","pod_name":"coredns-54996dc9b4-lrq2n","workloads":[{"name":"coredns","kind":"Deployment"}]},"is_reply":false},"time":"2026-11-26T22:32:35.846675015Z"}"#;
    pub const DNS_ANSWER: &str = r#"{"flow":{"time":"2026-11-26T22:32:35.846861163Z","verdict":"FORWARDED","IP":{"source":"10.48.0.155","destination":"10.48.0.69"},"l4":{"UDP":{"source_port":53,"destination_port":58559}},"source":{"identity":47484,"namespace":"kube-system","pod_name":"coredns-54996dc9b4-lrq2n","workloads":[{"name":"coredns","kind":"Deployment"}]},"destination":{"identity":37808,"namespace":"demo","pod_name":"probe"},"is_reply":true},"time":"2026-11-26T22:32:35.846861163Z"}"#;
    pub const SYN: &str = r#"{"flow":{"time":"2026-11-26T22:32:35.847323166Z","verdict":"FORWARDED","IP":{"source":"10.48.0.69","destination":"10.48.0.12"},"l4":{"TCP":{"source_port":44972,"destination_port":80,"flags":{"SYN":true}}},"source":{"identity":37808,"namespace":"demo","pod_name":"probe"},"destination":{"identity":46112,"namespace":"demo","pod_name":"nginx-5d5b7888f4-tsvlk","workloads":[{"name":"nginx","kind":"Deployment"}]},"is_reply":false},"time":"2026-11-26T22:32:35.847323166Z"}"#;
    pub const SYN_ACK: &str = r#"{"flow":{"time":"2026-11-26T22:32:35.847343784Z","verdict":"FORWARDED","IP":{"source":"10.48.0.12","destination":"10.48.0.69"},"l4":{"TCP":{"source_port":80,"destination_port":44972,"flags":{"SYN":true,"ACK":true}}},"source":{"identity":46112,"namespace":"demo","pod_name":"nginx-5d5b7888f4-tsvlk","workloads":[{"name":"nginx","kind":"Deployment"}]},"destination":{"identity":37808,"namespace":"demo","pod_name":"probe"},"is_reply":true},"time":"2026-11-26T22:32:35.847343784Z"}"#;
    pub const ACK: &str = r#"{"flow":{"time":"2026-11-26T22:32:35.847355526Z","verdict":"FORWARDED","IP":{"source":"10.48.0.69","destination":"10.48.0.12"},"l4":{"TCP":{"source_port":44972,"destination_port":80,"flags":{"ACK":true}}},"source":{"identity":37808,"namespace":"demo","pod_name":"probe"},"destination":{"identity":46112,"namespace":"demo","pod_name":"nginx-5d5b7888f4-tsvlk","workloads":[{"name":"nginx","kind":"Deployment"}]},"is_reply":false},"time":"2026-11-26T22:32:35.847355526Z"}"#;
    pub const REQUEST: &str = r#"{"flow":{"time":"2026-11-26T22:32:35.847390603Z","verdict":"FORWARDED","IP":{"source":"10.48.0.69","destination":"10.48.0.12"},"l4":{"TCP":{"source_port":44972,"destination_port":80,"flags":{"PSH":true,"ACK":true}}},"source":{"identity":37808,"namespace":"demo","pod_name":"probe"},"destination":{"identity":46112,"namespace":"demo","pod_name":"nginx-5d5b7888f4-tsvlk","workloads":[{"name":"nginx","kind":"Deployment"}]},"is_reply":false},"time":"2026-11-26T22:32:35.847390603Z"}"#;
    pub const RESPONSE: &str = r#"{"flow":{"time":"2026-11-26T22:32:35.847485870Z","verdict":"FORWARDED","IP":{"source":"10.48.0.12","destination":"10.48.0.69"},"l4":{"TCP":{"source_port":80,"destination_port":44972,"flags":{"PSH":true,"ACK":true}}},"source":{"identity":46112,"namespace":"demo","pod_name":"nginx-5d5b7888f4-tsvlk","workloads":[{"name":"nginx","kind":"Deployment"}]},"destination":{"identity":37808,"namespace":"demo","pod_name":"probe"},"is_reply":true},"time":"2026-11-26T22:32:35.847485870Z"}"#;
    /// A kubelet readiness probe: the node itself (identity 1) has no pod name.
    pub const PROBE_FROM_NODE: &str = r#"{"flow":{"time":"2026-11-26T22:29:27.998993220Z","verdict":"FORWARDED","IP":{"source":"10.48.0.51","destination":"10.48.0.155"},"l4":{"TCP":{"source_port":50342,"destination_port":8181,"flags":{"FIN":true,"ACK":true}}},"source":{"identity":1},"destination":{"identity":47484,"namespace":"kube-system","pod_name":"coredns-54996dc9b4-lrq2n","workloads":[{"name":"coredns","kind":"Deployment"}]},"is_reply":false},"time":"2026-11-26T22:29:27.998993220Z"}"#;
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn parses_a_tcp_flow_with_workload_and_flags() {
        let f = parse_line(SYN_ACK).unwrap();
        assert_eq!(f.proto, Proto::Tcp);
        assert_eq!(f.src.ip, Ipv4Addr::new(10, 48, 0, 12));
        assert_eq!((f.src.port, f.dst.port), (80, 44972));
        assert!(f.flags.syn && f.flags.ack && !f.flags.psh);
        assert!(f.is_reply);
        assert_eq!(f.verdict, Verdict::Forwarded);
        assert_eq!(
            f.src_ep.workload,
            Some(("Deployment".to_string(), "nginx".to_string()))
        );
        assert_eq!(f.dst_ep.pod, "probe");
        assert_eq!(f.dst_ep.workload, None);
        assert_eq!(f.time_ns % 1_000_000_000, 847_343_784);
    }

    #[test]
    fn parses_udp_and_reserved_identities() {
        let dns = parse_line(DNS_QUERY).unwrap();
        assert_eq!(dns.proto, Proto::Udp);
        assert_eq!(dns.dst.port, 53);
        assert_eq!(dns.flags, TcpFlags::default());

        let probe = parse_line(PROBE_FROM_NODE).unwrap();
        assert_eq!(probe.src_ep.identity, 1);
        assert!(probe.src_ep.pod.is_empty());
    }

    #[test]
    fn keeps_drop_reasons_and_skips_what_it_cannot_place() {
        let dropped = r#"{"flow":{"time":"2026-11-26T22:32:35.000000001Z","verdict":"DROPPED","drop_reason_desc":"POLICY_DENIED","IP":{"source":"10.48.0.69","destination":"10.48.0.12"},"l4":{"TCP":{"source_port":1,"destination_port":81,"flags":{"SYN":true}}},"source":{"identity":2},"destination":{"identity":3}}}"#;
        let f = parse_line(dropped).unwrap();
        assert_eq!(f.verdict, Verdict::Dropped);
        assert_eq!(f.drop_reason.as_deref(), Some("POLICY_DENIED"));
        assert!(!f.is_reply);

        // ICMP, IPv6 and junk are not part of the map
        let icmp = r#"{"flow":{"time":"2026-11-26T22:32:35Z","IP":{"source":"10.0.0.1","destination":"10.0.0.2"},"l4":{"ICMPv4":{"type":8}}}}"#;
        let v6 = r#"{"flow":{"time":"2026-11-26T22:32:35Z","IP":{"source":"fd00::1","destination":"fd00::2"},"l4":{"TCP":{"source_port":1,"destination_port":2}}}}"#;
        assert!(parse_line(icmp).is_none());
        assert!(parse_line(v6).is_none());
        assert!(parse_line("not json").is_none());
        assert!(parse_line("{}").is_none());
    }
}
