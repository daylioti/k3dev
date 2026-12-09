//! Combining command trees from several sources (the config file and the
//! ConfigMaps a cluster publishes)

use super::types::{CommandEntry, CommandGroup};

/// Merge `extra` into `base`. Groups, and submenus (entries without `exec`),
/// with the same name are combined; on any other name clash the entry already
/// in `base` wins, so earlier sources take precedence. Names compare ignoring
/// case, as command paths in keybindings do. New groups and entries keep their
/// order and go after the existing ones, so existing paths stay put.
pub fn merge_command_groups(base: &mut Vec<CommandGroup>, extra: Vec<CommandGroup>) {
    for group in extra {
        match base
            .iter_mut()
            .find(|g| g.name.eq_ignore_ascii_case(&group.name))
        {
            Some(existing) => {
                if existing.icon.is_empty() {
                    existing.icon = group.icon;
                }
                merge_entries(&mut existing.commands, group.commands);
            }
            None => base.push(group),
        }
    }
}

fn merge_entries(base: &mut Vec<CommandEntry>, extra: Vec<CommandEntry>) {
    for entry in extra {
        match base
            .iter_mut()
            .find(|e| e.name.eq_ignore_ascii_case(&entry.name))
        {
            Some(existing) if existing.exec.is_none() && entry.exec.is_none() => {
                merge_entries(&mut existing.commands, entry.commands);
            }
            Some(existing) => {
                tracing::debug!(
                    "Command '{}' is already defined; keeping the earlier definition",
                    existing.name
                );
            }
            None => base.push(entry),
        }
    }
}

/// The names leading to the entry at `path` (`[group, entry, sub, ...]`): what
/// identifies an entry across two versions of the tree, where indices shift.
pub fn command_name_path(groups: &[CommandGroup], path: &[usize]) -> Option<Vec<String>> {
    let (group_idx, rest) = path.split_first()?;
    let group = groups.get(*group_idx)?;
    let mut names = vec![group.name.to_lowercase()];
    let mut entries = &group.commands;
    for &idx in rest {
        let entry = entries.get(idx)?;
        names.push(entry.name.to_lowercase());
        entries = &entry.commands;
    }
    Some(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn groups(yaml: &str) -> Vec<CommandGroup> {
        serde_yml::from_str(yaml).unwrap()
    }

    fn names(entries: &[CommandEntry]) -> Vec<&str> {
        entries.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn new_groups_are_appended_and_same_named_groups_combined() {
        let mut base = groups(
            r#"
- name: "App"
  commands:
    - { name: "Shell", exec: { target: { type: host }, cmd: "sh" } }
"#,
        );
        let extra = groups(
            r#"
- name: "app"
  icon: "web"
  commands:
    - { name: "Logs", exec: { target: { type: host }, cmd: "logs" } }
- name: "Db"
  commands:
    - { name: "Dump", exec: { target: { type: host }, cmd: "dump" } }
"#,
        );

        merge_command_groups(&mut base, extra);

        assert_eq!(base.len(), 2);
        assert_eq!(base[0].name, "App");
        assert_eq!(base[0].icon, "web");
        assert_eq!(names(&base[0].commands), ["Shell", "Logs"]);
        assert_eq!(base[1].name, "Db");
    }

    #[test]
    fn earlier_definition_wins_a_name_clash() {
        let mut base = groups(
            r#"
- name: "App"
  icon: "box"
  commands:
    - { name: "Shell", exec: { target: { type: host }, cmd: "local" } }
"#,
        );
        let extra = groups(
            r#"
- name: "App"
  icon: "web"
  commands:
    - { name: "SHELL", exec: { target: { type: host }, cmd: "cluster" } }
"#,
        );

        merge_command_groups(&mut base, extra);

        assert_eq!(base[0].icon, "box");
        assert_eq!(base[0].commands.len(), 1);
        assert_eq!(base[0].commands[0].exec.as_ref().unwrap().cmd, "local");
    }

    #[test]
    fn submenus_merge_recursively() {
        let mut base = groups(
            r#"
- name: "App"
  commands:
    - name: "Tools"
      commands:
        - { name: "A", exec: { target: { type: host }, cmd: "a" } }
"#,
        );
        let extra = groups(
            r#"
- name: "App"
  commands:
    - name: "Tools"
      commands:
        - { name: "A", exec: { target: { type: host }, cmd: "other" } }
        - { name: "B", exec: { target: { type: host }, cmd: "b" } }
"#,
        );

        merge_command_groups(&mut base, extra);

        let tools = &base[0].commands[0];
        assert_eq!(names(&tools.commands), ["A", "B"]);
        assert_eq!(tools.commands[0].exec.as_ref().unwrap().cmd, "a");
    }

    #[test]
    fn name_path_follows_indices_and_ignores_case() {
        let tree = groups(
            r#"
- name: "App"
  commands:
    - name: "Tools"
      commands:
        - { name: "Build", exec: { target: { type: host }, cmd: "b" } }
"#,
        );
        assert_eq!(
            command_name_path(&tree, &[0, 0, 0]),
            Some(vec!["app".into(), "tools".into(), "build".into()])
        );
        assert_eq!(command_name_path(&tree, &[0, 1]), None);
    }
}
