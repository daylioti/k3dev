//! Which workload a pod belongs to, so recordings compare workload to
//! workload even after a redeploy renamed every pod.

use std::collections::HashMap;

use anyhow::{Context, Result};
use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, ListParams};

use crate::k8s::K8sClient;

use super::sampler::UNKNOWN_POD;

/// Key of pods the agent couldn't name
pub const UNATTRIBUTED: &str = "(unattributed)";

/// `namespace/Kind/name`
pub fn workload_key(namespace: &str, kind: &str, name: &str) -> String {
    format!("{}/{}/{}", namespace, kind, name)
}

/// (namespace, kind, name) of a key; the whole key as the name for
/// `UNATTRIBUTED` and anything else not in `workload_key`'s form
pub fn split_key(key: &str) -> (&str, &str, &str) {
    let mut parts = key.splitn(3, '/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(namespace), Some(kind), Some(name)) => (namespace, kind, name),
        _ => ("", "", key),
    }
}

/// The pod's owning workload as (kind, name): a ReplicaSet's pods belong to
/// its Deployment, other owners (StatefulSet, DaemonSet, Job…) own theirs
/// directly, and a pod nothing owns is its own workload.
pub fn owner_of(pod: &Pod) -> (String, String) {
    let meta = &pod.metadata;
    let owner = meta.owner_references.as_ref().and_then(|refs| {
        refs.iter()
            .find(|r| r.controller == Some(true))
            .or_else(|| refs.first())
    });
    let Some(owner) = owner else {
        return ("Pod".to_string(), meta.name.clone().unwrap_or_default());
    };
    // A Deployment names its ReplicaSets `<deployment>-<pod-template-hash>`
    let hash = meta
        .labels
        .as_ref()
        .and_then(|l| l.get("pod-template-hash"));
    if owner.kind == "ReplicaSet" {
        if let Some(deployment) = hash.and_then(|h| owner.name.strip_suffix(&format!("-{}", h))) {
            return ("Deployment".to_string(), deployment.to_string());
        }
    }
    (owner.kind.clone(), owner.name.clone())
}

/// Pod → workload key for one cluster
#[derive(Debug, Clone, Default)]
pub struct Owners {
    /// (namespace, pod) → key
    map: HashMap<(String, String), String>,
}

impl Owners {
    pub fn from_pods(pods: &[Pod]) -> Self {
        let map = pods
            .iter()
            .filter_map(|pod| {
                let namespace = pod.metadata.namespace.clone()?;
                let name = pod.metadata.name.clone()?;
                let (kind, owner) = owner_of(pod);
                let key = workload_key(&namespace, &kind, &owner);
                Some(((namespace, name), key))
            })
            .collect();
        Self { map }
    }

    /// Every pod's owner, from the Kubernetes API
    pub async fn load(client: &K8sClient) -> Result<Self> {
        let pods: Api<Pod> = Api::all(client.client().clone());
        let list = pods
            .list(&ListParams::default())
            .await
            .context("Failed to list pods")?;
        Ok(Self::from_pods(&list.items))
    }

    /// Take in a newer pod list. Pods only the old one had keep their owner:
    /// one can be gone from the API while its containers still shut down.
    pub fn add(&mut self, newer: Owners) {
        self.map.extend(newer.map);
    }

    pub fn key(&self, namespace: &str, pod: &str) -> String {
        if pod == UNKNOWN_POD {
            return UNATTRIBUTED.to_string();
        }
        self.map
            .get(&(namespace.to_string(), pod.to_string()))
            .cloned()
            .unwrap_or_else(|| workload_key(namespace, "Pod", pod))
    }

    /// The API listed this pod (pods the agent couldn't name count as known)
    pub fn knows(&self, namespace: &str, pod: &str) -> bool {
        pod == UNKNOWN_POD
            || self
                .map
                .contains_key(&(namespace.to_string(), pod.to_string()))
    }
}

#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;

    /// Owners of pods in namespace `shop`: (pod, kind, name)
    pub fn owners_for(pods: &[(&str, &str, &str)]) -> Owners {
        Owners {
            map: pods
                .iter()
                .map(|(pod, kind, name)| {
                    (
                        ("shop".to_string(), pod.to_string()),
                        workload_key("shop", kind, name),
                    )
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};
    use std::collections::BTreeMap;

    fn pod(ns: &str, name: &str, owner: Option<(&str, &str)>, hash: Option<&str>) -> Pod {
        Pod {
            metadata: ObjectMeta {
                namespace: Some(ns.into()),
                name: Some(name.into()),
                owner_references: owner.map(|(kind, name)| {
                    vec![OwnerReference {
                        kind: kind.into(),
                        name: name.into(),
                        controller: Some(true),
                        ..Default::default()
                    }]
                }),
                labels: hash.map(|h| BTreeMap::from([("pod-template-hash".into(), h.into())])),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn replicaset_pod_maps_to_deployment() {
        let p = pod(
            "shop",
            "api-7f9c6d8b5-x2x9z",
            Some(("ReplicaSet", "api-7f9c6d8b5")),
            Some("7f9c6d8b5"),
        );
        assert_eq!(owner_of(&p), ("Deployment".into(), "api".into()));
    }

    #[test]
    fn replicaset_without_template_hash_stays_a_replicaset() {
        let p = pod("shop", "rs-abcde", Some(("ReplicaSet", "rs")), None);
        assert_eq!(owner_of(&p), ("ReplicaSet".into(), "rs".into()));
    }

    #[test]
    fn statefulset_pod_keeps_owner() {
        let p = pod("db", "pg-0", Some(("StatefulSet", "pg")), None);
        assert_eq!(owner_of(&p), ("StatefulSet".into(), "pg".into()));
    }

    #[test]
    fn a_pod_gone_from_the_api_keeps_its_owner() {
        let mut owners = tests_support::owners_for(&[("api-1", "Deployment", "api")]);
        owners.add(tests_support::owners_for(&[("api-2", "Deployment", "api")]));
        assert_eq!(owners.key("shop", "api-1"), "shop/Deployment/api");
        assert_eq!(owners.key("shop", "api-2"), "shop/Deployment/api");
    }

    #[test]
    fn bare_pod_is_its_own_workload() {
        let p = pod("default", "probe", None, None);
        assert_eq!(owner_of(&p), ("Pod".into(), "probe".into()));
    }

    #[test]
    fn owners_key_pods_and_fall_back_to_the_pod() {
        let owners = Owners::from_pods(&[pod(
            "shop",
            "api-7f9c6d8b5-x2x9z",
            Some(("ReplicaSet", "api-7f9c6d8b5")),
            Some("7f9c6d8b5"),
        )]);
        assert_eq!(
            owners.key("shop", "api-7f9c6d8b5-x2x9z"),
            "shop/Deployment/api"
        );
        assert!(owners.knows("shop", "api-7f9c6d8b5-x2x9z"));
        assert_eq!(owners.key("shop", "new-pod"), "shop/Pod/new-pod");
        assert!(!owners.knows("shop", "new-pod"));
    }

    #[test]
    fn unknown_pod_is_unattributed() {
        let owners = Owners::default();
        assert_eq!(owners.key(UNKNOWN_POD, UNKNOWN_POD), UNATTRIBUTED);
        assert!(owners.knows(UNKNOWN_POD, UNKNOWN_POD));
    }

    #[test]
    fn split_key_round_trips() {
        assert_eq!(
            split_key(&workload_key("shop", "Deployment", "api")),
            ("shop", "Deployment", "api")
        );
        assert_eq!(split_key(UNATTRIBUTED), ("", "", UNATTRIBUTED));
    }
}
