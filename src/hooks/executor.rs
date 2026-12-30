use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::{timeout, Duration};

use crate::config::{HookCommand, HookEvent, HooksConfig};
use crate::ui::components::OutputLine;

/// Executor for running hook commands
pub struct HookExecutor {
    config: HooksConfig,
    /// Standalone kubeconfig pinned to this cluster, if one has been written.
    /// Without it no hook runs, unless its configured env has a `KUBECONFIG`.
    kubeconfig: Option<PathBuf>,
    /// Kubeconfig context name for this cluster
    context: String,
}

impl HookExecutor {
    pub fn new(config: HooksConfig, kubeconfig: Option<PathBuf>, context: String) -> Self {
        Self {
            config,
            kubeconfig,
            context,
        }
    }

    /// Environment for a hook process.
    ///
    /// `KUBECONFIG` and `K3DEV_CONTEXT` are injected so a hook reaches the
    /// cluster it was fired for rather than whatever the user's current-context
    /// points at — which may well be a context left over from a deleted
    /// cluster. Configured env wins, so a hook can still opt out.
    fn hook_env(&self, hook: &HookCommand) -> HashMap<String, String> {
        let mut env: HashMap<String, String> = HashMap::new();

        env.insert("K3DEV_CONTEXT".to_string(), self.context.clone());
        if let Some(path) = &self.kubeconfig {
            env.insert("KUBECONFIG".to_string(), path.to_string_lossy().to_string());
        }

        // Global env, then hook-specific env (most specific wins)
        for (key, value) in self.config.env.iter().chain(hook.env.iter()) {
            env.insert(key.clone(), expand_home(value));
        }

        env
    }

    /// Execute all hooks for a given event
    pub async fn execute_hooks(
        &self,
        event: HookEvent,
        output_tx: mpsc::Sender<OutputLine>,
    ) -> Result<()> {
        let hooks = self.config.get_hooks(event);

        if hooks.is_empty() {
            return Ok(());
        }

        let _ = output_tx
            .send(OutputLine::info(format!(
                "Running {} hooks ({} total)...",
                event.as_str(),
                hooks.len()
            )))
            .await;

        for (index, hook) in hooks.iter().enumerate() {
            let _ = output_tx
                .send(OutputLine::info(format!(
                    "[{}/{}] {}",
                    index + 1,
                    hooks.len(),
                    hook.name
                )))
                .await;

            match self.execute_hook(hook, output_tx.clone()).await {
                Ok(_) => {
                    let _ = output_tx
                        .send(OutputLine::success(format!("  {} completed", hook.name)))
                        .await;
                }
                Err(e) => {
                    let message = format!("  {} failed: {}", hook.name, e);
                    let line = if hook.continue_on_error || !event.fails_start() {
                        OutputLine::warning(message)
                    } else {
                        OutputLine::error(message)
                    };
                    let _ = output_tx.send(line).await;

                    if !hook.continue_on_error {
                        return Err(anyhow!("Hook '{}' failed: {}", hook.name, e));
                    }
                }
            }
        }

        let _ = output_tx
            .send(OutputLine::success(format!(
                "{} hooks completed",
                event.as_str()
            )))
            .await;

        Ok(())
    }

    /// Execute a single hook command
    async fn execute_hook(
        &self,
        hook: &HookCommand,
        output_tx: mpsc::Sender<OutputLine>,
    ) -> Result<()> {
        // Expand workdir if specified
        let workdir = if let Some(ref wd) = hook.workdir {
            let expanded = expand_home(wd);
            let path = PathBuf::from(&expanded);
            if !path.exists() {
                return Err(anyhow!("Working directory does not exist: {}", expanded));
            }
            Some(expanded)
        } else {
            None
        };

        let env = self.hook_env(hook);
        if !env.contains_key("KUBECONFIG") {
            return Err(anyhow!(
                "Not run: the kubeconfig of cluster '{}' is missing, and kubectl would use \
                 your current context instead. `k3dev start` writes it again",
                self.context
            ));
        }

        // Build the command (platform-aware shell)
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.arg("/C").arg(&hook.command);
            c
        } else {
            let mut c = Command::new("sh");
            c.arg("-c").arg(&hook.command);
            c
        };

        if let Some(ref wd) = workdir {
            cmd.current_dir(wd);
        }

        // Set environment variables
        for (key, value) in &env {
            cmd.env(key, value);
        }

        // Configure stdio for streaming output
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        // A cancelled operation stops the hook too, rather than leaving it
        // waiting on a prompt nobody can answer any more
        cmd.kill_on_drop(true);

        // Under the TUI, give the hook a pty so tty prompts reach the popup
        let pty = crate::tty::attach_pty(&mut cmd)?;

        // Spawn the process
        let mut child = cmd.spawn()?;

        let pty_io = match pty {
            Some(pty) => Some(pty.start_io().await),
            None => None,
        };

        // Get stdout and stderr handles
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        // Spawn tasks to read stdout and stderr
        let mut stdout_handle = tokio::spawn(forward_lines(stdout, output_tx.clone(), |text| {
            OutputLine::info(text)
        }));
        let mut stderr_handle = tokio::spawn(forward_lines(stderr, output_tx.clone(), |text| {
            OutputLine::warning(text)
        }));

        // Wait for the process with timeout
        let timeout_duration = Duration::from_secs(hook.timeout);
        let result = timeout(timeout_duration, child.wait()).await;

        if result.is_err() {
            // Its output only ends with the process, so kill it first
            let _ = child.kill().await;
        }
        // The command is over, and what it wrote is read within a moment. The
        // output itself can stay open for much longer: a process the command
        // left in the background holds it for as long as it runs. Hence the
        // short wait, where waiting for the end would take the hook's timeout
        // out of force.
        let _ = timeout(OUTPUT_GRACE, async {
            let _ = (&mut stdout_handle).await;
            let _ = (&mut stderr_handle).await;
        })
        .await;
        stdout_handle.abort();
        stderr_handle.abort();
        if let Some(pty_io) = pty_io {
            pty_io.finish().await;
        }

        match result {
            Ok(Ok(status)) => {
                if status.success() {
                    Ok(())
                } else {
                    Err(anyhow!(
                        "Command exited with code {}",
                        status.code().unwrap_or(-1)
                    ))
                }
            }
            Ok(Err(e)) => Err(anyhow!("Failed to execute command: {}", e)),
            Err(_) => Err(anyhow!("Command timed out after {} seconds", hook.timeout)),
        }
    }
}

/// How long a hook's output is still read after its command has ended
const OUTPUT_GRACE: Duration = Duration::from_secs(1);

/// Pass a hook's output on, line by line.
///
/// Bytes that are not UTF-8 are replaced, not refused: giving up on them would
/// close the output under the command, which then dies of the next write.
async fn forward_lines<R>(
    source: Option<R>,
    output_tx: mpsc::Sender<OutputLine>,
    line: fn(String) -> OutputLine,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    let Some(source) = source else { return };
    let mut reader = BufReader::new(source);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let text = String::from_utf8_lossy(&buf);
        let text = text.trim_end_matches(['\n', '\r']);
        let _ = output_tx.send(line(format!("  {}", text))).await;
    }
}

/// Expand ~ to home directory in a path string
fn expand_home(path: &str) -> String {
    if path.starts_with('~') {
        if let Some(home) = dirs::home_dir() {
            return path.replacen('~', &home.to_string_lossy(), 1);
        }
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_expand_home() {
        let home = dirs::home_dir().unwrap();
        let home_str = home.to_string_lossy();

        assert_eq!(expand_home("~"), home_str.to_string());
        assert_eq!(expand_home("~/foo/bar"), format!("{}/foo/bar", home_str));
        assert_eq!(expand_home("/absolute/path"), "/absolute/path");
        assert_eq!(expand_home("relative/path"), "relative/path");
    }
}

#[cfg(test)]
mod env_tests {
    use super::*;

    fn executor(kubeconfig: Option<PathBuf>) -> HookExecutor {
        HookExecutor::new(HooksConfig::default(), kubeconfig, "k3dev".to_string())
    }

    fn hook() -> HookCommand {
        HookCommand {
            name: "t".to_string(),
            command: "true".to_string(),
            workdir: None,
            env: HashMap::new(),
            continue_on_error: false,
            timeout: 30,
        }
    }

    #[test]
    fn injects_cluster_context_and_pinned_kubeconfig() {
        let env = executor(Some(PathBuf::from("/state/k3dev.yaml"))).hook_env(&hook());

        assert_eq!(env.get("K3DEV_CONTEXT").map(String::as_str), Some("k3dev"));
        assert_eq!(
            env.get("KUBECONFIG").map(String::as_str),
            Some("/state/k3dev.yaml")
        );
    }

    #[tokio::test]
    async fn without_a_pinned_kubeconfig_a_hook_does_not_run() {
        let _guard = crate::tty::test_guard().await;
        let (tx, _rx) = mpsc::channel::<OutputLine>(32);
        let result = executor(None).execute_hook(&hook(), tx.clone()).await;
        let message = result.unwrap_err().to_string();
        assert!(message.contains("kubeconfig of cluster 'k3dev' is missing"));

        // One it names itself is as good
        let mut h = hook();
        h.env
            .insert("KUBECONFIG".to_string(), "/custom/config".to_string());
        assert!(executor(None).execute_hook(&h, tx).await.is_ok());
    }

    #[test]
    fn user_env_wins_over_injected_defaults() {
        let mut h = hook();
        h.env
            .insert("KUBECONFIG".to_string(), "/custom/config".to_string());

        let env = executor(Some(PathBuf::from("/state/k3dev.yaml"))).hook_env(&h);

        assert_eq!(
            env.get("KUBECONFIG").map(String::as_str),
            Some("/custom/config")
        );
    }
}

#[cfg(all(test, unix))]
mod failure_tests {
    use super::*;
    use crate::ui::components::OutputType;

    /// Run one failing hook for `event`; the result, and how its failure was
    /// reported.
    async fn run_failing(event: HookEvent, continue_on_error: bool) -> (Result<()>, OutputType) {
        // No terminal attached by another test while this one runs
        let _guard = crate::tty::test_guard().await;
        let hooks = vec![HookCommand {
            name: "broken".to_string(),
            command: "exit 3".to_string(),
            workdir: None,
            env: HashMap::new(),
            continue_on_error,
            timeout: 10,
        }];
        let mut config = HooksConfig::default();
        match event {
            HookEvent::OnClusterAvailable => config.on_cluster_available = hooks,
            HookEvent::OnServicesDeployed => config.on_services_deployed = hooks,
            HookEvent::OnSnapshotCreated => config.on_snapshot_created = hooks,
        }
        let kubeconfig = Some("/state/k3dev.yaml".into());
        let executor = HookExecutor::new(config, kubeconfig, "k3dev".to_string());
        let (tx, mut rx) = mpsc::channel::<OutputLine>(32);
        let result = executor.execute_hooks(event, tx).await;
        while let Some(line) = rx.recv().await {
            if line.content.contains("broken failed") {
                return (result, line.output_type);
            }
        }
        panic!("the failure was not reported");
    }

    #[tokio::test]
    async fn a_failing_hook_is_an_error() {
        let (result, reported) = run_failing(HookEvent::OnServicesDeployed, false).await;
        let message = result.unwrap_err().to_string();
        assert!(message.contains("'broken'") && message.contains("code 3"));
        assert!(matches!(reported, OutputType::Error));
    }

    /// Also when a process the hook started outlives it with its output open
    #[tokio::test]
    async fn a_hook_ends_at_its_timeout() {
        let _guard = crate::tty::test_guard().await;
        let hook = HookCommand {
            name: "slow".to_string(),
            command: "echo begun; sleep 6; true".to_string(),
            workdir: None,
            env: HashMap::new(),
            continue_on_error: false,
            timeout: 1,
        };
        let executor = HookExecutor::new(
            HooksConfig::default(),
            Some("/state/k3dev.yaml".into()),
            "k3dev".to_string(),
        );
        let (tx, mut rx) = mpsc::channel::<OutputLine>(32);
        let start = std::time::Instant::now();
        let result = executor.execute_hook(&hook, tx).await;
        assert!(result.unwrap_err().to_string().contains("timed out"));
        assert!(rx.recv().await.unwrap().content.contains("begun"));
        // Nothing holds on to the output any more
        assert!(rx.recv().await.is_none());
        let took = start.elapsed();
        assert!(took < Duration::from_secs(4), "took {:?}", took);
    }

    /// One hook on its own: its result, what it printed, and how long it took
    async fn run_one(command: &str, timeout: u64) -> (Result<()>, Vec<String>, Duration) {
        let _guard = crate::tty::test_guard().await;
        let hook = HookCommand {
            name: "one".to_string(),
            command: command.to_string(),
            workdir: None,
            env: HashMap::new(),
            continue_on_error: false,
            timeout,
        };
        let executor = HookExecutor::new(
            HooksConfig::default(),
            Some("/state/k3dev.yaml".into()),
            "k3dev".to_string(),
        );
        let (tx, mut rx) = mpsc::channel::<OutputLine>(32);
        let start = std::time::Instant::now();
        let result = executor.execute_hook(&hook, tx).await;
        let took = start.elapsed();
        let mut lines = Vec::new();
        while let Some(line) = rx.recv().await {
            lines.push(line.content);
        }
        (result, lines, took)
    }

    /// A command that has ended is not waited for any longer, whatever it
    /// left running with its output open
    #[tokio::test]
    async fn a_hook_is_over_when_its_command_is() {
        let (result, lines, took) = run_one("sleep 6 & echo begun", 30).await;
        assert!(result.is_ok(), "{:?}", result);
        assert!(lines.iter().any(|l| l.contains("begun")), "{:?}", lines);
        assert!(took < Duration::from_secs(4), "took {:?}", took);
    }

    #[tokio::test]
    async fn output_that_is_not_utf8_is_shown_and_does_not_end_the_hook() {
        let (result, lines, _) = run_one("printf 'caf\\351\\n'; echo after", 10).await;
        assert!(result.is_ok(), "{:?}", result);
        assert!(lines.iter().any(|l| l.contains("caf")), "{:?}", lines);
        assert!(lines.iter().any(|l| l.contains("after")), "{:?}", lines);
    }

    #[tokio::test]
    async fn a_failure_that_does_not_fail_the_start_is_a_warning() {
        let (result, reported) = run_failing(HookEvent::OnServicesDeployed, true).await;
        assert!(result.is_ok());
        assert!(matches!(reported, OutputType::Warning));

        let (_, reported) = run_failing(HookEvent::OnSnapshotCreated, false).await;
        assert!(matches!(reported, OutputType::Warning));
    }
}

#[cfg(all(test, unix))]
mod terminal_tests {
    use super::*;
    use crate::app::AppMessage;

    #[tokio::test]
    async fn tty_prompt_is_routed_through_the_attached_terminal() {
        let _guard = crate::tty::test_guard().await;
        let (app_tx, mut app_rx) = mpsc::channel::<AppMessage>(32);
        crate::tty::attach(app_tx);

        let hook = HookCommand {
            name: "mfa".to_string(),
            command:
                "printf 'Enter code: ' > /dev/tty; read -r code < /dev/tty; echo \"got $code\""
                    .to_string(),
            workdir: None,
            env: HashMap::new(),
            continue_on_error: false,
            timeout: 10,
        };
        let executor = HookExecutor::new(
            HooksConfig::default(),
            Some("/state/k3dev.yaml".into()),
            "k3dev".to_string(),
        );
        let (out_tx, mut out_rx) = mpsc::channel::<OutputLine>(32);
        let run = tokio::spawn(async move { executor.execute_hook(&hook, out_tx).await });

        let input = match app_rx.recv().await {
            Some(AppMessage::ChildTtyOpened { input }) => input,
            _ => panic!("expected the child terminal to open first"),
        };
        match app_rx.recv().await {
            Some(AppMessage::ChildTtyOutput(text)) => assert_eq!(text, "Enter code: "),
            _ => panic!("expected the tty prompt"),
        }
        input.send(b"123456\r".to_vec()).await.unwrap();

        run.await.unwrap().unwrap();
        let mut lines = Vec::new();
        while let Ok(line) = out_rx.try_recv() {
            lines.push(line.content);
        }
        assert!(
            lines.iter().any(|l| l.trim() == "got 123456"),
            "hook never received the typed input: {lines:?}"
        );
        // The tty echoes the typed code before the terminal closes
        loop {
            match app_rx.recv().await {
                Some(AppMessage::ChildTtyClosed) => break,
                Some(AppMessage::ChildTtyOutput(_)) => continue,
                _ => panic!("expected the child terminal to close"),
            }
        }

        crate::tty::detach();
    }

    /// Ctrl+C typed into the terminal interrupts the hook, even when k3dev
    /// runs with SIGINT ignored, as a background job of a non-interactive
    /// shell does.
    #[tokio::test]
    async fn ctrl_c_in_the_terminal_interrupts_the_hook() {
        use nix::sys::signal::{signal, SigHandler, Signal};

        let _guard = crate::tty::test_guard().await;
        let (app_tx, mut app_rx) = mpsc::channel::<AppMessage>(32);
        crate::tty::attach(app_tx);

        let hook = HookCommand {
            name: "mfa".to_string(),
            command: "printf 'Enter code: ' > /dev/tty; read -r code < /dev/tty".to_string(),
            workdir: None,
            env: HashMap::new(),
            continue_on_error: false,
            timeout: 10,
        };
        let executor = HookExecutor::new(
            HooksConfig::default(),
            Some("/state/k3dev.yaml".into()),
            "k3dev".to_string(),
        );
        let (out_tx, _out_rx) = mpsc::channel::<OutputLine>(32);
        // SAFETY: SIG_IGN installs no handler; the previous disposition is
        // restored once the hook has been spawned with SIGINT ignored
        let previous = unsafe { signal(Signal::SIGINT, SigHandler::SigIgn) }.unwrap();
        let run = tokio::spawn(async move { executor.execute_hook(&hook, out_tx).await });

        let input = match app_rx.recv().await {
            Some(AppMessage::ChildTtyOpened { input }) => input,
            _ => panic!("expected the child terminal to open first"),
        };
        unsafe { signal(Signal::SIGINT, previous) }.unwrap();
        assert!(matches!(
            app_rx.recv().await,
            Some(AppMessage::ChildTtyOutput(_))
        ));
        input.send(vec![0x03]).await.unwrap();

        let result = timeout(Duration::from_secs(5), run).await;
        crate::tty::detach();
        match result {
            Ok(Ok(Err(_))) => {}
            Ok(Ok(Ok(()))) => panic!("the interrupted hook reported success"),
            Ok(Err(e)) => panic!("the hook task failed: {e}"),
            Err(_) => panic!("Ctrl+C did not interrupt the hook"),
        }
    }

    /// A hook dropped while it waits at its prompt — the start was cancelled
    /// there — releases the terminal, so the app stops offering it input.
    #[tokio::test]
    async fn a_hook_dropped_at_its_prompt_releases_the_terminal() {
        let _guard = crate::tty::test_guard().await;
        let (app_tx, mut app_rx) = mpsc::channel::<AppMessage>(32);
        crate::tty::attach(app_tx);

        let hook = HookCommand {
            name: "mfa".to_string(),
            command: "printf 'Enter code: ' > /dev/tty; read -r code < /dev/tty".to_string(),
            workdir: None,
            env: HashMap::new(),
            continue_on_error: false,
            timeout: 10,
        };
        let executor = HookExecutor::new(
            HooksConfig::default(),
            Some("/state/k3dev.yaml".into()),
            "k3dev".to_string(),
        );
        let (out_tx, _out_rx) = mpsc::channel::<OutputLine>(32);
        let run = tokio::spawn(async move { executor.execute_hook(&hook, out_tx).await });

        assert!(matches!(
            app_rx.recv().await,
            Some(AppMessage::ChildTtyOpened { .. })
        ));
        assert!(matches!(
            app_rx.recv().await,
            Some(AppMessage::ChildTtyOutput(_))
        ));
        run.abort();
        let closed = timeout(Duration::from_secs(2), async {
            loop {
                match app_rx.recv().await {
                    Some(AppMessage::ChildTtyClosed) => return true,
                    Some(_) => continue,
                    None => return false,
                }
            }
        })
        .await;
        crate::tty::detach();

        assert!(
            matches!(closed, Ok(true)),
            "the terminal stayed open after its hook was dropped"
        );
    }

    /// Dropping a running hook — its operation was cancelled — stops it,
    /// rather than leaving it waiting on a prompt nobody can answer any more.
    #[tokio::test]
    async fn a_dropped_hook_is_stopped() {
        // No terminal attached by another test while this one runs
        let _guard = crate::tty::test_guard().await;
        let marker = std::env::temp_dir().join(format!("k3dev-hook-drop-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let hook = HookCommand {
            name: "slow".to_string(),
            command: format!("sleep 1; touch {}", marker.display()),
            workdir: None,
            env: HashMap::new(),
            continue_on_error: false,
            timeout: 10,
        };
        let executor = HookExecutor::new(
            HooksConfig::default(),
            Some("/state/k3dev.yaml".into()),
            "k3dev".to_string(),
        );
        let (out_tx, _out_rx) = mpsc::channel::<OutputLine>(32);

        let cut_short = timeout(
            Duration::from_millis(200),
            executor.execute_hook(&hook, out_tx),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let survived = marker.exists();
        let _ = std::fs::remove_file(&marker);

        assert!(
            cut_short.is_err(),
            "the hook finished before it was dropped"
        );
        assert!(!survived, "the dropped hook kept running");
    }
}
