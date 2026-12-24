//! The node's pod address range.

use std::fmt;
use std::net::Ipv4Addr;
use std::str::FromStr;

/// `a.b.c.0/24`: the node's pods get .2 to .254, the node itself is .1. The
/// kubelet stops at 110 pods, so one /24 is plenty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PodRange {
    base: u32,
}

impl PodRange {
    /// The node's own address on the pod network
    pub fn gateway(self) -> Ipv4Addr {
        Ipv4Addr::from(self.base + 1)
    }

    /// Every address a pod can get
    pub fn hosts(self) -> impl Iterator<Item = Ipv4Addr> {
        (2..=254).map(move |i| Ipv4Addr::from(self.base + i))
    }

    /// Whether `ip` is a pod's address (the gateway is the node's)
    pub fn is_pod(self, ip: Ipv4Addr) -> bool {
        let ip = u32::from(ip);
        ip & 0xffff_ff00 == self.base && (2..=254).contains(&(ip & 0xff))
    }
}

impl FromStr for PodRange {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let base = s
            .strip_suffix("/24")
            .and_then(|ip| ip.parse::<Ipv4Addr>().ok())
            .map(u32::from)
            .filter(|ip| ip & 0xff == 0)
            .ok_or_else(|| format!("'{}' is not an a.b.c.0/24 range", s))?;
        Ok(Self { base })
    }
}

impl fmt::Display for PodRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/24", Ipv4Addr::from(self.base))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_the_range_into_node_and_pods() {
        let r: PodRange = "10.44.0.0/24".parse().unwrap();
        assert_eq!(r.to_string(), "10.44.0.0/24");
        assert_eq!(r.gateway(), Ipv4Addr::new(10, 44, 0, 1));
        assert_eq!(r.hosts().count(), 253);
        assert!(r.is_pod(Ipv4Addr::new(10, 44, 0, 2)));
        assert!(!r.is_pod(r.gateway()));
        assert!(!r.is_pod(Ipv4Addr::new(10, 44, 0, 255)));
        assert!(!r.is_pod(Ipv4Addr::new(10, 44, 1, 2)));
    }

    #[test]
    fn rejects_other_ranges() {
        for bad in ["10.44.0.0/16", "10.44.0.5/24", "fd00::/24", "x", ""] {
            assert!(bad.parse::<PodRange>().is_err(), "{}", bad);
        }
    }
}
