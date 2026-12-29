//! Persisted cluster → config-file map.
//!
//! A k3dev cluster is defined by a whole config file (menu, hooks, info blocks,
//! ports), not just a kube context, so switching clusters at runtime means
//! finding the YAML that defines the target. Nothing else on disk records that
//! link, so every config the TUI opens, or the CLI starts or restarts a
//! cluster from, is remembered here.
//!
//! Kept separate from `clusters.json` on purpose: that file pins each cluster's
//! CIDR index, and nothing runs without it once it is damaged. This one is pure
//! UI convenience — losing it only shortens the switcher list.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{registry, ClusterConfig};

/// What the switcher needs to render and open one cluster
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigEntry {
    pub config_path: PathBuf,
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub api_port: u16,
    /// Unix seconds, used to order the switcher most-recent-first
    #[serde(default)]
    pub last_used: u64,
}

fn registry_path() -> PathBuf {
    ClusterConfig::state_dir().join("configs.json")
}

fn load(path: &Path) -> Result<BTreeMap<String, ConfigEntry>> {
    registry::read_state(path).with_context(|| {
        format!(
            "The list of cluster configs {} cannot be used, and k3dev left it as it is. Repair \
             it, or delete it: opening or starting a cluster lists that cluster again",
            path.display()
        )
    })
}

/// Every recorded cluster, name → config entry.
pub fn all() -> Result<BTreeMap<String, ConfigEntry>> {
    load(&registry_path())
}

/// Remember which config file defines `cluster_name`. Nothing about a cluster
/// follows from this file, so callers report an error and carry on.
///
/// The path is absolutised: the switcher may be opened from a different working
/// directory than the one the config was originally loaded from.
pub fn record(cluster_name: &str, config_path: &Path, domain: &str, api_port: u16) -> Result<()> {
    record_in(
        &registry_path(),
        cluster_name,
        config_path,
        domain,
        api_port,
    )
}

fn record_in(
    path: &Path,
    cluster_name: &str,
    config_path: &Path,
    domain: &str,
    api_port: u16,
) -> Result<()> {
    let config_path =
        std::fs::canonicalize(config_path).unwrap_or_else(|_| config_path.to_path_buf());
    let last_used = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let _lock = registry::lock_file(path);
    let mut map = load(path)?;
    map.insert(
        cluster_name.to_string(),
        ConfigEntry {
            config_path,
            domain: domain.to_string(),
            api_port,
            last_used,
        },
    );
    registry::write_state(path, &map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_damaged_list_is_refused_and_left_as_it_is() {
        let dir = std::env::temp_dir().join(format!("k3dev-configs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("configs.json");
        let record = |name| record_in(&path, name, Path::new("/project/k3dev.yml"), "a.dev", 6443);

        for content in ["", "not json", "{\"alpha\": {\"config_pa"] {
            std::fs::write(&path, content).unwrap();
            let error = format!("{:#}", record("alpha").unwrap_err());
            assert!(error.contains(&path.display().to_string()), "{error}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        }

        std::fs::remove_file(&path).unwrap();
        record("alpha").unwrap();
        record("beta").unwrap();
        assert!(load(&path).unwrap().keys().eq(["alpha", "beta"]));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
