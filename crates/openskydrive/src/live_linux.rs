//! The `start` subcommand: a live session with the realtime model.
//!
//! Threads: the main thread waits for the session to end; a network thread runs the
//! connection; a conductor thread reacts to the model's events; a worker thread executes
//! commands one at a time and takes pictures.
//!
//! Interruption works through turns. Every time the person starts speaking the turn number
//! goes up. Each batch of commands belongs to the turn in which it began, and work from an
//! earlier turn is never executed.

use crate::InputBackend;
use crate::StartOptions;
use crate::batch::{self, CallLog};
use crate::gate;
use crate::session_log;
use anyhow::Context;
use osd_capture::ScreenCapturer;
use osd_capture::{ChangeDetector, Frame, SettleRule, Settler};
use osd_command::{AimedAction, Command, Modifiers, MouseButton, MoveTarget, Point, parse_line};
use osd_engine::locate::LocateClient;
use osd_engine::protocol::SessionSettings;
use osd_engine::realtime::{ApiKey, RealtimeConfig, SessionEnd};
use osd_engine::reply_mode::SharedReplyMode;
use osd_engine::task_desk::TaskDesk;
use osd_engine::{EngineEvent, EngineInput, SAMPLE_RATE, instructions};
use osd_input::linux::portal::PointerSpace;
use osd_input::linux::{LinuxEventSink, UinputEventSink, monitor_physical_input};
use osd_input::{EventSink, Executor, ExecutorConfig, InputError, MouseAction, PictureGeometry, ScreenPoint};
use osd_overlay::cursor::Signals as MoodSignals;
use osd_overlay::{Mood, OverlayHandle, install};
use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// The Linux input sink: the portal backend or the uinput backend, chosen by a flag.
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
            SessionSink::Portal(sink) => {
                sink.set_pointer_space(pointer_space());
                sink.mouse(action, button, at, click_count, modifiers)
            }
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

/// The shared executor, for the Linux input sinks.
type SharedExecutor = Arc<Mutex<Executor<SessionSink>>>;

/// Locks the shared executor.
fn lock(executor: &SharedExecutor) -> MutexGuard<'_, Executor<SessionSink>> {
    executor.lock().expect("the executor lock is poisoned")
}

/// Set once the process is exiting on a signal. Nothing may clear the executor's cancel flag
/// after this.
static IS_SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

/// The screencast stream that absolute pointer positions go on, once a capture has
/// opened it: the capture and input portals are separate sessions, so this is how the
/// pointer side learns the stream the compositor maps positions onto.
static POINTER_SPACE: Mutex<Option<PointerSpace>> = Mutex::new(None);

/// The stream for absolute pointer positions, when a capture has opened it.
fn pointer_space() -> Option<PointerSpace> {
    *POINTER_SPACE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Records the stream a capture session is using, with the picture size commands use.
fn remember_pointer_space(capturer: &ScreenCapturer, picture: (u32, u32)) {
    let Some((stream, screen)) = capturer.stream_info() else {
        return;
    };
    let (Ok(x), Ok(y)) = (u32::try_from(screen.0), u32::try_from(screen.1)) else {
        return;
    };
    *POINTER_SPACE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
        Some(PointerSpace { stream, picture, screen: (x, y) });
}

/// Time for the screen to settle after earlier lines of a call, before a lookup.
const SETTLE: Duration = Duration::from_millis(350);
/// Time between two looks at the screen while waiting for it to stop changing.
const SETTLE_POLL: Duration = Duration::from_millis(60);
/// A connection that lasted at least this long counts as having worked; one that ended
/// sooner counts as a failed attempt.
const HEALTHY_CONNECTION: Duration = Duration::from_secs(30);
/// How long to wait for the words of a sound heard during a pause before treating it as
/// a request.
const WORDS_TIMEOUT: Duration = Duration::from_secs(3);
/// Longest wait for queued speech to finish playing before `--exit-when-idle` exits.
const MAX_PLAYBACK_WAIT: Duration = Duration::from_secs(120);
/// How long the person has to approve a risky step on the confirm chip.
const CONFIRM_WAIT: Duration = Duration::from_secs(15);

/// Work for the worker thread. `turn` is the turn the work belongs to.
enum Work {
    Line {
        call_id: String,
        line: String,
        turn: u64,
    },
    Finish {
        call_id: String,
        turn: u64,
        is_complete: bool,
    },
    /// The batch was cut off; drop its state and release what it held.
    Abort {
        call_id: String,
    },
    Picture,
    /// The session was renewed: forget open batches and let go of everything.
    Reset,
    /// Send a picture if the screen changed by itself and nothing is running.
    Watch,
    /// Send typed text, after any picture queued before it.
    Say(String),
    /// Ask for a reply to what the person said, after any picture queued before it.
    Reply,
    /// Call a tool of an added app.
    Tool {
        call_id: String,
        name: String,
        arguments: String,
        turn: u64,
    },
}

/// What the conductor reacts to.
enum Signal {
    /// Something from the model.
    Engine(EngineEvent),
    /// The connection ended and a new session is being started.
    Reconnecting,
    /// The words of a piece of speech heard during a pause did not arrive in time.
    WordsOverdue(String),
}

/// State shared between the conductor and the worker.
struct Shared {
    /// Set when the person presses a key; cleared when a new batch begins.
    has_person_typed: AtomicBool,
    /// True while a command is being carried out.
    is_executing: AtomicBool,
    /// True while a screen check is waiting in the worker's queue.
    is_watch_queued: AtomicBool,
    /// True while the assistant is paused because of a sound: no new command may start.
    is_held: AtomicBool,
    /// True from the moment a reply is known to be coming until it starts.
    is_reply_expected: AtomicBool,
    /// True while the model is producing a reply. Kept for the cursor.
    is_replying: AtomicBool,
    /// True from the start of a sound in the microphone until it ends. Kept for the cursor.
    is_person_speaking: AtomicBool,
    /// True while a position is being looked up. Kept for the cursor.
    is_looking: AtomicBool,
    /// True while the assistant waits for its name (`--wake-word`): nothing from the
    /// microphone or the screen is sent.
    is_asleep: AtomicBool,
    inputs: UnboundedSender<EngineInput>,
    turn: AtomicU64,
    /// Set while the executor should stop what it is doing.
    cancel: Arc<AtomicBool>,
    /// The task being worked on, and what the model was told about it.
    task: Mutex<TaskDesk>,
    /// When the session began; task times count from here.
    started: Instant,
}

impl Shared {
    fn turn(&self) -> u64 {
        self.turn.load(Ordering::SeqCst)
    }

    fn send(&self, input: EngineInput) {
        // A closed channel means the session is over and the process is about to exit.
        let _ = self.inputs.send(input);
    }

    /// The task desk. A panic while it was held cannot leave it half changed in a way that
    /// matters more than losing the task, so a poisoned lock is used as it is.
    fn task(&self) -> MutexGuard<'_, TaskDesk> {
        self.task.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The time since the session began, the clock of its tasks.
    fn now(&self) -> Duration {
        self.started.elapsed()
    }
}

/// Runs a live session until the connection ends or the process is interrupted.
///
/// # Errors
/// Returns an error when a permission, the API key, the screen or an audio device is missing.
pub fn run(options: StartOptions) -> anyhow::Result<()> {
    let api_key = load_api_key(&options.keychain_service, &options.keychain_account)?;
    run_with_key(options, api_key)
}

/// Ends the process at once after a failure that ends the session.
fn exit_on_failure(reason: &str) -> ! {
    session_log::record("error", reason);
    tracing::error!(reason, "session failed");
    std::process::exit(1)
}

pub fn run_with_key(options: StartOptions, api_key: ApiKey) -> anyhow::Result<()> {
    // Linux has no wake word: the microphone is always listening when the session runs.
    if options.wake_word {
        anyhow::bail!("--wake-word is not available on Linux: there is no speech recognition here");
    }
    if options.talk_key {
        anyhow::bail!("--talk-key is not available on Linux: there is no speech recognition here");
    }
    if options.say.is_some() && options.wake_word {
        anyhow::bail!("--say starts a request at once, so it cannot be used with --wake-word");
    }

    // On Wayland the protected-app guard cannot be enforced: a PipeWire screencast
    // stream cannot exclude windows, so a password manager or system password prompt
    // that is visible may appear in pictures. Warn the person once at session start.
    if is_running_on_wayland() {
        tracing::warn!(
            "running on Wayland: protected-app detection is unavailable, so a password \
             manager or system password prompt that is visible may appear in pictures. \
             Close sensitive apps before starting a session."
        );
    }

    // Linux has no display configuration to read, so the picture is `picture_width`
    // pixels wide and 16:9 tall; the first capture reports the real size.
    let width = options.picture_width;
    let height = (width * 9 / 16) as u32;

    if !options.no_log {
        match session_log::start() {
            Ok(path) => tracing::info!(path = %path.display(), "session log"),
            Err(error) => tracing::warn!(%error, "no session log will be written"),
        }
    }
    session_log::record(
        "start",
        &format!(
            "version {} model {} voice {} picture {width}x{height} audio {} backend {}",
            env!("CARGO_PKG_VERSION"),
            options.model,
            options.voice,
            if options.no_audio { "off" } else { "on" },
            options.input_backend,
        ),
    );
    let geometry = PictureGeometry {
        display_origin: ScreenPoint { x: 0.0, y: 0.0 },
        points_per_pixel: 1.0,
        width: width as f64,
        height: height as f64,
    };
    let sink = open_sink(options.input_backend, (width, height))?;
    let executor = Executor::new(sink, geometry, ExecutorConfig::default());
    let cancel = executor.cancel_flag();
    let executor: SharedExecutor = Arc::new(Mutex::new(executor));
    release_input_on_interrupt(Some(Arc::clone(&executor)))?;

    let overlay = install(geometry.points_per_pixel).context("there is no screen to draw the overlay on")?;
    if options.record {
        // Safe for the model's pictures: the capturer leaves this app's windows out.
        overlay.set_visible_in_recordings(true);
    }
    overlay.set_cursor_enabled(!options.no_cursor);
    // The cursor starts where the pointer is; from then on it goes where the assistant acts.
    match lock(&executor).pointer_in_picture() {
        Ok(pointer) => overlay.set_cursor(pointer),
        Err(error) => tracing::warn!(%error, "the cursor could not be placed yet"),
    }

    let (inputs, engine_inputs) = unbounded_channel();
    let shared = Arc::new(Shared {
        has_person_typed: AtomicBool::new(false),
        is_executing: AtomicBool::new(false),
        is_watch_queued: AtomicBool::new(false),
        is_held: AtomicBool::new(false),
        is_reply_expected: AtomicBool::new(false),
        is_replying: AtomicBool::new(false),
        is_person_speaking: AtomicBool::new(false),
        is_looking: AtomicBool::new(false),
        is_asleep: AtomicBool::new(false),
        inputs,
        turn: AtomicU64::new(0),
        cancel,
        task: Mutex::new(TaskDesk::default()),
        started: Instant::now(),
    });
    let (signals, signal_queue) = mpsc::channel();

    // Watches the person's own key presses without grabbing anything, so a takeover
    // ends a running batch. Held until the app exits: the watcher stops when dropped.
    let _key_monitor = monitor_physical_input({
        let shared = Arc::clone(&shared);
        move || {
            shared.has_person_typed.store(true, Ordering::SeqCst);
            if shared.is_executing.load(Ordering::SeqCst) {
                shared.cancel.store(true, Ordering::SeqCst);
            }
        }
    });
    if _key_monitor.is_none() {
        session_log::record("error", "the physical input monitor could not start");
        tracing::warn!(
            "the physical input monitor could not start (no readable device in /dev/input; \
             the input group is needed); typing will not end a running batch"
        );
    }

    let is_ready = Arc::new(AtomicBool::new(false));
    // The streams stop when dropped, so they are held until the app exits.
    let audio = if options.no_audio {
        None
    } else {
        Some(start_audio(&shared, Arc::clone(&is_ready), !options.no_echo_cancellation)?)
    };
    let playback = audio.as_ref().map(osd_audio::AudioIo::playback);
    spawn_cursor_mood(overlay, Arc::clone(&shared), audio.as_ref().map(osd_audio::AudioIo::playback));

    let locator = (!options.locator_model.trim().is_empty()).then(|| Locator {
        api_key: api_key.clone(),
        model: options.locator_model.trim().to_owned(),
        client: LocateClient::new(),
        is_broken: AtomicBool::new(false),
        refusals: AtomicU32::new(0),
    });
    // Started before the session, which offers their tools from its first message.
    let (toolbox, tools) = match options.mcp_config.as_deref() {
        Some(path) => {
            let (toolbox, tools, notes) = crate::toolbox::Toolbox::start(path)?;
            for note in &notes {
                session_log::record("mcp", note);
                eprintln!("openskydrive: {note}");
            }
            session_log::record("mcp", &format!("{} added tools", tools.len()));
            (Some(toolbox), tools)
        }
        None => (None, Vec::new()),
    };
    let mut model_instructions = instructions::build(width, height, locator.is_some());
    if !tools.is_empty() {
        model_instructions.push_str(crate::toolbox::INSTRUCTIONS_NOTE);
    }
    let config = RealtimeConfig {
        api_key,
        model: options.model.clone(),
        settings: SessionSettings {
            instructions: model_instructions,
            voice: options.voice.clone(),
            tools,
            is_text_only: false,
        },
        max_session: (options.session_minutes > 0.0)
            .then(|| Duration::from_secs_f64((options.session_minutes * 60.0).clamp(10.0, 55.0 * 60.0))),
    };
    spawn_network(
        config,
        engine_inputs,
        // A scripted run has nobody to ask again, so it ends with an error instead.
        !options.exit_when_idle,
        Arc::clone(&executor),
        Arc::clone(&shared.cancel),
        signals.clone(),
    );

    let (work, work_queue) = mpsc::channel();
    let worker = Worker {
        geometry,
        executor: Arc::clone(&executor),
        overlay,
        shared: Arc::clone(&shared),
        picture_width: options.picture_width,
        locator,
        toolbox: toolbox.map(std::cell::RefCell::new),
    };
    std::thread::spawn(move || worker.run(work_queue));
    spawn_screen_watch(options.watch_seconds, Arc::clone(&shared), Arc::clone(&is_ready), work.clone());
    let should_check_for_update = !options.no_update_check;
    let conductor = Conductor {
        shared,
        work,
        playback,
        executor,
        options,
        is_ready,
        call_turns: HashMap::new(),
        gate: gate::Gate::default(),
        signals: signals.clone(),
        transcript: batch::Transcript::default(),
        has_started: false,
        is_reply_active: false,
        is_reply_interrupted: false,
    };
    std::thread::spawn(move || conductor.run(signal_queue));

    if should_check_for_update {
        let newer_version = Arc::new(std::sync::OnceLock::new());
        // On its own thread: the answer only matters to the menu, and never delays a session.
        let newer_version = Arc::clone(&newer_version);
        std::thread::spawn(move || {
            if let Some(version) = osd_engine::update::check(env!("CARGO_PKG_VERSION")) {
                session_log::record("update", &format!("version {version} is available"));
                let _ = newer_version.set(version);
            }
        });
    }
    // The main thread runs the GTK loop: the overlay and the confirm chip draw and take
    // clicks on it. It never returns.
    osd_overlay::run_event_loop();
}

/// Reads the API key. The environment comes first. With the default item names, the key
/// pasted into the app comes next, so that a key entered in setup is the one used. Last is
/// the keychain item named by `service` and `account`, read through the system's own
/// `security` tool, which the keychain already trusts to read an item made on the command
/// line. When an item is named, the app's own key is never used in its place: a mistyped name
/// must not start a session on another key.
pub(crate) fn load_api_key(service: &str, account: &str) -> anyhow::Result<ApiKey> {
    if let Ok(key) = std::env::var("OPENAI_API_KEY") {
        let key = ApiKey::new(&key);
        if !key.is_empty() {
            return Ok(key);
        }
    }
    let is_default_item =
        service == crate::DEFAULT_KEYCHAIN_SERVICE && account == crate::DEFAULT_KEYCHAIN_ACCOUNT;
    if is_default_item && let Some(key) = crate::key_store::load() {
        return Ok(ApiKey::new(&key));
    }
    anyhow::bail!(
        "no OpenAI API key: set OPENAI_API_KEY, or store one in the key store (service `{service}`, account `{account}`)"
    )
}

/// Starts the microphone and speaker. With echo cancellation the microphone stays open all
/// the time. Without it the microphone sends silence while the model is speaking, because
/// the model would otherwise hear and interrupt itself.
/// Nothing is sent before the session is ready, so speech can never reach a session that
/// does not have its instructions yet.
fn start_audio(
    shared: &Arc<Shared>,
    is_ready: Arc<AtomicBool>,
    should_cancel_echo: bool,
) -> anyhow::Result<osd_audio::AudioIo> {
    // Filled in once the audio has started: the speaker's queue when the microphone must be
    // muted while it plays, nothing when echo cancellation makes that unnecessary.
    let mute_slot: Arc<Mutex<Option<osd_audio::Playback>>> = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&mute_slot);
    let inputs = shared.inputs.clone();
    let audio = osd_audio::start(SAMPLE_RATE, should_cancel_echo, move |samples| {
        let is_speaking = slot.lock().ok().and_then(|slot| slot.as_ref().map(osd_audio::Playback::is_active));
        let samples = if is_speaking == Some(true) { vec![0; samples.len()] } else { samples };
        if !is_ready.load(Ordering::SeqCst) {
            return;
        }
        // A closed channel means the session is over; the audio thread just stops sending.
        let _ = inputs.send(EngineInput::Audio(samples));
    })
    .context("could not start audio; check the Microphone permission")?;
    let is_echo_cancelled = audio.is_echo_cancelled();
    if !is_echo_cancelled && let Ok(mut slot) = mute_slot.lock() {
        *slot = Some(audio.playback());
    }
    session_log::record(
        "audio",
        if is_echo_cancelled { "echo cancellation on" } else { "echo cancellation off" },
    );
    tracing::info!(is_echo_cancelled, "audio started");
    Ok(audio)
}

/// How often the cursor's mood is brought up to date.
const MOOD_INTERVAL: Duration = Duration::from_millis(60);

/// Keeps the cursor showing what the assistant is doing: listening as soon as the person is
/// heard, otherwise looking, acting, speaking, thinking or idle.
fn spawn_cursor_mood(overlay: OverlayHandle, shared: Arc<Shared>, playback: Option<osd_audio::Playback>) {
    std::thread::spawn(move || {
        let mut shown = Mood::default();
        loop {
            std::thread::sleep(MOOD_INTERVAL);
            let mood = Mood::from_signals(MoodSignals {
                is_person_heard: shared.is_person_speaking.load(Ordering::SeqCst)
                    || shared.is_held.load(Ordering::SeqCst),
                is_looking: shared.is_looking.load(Ordering::SeqCst),
                is_acting: shared.is_executing.load(Ordering::SeqCst),
                is_speaking: playback.as_ref().is_some_and(osd_audio::Playback::is_active),
                is_thinking: shared.is_replying.load(Ordering::SeqCst)
                    || shared.is_reply_expected.load(Ordering::SeqCst),
            });
            if mood != shown {
                shown = mood;
                overlay.set_cursor_mood(mood);
            }
        }
    });
}

/// Asks the worker at regular intervals to check whether the screen changed. One check at
/// most waits in the queue, so a busy worker is never flooded.
fn spawn_screen_watch(
    seconds: f64,
    shared: Arc<Shared>,
    is_ready: Arc<AtomicBool>,
    work: mpsc::Sender<Work>,
) {
    if seconds <= 0.0 {
        return;
    }
    let interval = Duration::from_secs_f64(seconds.clamp(1.0, 600.0));
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(interval);
            if !is_ready.load(Ordering::SeqCst) || shared.is_watch_queued.swap(true, Ordering::SeqCst) {
                continue;
            }
            if work.send(Work::Watch).is_err() {
                return;
            }
        }
    });
}

/// Runs the connection on its own thread. When a session ends by itself (the service's
/// time limit, a dropped network) a new one is started on the same channels; the process
/// exits when the app closes its side or the connection keeps failing.
fn spawn_network(
    config: RealtimeConfig,
    mut inputs: UnboundedReceiver<EngineInput>,
    should_renew: bool,
    executor: SharedExecutor,
    cancel: Arc<AtomicBool>,
    signals: mpsc::Sender<Signal>,
) {
    std::thread::spawn(move || {
        // `failure` is `None` for a session the app ended itself.
        let stop = |failure: Option<&str>| -> ! {
            // With no session behind them, running and queued commands must stop at once.
            IS_SHUTTING_DOWN.store(true, Ordering::SeqCst);
            cancel.store(true, Ordering::SeqCst);
            release(&executor);
            match failure {
                Some(reason) => exit_on_failure(reason),
                None => std::process::exit(0),
            }
        };
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                let reason = batch::without_key(&error.to_string());
                session_log::record("error", &format!("session failed: {reason}"));
                tracing::error!(reason, "session failed");
                stop(Some(&reason));
            }
        };
        let mut has_worked = false;
        let mut failures = 0_u32;
        loop {
            let started = Instant::now();
            // Events go straight into the conductor's queue, so everything a session sent is
            // ahead of the notice that it ended.
            let event_signals = signals.clone();
            let mut on_event = move |event| event_signals.send(Signal::Engine(event)).is_ok();
            let reply_mode = SharedReplyMode::default();
            let result = runtime.block_on(osd_engine::realtime::run_session(
                config.clone(),
                reply_mode.clone(),
                &mut inputs,
                &mut on_event,
            ));
            let is_planned = matches!(result, Ok(SessionEnd::TimeLimit));
            let reason = match result {
                Ok(SessionEnd::InputsClosed) => {
                    session_log::record("end", "the app closed the session");
                    tracing::info!("session ended");
                    stop(None);
                }
                Ok(SessionEnd::TimeLimit) => "the session reached its time limit".to_owned(),
                Ok(SessionEnd::ServerClosed) => "the service closed the connection".to_owned(),
                // A service message can quote part of a refused key.
                Err(error) => batch::without_key(&error.to_string()),
            };
            if is_planned || started.elapsed() >= HEALTHY_CONNECTION {
                has_worked = true;
                failures = 0;
            } else {
                failures += 1;
            }
            // A session that never worked is a setup problem (a bad key, no network): retrying
            // would only delay the message.
            let delay = match (should_renew, is_planned, has_worked) {
                (false, _, _) | (true, false, false) => None,
                (true, true, _) => Some(Duration::ZERO),
                (true, false, true) => batch::reconnect_delay(failures),
            };
            let Some(delay) = delay else {
                session_log::record("error", &format!("session failed: {reason}"));
                tracing::error!(reason, "session failed");
                stop(Some(&reason));
            };
            session_log::record("reconnect", &reason);
            tracing::warn!(reason, "renewing the session");
            // The conductor only stops when the process exits.
            let _ = signals.send(Signal::Reconnecting);
            std::thread::sleep(delay);
            // What was queued for the old session means nothing to the new one.
            while inputs.try_recv().is_ok() {}
        }
    });
}

/// Lifts every held key and button.
fn release(executor: &SharedExecutor) {
    if let Err(error) = lock(executor).release_all() {
        tracing::error!(%error, "could not release held input");
    }
}

/// Exit status used when the process is interrupted by a signal, following shell convention.
const INTERRUPTED_EXIT_CODE: i32 = 130;

/// On Ctrl-C or termination, stops execution and lifts every held key and button.
fn release_input_on_interrupt(executor: Option<SharedExecutor>) -> anyhow::Result<()> {
    // The flag is fetched now, while nothing else holds the lock: at interrupt time a running
    // command may be holding it, and setting the flag is what makes that command let go.
    let cancel = executor.as_ref().map(|executor| lock(executor).cancel_flag());
    ctrlc::set_handler(move || {
        IS_SHUTTING_DOWN.store(true, Ordering::SeqCst);
        crate::session_log::record("end", "stopped by a signal");
        if let (Some(executor), Some(cancel)) = (&executor, &cancel) {
            cancel.store(true, Ordering::Relaxed);
            if let Err(error) = lock(executor).release_all() {
                tracing::error!(%error, "could not release held input");
            }
        }
        std::process::exit(INTERRUPTED_EXIT_CODE);
    })
    .context("could not install the interrupt handler")
}

/// Opens the input sink for the chosen backend.
fn open_sink(backend: InputBackend, picture: (u32, u32)) -> anyhow::Result<SessionSink> {
    let centre = ScreenPoint { x: f64::from(picture.0) / 2.0, y: f64::from(picture.1) / 2.0 };
    match backend {
        InputBackend::Portal => Ok(SessionSink::Portal(
            LinuxEventSink::new(centre).context("could not open the portal input backend")?,
        )),
        InputBackend::Uinput => Ok(SessionSink::Uinput(
            UinputEventSink::new(centre, picture)
                .context("could not open the uinput input backend; run the uinput setup first")?,
        )),
    }
}

/// The name of the frontmost app when it is one that holds secrets.
///
/// Linux has no accessibility inspector for the frontmost app, so this always reports
/// unknown; the protected-app guard is the one accepted gap for v1.
fn protected_frontmost_app() -> Option<String> {
    None
}

/// Refuses to go on while an app that holds secrets is frontmost.
///
/// Linux has no accessibility API to detect the frontmost app, so we cannot
/// verify that an app holding secrets is not frontmost. Fail closed: refuse
/// every risky action rather than silently allowing it. Screen capture is a
/// separate, documented limitation (see SECURITY.md).
fn refuse_protected_app() -> Result<(), String> {
    Err("protected-app detection is unavailable on Linux; risky actions are refused".to_owned())
}

/// Reacts to the model's events.
struct Conductor {
    shared: Arc<Shared>,
    work: mpsc::Sender<Work>,
    playback: Option<osd_audio::Playback>,
    executor: SharedExecutor,
    options: StartOptions,
    is_ready: Arc<AtomicBool>,
    /// The turn in which each open batch began.
    call_turns: HashMap<String, u64>,
    /// Decides whether a sound from the microphone stops the assistant.
    gate: gate::Gate,
    /// For timers that report back to this conductor.
    signals: mpsc::Sender<Signal>,
    /// What was said lately, to hand to a renewed session.
    transcript: batch::Transcript,
    /// True once the first session has been ready.
    has_started: bool,
    /// True while the model is producing a reply.
    is_reply_active: bool,
    /// True from an interruption until the interrupted reply has ended. Batches that begin
    /// in between belong to that reply and must not run.
    is_reply_interrupted: bool,
}

impl Conductor {
    fn run(mut self, signals: mpsc::Receiver<Signal>) {
        let mut spoken = String::new();
        let mut had_call = false;
        for signal in signals {
            let event = match signal {
                Signal::Engine(event) => event,
                Signal::Reconnecting => {
                    // Nothing may be sent or carried out until the new session is ready.
                    self.is_ready.store(false, Ordering::SeqCst);
                    self.interrupt();
                    self.set_reply_active(false);
                    self.shared.is_person_speaking.store(false, Ordering::SeqCst);
                    self.is_reply_interrupted = false;
                    self.call_turns.clear();
                    spoken.clear();
                    had_call = false;
                    self.send_work(Work::Reset);
                    continue;
                }
                Signal::WordsOverdue(item_id) => {
                    let step = self.gate.on_timeout(&item_id);
                    self.follow(step);
                    continue;
                }
            };
            match event {
                EngineEvent::Ready => {
                    self.is_ready.store(true, Ordering::SeqCst);
                    tracing::info!("ready");
                    session_log::record("ready", "");
                    if std::mem::replace(&mut self.has_started, true) {
                        // A renewed session: give it the recent conversation, then the screen.
                        if let Some(context) = self.transcript.as_context() {
                            self.shared.send(EngineInput::Context(context));
                        }
                        self.send_work(Work::Picture);
                        continue;
                    }
                    self.send_work(Work::Picture);
                    if let Some(text) = self.options.say.clone() {
                        session_log::record("typed", &text);
                        self.transcript.push("User", &text);
                        self.shared.is_reply_expected.store(true, Ordering::SeqCst);
                        self.send_work(Work::Say(text));
                    }
                }
                EngineEvent::SpeechStarted => {
                    self.shared.is_person_speaking.store(true, Ordering::SeqCst);
                    let step = self.gate.on_speech_started(self.is_busy());
                    self.follow(step);
                }
                EngineEvent::SpeechStopped { item_id } => {
                    self.shared.is_person_speaking.store(false, Ordering::SeqCst);
                    let step = self.gate.on_speech_stopped(&item_id);
                    self.follow(step);
                }
                // Audio still arriving from a reply the person interrupted is not played.
                EngineEvent::Audio(_) if self.is_reply_interrupted => {}
                EngineEvent::Audio(samples) => {
                    if let Some(playback) = &self.playback {
                        playback.push(&samples);
                    }
                }
                EngineEvent::AssistantText(text) => spoken.push_str(&text),
                EngineEvent::UserText { item_id, text } => {
                    session_log::record("you", text.trim());
                    let step = self.gate.on_transcript(&item_id, &text);
                    // Noise that was heard as a word is not part of the conversation.
                    let is_noise =
                        matches!(step, gate::Step::Resume { discard: Some(_), .. } | gate::Step::Discard(_));
                    if !is_noise {
                        self.transcript.push("User", &text);
                        print_line("You", text.trim());
                    }
                    self.follow(step);
                }
                EngineEvent::CommandLine { call_id, line } => {
                    had_call = true;
                    let turn = self.turn_of(&call_id);
                    self.send_work(Work::Line { call_id, line, turn });
                }
                EngineEvent::CallFinished { call_id, is_complete } => {
                    had_call = true;
                    let turn = self.turn_of(&call_id);
                    // A batch from before the person spoke does not carry the task on.
                    if expects_reply_for_call(turn, self.shared.turn()) {
                        self.shared.task().record_act(self.shared.now());
                    }
                    self.call_turns.remove(&call_id);
                    // Only the current turn's batch expects a reply; stale ones return `should_reply: false`.
                    if expects_reply_for_call(turn, self.shared.turn()) {
                        self.shared.is_reply_expected.store(true, Ordering::SeqCst);
                    }
                    self.send_work(Work::Finish { call_id, turn, is_complete });
                }
                EngineEvent::TaskCall { call_id, name, arguments } => {
                    had_call = true;
                    let turn = self.turn_of(&call_id);
                    self.call_turns.remove(&call_id);
                    // As for a batch: only the current turn's call counts and asks for a reply.
                    let should_reply = expects_reply_for_call(turn, self.shared.turn());
                    let report = if should_reply {
                        self.shared.task().answer(&name, arguments.as_deref(), self.shared.now())
                    } else {
                        format!("Not done: {}.", batch::INTERRUPTED)
                    };
                    session_log::record(
                        "task",
                        &format!("{name}: {}", report.lines().next().unwrap_or_default()),
                    );
                    if should_reply {
                        self.shared.is_reply_expected.store(true, Ordering::SeqCst);
                    }
                    self.shared.send(EngineInput::CallResult {
                        call_id,
                        report,
                        picture: None,
                        zoom: None,
                        should_reply,
                    });
                }
                EngineEvent::ResponseStarted { is_cancelled } => {
                    self.set_reply_active(true);
                    // A reply cancelled as it starts is not the one being waited for.
                    if !is_cancelled {
                        self.shared.is_reply_expected.store(false, Ordering::SeqCst);
                    }
                    // A reply requested before the interruption is cancelled as it starts;
                    // anything it still sends belongs to the turn before.
                    self.is_reply_interrupted |= is_cancelled;
                }
                EngineEvent::ToolCall { call_id, name, arguments } => {
                    had_call = true;
                    // A call that ends while an interrupted reply winds down is the turn before's.
                    let turn = self.turn_of(&call_id);
                    self.call_turns.remove(&call_id);
                    if expects_reply_for_call(turn, self.shared.turn()) {
                        // An added tool acts for the task as `act` does: it counts toward its limits.
                        self.shared.task().record_act(self.shared.now());
                        self.shared.is_reply_expected.store(true, Ordering::SeqCst);
                    }
                    self.send_work(Work::Tool { call_id, name, arguments, turn });
                }
                EngineEvent::CallAborted { call_id } => {
                    self.call_turns.remove(&call_id);
                    self.send_work(Work::Abort { call_id });
                }
                EngineEvent::ResponseDone { status, is_followup_requested } => {
                    self.set_reply_active(false);
                    self.is_reply_interrupted = false;
                    if !spoken.trim().is_empty() {
                        session_log::record("assistant", spoken.trim());
                        self.transcript.push("Assistant", &spoken);
                        print_line("OpenSkyDrive", spoken.trim());
                    }
                    if status != "completed" {
                        session_log::record("reply", &format!("ended as {status}"));
                    }
                    spoken.clear();
                    tracing::debug!(status, "reply ended");
                    // A reply without commands means the model is done and waiting for the person.
                    let is_idle = !had_call && !is_followup_requested && status == "completed";
                    if self.options.exit_when_idle && is_idle {
                        self.exit_after_playback();
                    }
                    had_call = false;
                }
                EngineEvent::Error(message) if !self.is_ready.load(Ordering::SeqCst) => {
                    let message = batch::without_key(&message);
                    session_log::record("error", &format!("the service rejected the session: {message}"));
                    tracing::error!(message, "the service rejected the session");
                    exit_on_failure(&format!("the service rejected the session: {message}"));
                }
                // Counted only by the evaluations.
                EngineEvent::Usage(_) => {}
                EngineEvent::TranscriptionUsage(_) => {}
                EngineEvent::Error(message) => {
                    // The error may be a refused reply, which then never starts.
                    self.shared.is_reply_expected.store(false, Ordering::SeqCst);
                    session_log::record("error", &message);
                    tracing::warn!(message, "the service reported an error");
                    // With nothing running, no reply will end and trigger the exit below.
                    if self.options.exit_when_idle && !self.is_reply_active {
                        std::process::exit(1);
                    }
                }
            }
        }
    }

    /// Records whether the model is producing a reply, here and for the cursor.
    fn set_reply_active(&mut self, is_active: bool) {
        self.is_reply_active = is_active;
        self.shared.is_replying.store(is_active, Ordering::SeqCst);
    }

    /// The turn a batch belongs to: the turn in which its first line arrived. A batch that
    /// begins while an interrupted reply is still winding down belongs to the turn before.
    fn turn_of(&mut self, call_id: &str) -> u64 {
        let current = self.shared.turn();
        let turn = if self.is_reply_interrupted { current.wrapping_sub(1) } else { current };
        *self.call_turns.entry(call_id.to_owned()).or_insert(turn)
    }

    /// True while the assistant is talking or acting, or is about to.
    fn is_busy(&self) -> bool {
        self.is_reply_active
            || !self.call_turns.is_empty()
            || self.shared.is_executing.load(Ordering::SeqCst)
            || self.shared.is_reply_expected.load(Ordering::SeqCst)
            || self.playback.as_ref().is_some_and(osd_audio::Playback::is_active)
    }

    /// Carries out what the gate decided about a sound from the microphone.
    fn follow(&mut self, step: gate::Step) {
        match step {
            gate::Step::Nothing => {}
            gate::Step::Look => self.send_work(Work::Picture),
            gate::Step::Pause => {
                session_log::record("pause", "a sound was heard; waiting to learn if it is speech");
                self.set_held(true);
            }
            gate::Step::Wait(item_id) => {
                let signals = self.signals.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(WORDS_TIMEOUT);
                    // The conductor only stops when the process exits.
                    let _ = signals.send(Signal::WordsOverdue(item_id));
                });
            }
            gate::Step::Reply => self.ask_for_reply(),
            gate::Step::Interrupt { should_reply } => {
                self.interrupt();
                if should_reply {
                    self.ask_for_reply();
                }
            }
            gate::Step::Discard(item_id) => self.shared.send(EngineInput::Discard(item_id)),
            gate::Step::Resume { discard, should_reply } => {
                session_log::record("resume", "it was not a request; carrying on");
                if let Some(item_id) = discard {
                    self.shared.send(EngineInput::Discard(item_id));
                }
                self.set_held(false);
                if should_reply {
                    // Asked for once the assistant has finished what it was saying.
                    self.shared.send(EngineInput::Reply);
                }
            }
        }
    }

    /// Asks the model to answer the person. The request goes through the worker so that it
    /// follows the picture taken when they spoke; the model must see the screen as it is.
    fn ask_for_reply(&self) {
        self.shared.is_reply_expected.store(true, Ordering::SeqCst);
        self.send_work(Work::Reply);
    }

    /// Pauses or resumes the assistant's voice and its next commands, losing neither.
    fn set_held(&self, is_held: bool) {
        self.shared.is_held.store(is_held, Ordering::SeqCst);
        if let Some(playback) = &self.playback {
            playback.set_paused(is_held);
        }
    }

    /// The person started speaking: stop talking, stop acting, let go of everything.
    fn interrupt(&mut self) {
        self.gate.reset();
        self.shared.is_held.store(false, Ordering::SeqCst);
        self.shared.is_reply_expected.store(false, Ordering::SeqCst);
        // Only a reply that is running can be interrupted. When the model is idle, the reply
        // that follows this speech belongs to the new turn and must run.
        self.is_reply_interrupted = self.is_reply_active;
        session_log::record("interrupt", if self.is_reply_active { "during a reply" } else { "while idle" });
        self.shared.turn.fetch_add(1, Ordering::SeqCst);
        self.shared.cancel.store(true, Ordering::SeqCst);
        if let Some(playback) = &self.playback {
            playback.clear();
        }
        // Drops a reply that is owed or on its way, so the model does not talk over the person.
        self.shared.send(EngineInput::Cancel);
        // The cancel flag makes a running command return at once, which frees the lock.
        release(&self.executor);
        // The model should see the screen as it is when the person speaks.
        self.send_work(Work::Picture);
    }

    /// Waits for the spoken answer to finish playing, lingers, and exits.
    fn exit_after_playback(&self) -> ! {
        // Nothing after this point can end a pause, so the rest of the answer is played now.
        self.set_held(false);
        let deadline = Instant::now() + MAX_PLAYBACK_WAIT;
        while self.playback.as_ref().is_some_and(osd_audio::Playback::is_active) && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_secs_f64(self.options.linger.min(600.0)));
        std::process::exit(0);
    }

    fn send_work(&self, work: Work) {
        // The worker only stops when the process exits.
        let _ = self.work.send(work);
    }
}

fn print_line(speaker: &str, text: &str) {
    // Text from the service goes to a terminal; control characters could drive it.
    let text: String = text.chars().filter(|character| !character.is_control()).collect();
    // A closed stdout only loses the transcript.
    let _ = writeln!(std::io::stdout().lock(), "{speaker}: {text}");
}

/// What `find` needs to ask a vision model where things are.
struct Locator {
    api_key: osd_engine::realtime::ApiKey,
    model: String,
    /// Kept for the whole session, so only the first lookup opens a connection.
    client: LocateClient,
    /// Set once the service has refused the model or the key, so it is not asked again.
    is_broken: AtomicBool,
    /// Requests refused in a row for a reason that may lie in the request itself.
    refusals: AtomicU32,
}

/// Refused lookups in a row after which lookups are turned off for the session.
const MAX_REFUSALS: u32 = 3;

/// Executes commands and takes pictures, one thing at a time.
struct Worker {
    locator: Option<Locator>,
    geometry: PictureGeometry,
    executor: SharedExecutor,
    overlay: OverlayHandle,
    shared: Arc<Shared>,
    picture_width: u32,
    /// The MCP servers the person added, if any.
    toolbox: Option<std::cell::RefCell<crate::toolbox::Toolbox>>,
}

/// Refuses a key chord that is risky by itself (sending, deleting and so on): Linux has
/// no confirmation UI, so these fail closed instead of running unapproved. Plain Return
/// and Space are left alone: the focused control cannot be read on Linux, and refusing
/// them would stop every search and form.
fn refuse_risky_keys(command: &Command, held: Modifiers) -> Result<(), String> {
    let chords: &[osd_command::KeyChord] = match command {
        Command::Press(chord) => std::slice::from_ref(chord),
        Command::Keys { chords, .. } => chords,
        _ => return Ok(()),
    };
    match chords.iter().find_map(|chord| crate::risk::risk_in_keys(chord, held)) {
        Some(risk) => Err(format!(
            "refused: this key step could {} and Linux cannot ask for approval",
            risk.describe()
        )),
        None => Ok(()),
    }
}

/// The risk a command may carry, when it cannot be ruled out on Linux. There is no
/// accessibility API to read the control under the pointer or the one focused, so any
/// step that could activate a control is treated as unread and asked about; only steps
/// that activate nothing, or whose risk is known from the key combination, are classified.
fn unconfirmed_risk(
    command: &Command,
    held: Modifiers,
) -> Option<crate::risk::Risk> {
    use crate::risk::Risk;
    let for_chord = |chord: &osd_command::KeyChord| {
        crate::risk::risk_in_keys(chord, held)
            .or_else(|| crate::risk::is_activating_key(chord, held).then_some(Risk::Unread))
    };
    match command {
        // Moving and drawing activate nothing.
        Command::Move { .. } | Command::Zoom(_) | Command::Stop | Command::Release => None,
        Command::Press(chord) => for_chord(chord),
        Command::Keys { chords, .. } => chords.iter().find_map(for_chord),
        Command::Hold(osd_command::HoldTarget::Key(chord)) => for_chord(chord),
        // A held button over any control clicks it however the hold ends.
        Command::Hold(osd_command::HoldTarget::Button(_)) => Some(Risk::Unread),
        // A click, drag or scroll could work any control, and none can be read.
        Command::Click { .. } | Command::Drag { .. } | Command::Scroll { .. } => Some(Risk::Unread),
        // Everything else (typing, opening, finding) is refused or handled before acting.
        _ => None,
    }
}

impl Worker {
    fn run(self, queue: mpsc::Receiver<Work>) {
        let mut capturer: Option<ScreenCapturer> = None;
        let mut detector = ChangeDetector::default();
        let mut pace = batch::WatchPace::default();
        let mut calls: HashMap<String, CallLog> = HashMap::new();
        for work in queue {
            match work {
                // Asleep, the screen stays on this Mac like the microphone.
                Work::Picture | Work::Watch if self.shared.is_asleep.load(Ordering::SeqCst) => {
                    self.shared.is_watch_queued.store(false, Ordering::SeqCst);
                }
                Work::Picture => {
                    if let Some(frame) = self.capture(&mut capturer) {
                        detector.remember(&frame);
                        self.shared.send(EngineInput::Picture(frame.jpeg));
                    }
                }
                Work::Watch => {
                    self.shared.is_watch_queued.store(false, Ordering::SeqCst);
                    // While a batch is open its own result brings the next picture.
                    if !calls.is_empty() || !pace.may_send() {
                        continue;
                    }
                    let changed = self.capture(&mut capturer).filter(|frame| detector.is_new(frame));
                    pace.record(changed.is_some());
                    if let Some(frame) = changed {
                        detector.remember(&frame);
                        session_log::record("picture", "the screen changed");
                        self.shared.send(EngineInput::Picture(frame.jpeg));
                    }
                }
                Work::Say(text) => self.shared.send(EngineInput::Text(text)),
                Work::Reply => self.shared.send(EngineInput::Reply),
                Work::Tool { call_id, name, arguments, turn } => {
                    let report = self.use_tool(&name, &arguments, turn);
                    // Like a batch, a call from before the person spoke gets no reply of its own.
                    let should_reply = !self.is_stale(turn);
                    self.shared.send(EngineInput::CallResult {
                        call_id,
                        report,
                        picture: None,
                        zoom: None,
                        should_reply,
                    });
                }
                Work::Line { call_id, line, turn } => {
                    if !calls.contains_key(&call_id) {
                        // Keys pressed before this batch began say nothing about it.
                        self.shared.has_person_typed.store(false, Ordering::SeqCst);
                    }
                    let log = calls.entry(call_id).or_default();
                    self.wait_while_held(turn);
                    if self.is_stale(turn) {
                        log.fail(batch::INTERRUPTED);
                    } else {
                        self.run_line(&line, turn, log, &mut capturer);
                    }
                }
                Work::Reset => {
                    calls.clear();
                    release(&self.executor);
                }
                Work::Abort { call_id } => {
                    calls.remove(&call_id);
                    release(&self.executor);
                }
                Work::Finish { call_id, turn, is_complete } => {
                    let mut log = calls.remove(&call_id).unwrap_or_default();
                    if !is_complete {
                        log.fail(batch::CUT_OFF);
                    }
                    self.finish(call_id, turn, log, &mut capturer, &mut detector);
                }
            }
        }
    }

    /// Reports a finished batch to the model, with a picture taken after the screen settles.
    fn finish(
        &self,
        call_id: String,
        turn: u64,
        mut log: CallLog,
        capturer: &mut Option<ScreenCapturer>,
        detector: &mut ChangeDetector,
    ) {
        release(&self.executor);
        let waited = Instant::now();
        let mut picture = self.settled_picture(turn, capturer);
        let waited = waited.elapsed();
        // The person may have started speaking during the settle or the capture. Their words
        // decide what happens next, so the model must not start replying over them.
        let is_stale = self.is_stale(turn);
        if is_stale {
            log.fail(batch::INTERRUPTED);
            picture = None;
        }
        // A click that changes nothing on screen has usually missed; the model is told, since
        // it otherwise goes on as if the click had worked.
        let is_unchanged = picture.as_ref().is_some_and(|frame| detector.shows_the_same(frame));
        if is_unchanged && log.has_clicked_cleanly() {
            log.set_screen_unchanged();
            session_log::record("click", "the screen looks the same as before it");
        }
        let zoom = picture.as_ref().and(log.zoom()).and_then(|point| {
            let region =
                osd_capture::zoom_region(point.x, point.y, self.geometry.width, self.geometry.height);
            let frame = self.capture_zoom(capturer, region)?;
            log.set_zoom_note(batch::zoom_note(region));
            Some(frame.jpeg)
        });
        let pointer = lock(&self.executor).pointer_in_picture().ok();
        let frontmost: Option<String> = None;
        session_log::record("front app", frontmost.as_deref().unwrap_or("unknown"));
        session_log::record(
            "result",
            &format!(
                "{} picture {}",
                log.summary(),
                match picture {
                    Some(_) => format!("sent after {:.2} s", waited.as_secs_f64()),
                    None => "not sent".to_owned(),
                }
            ),
        );
        self.shared.send(EngineInput::CallResult {
            call_id,
            report: log.report(pointer, picture.is_some(), frontmost.as_deref()),
            picture: picture.map(|frame| {
                detector.remember(&frame);
                frame.jpeg
            }),
            zoom,
            should_reply: !is_stale,
        });
    }

    /// Waits while the assistant is paused because of a sound. The pause ends when the sound
    /// turns out to be noise, or when the person's words make this batch stale. Returns how
    /// long it waited.
    fn wait_while_held(&self, turn: u64) -> Duration {
        let started = Instant::now();
        while self.shared.is_held.load(Ordering::SeqCst)
            // A key or button held down must not stay down for the length of a pause: the
            // batch goes on until it has let go.
            && !lock(&self.executor).is_holding()
            && !self.is_stale(turn)
            && !IS_SHUTTING_DOWN.load(Ordering::SeqCst)
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        started.elapsed()
    }

    /// Takes a fresh picture and asks the vision model where the described things are: one
    /// entry per target, `None` for one that is not visible. Runs after the protected-app
    /// check, so such a window is never sent.
    fn locate(
        &self,
        targets: &[String],
        turn: u64,
        capturer: &mut Option<ScreenCapturer>,
    ) -> Result<Vec<Option<(u32, u32)>>, String> {
        const UNAVAILABLE: &str = "finding things by description is not available in this session; do not use `find`, `click on`, `move on` or `drag on` again. Take positions from the picture coordinates instead, and use `zoom` for small targets";
        let locator = self.locator.as_ref().ok_or(UNAVAILABLE)?;
        if locator.is_broken.load(Ordering::SeqCst) {
            return Err(UNAVAILABLE.to_owned());
        }
        if targets.is_empty() || targets.len() > osd_engine::locate::MAX_TARGETS {
            return Err(format!("name 1 to {} things, separated by `;`", osd_engine::locate::MAX_TARGETS));
        }
        let frame = self.capture(capturer).ok_or("could not take a picture")?;
        // Taking the picture takes a moment; a person who spoke meanwhile does not want it sent.
        if self.is_stale(turn) || IS_SHUTTING_DOWN.load(Ordering::SeqCst) {
            return Err(batch::INTERRUPTED.to_owned());
        }
        let _looking = ExecutingGuard::new(&self.shared.is_looking);
        // The request runs on its own thread so that an interruption is noticed at once
        // instead of after the service answers.
        let (sender, receiver) = mpsc::channel();
        let (client, api_key) = (locator.client.clone(), locator.api_key.clone());
        let (model, wanted) = (locator.model.clone(), targets.to_vec());
        std::thread::spawn(move || {
            let on_usage = |_: &osd_engine::cost::TextUsage| {};
            let result = client.locate(&api_key, &model, &frame.jpeg, frame.width, frame.height, &wanted, &on_usage);
            // The receiver is gone when the lookup was abandoned.
            let _ = sender.send(result);
        });
        let positions = loop {
            if self.is_stale(turn) || IS_SHUTTING_DOWN.load(Ordering::SeqCst) {
                return Err(batch::INTERRUPTED.to_owned());
            }
            match receiver.recv_timeout(Duration::from_millis(50)) {
                Ok(result) => break result,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("the lookup stopped unexpectedly".to_owned());
                }
            }
        };
        match positions {
            Ok(positions) => {
                locator.refusals.store(0, Ordering::SeqCst);
                Ok(positions)
            }
            // One refused request can be about that picture alone; several in a row are not.
            Err(error)
                if error.is_permanent()
                    || (error.is_refusal()
                        && locator.refusals.fetch_add(1, Ordering::SeqCst) + 1 >= MAX_REFUSALS) =>
            {
                locator.is_broken.store(true, Ordering::SeqCst);
                let reason = match &error {
                    osd_engine::locate::LocateError::Refused(_, reason) => reason.as_str(),
                    _ => "",
                };
                tracing::error!(%error, reason, "lookups are turned off for this session; check --locator-model");
                Err(UNAVAILABLE.to_owned())
            }
            Err(error) => {
                // Refusals count only in a row: any other outcome breaks the run.
                if !error.is_refusal() {
                    locator.refusals.store(0, Ordering::SeqCst);
                }
                Err(error.to_string())
            }
        }
    }

    /// Turns a pointer command aimed by description into one with coordinates, so the model
    /// can aim and act in the same call instead of spending a call on the lookup. Fails,
    /// which stops the batch, when a target is not visible: nothing is ever clicked on a guess.
    fn aim(
        &self,
        action: AimedAction,
        targets: &[String],
        turn: u64,
        log: &mut CallLog,
        capturer: &mut Option<ScreenCapturer>,
    ) -> Result<Command, String> {
        if self.is_stale(turn) || IS_SHUTTING_DOWN.load(Ordering::SeqCst) {
            return Err(batch::INTERRUPTED.to_owned());
        }
        // A lookup takes a second or two; nothing may stay held down for that long.
        if lock(&self.executor).is_holding() {
            return Err("release what is held before aiming at a description".to_owned());
        }
        if !log.is_untouched() {
            // Earlier lines of this call may have changed the screen; look once it is still.
            std::thread::sleep(SETTLE);
        }
        let started = Instant::now();
        let pointer_before = lock(&self.executor).pointer_in_picture().map_err(|error| error.to_string())?;
        let positions = self.locate(targets, turn, capturer)?;
        // A sound during the lookup pauses the assistant like it does between lines.
        let paused_for = self.wait_while_held(turn);
        if self.is_stale(turn) || IS_SHUTTING_DOWN.load(Ordering::SeqCst) {
            return Err(batch::INTERRUPTED.to_owned());
        }
        // A pause can last long enough for a dialog to come up where the target was. A blip of
        // noise cannot, and must not cost a paid lookup.
        if paused_for > batch::MAX_AIM_PAUSE {
            return Err(batch::PAUSED_WHILE_AIMING.to_owned());
        }
        // The lookup, and a pause, took a moment. The positions belong to the picture the
        // lookup was given, so they are dropped when the person has since moved the mouse or
        // a protected app came up.
        let pointer_after = lock(&self.executor).pointer_in_picture().map_err(|error| error.to_string())?;
        if batch::has_pointer_drifted(Some(pointer_before), pointer_after) {
            return Err(batch::MOUSE_MOVED.to_owned());
        }
        refuse_protected_app()?;
        let found = batch::aimed_points(targets, &positions)?;
        let note = osd_engine::locate::describe(targets, &positions);
        // The log keeps counts only: descriptions name what is on the screen.
        session_log::record(
            "found",
            &format!(
                "{} of {} ({:.1} s)",
                positions.iter().flatten().count(),
                targets.len(),
                started.elapsed().as_secs_f64()
            ),
        );
        // The positions go back to the model too, so it can reuse them without a lookup.
        log.add_note(&note);
        action.at(&found).ok_or_else(|| "the wrong number of things was described".to_owned())
    }

    /// Takes an enlarged picture of `region`, under the same rule as [`Worker::capture`].
    fn capture_zoom(&self, capturer: &Option<ScreenCapturer>, region: osd_capture::Region) -> Option<Frame> {
        if self.shared.is_asleep.load(Ordering::SeqCst) || protected_frontmost_app().is_some() {
            return None;
        }
        match capturer.as_ref()?.capture_region(region) {
            Ok(frame) => Some(frame),
            Err(error) => {
                tracing::error!(%error, "could not take an enlarged picture");
                None
            }
        }
    }

    fn is_stale(&self, turn: u64) -> bool {
        turn != self.shared.turn()
    }

    /// Runs a call to an added app's tool, after the person's click when it reads as risky
    /// or its app is set to ask first, and returns the report for the model.
    fn use_tool(&self, name: &str, arguments: &str, turn: u64) -> String {
        let Some(toolbox) = &self.toolbox else {
            return crate::toolbox::failure("no apps were added");
        };
        let arguments = match crate::toolbox::parse_arguments(arguments) {
            Ok(arguments) => arguments,
            Err(report) => return report,
        };
        let should_stop = || self.is_stale(turn) || IS_SHUTTING_DOWN.load(Ordering::SeqCst);
        // A sound may be the person interrupting: wait to know, as a batch does between lines.
        self.wait_while_held(turn);
        if should_stop() {
            return batch::INTERRUPTED.to_owned();
        }
        let question = toolbox.borrow().question(name, &arguments);
        if let Some(question) = question {
            // Linux has no confirm chip: a call that needs the person's approval cannot be
            // asked about here, so fail closed instead of acting without their consent.
            session_log::record("confirm", &format!("no confirmation UI for {name}: {question}"));
            return crate::toolbox::failure(
                "the person must confirm this call, but this platform has no confirmation chip; ask them instead",
            );
        }
        // After the answer, the person may have started speaking.
        self.wait_while_held(turn);
        if should_stop() {
            return batch::INTERRUPTED.to_owned();
        }
        session_log::record("tool", name);
        // A stop or the person's words end the wait at once; the server is told to cancel.
        let report = toolbox.borrow_mut().call(name, &arguments, &should_stop);
        session_log::record("tool", &format!("{name} returned {} characters", report.chars().count()));
        if should_stop() {
            return format!("{} {report}", batch::INTERRUPTED);
        }
        report
    }

    /// Takes a picture, unless an app that holds secrets is frontmost: its window must never
    /// be sent to the model. The capturer is created on first use and again after a failure.
    /// A picture of the screen once it has stopped changing after a batch, or `None` when the
    /// turn was overtaken or no picture can be taken. Waiting for the screen, and not for a
    /// fixed time, gives a quick answer on a quiet screen and a finished picture after a
    /// transition.
    fn settled_picture(&self, turn: u64, capturer: &mut Option<ScreenCapturer>) -> Option<Frame> {
        let started = Instant::now();
        let mut settler = Settler::new(SettleRule::default());
        let mut latest: Option<Frame> = None;
        loop {
            if self.is_stale(turn) {
                return None;
            }
            let Some(frame) = self.capture(capturer) else {
                // One failed look must not cost the picture: an earlier one is better than none.
                return latest;
            };
            if settler.observe(started.elapsed(), &frame.thumbnail) {
                return Some(frame);
            }
            latest = Some(frame);
            std::thread::sleep(SETTLE_POLL);
        }
    }

    fn capture(&self, capturer: &mut Option<ScreenCapturer>) -> Option<Frame> {
        if self.shared.is_asleep.load(Ordering::SeqCst) {
            tracing::info!("no picture taken while asleep");
            return None;
        }
        if let Some(app) = protected_frontmost_app() {
            tracing::info!(app, "no picture taken while a protected app is frontmost");
            return None;
        }
        if capturer.is_none() {
            match ScreenCapturer::new(self.picture_width, batch::is_hidden_from_pictures) {
                Ok(created) => *capturer = Some(created),
                Err(error) => tracing::error!(%error, "screen capture is unavailable"),
            }
        }
        match capturer.as_ref()?.capture() {
            Ok(frame) => {
                remember_pointer_space(capturer.as_ref()?, (frame.width, frame.height));
                Some(frame)
            }
            Err(error) => {
                tracing::error!(%error, "could not take a picture");
                // Start afresh next time, in case the capturer itself went bad.
                *capturer = None;
                None
            }
        }
    }

    fn run_line(&self, line: &str, turn: u64, log: &mut CallLog, capturer: &mut Option<ScreenCapturer>) {
        if log.has_failed() {
            return;
        }
        let parsed = parse_line(line);
        // After a find only lines that act on nothing may follow: drawing around what was found
        // is what find is for, but an input line would act on a guess.
        let is_safe_after_find = matches!(&parsed,
            Ok(command) if command.is_annotation() || matches!(command, Command::Zoom(_) | Command::Stop));
        if log.has_found() && !is_safe_after_find {
            session_log::record("command", &batch::loggable(line));
            session_log::record("failed", batch::AFTER_FIND);
            return log.fail(batch::AFTER_FIND);
        }
        // A line that describes something right after typed text is most likely the rest of
        // that text, broken over two lines: it is private, and must not be logged, sent to
        // the lookup model or acted on.
        let is_stray_text =
            log.follows_text() && matches!(parsed, Ok(Command::Aimed { .. } | Command::Find(_)));
        log.set_follows_text(matches!(parsed, Ok(Command::Text(_))));
        let shown = if is_stray_text { batch::hidden(line) } else { batch::loggable(line) };
        tracing::info!(command = %shown, "command");
        session_log::record("command", &shown);
        if is_stray_text {
            release(&self.executor);
            session_log::record("failed", batch::AIMED_AFTER_TEXT);
            return log.fail(batch::AIMED_AFTER_TEXT);
        }
        let command = match parsed {
            Ok(command) => command,
            Err(error) => {
                release(&self.executor);
                session_log::record("failed", &batch::loggable_error(&error));
                return log.fail(&format!("`{line}`: {error}"));
            }
        };
        if let Err(reason) = self.execute(&command, turn, log, capturer) {
            release(&self.executor);
            // A reason can quote a description, which names what is on the screen.
            session_log::record("failed", &batch::without_quotes(&reason));
            log.fail(&format!("`{line}`: {reason}"));
        } else {
            log.record_success();
        }
    }

    fn execute(
        &self,
        command: &Command,
        turn: u64,
        log: &mut CallLog,
        capturer: &mut Option<ScreenCapturer>,
    ) -> Result<(), String> {
        if command.is_annotation() {
            self.overlay.apply(command.clone());
            return Ok(());
        }
        if matches!(command, Command::Stop) {
            return Err("stopped as requested".to_owned());
        }
        if let Command::Zoom(point) = command {
            log.request_zoom(*point);
            return Ok(());
        }
        if matches!(
            command,
            Command::Open(_) | Command::OpenAddress(_) | Command::Window(_) | Command::Inspect
        ) {
            // Opening apps and web addresses and arranging windows needs the frontmost app;
            // inspect needs one that can be outlined.
            return Err(
                "opening apps, opening web addresses, arranging windows and inspect are not available on Linux"
                    .to_owned(),
            );
        }
        if matches!(command, Command::Text(_)) {
            // Typing is a risky write action: we cannot verify the frontmost app is not
            // one that holds secrets, so refuse it.
            return Err("typing is refused on Linux: protected-app detection is unavailable".to_owned());
        }
        refuse_risky_keys(command, lock(&self.executor).held_modifiers())?;
        if let Command::Find(text) = command {
            if self.is_stale(turn) || IS_SHUTTING_DOWN.load(Ordering::SeqCst) {
                return Err(batch::INTERRUPTED.to_owned());
            }
            // Alone in its call: nothing is held down or still moving while the lookup runs,
            // its result always fits, and a stray line of typed text that happens to start
            // with "find" is not sent anywhere.
            if !log.is_untouched() {
                return Err("find must be the only line of a call".to_owned());
            }
            let targets = osd_engine::locate::targets(text);
            let positions = self.locate(&targets, turn, capturer)?;
            log.add_note(&osd_engine::locate::describe(&targets, &positions));
            log.mark_found();
            return Ok(());
        }
        let aimed;
        let command = match command {
            Command::Aimed { action, targets } => {
                aimed = self.aim(*action, targets, turn, log, capturer)?;
                &aimed
            }
            other => other,
        };
        if let Command::Keys { chords, times } = command {
            return self.press_row(chords, *times, turn, log);
        }
        self.act(command, turn, log, Duration::ZERO)
    }

    /// Presses a row of keys one press at a time, with everything that happens between two
    /// lines of a call happening between two presses as well: a sound pauses the row, and a
    /// protected app coming to the front, the person typing or speaking ends it. A row can
    /// last seconds, far too long to run unchecked.
    fn press_row(
        &self,
        chords: &[osd_command::KeyChord],
        times: u32,
        turn: u64,
        log: &mut CallLog,
    ) -> Result<(), String> {
        let mut is_first = true;
        for _ in 0..times {
            for chord in chords {
                if !std::mem::take(&mut is_first) {
                    self.wait_while_held(turn);
                    refuse_protected_app()?;
                }
                self.act(&Command::Press(*chord), turn, log, osd_input::KEY_GAP)?;
            }
        }
        Ok(())
    }

    /// Asks the person to approve `command` on the confirm chip when it could be risky.
    /// No answer, or a stop, is no. Never by voice: a spoken "yes" could come from the page
    /// or from the model's own speech.
    fn confirm_if_risky(&self, command: &Command, turn: u64) -> Result<(), String> {
        let held = lock(&self.executor).held_modifiers();
        let Some(risk) = unconfirmed_risk(command, held) else {
            return Ok(());
        };
        let should_stop = || IS_SHUTTING_DOWN.load(Ordering::SeqCst) || self.is_stale(turn);
        session_log::record("confirm", &format!("asked to {}", risk.describe()));
        let is_allowed = self.overlay.ask(&crate::risk::question(risk, None), CONFIRM_WAIT, &should_stop);
        session_log::record("confirm", if is_allowed { "allowed" } else { "not allowed" });
        if should_stop() {
            return Err(batch::INTERRUPTED.to_owned());
        }
        if !is_allowed {
            return Err(format!(
                "the person did not allow this step ({}), so it was not done; do not try it another way, ask them instead",
                risk.describe()
            ));
        }
        Ok(())
    }

    /// Carries out one input command, then waits `linger` so the app can take it in. Checked
    /// first: that the turn still stands, that the person has not typed, and that the pointer
    /// is where the last command left it.
    fn act(&self, command: &Command, turn: u64, log: &mut CallLog, linger: Duration) -> Result<(), String> {
        self.confirm_if_risky(command, turn)?;
        let mut executor = lock(&self.executor);
        let _executing = ExecutingGuard::new(&self.shared.is_executing);
        // An interruption from an earlier turn is over once work from the current turn starts.
        // Checking again after clearing closes the gap in which a new interruption, or the
        // process shutting down, could set the flag just before it is cleared here.
        self.shared.cancel.store(false, Ordering::SeqCst);
        if self.is_stale(turn) || IS_SHUTTING_DOWN.load(Ordering::SeqCst) {
            self.shared.cancel.store(true, Ordering::SeqCst);
            return Err(batch::INTERRUPTED.to_owned());
        }
        if self.shared.has_person_typed.load(Ordering::SeqCst) {
            return Err(batch::PERSON_TYPED.to_owned());
        }
        let before = executor.pointer_in_picture().map_err(|error| error.to_string())?;
        if batch::has_pointer_drifted(log.expected_pointer(), before) {
            return Err(batch::MOUSE_MOVED.to_owned());
        }
        if let Some(target) = cursor_target(command) {
            self.overlay.set_cursor(target);
        }
        let explain = |error: osd_input::InputError| {
            // A key press cancels the running command; say why, not just that it was cancelled.
            if self.shared.has_person_typed.load(Ordering::SeqCst) {
                batch::PERSON_TYPED.to_owned()
            } else {
                error.to_string()
            }
        };
        executor.execute(command).map_err(explain)?;
        if !linger.is_zero() {
            // The executor's own pause, so that an interruption cuts it short.
            let milliseconds = u64::try_from(linger.as_millis()).unwrap_or(u64::MAX);
            executor.execute(&Command::Sleep { milliseconds }).map_err(explain)?;
        }
        let after = executor.pointer_in_picture().map_err(|error| error.to_string())?;
        self.overlay.set_cursor(after);
        if matches!(command, Command::Click { .. } | Command::Drag { .. }) {
            self.overlay.click_cursor();
        }
        if matches!(command, Command::Click { .. }) {
            log.record_click(after);
        }
        log.set_expected_pointer(after);
        Ok(())
    }
}

/// Marks something as going on (a command, a lookup) for as long as it lives.
struct ExecutingGuard<'a>(&'a AtomicBool);

impl<'a> ExecutingGuard<'a> {
    fn new(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self(flag)
    }
}

impl Drop for ExecutingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Where a command will leave the pointer, when that is known in advance.
fn cursor_target(command: &Command) -> Option<Point> {
    match command {
        Command::Move { target: MoveTarget::Absolute(point), .. } => Some(*point),
        Command::Click { at: Some(point), .. } => Some(*point),
        Command::Drag { path, .. } => path.last().copied(),
        _ => None,
    }
}

/// True when a finished tool call still belongs to the active turn and should ask for a reply.
fn expects_reply_for_call(call_turn: u64, current_turn: u64) -> bool {
    call_turn == current_turn
}

/// Returns true when the session is running under a Wayland compositor.
///
/// Detected from the `XDG_SESSION_TYPE` environment variable (set by most display
/// managers) and the presence of `WAYLAND_DISPLAY`. Neither check is perfect — a
/// nested X11 session inside Wayland could report either way — but together they
/// catch the common case well enough to warn the person once at session start.
fn is_running_on_wayland() -> bool {
    std::env::var("XDG_SESSION_TYPE").is_ok_and(|v| v == "wayland")
        || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_call_finished_does_not_expect_a_reply() {
        assert!(expects_reply_for_call(4, 4));
        assert!(!expects_reply_for_call(3, 4));
    }

    use super::*;

    #[test]
    fn refuse_protected_app_fails_closed_on_linux() {
        // Protected-app detection is unavailable on Linux, so every risky action
        // must be refused rather than silently allowed.
        assert!(refuse_protected_app().is_err());
        assert_eq!(
            refuse_protected_app().unwrap_err(),
            "protected-app detection is unavailable on Linux; risky actions are refused"
        );
    }

    #[test]
    fn activations_that_cannot_be_read_are_asked_about() {
        use crate::risk::Risk;
        let held = Modifiers::default();
        let click = Command::Click { button: MouseButton::Left, count: 1, at: None };
        assert_eq!(unconfirmed_risk(&click, held), Some(Risk::Unread));
        let scroll = Command::Scroll { dy: 100, dx: 0 };
        assert_eq!(unconfirmed_risk(&scroll, held), Some(Risk::Unread));
        let hold = Command::Hold(osd_command::HoldTarget::Button(MouseButton::Left));
        assert_eq!(unconfirmed_risk(&hold, held), Some(Risk::Unread));
        // Return could work any focused button.
        let enter = Command::Press(osd_command::KeyChord::parse("return").expect("parses"));
        assert_eq!(unconfirmed_risk(&enter, held), Some(Risk::Unread));
        // A plain shortcut activates nothing.
        let copy = Command::Press(osd_command::KeyChord::parse("cmd+c").expect("parses"));
        assert_eq!(unconfirmed_risk(&copy, held), None);
        // The known risky combinations are named.
        let send = Command::Press(osd_command::KeyChord::parse("cmd+return").expect("parses"));
        assert_eq!(unconfirmed_risk(&send, held), Some(Risk::Send));
        // Moving activates nothing.
        let move_ = Command::Move {
            target: osd_command::MoveTarget::Absolute(osd_command::Point::new(10.0, 20.0)),
            speed: None,
        };
        assert_eq!(unconfirmed_risk(&move_, held), None);
    }

    #[test]
    fn risky_key_chords_are_refused_on_linux() {
        let held = Modifiers::default();
        for risky in ["cmd+return", "cmd+shift+d", "cmd+delete"] {
            let command = Command::Press(osd_command::KeyChord::parse(risky).expect("parses"));
            assert!(refuse_risky_keys(&command, held).is_err(), "{risky} must be refused");
        }
        for safe in ["return", "ctrl+c", "cmd+c"] {
            let command = Command::Press(osd_command::KeyChord::parse(safe).expect("parses"));
            assert!(refuse_risky_keys(&command, held).is_ok(), "{safe} must run");
        }
        // A held Command counts down for the keys pressed with it.
        let held_command = Modifiers { command: true, ..Modifiers::default() };
        let command = Command::Press(osd_command::KeyChord::parse("return").expect("parses"));
        assert!(refuse_risky_keys(&command, held_command).is_err());
    }

    #[test]
    fn is_running_on_wayland_runs_without_panic() {
        // Reads only environment variables; never mutates global state.
        let _ = is_running_on_wayland();
    }
}
