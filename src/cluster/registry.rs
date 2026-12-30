//! Persisted per-cluster index registry.
//!
//! Each cluster gets a stable small integer used to derive non-overlapping
//! pod/service CIDRs. The index must be persisted (not hashed from the name)
//! so two clusters can never silently collide on the same subnet.

use anyhow::{Context, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use super::ClusterConfig;

/// Highest index that still yields a valid `10.{42+2i}.0.0/16` pair
pub const MAX_INDEX: u16 = 100;

fn registry_path() -> PathBuf {
    ClusterConfig::state_dir().join("clusters.json")
}

/// The registry, or an error that says how to get it back. The indices of
/// existing clusters are in their containers' arguments, so it can be rewritten.
fn load(path: &Path) -> Result<BTreeMap<String, u16>> {
    read_state(path).with_context(|| {
        format!(
            "The cluster registry {} cannot be used, and k3dev left it as it is: with a new one, \
             existing clusters would get other networks and ports. Restore the file, or write it \
             again as {{\"<cluster>\": <index>, ...}}. An existing cluster's index is (N - 42) / 2, \
             with N from the --cluster-cidr=10.N.0.0/16 that `docker inspect <cluster>-server` \
             shows. Delete the file only if there are no clusters",
            path.display()
        )
    })
}

/// Read a JSON state file. Only a missing one counts as empty: a write replaces
/// the whole file, so taking one that cannot be used for an empty one would
/// lose everything it records.
pub(super) fn read_state<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(serde_json::from_str(&content)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}

/// Write a JSON state file atomically (temp file + rename), so that neither a
/// crash nor a full disk leaves half of it. Synced before the rename: a
/// filesystem may otherwise persist the new name before the content.
pub(super) fn write_state<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let json = serde_json::to_string_pretty(value)?;
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::File::create(&tmp)
        .and_then(|mut file| {
            file.write_all(json.as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
        .with_context(|| format!("Failed to write {}", path.display()))
}

/// Hold an exclusive lock on a JSON state file under `~/.k3dev` for one
/// read-modify-write; it is released when the returned file is dropped.
///
/// Without it, two k3dev processes updating the file at the same moment both
/// read the same map and the second write drops the first's change — here, two
/// clusters handed the same lowest free index and so one set of CIDRs. The lock
/// is taken on a sidecar file because the state file is replaced by rename, and
/// a lock on the replaced inode would not cover the new one.
///
/// Best effort: if the lock cannot be taken the caller proceeds unlocked, as
/// before, rather than failing cluster start over a bookkeeping file.
pub(super) fn lock_file(data_path: &Path) -> Option<std::fs::File> {
    let path = data_path.with_extension("json.lock");
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| {
            tracing::warn!(error = %e, path = %path.display(), "Failed to open state file lock");
        })
        .ok()?;
    if let Err(e) = file.lock() {
        tracing::warn!(error = %e, path = %path.display(), "Failed to lock state file");
        return None;
    }
    Some(file)
}

/// Lowest index not already reserved, capped at [`MAX_INDEX`].
fn lowest_free(used: &[u16]) -> u16 {
    (0..=MAX_INDEX)
        .find(|i| !used.contains(i))
        .unwrap_or(MAX_INDEX)
}

/// The index `map` records for `cluster_name`, else the one it would be given
fn index_in(map: &BTreeMap<String, u16>, cluster_name: &str) -> u16 {
    map.get(cluster_name).copied().unwrap_or_else(|| {
        let used: Vec<u16> = map.values().copied().collect();
        lowest_free(&used)
    })
}

/// The index of `cluster_name`, without recording it for a cluster that has
/// none yet: for callers that do not bring a cluster up.
pub fn lookup_index(cluster_name: &str) -> Result<u16> {
    Ok(index_in(&load(&registry_path())?, cluster_name))
}

/// Resolve the index for `cluster_name`, allocating the lowest free one on
/// first use. Called once at config construction, so blocking I/O is fine.
pub fn resolve_index(cluster_name: &str) -> Result<u16> {
    resolve_index_in(&registry_path(), cluster_name)
}

fn resolve_index_in(path: &Path, cluster_name: &str) -> Result<u16> {
    let _lock = lock_file(path);
    let mut map = load(path)?;
    let index = index_in(&map, cluster_name);
    if map.insert(cluster_name.to_string(), index).is_none() {
        write_state(path, &map)?;
    }
    Ok(index)
}

/// Record a hand-pinned `cluster_index` so that auto-allocation for other
/// clusters avoids it. Without this an index pinned in a config file is
/// invisible here and the next cluster is handed the same one, which means two
/// clusters on identical pod/service CIDRs.
///
/// Out-of-range values are clamped: `42 + 2 * index` has to stay a valid octet,
/// and in a debug build it would otherwise overflow.
pub fn reserve_index(cluster_name: &str, index: u16) -> Result<u16> {
    let index = if index > MAX_INDEX {
        tracing::warn!(
            cluster = %cluster_name,
            requested = index,
            max = MAX_INDEX,
            "cluster_index out of range, clamping"
        );
        MAX_INDEX
    } else {
        index
    };

    let path = registry_path();
    let _lock = lock_file(&path);
    let mut map = load(&path)?;
    if map.get(cluster_name) != Some(&index) {
        map.insert(cluster_name.to_string(), index);
        write_state(&path, &map)?;
    }
    Ok(index)
}

/// Record the index of every cluster that exists, as `found` in its container.
///
/// A registry can be without them: written by a k3dev that kept none, or lost.
/// The next cluster would then be given an index that is taken, and with it
/// the networks and the API port of a cluster that is there. A cluster
/// recorded on such an index without a container of its own is moved off it.
pub fn adopt_existing(found: &BTreeMap<String, u16>) -> Result<()> {
    adopt_existing_in(&registry_path(), found)
}

fn adopt_existing_in(path: &Path, found: &BTreeMap<String, u16>) -> Result<()> {
    if found.is_empty() {
        return Ok(());
    }
    let _lock = lock_file(path);
    let mut map = load(path)?;
    let before = map.clone();

    for (cluster, index) in found {
        map.insert(cluster.clone(), *index);
    }
    let displaced: Vec<String> = map
        .iter()
        .filter(|(cluster, index)| {
            !found.contains_key(*cluster) && found.values().any(|taken| taken == *index)
        })
        .map(|(cluster, _)| cluster.clone())
        .collect();
    for cluster in displaced {
        let used: Vec<u16> = map.values().copied().collect();
        map.insert(cluster, lowest_free(&used));
    }

    if map != before {
        write_state(path, &map)?;
    }
    Ok(())
}

/// Every known cluster name → index reservation.
pub fn all() -> Result<BTreeMap<String, u16>> {
    load(&registry_path())
}

/// Drop a cluster's index reservation (called on `delete`). The cluster is gone
/// by then, so a registry that cannot be updated is only logged.
pub fn release_index(cluster_name: &str) {
    if let Err(e) = release_index_in(&registry_path(), cluster_name) {
        tracing::warn!("Failed to release the index of {}: {:#}", cluster_name, e);
    }
}

fn release_index_in(path: &Path, cluster_name: &str) -> Result<()> {
    let _lock = lock_file(path);
    let mut map = load(path)?;
    if map.remove(cluster_name).is_some() {
        write_state(path, &map)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The allocator must never hand out an index that is already taken —
    /// including one another cluster pinned by hand in its config file, which
    /// is why pinned indices are written to the registry too.
    #[test]
    fn lowest_free_index_skips_every_reservation() {
        assert_eq!(lowest_free(&[]), 0);
        assert_eq!(lowest_free(&[0, 2]), 1);
        assert_eq!(lowest_free(&[1, 0]), 2);
        // Exhausted: never returns an index that would overflow the octet
        let all: Vec<u16> = (0..=MAX_INDEX).collect();
        assert_eq!(lowest_free(&all), MAX_INDEX);
    }

    /// A registry file of its own for one test
    fn temp_registry(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("k3dev-registry-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("clusters.json")
    }

    #[test]
    fn a_damaged_registry_is_refused_and_left_as_it_is() {
        let path = temp_registry("damaged");
        let damaged: [&[u8]; 6] = [
            b"",
            b"not json",
            b"{\"alpha\": 0, \"be",
            b"{\"alpha\": \"zero\"}",
            b"[]",
            b"{\"alpha\": 0}\xff",
        ];
        for content in damaged {
            std::fs::write(&path, content).unwrap();

            let error = format!("{:#}", resolve_index_in(&path, "gamma").unwrap_err());
            assert!(error.contains(&path.display().to_string()), "{error}");
            assert!(release_index_in(&path, "alpha").is_err());
            assert_eq!(std::fs::read(&path).unwrap(), content);
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A directory in its place fails to read for any user; root, whom tests
    /// may run as, reads a file whatever its mode.
    #[test]
    fn an_unreadable_registry_is_refused() {
        let path = temp_registry("unreadable");
        std::fs::create_dir(&path).unwrap();
        assert!(resolve_index_in(&path, "gamma").is_err());
        assert!(path.is_dir());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_missing_registry_is_an_empty_one() {
        let path = temp_registry("missing");
        assert_eq!(resolve_index_in(&path, "alpha").unwrap(), 0);
        assert_eq!(resolve_index_in(&path, "beta").unwrap(), 1);
        release_index_in(&path, "alpha").unwrap();
        assert_eq!(load(&path).unwrap(), BTreeMap::from([("beta".into(), 1)]));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_failed_write_keeps_the_old_file_and_leaves_no_other() {
        let path = temp_registry("write");
        // A directory cannot be replaced by a rename of a file
        std::fs::create_dir_all(path.join("kept")).unwrap();
        assert!(write_state(&path, &BTreeMap::from([("alpha", 0)])).is_err());
        assert!(path.join("kept").exists());
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_cluster_that_exists_keeps_its_index_and_one_that_does_not_makes_way() {
        let path = temp_registry("adopt");
        // "new" was given the lowest free index of a registry that had lost
        // "old", whose container still runs on it
        resolve_index_in(&path, "new").unwrap();
        resolve_index_in(&path, "other").unwrap();
        let found = BTreeMap::from([("old".to_string(), 0)]);
        adopt_existing_in(&path, &found).unwrap();

        let map = load(&path).unwrap();
        assert_eq!(map["old"], 0);
        assert_eq!(map["other"], 1);
        assert_eq!(map["new"], 2);

        // Nothing to do the second time
        adopt_existing_in(&path, &found).unwrap();
        assert_eq!(load(&path).unwrap(), map);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_recorded_index_wins_over_the_lowest_free_one() {
        let map = BTreeMap::from([("a".to_string(), 0), ("b".to_string(), 4)]);
        assert_eq!(index_in(&map, "b"), 4);
        assert_eq!(index_in(&map, "new"), 1);
    }
}
