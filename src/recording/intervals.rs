//! Two consecutive agent samples → one interval: what the cluster, its
//! system part and each workload used in between. Cumulative counters become
//! deltas (exact whatever the interval), gauges are taken at the interval's
//! end.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use super::sampler::{ContainerSample, PodSample, Sample, UNKNOWN_POD};
use super::workloads::Owners;

/// Usage over one interval
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    /// CPU time, µs
    pub cpu_us: u64,
    /// Time throttled by a CPU limit, µs
    #[serde(default)]
    pub thr_us: u64,
    /// CPU limit enforcement periods, and how many of them throttled
    #[serde(default)]
    pub periods: u64,
    #[serde(default)]
    pub throttled: u64,
    /// Working set at the interval's end, bytes
    pub ws: u64,
    /// Highest memory use during the interval (page cache included), bytes.
    /// For a workload: its largest pod's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rd: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wr: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rx: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx: Option<u64>,
    #[serde(default)]
    pub oom: u64,
    #[serde(default)]
    pub restarts: u32,
    /// Pods at the interval's end
    #[serde(default)]
    pub pods: u32,
}

/// One line of samples.jsonl
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Interval {
    /// End of the interval, seconds since the window opened
    pub t: f64,
    /// Length, seconds
    pub dt: f64,
    /// Everything under the cluster's cgroup
    pub cluster: Usage,
    /// The cluster minus its pods: the k3s server and the agent
    pub system: Usage,
    /// By workload key (`namespace/Kind/name`)
    pub workloads: BTreeMap<String, Usage>,
}

/// What happened between `prev` and `cur`. None when `cur` isn't later.
/// `start_ts` is the timestamp of the sample that opened the window.
///
/// A pod or container missing from `prev` was created after it, so all of
/// its counters fall in this interval. One missing from `cur` is gone; what
/// it used since `prev` is lost to its workload but not to `cluster`, whose
/// cgroup counts every child it ever had.
pub fn interval(prev: &Sample, cur: &Sample, start_ts: u64, owners: &Owners) -> Option<Interval> {
    if cur.ts <= prev.ts {
        return None;
    }

    let mut workloads: BTreeMap<String, Usage> = BTreeMap::new();

    let prev_pods: HashMap<&str, &PodSample> =
        prev.pods.iter().map(|p| (p.dir.as_str(), p)).collect();
    for pod in &cur.pods {
        let before = prev_pods.get(pod.dir.as_str());
        let g = &pod.group;
        let pg = before.map(|p| &p.group);
        let w = workloads.entry(owners.key(&pod.ns, &pod.pod)).or_default();
        w.cpu_us += counter(g.cpu, pg.map(|p| p.cpu));
        w.ws += g.working_set();
        w.peak = max_opt(w.peak, gauge(g.pk));
        w.rd = add_opt(w.rd, optional(g.rd, pg.map(|p| p.rd)));
        w.wr = add_opt(w.wr, optional(g.wr, pg.map(|p| p.wr)));
        w.rx = add_opt(w.rx, optional(pod.rx, before.map(|p| p.rx)));
        w.tx = add_opt(w.tx, optional(pod.tx, before.map(|p| p.tx)));
        w.oom += optional(g.oom, pg.map(|p| p.oom)).unwrap_or(0);
        w.pods += 1;
    }

    // Throttling is accounted where the limit is: on each container
    let prev_containers: HashMap<&str, &ContainerSample> =
        prev.containers.iter().map(|c| (c.id.as_str(), c)).collect();
    for c in cur.containers.iter().filter(|c| c.pod != UNKNOWN_POD) {
        // One that had no name yet wasn't counted, so it is new here
        let before = prev_containers
            .get(c.id.as_str())
            .filter(|p| p.pod != UNKNOWN_POD);
        let w = workloads.entry(owners.key(&c.ns, &c.pod)).or_default();
        w.thr_us += counter(c.thr, before.map(|p| p.thr));
        w.periods += counter(c.nrp, before.map(|p| p.nrp));
        w.throttled += counter(c.nrt, before.map(|p| p.nrt));
        // A container first seen now that is not its first run restarted
        // in this interval; init and app containers starting are attempt 0
        if before.is_none() && c.at > 0 {
            w.restarts += 1;
        }
    }

    let (root, kp) = (&cur.root, &cur.kp);
    let (proot, pkp) = (&prev.root, &prev.kp);
    let cluster = Usage {
        cpu_us: counter(root.cpu, Some(proot.cpu)),
        thr_us: counter(root.thr, Some(proot.thr)),
        periods: counter(root.nrp, Some(proot.nrp)),
        throttled: counter(root.nrt, Some(proot.nrt)),
        ws: root.working_set(),
        peak: gauge(root.pk),
        rd: optional(root.rd, Some(proot.rd)),
        wr: optional(root.wr, Some(proot.wr)),
        // Pod-to-pod traffic would count twice, once at each end
        rx: None,
        tx: None,
        oom: optional(root.oom, Some(proot.oom)).unwrap_or(0),
        restarts: workloads.values().map(|w| w.restarts).sum(),
        pods: cur.pods.len() as u32,
    };
    let pods_rd = optional(kp.rd, Some(pkp.rd));
    let pods_wr = optional(kp.wr, Some(pkp.wr));
    let system = Usage {
        cpu_us: cluster
            .cpu_us
            .saturating_sub(counter(kp.cpu, Some(pkp.cpu))),
        ws: root.working_set().saturating_sub(kp.working_set()),
        rd: cluster.rd.zip(pods_rd).map(|(a, b)| a.saturating_sub(b)),
        wr: cluster.wr.zip(pods_wr).map(|(a, b)| a.saturating_sub(b)),
        ..Usage::default()
    };

    Some(Interval {
        t: cur.ts.saturating_sub(start_ts) as f64 / 1e6,
        dt: (cur.ts - prev.ts) as f64 / 1e6,
        cluster,
        system,
        workloads,
    })
}

/// Growth of a cumulative counter; from zero for a cgroup new since `prev`.
/// A counter can't shrink, so a smaller value (a different cgroup that took
/// the name) counts from zero too.
fn counter(cur: u64, prev: Option<u64>) -> u64 {
    match prev {
        Some(p) if cur >= p => cur - p,
        _ => cur,
    }
}

/// `counter` for a value the agent may not have (-1)
fn optional(cur: i64, prev: Option<i64>) -> Option<u64> {
    if cur < 0 {
        return None;
    }
    match prev {
        Some(p) if p < 0 => None,
        p => Some(counter(cur as u64, p.map(|p| p as u64))),
    }
}

fn gauge(value: i64) -> Option<u64> {
    (value >= 0).then_some(value as u64)
}

fn add_opt(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
    }
}

fn max_opt(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::recording::sampler::{ContainerSample, Group, PodSample};

    pub fn group(cpu: u64, mem: u64) -> Group {
        Group {
            cpu,
            mem,
            ..Group::default()
        }
    }

    pub fn pod(dir: &str, name: &str, cpu: u64, mem: u64) -> PodSample {
        PodSample {
            dir: dir.into(),
            pod: name.into(),
            ns: "shop".into(),
            group: group(cpu, mem),
            rx: -1,
            tx: -1,
        }
    }

    pub fn container(id: &str, pod: &str, pd: &str) -> ContainerSample {
        ContainerSample {
            id: id.into(),
            pod: pod.into(),
            ns: "shop".into(),
            thr: 0,
            nrp: 0,
            nrt: 0,
            pd: pd.into(),
            at: 0,
        }
    }

    pub fn sample(ts: u64, root: Group, kp: Group, pods: Vec<PodSample>) -> Sample {
        let containers = pods
            .iter()
            .map(|p| container(&format!("c-{}", p.dir), &p.pod, &p.dir))
            .collect();
        Sample {
            ts,
            rq: false,
            nl: false,
            root,
            kp,
            pods,
            containers,
        }
    }

    const SEC: u64 = 1_000_000;

    #[test]
    fn cluster_cpu_is_root_counter_delta() {
        let a = sample(10 * SEC, group(5 * SEC, 100), group(0, 0), vec![]);
        let b = sample(12 * SEC, group(8 * SEC, 300), group(0, 0), vec![]);
        let iv = interval(&a, &b, 10 * SEC, &Owners::default()).unwrap();
        assert_eq!(iv.cluster.cpu_us, 3 * SEC);
        assert_eq!(iv.cluster.ws, 300);
        assert_eq!(iv.dt, 2.0);
        assert_eq!(iv.t, 2.0);
    }

    #[test]
    fn interval_needs_a_later_sample() {
        let a = sample(10 * SEC, group(0, 0), group(0, 0), vec![]);
        assert!(interval(&a, &a, 10 * SEC, &Owners::default()).is_none());
    }

    #[test]
    fn system_is_root_minus_pods_subtree() {
        let a = sample(SEC, group(10 * SEC, 0), group(6 * SEC, 0), vec![]);
        let b = sample(2 * SEC, group(13 * SEC, 900), group(8 * SEC, 600), vec![]);
        let iv = interval(&a, &b, SEC, &Owners::default()).unwrap();
        assert_eq!(iv.system.cpu_us, SEC);
        assert_eq!(iv.system.ws, 300);
    }

    #[test]
    fn pods_without_a_known_owner_are_their_own_workload() {
        let mut p1 = pod("pod1", "api-1", 2 * SEC, 100);
        let mut p2 = pod("pod2", "api-2", 4 * SEC, 200);
        let a = sample(SEC, group(0, 0), group(0, 0), vec![p1.clone(), p2.clone()]);
        p1.group.cpu = 3 * SEC;
        p1.group.pk = 150;
        p2.group.cpu = 6 * SEC;
        p2.group.pk = 250;
        let b = sample(2 * SEC, group(0, 0), group(0, 0), vec![p1, p2]);
        let iv = interval(&a, &b, SEC, &Owners::default()).unwrap();
        // No owner known: each pod is its own workload
        assert_eq!(iv.workloads.len(), 2);
        let api1 = &iv.workloads["shop/Pod/api-1"];
        assert_eq!(api1.cpu_us, SEC);
        assert_eq!(api1.peak, Some(150));
        assert_eq!(api1.pods, 1);
    }

    #[test]
    fn workload_sums_replicas_and_takes_largest_pod_peak() {
        use crate::recording::workloads::tests_support::owners_for;
        let owners = owners_for(&[
            ("api-1", "Deployment", "api"),
            ("api-2", "Deployment", "api"),
        ]);
        let mut p1 = pod("pod1", "api-1", 2 * SEC, 100);
        let mut p2 = pod("pod2", "api-2", 4 * SEC, 200);
        let a = sample(SEC, group(0, 0), group(0, 0), vec![p1.clone(), p2.clone()]);
        p1.group.cpu = 3 * SEC;
        p1.group.pk = 150;
        p2.group.cpu = 6 * SEC;
        p2.group.pk = 250;
        let b = sample(2 * SEC, group(0, 0), group(0, 0), vec![p1, p2]);
        let iv = interval(&a, &b, SEC, &owners).unwrap();
        let api = &iv.workloads["shop/Deployment/api"];
        assert_eq!(api.cpu_us, 3 * SEC);
        assert_eq!(api.ws, 300);
        assert_eq!(api.peak, Some(250));
        assert_eq!(api.pods, 2);
    }

    #[test]
    fn pod_born_mid_window_counts_from_zero() {
        let a = sample(SEC, group(0, 0), group(0, 0), vec![]);
        let b = sample(
            2 * SEC,
            group(0, 0),
            group(0, 0),
            vec![pod("pod9", "job-1", SEC / 2, 10)],
        );
        let iv = interval(&a, &b, SEC, &Owners::default()).unwrap();
        assert_eq!(iv.workloads["shop/Pod/job-1"].cpu_us, SEC / 2);
    }

    #[test]
    fn deleted_pod_does_not_underflow() {
        let a = sample(
            SEC,
            group(9 * SEC, 0),
            group(5 * SEC, 0),
            vec![pod("pod1", "gone", 5 * SEC, 10)],
        );
        // Counters of a cgroup that went away can't go backwards into the
        // totals: the root still counts what the pod used
        let b = sample(2 * SEC, group(9 * SEC, 0), group(4 * SEC, 0), vec![]);
        let iv = interval(&a, &b, SEC, &Owners::default()).unwrap();
        assert!(iv.workloads.is_empty());
        assert_eq!(iv.cluster.cpu_us, 0);
        assert_eq!(iv.system.cpu_us, 0);
    }

    #[test]
    fn throttling_comes_from_containers() {
        let p = pod("pod1", "api-1", 0, 0);
        let mut a = sample(SEC, group(0, 0), group(0, 0), vec![p.clone()]);
        let mut b = sample(2 * SEC, group(0, 0), group(0, 0), vec![p]);
        a.containers[0].thr = 100;
        a.containers[0].nrp = 10;
        a.containers[0].nrt = 2;
        b.containers[0].thr = 400;
        b.containers[0].nrp = 20;
        b.containers[0].nrt = 7;
        let iv = interval(&a, &b, SEC, &Owners::default()).unwrap();
        let w = &iv.workloads["shop/Pod/api-1"];
        assert_eq!((w.thr_us, w.periods, w.throttled), (300, 10, 5));
    }

    #[test]
    fn a_container_run_again_is_a_restart() {
        let p = pod("pod1", "api-1", 0, 0);
        let a = sample(SEC, group(0, 0), group(0, 0), vec![p.clone()]);
        let mut b = sample(2 * SEC, group(0, 0), group(0, 0), vec![p]);
        b.containers[0].id = "c-restarted".into();
        b.containers[0].at = 1;
        // The pod's pause container is unnamed and isn't counted
        b.containers
            .push(container("pause-new", UNKNOWN_POD, "pod1"));
        let iv = interval(&a, &b, SEC, &Owners::default()).unwrap();
        assert_eq!(iv.workloads["shop/Pod/api-1"].restarts, 1);
        assert_eq!(iv.cluster.restarts, 1);
    }

    #[test]
    fn a_pod_starting_its_containers_is_not_a_restart() {
        // The sandbox is up before the app container (CNI, image pull), and
        // an init container runs before it: first runs, attempt 0
        let p = pod("pod1", "api-1", 0, 0);
        let mut a = sample(SEC, group(0, 0), group(0, 0), vec![p.clone()]);
        a.containers = vec![container("init", "api-1", "pod1")];
        let mut b = sample(2 * SEC, group(0, 0), group(0, 0), vec![p]);
        b.containers = vec![container("app", "api-1", "pod1")];
        let iv = interval(&a, &b, SEC, &Owners::default()).unwrap();
        assert_eq!(iv.workloads["shop/Pod/api-1"].restarts, 0);
    }

    #[test]
    fn a_new_pod_whose_container_already_restarted_counts_it() {
        let a = sample(SEC, group(0, 0), group(0, 0), vec![]);
        let mut b = sample(
            2 * SEC,
            group(0, 0),
            group(0, 0),
            vec![pod("pod2", "api-2", 0, 0)],
        );
        b.containers[0].at = 1;
        let iv = interval(&a, &b, SEC, &Owners::default()).unwrap();
        assert_eq!(iv.workloads["shop/Pod/api-2"].restarts, 1);
    }

    #[test]
    fn a_container_docker_had_not_listed_yet_still_counts_as_restarted() {
        let mut a = sample(
            SEC,
            group(0, 0),
            group(0, 0),
            vec![pod("pod1", "api-1", 0, 0)],
        );
        // Its cgroup was there, its name not yet
        a.containers = vec![container("c-new", UNKNOWN_POD, "pod1")];
        a.containers[0].thr = 5;
        let mut b = sample(
            2 * SEC,
            group(0, 0),
            group(0, 0),
            vec![pod("pod1", "api-1", 0, 0)],
        );
        b.containers = vec![container("c-new", "api-1", "pod1")];
        b.containers[0].at = 1;
        b.containers[0].thr = 7;
        let iv = interval(&a, &b, SEC, &Owners::default()).unwrap();
        assert_eq!(iv.workloads["shop/Pod/api-1"].restarts, 1);
        // Nothing of it was counted before
        assert_eq!(iv.workloads["shop/Pod/api-1"].thr_us, 7);
    }

    #[test]
    fn network_bytes_missed_in_one_sample_count_in_the_next() {
        let at = |ts, rx| {
            let mut p = pod("pod1", "api-1", 0, 0);
            (p.rx, p.tx) = (rx, rx);
            sample(ts, group(0, 0), group(0, 0), vec![p])
        };
        let a = at(SEC, 100);
        let mut b = at(2 * SEC, -1);
        b.keep_network_of(&a);
        let mut c = at(3 * SEC, 900);
        c.keep_network_of(&b);
        let owners = Owners::default();
        let rx = |p, c| interval(p, c, SEC, &owners).unwrap().workloads["shop/Pod/api-1"].rx;
        assert_eq!(rx(&a, &b), Some(0));
        assert_eq!(rx(&b, &c), Some(800));
        // A pod on the node's network never has counters
        let mut host = at(2 * SEC, -1);
        host.keep_network_of(&at(SEC, -1));
        assert_eq!(host.pods[0].rx, -1);
    }

    #[test]
    fn peak_unavailable_stays_none() {
        let a = sample(SEC, group(0, 0), group(0, 0), vec![pod("pod1", "x", 0, 0)]);
        let b = sample(
            2 * SEC,
            group(0, 0),
            group(0, 0),
            vec![pod("pod1", "x", 0, 0)],
        );
        let iv = interval(&a, &b, SEC, &Owners::default()).unwrap();
        assert_eq!(iv.cluster.peak, None);
        assert_eq!(iv.workloads["shop/Pod/x"].peak, None);
        assert_eq!(iv.workloads["shop/Pod/x"].rd, None);
    }

    #[test]
    fn network_and_io_are_deltas() {
        let mut p = pod("pod1", "x", 0, 0);
        p.rx = 1000;
        p.tx = 500;
        p.group.rd = 10;
        p.group.wr = 20;
        let a = sample(SEC, group(0, 0), group(0, 0), vec![p.clone()]);
        p.rx = 4000;
        p.tx = 700;
        p.group.rd = 15;
        p.group.wr = 120;
        let b = sample(2 * SEC, group(0, 0), group(0, 0), vec![p]);
        let iv = interval(&a, &b, SEC, &Owners::default()).unwrap();
        let w = &iv.workloads["shop/Pod/x"];
        assert_eq!((w.rx, w.tx), (Some(3000), Some(200)));
        assert_eq!((w.rd, w.wr), (Some(5), Some(100)));
    }

    #[test]
    fn shared_netns_pod_has_no_network() {
        let p = pod("pod1", "hostnet", 0, 0);
        let a = sample(SEC, group(0, 0), group(0, 0), vec![p.clone()]);
        let b = sample(2 * SEC, group(0, 0), group(0, 0), vec![p]);
        let iv = interval(&a, &b, SEC, &Owners::default()).unwrap();
        assert_eq!(iv.workloads["shop/Pod/hostnet"].rx, None);
    }

    #[test]
    fn oom_kills_are_counted() {
        let mut p = pod("pod1", "x", 0, 0);
        p.group.oom = 1;
        let a = sample(SEC, group(0, 0), group(0, 0), vec![p.clone()]);
        p.group.oom = 3;
        let b = sample(2 * SEC, group(0, 0), group(0, 0), vec![p]);
        let iv = interval(&a, &b, SEC, &Owners::default()).unwrap();
        assert_eq!(iv.workloads["shop/Pod/x"].oom, 2);
    }
}
