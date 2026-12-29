//! Command execution utilities
//!
//! This module provides helper types for executing async commands with
//! common patterns like output forwarding, timeouts, and cancellation.

use std::future::Future;
use std::time::Duration;
use tokio::sync::mpsc;

use crate::app::AppMessage;
use crate::ui::components::OutputLine;

/// Context for command execution
pub struct CommandContext {
    /// Sender for output lines
    pub output_tx: mpsc::Sender<OutputLine>,
    /// How the operation ended, for the task that forwards its output
    ended_tx: mpsc::Sender<Result<(), String>>,
    /// Timeout duration
    pub timeout: Duration,
}

impl CommandContext {
    /// Create a new command context
    pub fn new(
        message_tx: mpsc::Sender<AppMessage>,
        timeout: Duration,
    ) -> (Self, mpsc::Sender<OutputLine>) {
        let (output_tx, mut output_rx) = mpsc::channel::<OutputLine>(100);
        let (ended_tx, mut ended_rx) = mpsc::channel::<Result<(), String>>(1);

        // Forward the output, and the completion after the lines sent before it.
        // Not after the last line: what the operation left running in the
        // background can go on reporting for long.
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(line) = output_rx.recv() => {
                        let _ = message_tx.send(AppMessage::OutputLine(line)).await;
                    }
                    Some(result) = ended_rx.recv() => {
                        while let Ok(line) = output_rx.try_recv() {
                            let _ = message_tx.send(AppMessage::OutputLine(line)).await;
                        }
                        let exit_code = i32::from(result.is_err());
                        if let Err(e) = result {
                            // An output line, since the popup that shows the
                            // command's output doesn't show `AppMessage::Error`
                            let _ = message_tx
                                .send(AppMessage::OutputLine(OutputLine::error(e)))
                                .await;
                        }
                        let _ = message_tx.send(AppMessage::CommandComplete(exit_code)).await;
                    }
                    else => break,
                }
            }
        });

        (
            Self {
                output_tx: output_tx.clone(),
                ended_tx,
                timeout,
            },
            output_tx,
        )
    }

    /// Execute an async operation with timeout and proper completion handling
    ///
    /// The operation receives an output sender and should return Ok(()) on success
    /// or Err(error_message) on failure.
    pub async fn execute<F, Fut>(self, operation: F)
    where
        F: FnOnce(mpsc::Sender<OutputLine>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), String>> + Send,
    {
        let result = tokio::time::timeout(self.timeout, operation(self.output_tx))
            .await
            .unwrap_or_else(|_| Err("Operation timed out".to_string()));
        let _ = self.ended_tx.send(result).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_command_context_creation() {
        let (tx, _rx) = mpsc::channel(10);
        let (ctx, _output_tx) = CommandContext::new(tx, Duration::from_secs(1));
        assert_eq!(ctx.timeout, Duration::from_secs(1));
    }

    #[tokio::test]
    async fn a_failure_is_part_of_the_commands_output() {
        let (tx, mut rx) = mpsc::channel(10);
        let (ctx, _output_tx) = CommandContext::new(tx, Duration::from_secs(1));
        ctx.execute(|_| async { Err("it broke".to_string()) }).await;
        assert!(matches!(
            rx.recv().await,
            Some(AppMessage::OutputLine(line)) if line.content == "it broke"
        ));
        assert!(matches!(
            rx.recv().await,
            Some(AppMessage::CommandComplete(1))
        ));
    }

    /// Several workers, as in the app, so that the tasks really race
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn completion_follows_the_output_but_not_what_runs_on() {
        for _ in 0..200 {
            let (tx, mut rx) = mpsc::channel(100);
            let (ctx, background_tx) = CommandContext::new(tx, Duration::from_secs(5));
            ctx.execute(|output| async move {
                for i in 0..20 {
                    let _ = output.send(OutputLine::info(i.to_string())).await;
                }
                Err("it broke".to_string())
            })
            .await;

            let mut lines = Vec::new();
            while let Some(AppMessage::OutputLine(line)) = rx.recv().await {
                lines.push(line.content);
            }
            assert_eq!(lines.len(), 21, "{lines:?}");
            assert_eq!(lines[20], "it broke");

            let _ = background_tx.send(OutputLine::info("deployed")).await;
            assert!(matches!(
                rx.recv().await,
                Some(AppMessage::OutputLine(line)) if line.content == "deployed"
            ));
        }
    }
}
