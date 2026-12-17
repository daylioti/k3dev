//! `k3dev desktop --install` / `--uninstall`: add k3dev to the desktop's
//! application launcher, pointing at this binary.
//!
//! Linux gets two XDG entries — the window, and the TUI in a terminal — plus
//! an icon. macOS gets a minimal `~/Applications/k3dev.app`: the icon, and as
//! its executable a link to this binary, which opens the window when it starts
//! without a terminal.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

use crate::desktop::icon;

/// The binary and config file the launcher entries should run.
struct Target {
    exe: PathBuf,
    config: Option<PathBuf>,
}

impl Target {
    fn resolve(config: Option<&str>) -> Result<Self> {
        let exe = std::env::current_exe()
            .and_then(|p| p.canonicalize())
            .context("Failed to locate the k3dev binary")?;
        // The launcher starts from an arbitrary working directory, so a
        // relative path would not survive
        let config = config
            .map(|c| {
                Path::new(c)
                    .canonicalize()
                    .with_context(|| format!("Config file not found: {}", c))
            })
            .transpose()?;
        Ok(Self { exe, config })
    }

    /// `k3dev [--config <path>]`, before any subcommand
    #[cfg(not(target_os = "macos"))]
    fn args(&self) -> Vec<String> {
        let mut args = vec![self.exe.to_string_lossy().into_owned()];
        if let Some(config) = &self.config {
            args.push("--config".into());
            args.push(config.to_string_lossy().into_owned());
        }
        args
    }
}

pub fn install(config: Option<&str>) -> Result<()> {
    let target = Target::resolve(config)?;
    let written = write_entries(&target)?;
    for path in &written {
        println!("Wrote {}", path.display());
    }
    println!(
        "Launcher entries run {}; re-run `k3dev desktop --install` if the binary moves.",
        target.exe.display()
    );
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let mut removed = 0;
    for path in installed_paths()? {
        let result = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match result {
            Ok(()) => {
                println!("Removed {}", path.display());
                removed += 1;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("Failed to remove {}", path.display()))
            }
        }
    }
    if removed == 0 {
        println!("No launcher entries were installed.");
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::*;

    fn data_dir() -> Result<PathBuf> {
        dirs::data_dir().context("Cannot determine the XDG data directory")
    }

    fn paths() -> Result<(PathBuf, PathBuf, PathBuf)> {
        let data = data_dir()?;
        let apps = data.join("applications");
        Ok((
            apps.join("k3dev.desktop"),
            apps.join("k3dev-tui.desktop"),
            data.join("icons/hicolor/scalable/apps/k3dev.svg"),
        ))
    }

    pub(super) fn write_entries(target: &Target) -> Result<Vec<PathBuf>> {
        let (gui, tui, icon_path) = paths()?;
        let args = target.args();
        let entries = [
            (gui, desktop_entry(&args, true)),
            (tui, desktop_entry(&args, false)),
            (icon_path, icon::SVG.to_string()),
        ];
        for (path, content) in &entries {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("Failed to create {}", parent.display()))?;
            }
            std::fs::write(path, content)
                .with_context(|| format!("Failed to write {}", path.display()))?;
        }
        Ok(entries.into_iter().map(|(path, _)| path).collect())
    }

    pub(super) fn installed_paths() -> Result<Vec<PathBuf>> {
        let (gui, tui, icon) = paths()?;
        Ok(vec![gui, tui, icon])
    }

    /// A launcher entry for the window (`gui`) or for the TUI in a terminal.
    pub(super) fn desktop_entry(args: &[String], gui: bool) -> String {
        let mut exec: Vec<String> = args.iter().map(|a| exec_quote(a)).collect();
        let (name, comment, extra) = if gui {
            exec.push("desktop".into());
            (
                "k3dev",
                "Manage local k3s clusters in Docker",
                "Terminal=false\nStartupWMClass=k3dev\n",
            )
        } else {
            (
                "k3dev (terminal)",
                "Manage local k3s clusters in Docker, in the terminal UI",
                "Terminal=true\n",
            )
        };
        format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name={name}\n\
             GenericName=Kubernetes cluster manager\n\
             Comment={comment}\n\
             Exec={exec}\n\
             Icon=k3dev\n\
             {extra}\
             Categories=Development;\n\
             Keywords=kubernetes;k3s;docker;cluster;\n",
            exec = exec.join(" "),
        )
    }

    /// Quote one `Exec` argument. Per the Desktop Entry spec the argument is
    /// double-quoted with `"`, `` ` ``, `$` and `\` backslash-escaped, `%`
    /// doubled (it introduces field codes), and then — because `Exec` is a
    /// key-file string — every backslash is escaped once more.
    pub(super) fn exec_quote(arg: &str) -> String {
        let mut quoted = String::with_capacity(arg.len() + 2);
        quoted.push('"');
        for c in arg.chars() {
            match c {
                '"' | '`' | '$' | '\\' => {
                    quoted.push('\\');
                    quoted.push(c);
                }
                '%' => quoted.push_str("%%"),
                _ => quoted.push(c),
            }
        }
        quoted.push('"');
        quoted.replace('\\', "\\\\")
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;

    fn bundle() -> Result<PathBuf> {
        Ok(dirs::home_dir()
            .context("Cannot determine the home directory")?
            .join("Applications/k3dev.app"))
    }

    pub(super) fn write_entries(target: &Target) -> Result<Vec<PathBuf>> {
        let bundle = bundle()?;
        // A new bundle rather than new files in the old one: macOS keeps
        // showing the icon it cached for a bundle that looks unchanged
        match std::fs::remove_dir_all(&bundle) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("Failed to replace {}", bundle.display()));
            }
            _ => {}
        }
        let macos = bundle.join("Contents/MacOS");
        let resources = bundle.join("Contents/Resources");
        for dir in [&macos, &resources] {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("Failed to create {}", dir.display()))?;
        }
        let icon_path = resources.join("k3dev.icns");
        std::fs::write(&icon_path, icon::icns()?)
            .with_context(|| format!("Failed to write {}", icon_path.display()))?;

        let plist_path = bundle.join("Contents/Info.plist");
        std::fs::write(&plist_path, info_plist(target.config.as_deref()))
            .with_context(|| format!("Failed to write {}", plist_path.display()))?;

        // The binary itself rather than a script that runs it: macOS 26 shows
        // a menu bar icon only for a process it can tie to its app bundle. A
        // link, so the app follows the binary when it is updated in place.
        let executable = macos.join("k3dev");
        std::os::unix::fs::symlink(&target.exe, &executable)
            .with_context(|| format!("Failed to link {}", executable.display()))?;

        Ok(vec![bundle])
    }

    /// The app starts with no arguments, so the config comes as an
    /// environment variable that `--config` reads.
    pub(super) fn info_plist(config: Option<&Path>) -> String {
        let environment = config
            .map(|config| {
                format!(
                    "  <key>LSEnvironment</key><dict><key>K3DEV_CONFIG</key><string>{}</string></dict>\n",
                    xml_escape(&config.to_string_lossy())
                )
            })
            .unwrap_or_default();
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>k3dev</string>
  <key>CFBundleDisplayName</key><string>k3dev</string>
  <key>CFBundleIdentifier</key><string>io.github.daylioti.k3dev</string>
  <key>CFBundleExecutable</key><string>k3dev</string>
  <key>CFBundleIconFile</key><string>k3dev</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>{}</string>
  <key>NSHighResolutionCapable</key><true/>
{}</dict>
</plist>
"#,
            env!("CARGO_PKG_VERSION"),
            environment
        )
    }

    fn xml_escape(text: &str) -> String {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    pub(super) fn installed_paths() -> Result<Vec<PathBuf>> {
        Ok(vec![bundle()?])
    }
}

use platform::{installed_paths, write_entries};

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use super::platform::info_plist;
    use std::path::Path;

    #[test]
    fn the_config_reaches_the_app_as_an_environment_variable() {
        assert!(!info_plist(None).contains("LSEnvironment"));
        let plist = info_plist(Some(Path::new("/Users/me/R&D/k3dev.yml")));
        assert!(plist.contains(
            "<key>LSEnvironment</key><dict><key>K3DEV_CONFIG</key><string>/Users/me/R&amp;D/k3dev.yml</string></dict>"
        ));
    }
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::platform::{desktop_entry, exec_quote};

    #[test]
    fn exec_arguments_are_quoted_for_the_key_file() {
        assert_eq!(exec_quote("/usr/bin/k3dev"), r#""/usr/bin/k3dev""#);
        assert_eq!(exec_quote("/opt/my apps/k3dev"), r#""/opt/my apps/k3dev""#);
        // `$` is escaped for Exec (`\$`), then the backslash for the key file
        assert_eq!(exec_quote("/a$b"), r#""/a\\$b""#);
        assert_eq!(exec_quote(r"C:\x"), r#""C:\\\\x""#);
        assert_eq!(exec_quote("50%"), r#""50%%""#);
    }

    #[test]
    fn only_the_window_entry_runs_the_desktop_subcommand() {
        let args = vec![
            "/home/u/.local/bin/k3dev".to_string(),
            "--config".to_string(),
            "/home/u/k3dev.yml".to_string(),
        ];
        let gui = desktop_entry(&args, true);
        assert!(gui.contains(
            "Exec=\"/home/u/.local/bin/k3dev\" \"--config\" \"/home/u/k3dev.yml\" desktop\n"
        ));
        assert!(gui.contains("Terminal=false\nStartupWMClass=k3dev\n"));

        let tui = desktop_entry(&args, false);
        assert!(
            tui.contains("Exec=\"/home/u/.local/bin/k3dev\" \"--config\" \"/home/u/k3dev.yml\"\n")
        );
        assert!(tui.contains("Terminal=true\n"));
    }
}
