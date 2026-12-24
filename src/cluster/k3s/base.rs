//! The base snapshot baked into the k3dev k3s image
//!
//! The image pipeline starts a cluster, keeps the part of its datastore that is
//! the same for every cluster (CRDs, RBAC, installed Helm releases) and ships
//! it in the image, see `docker/base-snapshot/`. A new cluster starts from that
//! instead of an empty datastore, so Traefik is not installed again.
//!
//! It holds no keys, certificates, tokens, nodes or addresses: k3s creates
//! those on its first start, as it does without a base snapshot.
//!
//! An image without one (upstream `rancher/k3s`) starts empty.

use super::K3sManager;
use crate::cluster::config::ClusterConfig;

impl K3sManager {
    /// Where the image keeps the base snapshot
    const BASE_SNAPSHOT_DIR: &'static str = "/usr/local/share/k3dev-base";

    /// Objects still to be created in a cluster seeded from the base snapshot,
    /// relative to the rancher data dir. Gone once they exist.
    const BASE_PENDING_OBJECTS: &'static str = "server/k3dev-base-objects.yaml";

    /// Shell run before k3s starts in a new cluster's container: seed the
    /// datastore, unless the volume already holds one.
    ///
    /// The Helm releases in it are labelled with a hash that depends on the
    /// cluster's CIDRs, so the image has a sed script for each pair of them.
    /// Without the right labels k3s would install the charts again, which fails
    /// for some, so a pair it has no script for starts empty.
    pub(super) fn base_seed_script(config: &ClusterConfig) -> String {
        format!(
            "if [ -f {hashes} ] && [ ! -e {data}/server/db/state.db ]; then \
               mkdir -p {data}/server/db && chmod 700 {data}/server {data}/server/db && \
               cp {base}/objects.yaml {data}/{pending} && \
               sed -f {hashes} {base}/state.db > {data}/server/db/state.db.tmp && \
               chmod 600 {data}/server/db/state.db.tmp && \
               mv {data}/server/db/state.db.tmp {data}/server/db/state.db || exit 1; \
             fi; ",
            hashes = Self::base_hashes_path(config),
            base = Self::BASE_SNAPSHOT_DIR,
            data = Self::RANCHER_DATA_PATH,
            pending = Self::BASE_PENDING_OBJECTS,
        )
    }

    /// Script in the image with the Helm hashes for this cluster's CIDRs
    fn base_hashes_path(config: &ClusterConfig) -> String {
        format!(
            "{}/helm-hashes/{}.sed",
            Self::BASE_SNAPSHOT_DIR,
            format!("{}-{}", config.cluster_cidr(), config.service_cidr()).replace('/', "_")
        )
    }

    /// Shell run in the background next to k3s: create the seeded cluster's
    /// remaining objects once the API answers. These are the ones the base
    /// snapshot cannot hold, as a Service carries an address from the cluster's
    /// own range and a Deployment the status of pods that don't exist here.
    ///
    /// The field manager is Helm's own, so its upgrades keep owning them. Part
    /// of every start, so an interrupted first one is finished by the next.
    pub(super) fn base_objects_script() -> String {
        format!(
            "( f={data}/{pending}; while [ -f $f ]; do \
               /bin/kubectl --kubeconfig /etc/rancher/k3s/k3s.yaml apply --server-side \
                 --field-manager=helm --request-timeout=10s -f $f >/dev/null 2>&1 && rm -f $f || \
               sleep 0.3; \
             done ) & ",
            data = Self::RANCHER_DATA_PATH,
            pending = Self::BASE_PENDING_OBJECTS,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_are_valid_shell() {
        let script = format!(
            "{}{}true",
            K3sManager::base_seed_script(&ClusterConfig::default()),
            K3sManager::base_objects_script()
        );
        let status = std::process::Command::new("sh")
            .args(["-n", "-c", &script])
            .status()
            .unwrap();
        assert!(status.success(), "sh -n rejected: {}", script);
    }

    /// Run the seed script of the cluster at `index`, its paths moved under `root`
    fn seed_in(root: &std::path::Path, index: u16) {
        let root = root.to_str().unwrap();
        let config = ClusterConfig {
            cluster_index: index,
            ..ClusterConfig::default()
        };
        let script = K3sManager::base_seed_script(&config)
            .replace(K3sManager::BASE_SNAPSHOT_DIR, &format!("{root}/base"))
            .replace(K3sManager::RANCHER_DATA_PATH, &format!("{root}/data"));
        let status = std::process::Command::new("sh")
            .args(["-c", &script])
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn seeds_only_an_empty_volume() {
        let root = &std::env::temp_dir().join(format!("k3dev-base-seed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(root);
        std::fs::create_dir_all(root).unwrap();
        let db = root.join("data/server/db/state.db");
        let pending = root.join("data").join(K3sManager::BASE_PENDING_OBJECTS);

        // Upstream image: nothing to seed from
        seed_in(root, 1);
        assert!(!db.exists());

        let hashes = root.join("base/helm-hashes");
        std::fs::create_dir_all(&hashes).unwrap();
        std::fs::write(root.join("base/state.db"), "hash AAA").unwrap();
        std::fs::write(root.join("base/objects.yaml"), "objects").unwrap();
        std::fs::write(
            hashes.join("10.44.0.0_16-10.45.0.0_16.sed"),
            "s/AAA/BBB/g\n",
        )
        .unwrap();

        // No Helm hashes for the CIDRs of this index
        seed_in(root, 2);
        assert!(!db.exists());
        assert!(!pending.exists());

        seed_in(root, 1);
        assert_eq!(std::fs::read_to_string(&db).unwrap().trim_end(), "hash BBB");
        assert!(pending.exists());

        // The cluster's own state survives the next start of its container
        std::fs::write(&db, "cluster").unwrap();
        std::fs::remove_file(&pending).unwrap();
        seed_in(root, 1);
        assert_eq!(std::fs::read_to_string(&db).unwrap(), "cluster");
        assert!(!pending.exists());
        let _ = std::fs::remove_dir_all(root);
    }
}
