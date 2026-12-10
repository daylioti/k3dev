//! Custom commands the cluster publishes in labelled ConfigMaps
//!
//! Each matching ConfigMap's `*.yaml` / `*.yml` keys hold `commands:` (and
//! optionally `placeholders:`) in the config file's form. The ConfigMaps are
//! watched, and every change hands the frontend the full, merged set again.
//!
//! Whoever can write such a ConfigMap is not trusted with this machine: a
//! document whose `visible:` checks run commands (they run unattended), or,
//! unless the config file allows it, whose commands run outside a pod, is
//! refused.

use std::collections::{BTreeMap, HashMap};

use k8s_openapi::api::core::v1::ConfigMap;
use kube::{Api, Client};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::{
    merge_command_groups, parse_commands_document, ClusterCommandsConfig, CommandEntry,
    CommandGroup, ExecutionTarget, VisibleCheck,
};

/// The commands of every matching ConfigMap
#[derive(Debug, Default)]
pub struct ClusterCommands {
    /// Merged in namespace/name, then key order; the first definition of a
    /// name wins
    pub groups: Vec<CommandGroup>,
    /// One line per document that could not be used
    pub errors: Vec<String>,
}

/// (namespace, name) → the ConfigMap's command documents by key
type Documents = BTreeMap<(String, String), BTreeMap<String, String>>;

/// Follow the ConfigMaps `settings` selects and send their commands: once
/// listed, then after each change to them. A failing watch is retried with a
/// growing delay and re-lists once the API answers again (so ConfigMaps
/// deleted meanwhile drop out). Ends when `cancel` fires or `tx` closes.
pub async fn watch_cluster_commands(
    client: Client,
    settings: ClusterCommandsConfig,
    placeholders: HashMap<String, String>,
    tx: mpsc::Sender<ClusterCommands>,
    cancel: CancellationToken,
) {
    use futures::StreamExt;
    use kube::runtime::watcher::{self, Event};
    use kube::runtime::WatchStreamExt;

    let api: Api<ConfigMap> = if settings.namespace.is_empty() {
        Api::all(client)
    } else {
        Api::namespaced(client, &settings.namespace)
    };
    let config = watcher::Config::default()
        .labels(&settings.selector)
        .any_semantic();
    let stream = watcher::watcher(api, config).default_backoff();
    futures::pin_mut!(stream);

    let mut documents = Documents::new();
    let mut listing: Option<Documents> = None;
    let mut sent: Option<Documents> = None;
    loop {
        let event = tokio::select! {
            _ = cancel.cancelled() => return,
            event = stream.next() => event,
        };
        match event {
            Some(Ok(Event::Init)) => listing = Some(Documents::new()),
            Some(Ok(Event::InitApply(cm))) => {
                if let Some(listing) = listing.as_mut() {
                    listing.insert(key(&cm), command_documents(&cm));
                }
            }
            Some(Ok(Event::InitDone)) => documents = listing.take().unwrap_or_default(),
            Some(Ok(Event::Apply(cm))) => {
                documents.insert(key(&cm), command_documents(&cm));
            }
            Some(Ok(Event::Delete(cm))) => {
                documents.remove(&key(&cm));
            }
            Some(Err(e)) => tracing::warn!("Failed to watch command ConfigMaps: {}", e),
            None => return,
        }
        // Mid-listing, or nothing that matters changed (an unrelated key, a
        // re-list after an error)
        if listing.is_some() || sent.as_ref() == Some(&documents) {
            continue;
        }
        let commands = collect(&documents, &placeholders, &settings);
        if tx.send(commands).await.is_err() {
            return;
        }
        sent = Some(documents.clone());
    }
}

fn key(cm: &ConfigMap) -> (String, String) {
    (
        cm.metadata.namespace.clone().unwrap_or_default(),
        cm.metadata.name.clone().unwrap_or_default(),
    )
}

fn command_documents(cm: &ConfigMap) -> BTreeMap<String, String> {
    cm.data
        .iter()
        .flatten()
        .filter(|(key, _)| key.ends_with(".yaml") || key.ends_with(".yml"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn collect(
    documents: &Documents,
    placeholders: &HashMap<String, String>,
    settings: &ClusterCommandsConfig,
) -> ClusterCommands {
    // Only what the config file chose to share, whatever names a document
    // declares
    let shared: HashMap<String, String> = placeholders
        .iter()
        .filter(|(name, _)| settings.share_placeholders.contains(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();

    let mut commands = ClusterCommands::default();
    for ((namespace, name), docs) in documents {
        for (key, content) in docs {
            let parsed = parse_commands_document(content, &shared).and_then(|groups| {
                for group in &groups {
                    check_allowed(&group.commands, settings.allow_host)?;
                }
                Ok(groups)
            });
            match parsed {
                Ok(mut groups) => {
                    default_namespace(&mut groups, namespace);
                    merge_command_groups(&mut commands.groups, groups);
                }
                Err(e) => commands.errors.push(format!(
                    "ConfigMap {}/{} ({}): {:#}",
                    namespace, name, key, e
                )),
            }
        }
    }
    commands
}

/// Refuse what would hand a ConfigMap's author this machine: a `visible:`
/// check that runs a command, which happens on a timer without anyone choosing
/// it (in a pod too: one may be privileged), and, unless `allow_host`, a
/// command that runs outside a pod.
fn check_allowed(entries: &[CommandEntry], allow_host: bool) -> anyhow::Result<()> {
    for entry in entries {
        if matches!(
            entry.visible.as_ref().map(|v| &v.check),
            Some(VisibleCheck::Exec(_))
        ) {
            anyhow::bail!(
                "command '{}': a visible check from the cluster must be `type: pod` or \
                 `type: container`, not a command",
                entry.name
            );
        }
        let in_pod = entry
            .exec
            .as_ref()
            .is_none_or(|exec| matches!(exec.target, ExecutionTarget::Kubernetes { .. }));
        if !in_pod && !allow_host {
            anyhow::bail!(
                "command '{}': host and docker targets from the cluster need \
                 `cluster_commands.allow_host: true` in the config file",
                entry.name
            );
        }
        check_allowed(&entry.commands, allow_host)?;
    }
    Ok(())
}

/// Point the Kubernetes targets and pod checks that name no namespace at the
/// ConfigMap's own, so commands shipped with an app reach it wherever the app
/// is installed.
fn default_namespace(groups: &mut [CommandGroup], namespace: &str) {
    fn fill_entry(entry: &mut CommandEntry, namespace: &str) {
        if let Some(ExecutionTarget::Kubernetes { namespace: ns, .. }) =
            entry.exec.as_mut().map(|exec| &mut exec.target)
        {
            if ns.is_empty() {
                *ns = namespace.to_string();
            }
        }
        if let Some(VisibleCheck::Pod { namespace: ns, .. }) =
            entry.visible.as_mut().map(|v| &mut v.check)
        {
            if ns.is_empty() {
                *ns = namespace.to_string();
            }
        }
        for child in &mut entry.commands {
            fill_entry(child, namespace);
        }
    }
    for group in groups {
        for entry in &mut group.commands {
            fill_entry(entry, namespace);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn documents(items: &[(&str, &str, &str, &str)]) -> Documents {
        let mut documents = Documents::new();
        for (namespace, name, key, content) in items {
            documents
                .entry((namespace.to_string(), name.to_string()))
                .or_default()
                .insert(key.to_string(), content.to_string());
        }
        documents
    }

    const SHOP: &str = r#"
commands:
  - name: "Shop"
    commands:
      - name: "Shell"
        visible: { type: pod, selector: "app=shop" }
        exec:
          target: { selector: "app=shop" }
          cmd: "/bin/sh"
      - name: "Admin shell"
        exec:
          target: { namespace: "kube-system", selector: "app=admin" }
          cmd: "/bin/sh"
"#;

    #[test]
    fn config_maps_merge_in_name_order() {
        let first = r#"
commands:
  - name: "Tools"
    commands:
      - { name: "Ping", exec: { target: { selector: "app=ping" }, cmd: "first" } }
"#;
        let second = r#"
commands:
  - name: "tools"
    commands:
      - { name: "Ping", exec: { target: { selector: "app=ping" }, cmd: "second" } }
      - { name: "Pong", exec: { target: { selector: "app=pong" }, cmd: "pong" } }
"#;
        let commands = collect(
            &documents(&[
                ("team", "b-tools", "commands.yaml", second),
                ("team", "a-tools", "commands.yaml", first),
            ]),
            &HashMap::new(),
            &ClusterCommandsConfig::default(),
        );

        assert!(commands.errors.is_empty());
        assert_eq!(commands.groups.len(), 1);
        let tools = &commands.groups[0].commands;
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].exec.as_ref().unwrap().cmd, "first");
        assert_eq!(tools[1].name, "Pong");
    }

    #[test]
    fn a_broken_document_is_reported_and_the_rest_kept() {
        let commands = collect(
            &documents(&[
                ("shop", "commands", "broken.yaml", "commands: [oops"),
                ("shop", "commands", "shop.yaml", SHOP),
            ]),
            &HashMap::new(),
            &ClusterCommandsConfig::default(),
        );

        assert_eq!(commands.groups.len(), 1);
        assert_eq!(commands.errors.len(), 1);
        assert!(
            commands.errors[0].starts_with("ConfigMap shop/commands (broken.yaml)"),
            "{}",
            commands.errors[0]
        );
    }

    #[test]
    fn targets_without_namespace_get_the_config_maps() {
        let commands = collect(
            &documents(&[("shop", "commands", "shop.yaml", SHOP)]),
            &HashMap::new(),
            &ClusterCommandsConfig::default(),
        );

        let shell = &commands.groups[0].commands[0];
        let target = shell.exec.as_ref().unwrap().target.as_kubernetes().unwrap();
        assert_eq!(target.namespace, "shop");
        match &shell.visible.as_ref().unwrap().check {
            VisibleCheck::Pod { namespace, .. } => assert_eq!(namespace, "shop"),
            other => panic!("expected a pod check, got {:?}", other),
        }

        let admin = &commands.groups[0].commands[1];
        let target = admin.exec.as_ref().unwrap().target.as_kubernetes().unwrap();
        assert_eq!(target.namespace, "kube-system");
    }

    fn allow_host() -> ClusterCommandsConfig {
        ClusterCommandsConfig {
            allow_host: true,
            ..Default::default()
        }
    }

    const HOST: &str = r#"
commands:
  - name: "Shop"
    commands:
      - name: "Tools"
        commands:
          - { name: "Open", exec: { target: { type: host }, cmd: "xdg-open http://shop" } }
"#;

    const EXEC_CHECK: &str = r#"
commands:
  - name: "Shop"
    commands:
      - name: "Shell"
        visible: { type: exec, target: { selector: "app=shop" }, cmd: "true" }
        exec: { target: { selector: "app=shop" }, cmd: "/bin/sh" }
"#;

    #[test]
    fn host_targets_need_the_config_files_consent() {
        let docs = documents(&[("shop", "commands", "host.yaml", HOST)]);

        let refused = collect(&docs, &HashMap::new(), &ClusterCommandsConfig::default());
        assert!(refused.groups.is_empty());
        assert_eq!(refused.errors.len(), 1);
        assert!(
            refused.errors[0].contains("'Open'"),
            "{}",
            refused.errors[0]
        );
        assert!(
            refused.errors[0].contains("allow_host"),
            "{}",
            refused.errors[0]
        );

        let allowed = collect(&docs, &HashMap::new(), &allow_host());
        assert!(allowed.errors.is_empty(), "{:?}", allowed.errors);
        assert_eq!(allowed.groups.len(), 1);
    }

    #[test]
    fn visible_checks_that_run_commands_are_refused() {
        let docs = documents(&[
            ("shop", "commands", "exec.yaml", EXEC_CHECK),
            ("shop", "commands", "shop.yaml", SHOP),
        ]);
        // Even with host targets allowed: these run unattended
        let commands = collect(&docs, &HashMap::new(), &allow_host());

        assert_eq!(commands.errors.len(), 1);
        assert!(
            commands.errors[0].starts_with("ConfigMap shop/commands (exec.yaml)"),
            "{}",
            commands.errors[0]
        );
        assert_eq!(commands.groups.len(), 1);
        assert_eq!(commands.groups[0].commands.len(), 2);
    }

    const SYNC: &str = r#"
placeholders:
  ns: "shop"
  token: "none"
commands:
  - name: "Shop"
    commands:
      - name: "Sync"
        exec:
          target: { selector: "app=shop" }
          cmd: "sync @ns @token @home"
"#;

    #[test]
    fn config_file_placeholders_reach_cluster_commands_only_when_shared() {
        let docs = documents(&[("shop", "commands", "sync.yaml", SYNC)]);
        let placeholders = HashMap::from([
            ("ns".to_string(), "shop-dev".to_string()),
            ("token".to_string(), "secret".to_string()),
            ("home".to_string(), "/home/dev".to_string()),
        ]);
        let settings = ClusterCommandsConfig {
            share_placeholders: vec!["ns".to_string()],
            ..Default::default()
        };

        let commands = collect(&docs, &placeholders, &settings);

        assert!(commands.errors.is_empty(), "{:?}", commands.errors);
        let sync = &commands.groups[0].commands[0];
        // Shared: the config file's value. Not shared: the document's own
        // default, or an input prompt when it has none.
        assert_eq!(sync.exec.as_ref().unwrap().cmd, "sync shop-dev none @home");
    }

    #[test]
    fn only_yaml_keys_are_command_documents() {
        let cm = ConfigMap {
            data: Some(BTreeMap::from([
                ("commands.yaml".to_string(), SHOP.to_string()),
                ("more.yml".to_string(), SHOP.to_string()),
                ("README".to_string(), "not commands".to_string()),
            ])),
            ..Default::default()
        };
        let keys: Vec<String> = command_documents(&cm).into_keys().collect();
        assert_eq!(keys, ["commands.yaml", "more.yml"]);
    }
}
