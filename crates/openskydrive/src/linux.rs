//! Linux entry points.
//!
//! The Linux backends land in later tasks: capture (2), overlay (3), input (4)
//! and the app shell (5). Until then each subcommand reports that it is not
//! available yet, naming what it would do, so a missing backend is never silent.

use crate::live_linux;
use crate::{Cli, CliCommand, InputBackend, resolve};
use anyhow::Context;
use osd_command::{Command, Modifiers, MouseButton, parse_line};
use osd_input::linux::{LinuxEventSink, UinputEventSink};
use osd_input::{EventSink, Executor, ExecutorConfig, InputError, MouseAction, PictureGeometry, ScreenPoint};
use osd_overlay::{OverlayHandle, install};
use std::io::BufRead;
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod doctor;

/// How long a multi-key row pauses between presses, as in a live session.
const KEY_GAP: Duration = osd_input::KEY_GAP;

/// Runs one command on Linux.
///
/// # Errors
/// Returns an error only when writing the message to standard output fails.
pub fn run(cli: Cli) -> anyhow::Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();
    let Cli { command, working_dir, .. } = cli;
    let base = working_dir.as_deref();
    let Some(command) = command else {
        print_line("OpenSkyDrive on Linux: there is no session yet; the Linux backends are not built.");
        return Ok(());
    };
    match command {
        CliCommand::Doctor { .. } => doctor::report(),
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
            Ok(())
        }
        CliCommand::Start(options) => live_linux::run(options),
        CliCommand::Setup => unavailable("setup"),
        CliCommand::FailureDialog { .. } => unavailable("failure-dialog"),
        CliCommand::Open(_) => unavailable("open"),
        CliCommand::AudioCheck => unavailable("audio-check"),
        CliCommand::CursorDemo { .. } => unavailable("cursor-demo"),
        CliCommand::Logs { .. } => unavailable("logs"),
        CliCommand::Run(options) => run_session(options),
    }
}

/// Reads commands from standard input and carries them out with the chosen input sink,
/// showing the agent cursor on the overlay as it goes.
fn run_session(options: crate::RunOptions) -> anyhow::Result<()> {
    let geometry = picture_geometry(options.picture_width);
    let centre = ScreenPoint { x: geometry.width / 2.0, y: geometry.height / 2.0 };
    let sink: SessionSink = match options.input_backend {
        InputBackend::Portal => SessionSink::Portal(
            LinuxEventSink::new(centre, (geometry.width as u32, geometry.height as u32))
                .context("could not open the portal input backend")?,
        ),
        InputBackend::Uinput => SessionSink::Uinput(
            UinputEventSink::new(centre, (geometry.width as u32, geometry.height as u32))
                .context("could not open the uinput input backend; run `scripts/setup-uinput.sh`")?,
        ),
    };
    let executor = Arc::new(Mutex::new(Executor::new(sink, geometry, ExecutorConfig::default())));
    let overlay = install(geometry.points_per_pixel).context("there is no screen to draw the overlay on")?;

    // The GTK main loop owns the overlay window, so the command loop runs on a
    // worker thread and the main thread runs the loop. The worker exits the
    // process when the input stream ends, which also stops the GTK loop.
    let worker_executor = Arc::clone(&executor);
    std::thread::spawn(move || {
        let succeeded = run_lines(|command| execute_command(command, &worker_executor, &overlay));
        if let Err(error) = lock(&worker_executor).release_all() {
            tracing::error!(%error, "could not release held input");
        }
        // Stop the GTK loop before exiting, so the overlay is not redrawn while
        // the process tears down; the main thread exits with the same code.
        let code = if succeeded { 0 } else { 1 };
        osd_overlay::request_shutdown(code);
        let _ = osd_overlay::wait_shutdown_timeout(Duration::from_secs(2));
        std::process::exit(code);
    });

    // The main thread runs the GTK loop: the overlay and the confirm chip draw
    // and take clicks on it. It never returns.
    osd_overlay::run_event_loop();
}

/// One input session: the portal backend or the uinput backend.
enum SessionSink {
    Portal(LinuxEventSink),
    Uinput(UinputEventSink),
}

impl EventSink for SessionSink {
    fn pointer_position(&mut self) -> Result<ScreenPoint, InputError> {
        match self {
            SessionSink::Portal(sink) => sink.pointer_position(),
            SessionSink::Uinput(sink) => sink.pointer_position(),
        }
    }

    fn mouse(
        &mut self,
        action: MouseAction,
        button: MouseButton,
        at: ScreenPoint,
        click_count: u8,
        modifiers: Modifiers,
    ) -> Result<(), InputError> {
        match self {
            SessionSink::Portal(sink) => sink.mouse(action, button, at, click_count, modifiers),
            SessionSink::Uinput(sink) => sink.mouse(action, button, at, click_count, modifiers),
        }
    }

    fn key(&mut self, keycode: u16, is_down: bool, modifiers: Modifiers) -> Result<(), InputError> {
        match self {
            SessionSink::Portal(sink) => sink.key(keycode, is_down, modifiers),
            SessionSink::Uinput(sink) => sink.key(keycode, is_down, modifiers),
        }
    }

    fn type_character(&mut self, character: char) -> Result<(), InputError> {
        match self {
            SessionSink::Portal(sink) => sink.type_character(character),
            SessionSink::Uinput(sink) => sink.type_character(character),
        }
    }

    fn scroll(&mut self, dy: i32, dx: i32, modifiers: Modifiers) -> Result<(), InputError> {
        match self {
            SessionSink::Portal(sink) => sink.scroll(dy, dx, modifiers),
            SessionSink::Uinput(sink) => sink.scroll(dy, dx, modifiers),
        }
    }

    fn pause(&mut self, duration: Duration) {
        match self {
            SessionSink::Portal(sink) => sink.pause(duration),
            SessionSink::Uinput(sink) => sink.pause(duration),
        }
    }
}

/// Carries out one command, stopping the session on the first failure.
fn execute_command(
    command: &Command,
    executor: &Arc<Mutex<Executor<SessionSink>>>,
    overlay: &OverlayHandle,
) -> Result<(), InputError> {
    if command.is_annotation() {
        overlay.apply(command.clone());
        return Ok(());
    }
    if matches!(command, Command::Inspect) {
        return Err(InputError::Other("inspect is not available on Linux".into()));
    }
    if matches!(command, Command::Open(_) | Command::OpenAddress(_) | Command::Window(_)) {
        return Err(InputError::Other(
            "opening apps, opening web addresses and arranging windows are not available on Linux".into(),
        ));
    }
    if matches!(command, Command::Find(_) | Command::Aimed { .. }) {
        return Err(InputError::Other("finding things by description is not available in `run`".into()));
    }
    show_cursor_target(command, overlay);
    let mut executor = lock(executor);
    if let Command::Keys { chords, times } = command {
        // One press at a time, as in a live session.
        for (index, press) in key_presses(chords, *times).iter().enumerate() {
            if index > 0 {
                std::thread::sleep(KEY_GAP);
            }
            executor.execute(press)?;
        }
        return Ok(());
    }
    match executor.execute(command) {
        Ok(()) => {
            overlay.set_cursor(executor.pointer_in_picture()?);
            if matches!(command, Command::Click { .. } | Command::Drag { .. }) {
                overlay.click_cursor();
            }
            Ok(())
        }
        Err(InputError::NotInput) => {
            tracing::info!(?command, "not supported by `run` yet");
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Shows the agent cursor at a command's target before the pointer gets there.
fn show_cursor_target(command: &Command, overlay: &OverlayHandle) {
    let target = match command {
        Command::Move { target: osd_command::MoveTarget::Absolute(point), .. } => Some(*point),
        Command::Click { at: Some(point), .. } => Some(*point),
        Command::Drag { path, .. } => path.last().copied(),
        _ => None,
    };
    if let Some(point) = target {
        overlay.set_cursor(point);
    }
}

/// A row of keys as single presses, in the order they are pressed: the whole row `times` times.
fn key_presses(chords: &[osd_command::KeyChord], times: u32) -> Vec<Command> {
    (0..times).flat_map(|_| chords.iter().map(|chord| Command::Press(*chord))).collect()
}

/// Reads commands from standard input line by line and passes each to `execute`, stopping on
/// the first error or `stop`. Returns true if every line ran.
fn run_lines<F>(mut execute: F) -> bool
where
    F: FnMut(&Command) -> Result<(), InputError>,
{
    for line in std::io::stdin().lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(error) => {
                tracing::error!(%error, "could not read standard input");
                return false;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let command = match parse_line(&line) {
            Ok(Command::Stop) => return true,
            Ok(command) => command,
            Err(error) => {
                tracing::error!(error = %error, line = %line, "stopped: invalid command");
                return false;
            }
        };
        if let Err(error) = execute(&command) {
            tracing::error!(%error, line = %line, "stopped: command failed");
            return false;
        }
    }
    true
}

/// Locks the shared executor.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().expect("the executor lock is poisoned")
}

/// How large the captured picture is: Linux has no display configuration to read yet, so the
/// picture is `width` pixels wide and 16:9 tall, one pixel per screen point.
fn picture_geometry(picture_width: Option<f64>) -> PictureGeometry {
    let width = picture_width.filter(|width| width.is_finite() && *width >= 64.0).unwrap_or(1280.0);
    let height = width * 9.0 / 16.0;
    PictureGeometry { display_origin: ScreenPoint { x: 0.0, y: 0.0 }, points_per_pixel: 1.0, width, height }
}

/// Prints one line to standard output. A closed pipe is not an error.
fn print_line(text: &str) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{text}");
}

/// Prints that a command is not available on Linux yet.
fn unavailable(command: &str) -> anyhow::Result<()> {
    print_line(&format!("OpenSkyDrive on Linux: `{command}` is not available yet."));
    Ok(())
}

/// Linux has no bundle identifiers, and a PipeWire screencast stream cannot
/// exclude windows, so nothing is hidden; the app hides the overlay around
/// each capture instead.
fn hidden_app(_bundle_id: &str) -> bool {
    false
}
