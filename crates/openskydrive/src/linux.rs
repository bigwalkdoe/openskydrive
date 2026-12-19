//! Linux entry points.
//!
//! The Linux backends land in later tasks: capture (2), overlay (3), input (4)
//! and the app shell (5). Until then each subcommand reports that it is not
//! available yet, naming what it would do, so a missing backend is never silent.

use crate::{Cli, CliCommand, resolve};

/// Runs one command on Linux.
///
/// # Errors
/// Returns an error only when writing the message to standard output fails.
pub fn run(cli: Cli) -> anyhow::Result<()> {
    let Cli { command, working_dir, .. } = cli;
    let base = working_dir.as_deref();
    let Some(command) = command else {
        print_line("OpenSkyDrive on Linux: there is no session yet; the Linux backends are not built.");
        return Ok(());
    };
    match command {
        CliCommand::Doctor { .. } => unavailable("doctor"),
        CliCommand::Inspect => unavailable("inspect"),
        CliCommand::Capture { path, .. } => print_line(&format!(
            "OpenSkyDrive on Linux: capture is not available yet; it would write {}.",
            resolve(base, &path).display()
        )),
        CliCommand::Start(_) => unavailable("start"),
        CliCommand::Setup => unavailable("setup"),
        CliCommand::FailureDialog { .. } => unavailable("failure-dialog"),
        CliCommand::Open(_) => unavailable("open"),
        CliCommand::AudioCheck => unavailable("audio-check"),
        CliCommand::CursorDemo { .. } => unavailable("cursor-demo"),
        CliCommand::Logs { .. } => unavailable("logs"),
        CliCommand::Run(_) => unavailable("run"),
    }
    Ok(())
}

/// Prints one line to standard output. A closed pipe is not an error.
fn print_line(text: &str) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{text}");
}

/// Prints that a command is not available on Linux yet.
fn unavailable(command: &str) {
    print_line(&format!("OpenSkyDrive on Linux: `{command}` is not available yet."));
}
