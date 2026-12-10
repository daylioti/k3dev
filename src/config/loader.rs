use anyhow::{anyhow, Context, Result};
use once_cell::sync::Lazy;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::types::{
    CommandEntry, CommandGroup, Config, ExecConfig, ExecutionTarget, Visible, VisibleCheck,
};

/// Lazy-compiled regex for matching @placeholder patterns (without capture)
static PLACEHOLDER_CHECK_REGEX: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"@\w+").expect("Invalid PLACEHOLDER_CHECK_REGEX pattern"));

/// Lazy-compiled regex for extracting @placeholder names (with capture)
static PLACEHOLDER_EXTRACT_REGEX: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"@(\w+)").expect("Invalid PLACEHOLDER_EXTRACT_REGEX pattern"));

/// Configuration file loader
pub struct ConfigLoader {
    config_path: Option<PathBuf>,
}

impl ConfigLoader {
    pub fn new(config_path: Option<&str>) -> Self {
        Self {
            config_path: config_path.map(PathBuf::from),
        }
    }

    /// Load and parse the configuration file
    pub fn load(&self) -> Result<Config> {
        let (config, _) = self.load_with_path()?;
        Ok(config)
    }

    /// Load and parse the configuration file, returning the resolved config file path
    pub fn load_with_path(&self) -> Result<(Config, PathBuf)> {
        let path = self.find_config_file()?;

        let content = fs::read_to_string(&path)
            .with_context(|| format!("Failed to read config file: {}", path.display()))?;

        let mut config: Config = serde_yml::from_str(&content)
            .with_context(|| format!("Failed to parse config file: {}", path.display()))?;

        self.resolve_placeholders(&mut config);
        self.validate(&config)?;

        Ok((config, path))
    }

    /// Search for configuration file in standard locations
    fn find_config_file(&self) -> Result<PathBuf> {
        // If explicit path provided, use it
        if let Some(path) = &self.config_path {
            let expanded = expand_home(path)?;
            if expanded.exists() {
                return Ok(expanded);
            }
            return Err(anyhow!("Config file not found: {}", path.display()));
        }

        local_config_file()
            .or_else(global_config_file)
            .ok_or_else(|| anyhow!("No configuration file found in standard locations"))
    }

    /// Replace @placeholder patterns with values from placeholders map
    fn resolve_placeholders(&self, config: &mut Config) {
        if config.placeholders.is_empty() {
            return;
        }

        let placeholders = config.placeholders.clone();

        for group in &mut config.commands {
            self.resolve_command_group(group, &placeholders);
        }

        for block in &mut config.info_blocks {
            block.name = self.replace_placeholders(&block.name, &placeholders);
            self.resolve_target(&mut block.exec.target, &placeholders);
            block.exec.workdir = self.replace_placeholders(&block.exec.workdir, &placeholders);
            block.exec.cmd = self.replace_placeholders(&block.exec.cmd, &placeholders);
            if let Some(v) = &mut block.visible {
                self.resolve_visible(v, &placeholders);
            }
        }
    }

    fn resolve_visible(&self, v: &mut Visible, placeholders: &HashMap<String, String>) {
        match &mut v.check {
            VisibleCheck::Pod {
                namespace,
                selector,
            } => {
                *namespace = self.replace_placeholders(namespace, placeholders);
                *selector = self.replace_placeholders(selector, placeholders);
            }
            VisibleCheck::Container { container } => {
                *container = self.replace_placeholders(container, placeholders);
            }
            VisibleCheck::Exec(exec) => {
                self.resolve_target(&mut exec.target, placeholders);
                exec.workdir = self.replace_placeholders(&exec.workdir, placeholders);
                exec.cmd = self.replace_placeholders(&exec.cmd, placeholders);
            }
        }
    }

    fn resolve_command_group(
        &self,
        group: &mut CommandGroup,
        placeholders: &HashMap<String, String>,
    ) {
        group.name = self.replace_placeholders(&group.name, placeholders);

        for entry in &mut group.commands {
            self.resolve_command_entry(entry, placeholders);
        }
    }

    fn resolve_command_entry(
        &self,
        entry: &mut CommandEntry,
        placeholders: &HashMap<String, String>,
    ) {
        entry.name = self.replace_placeholders(&entry.name, placeholders);

        if let Some(exec) = &mut entry.exec {
            self.resolve_target(&mut exec.target, placeholders);
            exec.workdir = self.replace_placeholders(&exec.workdir, placeholders);
            exec.cmd = self.replace_placeholders(&exec.cmd, placeholders);
        }

        if let Some(v) = &mut entry.visible {
            self.resolve_visible(v, placeholders);
        }

        // Recurse into nested commands
        for nested in &mut entry.commands {
            self.resolve_command_entry(nested, placeholders);
        }
    }

    fn resolve_target(&self, target: &mut ExecutionTarget, placeholders: &HashMap<String, String>) {
        match target {
            ExecutionTarget::Host => {}
            ExecutionTarget::Docker { container } => {
                *container = self.replace_placeholders(container, placeholders);
            }
            ExecutionTarget::Kubernetes {
                namespace,
                selector,
                pod_name,
                container,
            } => {
                *namespace = self.replace_placeholders(namespace, placeholders);
                *selector = self.replace_placeholders(selector, placeholders);
                *pod_name = self.replace_placeholders(pod_name, placeholders);
                *container = self.replace_placeholders(container, placeholders);
            }
        }
    }

    fn replace_placeholders(&self, s: &str, placeholders: &HashMap<String, String>) -> String {
        if s.is_empty() {
            return s.to_string();
        }

        let mut result = s.to_string();
        for (key, value) in placeholders {
            let pattern = format!("@{}", key);
            result = result.replace(&pattern, value);
        }
        result
    }

    /// Validate the configuration
    fn validate(&self, config: &Config) -> Result<()> {
        for group in &config.commands {
            if group.name.is_empty() {
                return Err(anyhow!("Command group must have a name"));
            }

            for cmd in &group.commands {
                self.validate_command_entry(cmd, &group.name)?;
            }
        }

        Ok(())
    }

    fn validate_command_entry(&self, entry: &CommandEntry, group_name: &str) -> Result<()> {
        if entry.name.is_empty() {
            return Err(anyhow!(
                "In group '{}': command must have a name",
                group_name
            ));
        }

        if let Some(exec) = &entry.exec {
            if exec.cmd.is_empty() {
                return Err(anyhow!(
                    "In group '{}': command '{}': exec.cmd is required",
                    group_name,
                    entry.name
                ));
            }

            match &exec.target {
                ExecutionTarget::Host => {}
                ExecutionTarget::Docker { container } => {
                    if container.is_empty() && !has_input_placeholders(container) {
                        return Err(anyhow!(
                            "In group '{}': command '{}': docker target requires 'container'",
                            group_name,
                            entry.name
                        ));
                    }
                }
                ExecutionTarget::Kubernetes {
                    selector, pod_name, ..
                } => {
                    if selector.is_empty()
                        && pod_name.is_empty()
                        && !has_input_placeholders(selector)
                        && !has_input_placeholders(pod_name)
                    {
                        return Err(anyhow!(
                            "In group '{}': command '{}': kubernetes target must specify selector or pod_name",
                            group_name,
                            entry.name
                        ));
                    }
                }
            }
        }

        // Validate nested commands
        for nested in &entry.commands {
            self.validate_command_entry(nested, group_name)?;
        }

        Ok(())
    }
}

/// The project's config: `./k3dev.yml` (or `.yaml`) in the working directory
pub fn local_config_file() -> Option<PathBuf> {
    ["./k3dev.yml", "./k3dev.yaml"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.exists())
}

/// The config used outside a project: the user's, else the system's (Linux
/// only)
pub fn global_config_file() -> Option<PathBuf> {
    let mut search_paths = Vec::new();
    if let Some(config_dir) = dirs::config_dir() {
        search_paths.push(config_dir.join("k3dev").join("config.yml"));
        search_paths.push(config_dir.join("k3dev").join("config.yaml"));
    }
    if cfg!(target_os = "linux") {
        search_paths.push(PathBuf::from("/etc/k3dev/config.yml"));
        search_paths.push(PathBuf::from("/etc/k3dev/config.yaml"));
    }
    search_paths.into_iter().find(|path| path.exists())
}

/// Parse a document holding `commands:` and optionally `placeholders:`, in the
/// same form as the config file, such as one the cluster publishes. Its
/// placeholders are resolved like the config file's; a name `overrides` also
/// defines (the config file's placeholders) takes the value from there.
pub fn parse_commands_document(
    content: &str,
    overrides: &HashMap<String, String>,
) -> Result<Vec<CommandGroup>> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Document {
        #[serde(default)]
        placeholders: HashMap<String, String>,
        #[serde(default)]
        commands: Vec<CommandGroup>,
    }

    let document: Document = serde_yml::from_str(content).context("Failed to parse commands")?;
    let mut config = Config {
        placeholders: document.placeholders,
        commands: document.commands,
        ..Default::default()
    };
    config
        .placeholders
        .extend(overrides.iter().map(|(k, v)| (k.clone(), v.clone())));

    let loader = ConfigLoader::new(None);
    loader.resolve_placeholders(&mut config);
    loader.validate(&config)?;
    Ok(config.commands)
}

/// Expand ~ to home directory
pub fn expand_home(path: &Path) -> Result<PathBuf> {
    let path_str = path.to_string_lossy();
    if let Some(stripped) = path_str.strip_prefix('~') {
        let home = dirs::home_dir().ok_or_else(|| anyhow!("Cannot determine home directory"))?;
        // Strip leading path separator (both / and \ for Windows compatibility)
        let rest = stripped
            .strip_prefix('/')
            .or_else(|| stripped.strip_prefix('\\'))
            .unwrap_or(stripped);
        Ok(home.join(rest))
    } else {
        Ok(path.to_path_buf())
    }
}

/// Check if a string contains unresolved @placeholder patterns
pub fn has_input_placeholders(s: &str) -> bool {
    PLACEHOLDER_CHECK_REGEX.is_match(s)
}

/// Extract all @placeholder names from a string
pub fn get_input_placeholders(s: &str) -> Vec<String> {
    let mut placeholders = Vec::new();
    let mut seen = HashSet::new();

    for cap in PLACEHOLDER_EXTRACT_REGEX.captures_iter(s) {
        if let Some(name) = cap.get(1) {
            let name_str = name.as_str().to_string();
            if !seen.contains(&name_str) {
                seen.insert(name_str.clone());
                placeholders.push(name_str);
            }
        }
    }

    placeholders
}

/// Get all placeholders from an ExecConfig (checking all fields)
pub fn get_exec_placeholders(exec: &ExecConfig) -> Vec<String> {
    let mut all_placeholders = Vec::new();
    let mut seen = HashSet::new();

    let mut fields: Vec<&str> = vec![&exec.workdir, &exec.cmd];
    match &exec.target {
        ExecutionTarget::Host => {}
        ExecutionTarget::Docker { container } => {
            fields.push(container);
        }
        ExecutionTarget::Kubernetes {
            namespace,
            selector,
            pod_name,
            container,
        } => {
            fields.push(namespace);
            fields.push(selector);
            fields.push(pod_name);
            fields.push(container);
        }
    }

    for field in fields {
        for placeholder in get_input_placeholders(field) {
            if !seen.contains(&placeholder) {
                seen.insert(placeholder.clone());
                all_placeholders.push(placeholder);
            }
        }
    }

    all_placeholders
}

/// Fill the `@name` input placeholders of an ExecConfig with the values the
/// user entered, in every field `get_exec_placeholders` reads them from.
pub fn substitute_exec_inputs(exec: &mut ExecConfig, values: &HashMap<String, String>) {
    let subst = |s: &mut String| {
        for (key, value) in values {
            let pattern = format!("@{}", key);
            *s = s.replace(&pattern, value);
        }
    };
    match &mut exec.target {
        ExecutionTarget::Host => {}
        ExecutionTarget::Docker { container } => subst(container),
        ExecutionTarget::Kubernetes {
            namespace,
            selector,
            pod_name,
            container,
        } => {
            subst(namespace);
            subst(selector);
            subst(pod_name);
            subst(container);
        }
    }
    subst(&mut exec.workdir);
    subst(&mut exec.cmd);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitute_exec_inputs_fills_target_workdir_and_cmd() {
        let mut exec = ExecConfig {
            target: ExecutionTarget::Kubernetes {
                namespace: "@ns".into(),
                selector: "app=@app".into(),
                pod_name: String::new(),
                container: "@ctr".into(),
            },
            workdir: "/srv/@app".into(),
            cmd: "run @args".into(),
            input: HashMap::new(),
        };
        let values: HashMap<String, String> = [
            ("ns", "web"),
            ("app", "shop"),
            ("ctr", "php"),
            ("args", "a b"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

        substitute_exec_inputs(&mut exec, &values);

        assert!(get_exec_placeholders(&exec).is_empty());
        assert_eq!(exec.workdir, "/srv/shop");
        assert_eq!(exec.cmd, "run a b");
        let k = exec.target.as_kubernetes().unwrap();
        assert_eq!(
            (k.namespace, k.selector, k.container),
            ("web", "app=shop", "php")
        );
    }

    const DOCUMENT: &str = r#"
placeholders:
  app: "shop"
  dir: "/srv"
commands:
  - name: "Shop"
    commands:
      - name: "Deploy @app"
        exec:
          target: { type: host }
          workdir: "@dir"
          cmd: "deploy @app @release"
"#;

    #[test]
    fn commands_document_resolves_its_own_placeholders() {
        let groups = parse_commands_document(DOCUMENT, &HashMap::new()).unwrap();
        let entry = &groups[0].commands[0];
        assert_eq!(entry.name, "Deploy shop");
        let exec = entry.exec.as_ref().unwrap();
        assert_eq!(exec.workdir, "/srv");
        // Not defined anywhere: left for an input prompt
        assert_eq!(exec.cmd, "deploy shop @release");
    }

    #[test]
    fn config_file_placeholders_override_the_documents() {
        let overrides = HashMap::from([("dir".to_string(), "/home/dev/shop".to_string())]);
        let groups = parse_commands_document(DOCUMENT, &overrides).unwrap();
        let exec = groups[0].commands[0].exec.as_ref().unwrap();
        assert_eq!(exec.workdir, "/home/dev/shop");
    }

    #[test]
    fn commands_document_is_validated_like_the_config_file() {
        let missing_cmd = r#"
commands:
  - name: "Shop"
    commands:
      - name: "Broken"
        exec: { target: { type: host }, cmd: "" }
"#;
        assert!(parse_commands_document(missing_cmd, &HashMap::new()).is_err());
    }

    #[test]
    fn commands_document_rejects_unknown_sections() {
        let typo = "command:\n  - name: \"Shop\"\n";
        assert!(parse_commands_document(typo, &HashMap::new()).is_err());
    }
}
