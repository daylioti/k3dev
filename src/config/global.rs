//! Global copies of cluster configs.
//!
//! A cluster is defined by a whole config file, usually a `k3dev.yml` kept in
//! its project. Starting a cluster from such a file keeps a copy of it in the
//! user config dir, one file per cluster name, so `k3dev start` can start any
//! cluster from any directory. Copies merge by cluster name: a new name adds a
//! file and leaves the others alone, and a name already there is replaced only
//! once the user agrees.
//!
//! A copy's first line records the file it came from. Hooks and host commands
//! resolve relative paths against the working directory, so a start from the
//! copy runs from that file's directory, as a start in the project would.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

use super::loader::{global_config_file, ConfigLoader};

const SOURCE_PREFIX: &str = "# k3dev: copied from ";
const NOTE: &str = "# Starting the cluster from that file offers to update this copy.";

/// A config `k3dev start` can pick outside a project
#[derive(Debug, Clone)]
pub struct GlobalConfig {
    pub cluster_name: String,
    pub domain: String,
    pub path: PathBuf,
    /// The file it was copied from; `None` for the global config file
    pub source: Option<PathBuf>,
}

/// How a cluster's copy compares with the config it would be copied from
#[derive(Debug, PartialEq)]
pub enum CopyState {
    /// The cluster has no copy yet
    Missing,
    /// The copy holds this config, copied from this file
    Current,
    Differs {
        /// The file the copy came from, when it is another one
        other_source: Option<PathBuf>,
        /// `None` when the content is the same; otherwise the top-level
        /// sections that differ, empty when only comments or formatting do
        changes: Option<Vec<String>>,
    },
}

/// Where the copies live: `<user config dir>/k3dev/clusters`
pub fn store_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("k3dev").join("clusters"))
}

/// Every config a start outside a project can pick: the copies, by cluster
/// name, then the global config file, if there is one.
pub fn all() -> Vec<GlobalConfig> {
    let mut configs = store_dir().map(|dir| list(&dir)).unwrap_or_default();
    configs.extend(global_config_file().map(|path| describe(&path)));
    configs
}

/// The copies in `dir`, ordered by cluster name
fn list(dir: &Path) -> Vec<GlobalConfig> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut configs: Vec<_> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("yml" | "yaml")
            )
        })
        .map(|path| describe(&path))
        .collect();
    configs.sort_by(|a, b| a.cluster_name.cmp(&b.cluster_name));
    configs
}

/// Name a config by the cluster it defines. One that does not parse is named
/// after its file, so it still shows up, and starting it reports the error.
fn describe(path: &Path) -> GlobalConfig {
    let loaded = ConfigLoader::new(Some(&path.to_string_lossy())).load();
    let source = std::fs::read_to_string(path)
        .ok()
        .and_then(|content| source_of(&content));
    match loaded {
        Ok(config) => GlobalConfig {
            cluster_name: config.infrastructure.cluster_name,
            domain: config.infrastructure.domain,
            path: path.to_path_buf(),
            source,
        },
        Err(_) => GlobalConfig {
            cluster_name: path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default(),
            domain: String::new(),
            path: path.to_path_buf(),
            source,
        },
    }
}

/// The copy for `cluster_name` in `dir`; `None` when the name cannot be a file
/// name. Cluster names also name Docker containers, so any valid one can.
pub fn copy_path(dir: &Path, cluster_name: &str) -> Option<PathBuf> {
    let mut chars = cluster_name.chars();
    let valid = chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    valid.then(|| dir.join(format!("{}.yml", cluster_name)))
}

/// Whether `path` is global already, in the user's or the system's k3dev
/// config dir, so there is nothing to copy
pub fn is_global(path: &Path) -> bool {
    let Ok(path) = std::fs::canonicalize(path) else {
        return false;
    };
    let mut roots = vec![PathBuf::from("/etc/k3dev")];
    roots.extend(dirs::config_dir().map(|dir| dir.join("k3dev")));
    roots
        .iter()
        .filter_map(|root| std::fs::canonicalize(root).ok())
        .any(|root| path.starts_with(root))
}

/// The file a copy was made from, as its first line records it
pub fn source_of(copy: &str) -> Option<PathBuf> {
    copy.lines()
        .next()?
        .strip_prefix(SOURCE_PREFIX)
        .map(PathBuf::from)
}

/// Compare the copy at `copy` with `content`, read from `source`
pub fn compare(copy: &Path, source: &Path, content: &str) -> CopyState {
    let Ok(existing) = std::fs::read_to_string(copy) else {
        return CopyState::Missing;
    };
    let other_source = source_of(&existing).filter(|recorded| recorded != source);
    let body = body(&existing);
    if other_source.is_none() && existing.starts_with(SOURCE_PREFIX) && body == content {
        return CopyState::Current;
    }
    let changes = (body != content).then(|| changed_sections(body, content));
    CopyState::Differs {
        other_source,
        changes,
    }
}

/// Write `content`, read from `source`, as the copy at `copy`.
///
/// Written to a temp file and renamed into place, so a start reading the copy
/// meanwhile never sees half of it.
pub fn save(copy: &Path, source: &Path, content: &str) -> Result<()> {
    let source_line = source.to_string_lossy();
    anyhow::ensure!(
        !source_line.contains(['\n', '\r']),
        "Cannot record {} as the source of a copy",
        source.display()
    );
    if let Some(dir) = copy.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("Failed to create {}", dir.display()))?;
    }
    let tmp = copy.with_extension(format!("yml.{}.tmp", std::process::id()));
    std::fs::write(
        &tmp,
        format!("{}{}\n{}\n{}", SOURCE_PREFIX, source_line, NOTE, content),
    )
    .with_context(|| format!("Failed to write {}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, copy) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("Failed to write {}", copy.display()));
    }
    Ok(())
}

/// A copy without the header `save` puts above the config
fn body(copy: &str) -> &str {
    if !copy.starts_with(SOURCE_PREFIX) {
        return copy;
    }
    let rest = copy.split_once('\n').map_or("", |(_, rest)| rest);
    match rest.strip_prefix(NOTE) {
        Some(after) => after.strip_prefix('\n').unwrap_or(after),
        None => rest,
    }
}

/// The top-level sections whose values differ between two configs, in the
/// order they appear; empty when either does not parse as a mapping
fn changed_sections(old: &str, new: &str) -> Vec<String> {
    use serde_yml::Value;
    let (Ok(Value::Mapping(old)), Ok(Value::Mapping(new))) = (
        serde_yml::from_str::<Value>(old),
        serde_yml::from_str::<Value>(new),
    ) else {
        return Vec::new();
    };
    let mut sections: Vec<String> = Vec::new();
    for key in old.keys().chain(new.keys()) {
        let Some(name) = key.as_str() else {
            continue;
        };
        if old.get(key) != new.get(key) && !sections.iter().any(|s| s == name) {
            sections.push(name.to_string());
        }
    }
    sections
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "# Shop\ninfrastructure:\n  cluster_name: shop\n  domain: shop.dev\n";

    /// A fresh directory for one test, removed when it ends
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("k3dev-global-{}-{}", name, std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn saved_copy_records_its_source_and_stays_a_valid_config() {
        let dir = TempDir::new("save");
        let copy = dir.0.join("clusters").join("shop.yml");
        let source = Path::new("/home/dev/shop/k3dev.yml");

        save(&copy, source, CONFIG).unwrap();

        let written = std::fs::read_to_string(&copy).unwrap();
        assert_eq!(source_of(&written).as_deref(), Some(source));
        assert_eq!(body(&written), CONFIG);
        let listed = list(&dir.0.join("clusters"));
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].cluster_name, "shop");
        assert_eq!(listed[0].domain, "shop.dev");
        assert_eq!(listed[0].source.as_deref(), Some(source));
    }

    #[test]
    fn compare_tells_missing_current_and_changed_apart() {
        let dir = TempDir::new("compare");
        let copy = dir.0.join("shop.yml");
        let source = Path::new("/home/dev/shop/k3dev.yml");

        assert_eq!(compare(&copy, source, CONFIG), CopyState::Missing);

        save(&copy, source, CONFIG).unwrap();
        assert_eq!(compare(&copy, source, CONFIG), CopyState::Current);

        let changed = CONFIG.replace("shop.dev", "shop.test") + "hooks: {}\n";
        assert_eq!(
            compare(&copy, source, &changed),
            CopyState::Differs {
                other_source: None,
                changes: Some(vec!["infrastructure".into(), "hooks".into()]),
            }
        );

        let comment_only = CONFIG.replace("# Shop", "# The shop");
        assert_eq!(
            compare(&copy, source, &comment_only),
            CopyState::Differs {
                other_source: None,
                changes: Some(vec![]),
            }
        );
    }

    #[test]
    fn same_content_from_another_file_still_differs() {
        let dir = TempDir::new("source");
        let copy = dir.0.join("shop.yml");
        save(&copy, Path::new("/home/dev/shop/k3dev.yml"), CONFIG).unwrap();

        assert_eq!(
            compare(&copy, Path::new("/home/dev/shop-v2/k3dev.yml"), CONFIG),
            CopyState::Differs {
                other_source: Some(PathBuf::from("/home/dev/shop/k3dev.yml")),
                changes: None,
            }
        );
    }

    #[test]
    fn a_file_put_there_by_hand_is_never_current() {
        let dir = TempDir::new("hand");
        let copy = dir.0.join("shop.yml");
        std::fs::write(&copy, CONFIG).unwrap();

        assert_eq!(
            compare(&copy, Path::new("/home/dev/shop/k3dev.yml"), CONFIG),
            CopyState::Differs {
                other_source: None,
                changes: None,
            }
        );
    }

    #[test]
    fn copy_path_takes_only_names_docker_would() {
        let dir = Path::new("/store");
        assert_eq!(
            copy_path(dir, "shop-1.dev_x"),
            Some(PathBuf::from("/store/shop-1.dev_x.yml"))
        );
        for bad in ["", "../etc", "a/b", ".hidden", "-x", "shöp"] {
            assert_eq!(copy_path(dir, bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_copy_that_does_not_parse_is_listed_by_file_name() {
        let dir = TempDir::new("broken");
        std::fs::write(dir.0.join("broken.yml"), "infrastructure: [").unwrap();
        std::fs::write(dir.0.join("notes.txt"), "not a config").unwrap();

        let listed = list(&dir.0);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].cluster_name, "broken");
    }
}
