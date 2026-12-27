//! Run tools without involving a shell. Never include command arguments
//! or the environment in diagnostics (they can include signing material).
use anyhow::{Context, Result, ensure};
use std::process::{Command, Stdio};

pub trait CommandExt {
    /// Use the caller's stdio unless the task configured a redirection.
    fn run(&mut self) -> Result<()>;
    /// Capture text output with trailing whitespace removed. Keep errors visible.
    fn read(&mut self) -> Result<String>;
}

impl CommandExt for Command {
    fn run(&mut self) -> Result<()> {
        let status = self
            .status()
            .with_context(|| format!("starting {:?}", self.get_program()))?;
        ensure!(
            status.success(),
            "{:?} exited with {status}",
            self.get_program()
        );
        Ok(())
    }

    fn read(&mut self) -> Result<String> {
        let output = self
            .stderr(Stdio::inherit())
            .output()
            .with_context(|| format!("starting {:?}", self.get_program()))?;
        ensure!(
            output.status.success(),
            "{:?} exited with {}",
            self.get_program(),
            output.status
        );
        Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
    }
}

/// A task implemented by a separate runtime should receive signals directly
/// (scheduled backup cancellation, for example) and preserve its exit status.
pub fn handoff(mut command: Command) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(command.exec()).with_context(|| format!("starting {:?}", command.get_program()))
    }
    #[cfg(not(unix))]
    {
        command.run()
    }
}
