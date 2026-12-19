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
    let _ = tracing_subscriber::fmt().with_max_level(tracing::Level::DEBUG).try_init();
    let Cli { command, working_dir, .. } = cli;
    let base = working_dir.as_deref();
    let Some(command) = command else {
        print_line("OpenSkyDrive on Linux: there is no session yet; the Linux backends are not built.");
        return Ok(());
    };
    match command {
        CliCommand::Doctor { .. } => unavailable("doctor"),
        CliCommand::Inspect => unavailable("inspect"),
        CliCommand::Capture { path, max_width } => {
            let path = resolve(base, &path);
            let frame = osd_capture::ScreenCapturer::new(max_width, hidden_app)
                .and_then(|capturer| capturer.capture())
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            std::fs::write(&path, &frame.jpeg)
                .map_err(|error| anyhow::anyhow!("could not write {}: {error}", path.display()))?;
            print_line(&format!(
                "OpenSkyDrive: wrote a {}x{} picture to {} ({} bytes).",
                frame.width,
                frame.height,
                path.display(),
                frame.jpeg.len()
            ));
        }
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

/// Linux has no bundle identifiers, and a PipeWire screencast stream cannot
/// exclude windows, so nothing is hidden; the app hides the overlay around
/// each capture instead.
fn hidden_app(_bundle_id: &str) -> bool {
    false
}
