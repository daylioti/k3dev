//! The environment the user's shell would give k3dev.
//!
//! An app launcher, the Dock or an autostart entry starts the app with the
//! graphical session's environment, which lacks whatever the user's shell rc
//! files export. Hooks, commands and exec placeholders run in k3dev's own
//! environment and expect those variables, as they find them under the TUI.

use std::ffi::OsString;
use std::io::Read;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context as _, Result};

/// Printed before the environment, to tell it from what rc files print
const MARKER: &str = "__K3DEV_SHELL_ENV__";

/// Plenty for rc files that set up version managers and prompts; one that
/// waits on a terminal or the network must not hold the window up for long
const TIMEOUT: Duration = Duration::from_secs(5);

/// Set by the shell about itself rather than by the user's setup
const SHELL_OWN: &[&[u8]] = &[b"PWD", b"OLDPWD", b"SHLVL", b"_"];

/// Take over the environment of the user's shell, run as an interactive login
/// shell: the variables it sets are added, those it changes replaced.
pub fn import() -> Result<()> {
    let shell = std::env::var_os("SHELL")
        .filter(|shell| !shell.is_empty())
        .context("SHELL is not set")?;
    let shell = Path::new(&shell);
    let vars = capture(command(shell), TIMEOUT)
        .with_context(|| format!("Failed to read the environment of {}", shell.display()))?;
    for (name, value) in vars {
        std::env::set_var(name, value);
    }
    Ok(())
}

/// The shell that prints its environment, after whatever its rc files print.
fn command(shell: &Path) -> Command {
    let mut command = Command::new(shell);
    // Login for the profile files, interactive for the rc files: a typical
    // ~/.bashrc returns early in a shell that is not interactive
    command
        .args(["-l", "-i", "-c"])
        .arg(format!("printf '%s' {MARKER}; /usr/bin/env -0"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // A session of its own, without a controlling terminal: an interactive
    // shell started from a background job of a terminal (`nohup k3dev
    // desktop &`) would otherwise stop its whole process group, k3dev
    // included, until brought to the foreground
    // SAFETY: setsid is async-signal-safe and touches no memory of the parent
    unsafe {
        command.pre_exec(|| {
            nix::unistd::setsid()
                .map(|_| ())
                .map_err(std::io::Error::from)
        });
    }
    command
}

/// Run `command` and read the environment it prints, giving up after `timeout`.
fn capture(mut command: Command, timeout: Duration) -> Result<Vec<(OsString, OsString)>> {
    let deadline = Instant::now() + timeout;
    let mut child = command.spawn().context("Failed to start the shell")?;
    let mut stdout = child.stdout.take().context("No pipe from the shell")?;
    // The read ends when everything holding the pipe has closed it, which a
    // process the rc files start in the background may never do
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut output = Vec::new();
        let _ = tx.send(stdout.read_to_end(&mut output).map(|_| output));
    });
    let output = rx.recv_timeout(timeout);
    // Let the shell exit by itself (it may be saving its history), and kill
    // it only past the deadline
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    let _ = child.wait();
    let output = match output {
        Ok(read) => read.context("Failed to read from the shell")?,
        Err(_) => bail!("The shell did not answer within {:?}", timeout),
    };
    parse(&output).context("The shell printed no environment")
}

/// The variables in `output`, past the marker; `None` without one.
fn parse(output: &[u8]) -> Option<Vec<(OsString, OsString)>> {
    let start = output
        .windows(MARKER.len())
        .position(|window| window == MARKER.as_bytes())?
        + MARKER.len();
    let vars = output[start..]
        .split(|&byte| byte == 0)
        .filter_map(|entry| {
            let eq = entry.iter().position(|&byte| byte == b'=')?;
            let (name, value) = (&entry[..eq], &entry[eq + 1..]);
            // `set_var` panics on an empty name
            if name.is_empty() || SHELL_OWN.contains(&name) {
                return None;
            }
            Some((
                OsString::from_vec(name.to_vec()),
                OsString::from_vec(value.to_vec()),
            ))
        })
        .collect();
    Some(vars)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect()
    }

    #[test]
    fn parse_skips_what_rc_files_print() {
        let output = format!("Welcome!\n{MARKER}A=1\0B=x=y\0EMPTY=\0");
        assert_eq!(
            parse(output.as_bytes()),
            Some(vars(&[("A", "1"), ("B", "x=y"), ("EMPTY", "")]))
        );
    }

    #[test]
    fn parse_keeps_multiline_values() {
        let output = format!("{MARKER}KEY=line one\nline two\0");
        assert_eq!(
            parse(output.as_bytes()),
            Some(vars(&[("KEY", "line one\nline two")]))
        );
    }

    #[test]
    fn parse_leaves_out_the_shells_own_variables() {
        let output = format!("{MARKER}PWD=/tmp\0OLDPWD=/\0SHLVL=2\0_=/usr/bin/env\0A=1\0");
        assert_eq!(parse(output.as_bytes()), Some(vars(&[("A", "1")])));
    }

    #[test]
    fn parse_skips_entries_set_var_would_refuse() {
        let output = format!("{MARKER}=nameless\0no-equals\0A=1\0");
        assert_eq!(parse(output.as_bytes()), Some(vars(&[("A", "1")])));
    }

    #[test]
    fn parse_needs_the_marker() {
        assert_eq!(parse(b"sh: printf: not found\nA=1\0"), None);
    }

    /// Capture from `/bin/sh` with `rc` as its rc file: a POSIX shell sources
    /// `$ENV` when interactive, as bash does ~/.bashrc
    fn capture_with_rc(
        name: &str,
        rc: &str,
        timeout: Duration,
    ) -> Result<Vec<(OsString, OsString)>> {
        let path =
            std::env::temp_dir().join(format!("k3dev-shell-env-{}-{}", name, std::process::id()));
        std::fs::write(&path, rc).unwrap();
        let mut command = command(Path::new("/bin/sh"));
        command.env("ENV", &path);
        let vars = capture(command, timeout);
        let _ = std::fs::remove_file(&path);
        vars
    }

    #[test]
    fn capture_reads_what_the_rc_file_exports() {
        let rc = "echo 'rc noise'\nexport K3DEV_SHELL_ENV_TEST='from rc'\n";
        let vars = capture_with_rc("export", rc, Duration::from_secs(10)).unwrap();
        assert!(vars.contains(&("K3DEV_SHELL_ENV_TEST".into(), "from rc".into())));
    }

    #[test]
    fn capture_gives_up_on_a_shell_that_hangs() {
        let started = Instant::now();
        let result = capture_with_rc("hang", "exec sleep 30\n", Duration::from_millis(300));
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
