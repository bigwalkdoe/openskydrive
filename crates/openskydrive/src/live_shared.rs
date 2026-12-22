//! Shared live-session pieces for macOS (`live`) and Linux (`live_linux`).
//!
//! The parts of the session that are the same on both platforms: the state the conductor
//! and the worker share, the messages between them, the timings, and small helpers. What
//! differs stays in the entry files, and the few enum variants only one platform has are
//! gated by `cfg`.

use crate::batch;
use crate::session_log;
use osd_audio::Playback;
use osd_command::{Command, MoveTarget, Point};
use osd_engine::reply_mode::SharedReplyMode;
use osd_engine::task_desk::TaskDesk;
use osd_engine::realtime::{RealtimeConfig, SessionEnd};
use osd_engine::{EngineEvent, EngineInput};
use osd_input::{EventSink, Executor};
use osd_overlay::cursor::Signals as MoodSignals;
use osd_overlay::{Mood, OverlayHandle};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

/// Time for the screen to settle after earlier lines of a call, before a lookup.
pub(crate) const SETTLE: Duration = Duration::from_millis(350);
/// Time between two looks at the screen while waiting for it to stop changing.
pub(crate) const SETTLE_POLL: Duration = Duration::from_millis(60);
/// A connection that lasted at least this long counts as having worked; one that ended
/// sooner counts as a failed attempt.
pub(crate) const HEALTHY_CONNECTION: Duration = Duration::from_secs(30);
/// How long to wait for the words of a sound heard during a pause before treating it as
/// a request.
pub(crate) const WORDS_TIMEOUT: Duration = Duration::from_secs(3);
/// Longest wait for queued speech to finish playing before `--exit-when-idle` exits.
pub(crate) const MAX_PLAYBACK_WAIT: Duration = Duration::from_secs(120);
/// Refused lookups in a row after which lookups are turned off for the session.
pub(crate) const MAX_REFUSALS: u32 = 3;
/// How long the person has to approve a risky step on the confirm chip.
pub(crate) const CONFIRM_WAIT: Duration = Duration::from_secs(15);

/// Work for the worker thread. `turn` is the turn the work belongs to.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Work {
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
    /// Remind the model of its task with this text from the app, and ask it to reply.
    #[cfg(target_os = "macos")]
    Nudge(String),
    /// Ask the model to tell the person how the task stands, with this text from the app.
    /// Unlike a reminder it is sent even when the task no longer runs: that is the news.
    #[cfg(target_os = "macos")]
    Tell {
        text: String,
        turn: u64,
    },
}

/// What the conductor reacts to.
pub(crate) enum Signal {
    /// Something from the model.
    Engine(EngineEvent),
    /// The connection ended and a new session is being started.
    Reconnecting,
    /// The words of a piece of speech heard during a pause did not arrive in time.
    WordsOverdue(String),
    /// The person made the stop gesture on the keyboard.
    #[cfg(target_os = "macos")]
    StopKey,
    /// The person typed or clicked while a task ran, at this session time: they took over,
    /// unless the click was on the app's own menu.
    #[cfg(target_os = "macos")]
    TakenOver { at: Duration },
    /// The menu's "Pause Task" or "Resume Task", with the task as the menu showed it.
    #[cfg(target_os = "macos")]
    TaskToggle(crate::status_item::TaskShown),
    /// The menu's "Stop Task".
    #[cfg(target_os = "macos")]
    TaskStop,
    /// Time to look at the running task again: its next round may be due, or a reminder
    /// was put off while the person spoke or the model was busy.
    #[cfg(target_os = "macos")]
    TaskCheck,
    /// The assistant went to sleep (`--wake-word`): stop talking and acting.
    #[cfg(target_os = "macos")]
    Asleep,
    /// Something the session cannot go on without failed: stop everything, let go of
    /// every key and button, and end with this reason.
    #[cfg(target_os = "macos")]
    Failed(String),
}

/// State shared between the conductor and the worker.
pub(crate) struct Shared {
    /// Set when the person presses a key; cleared when a new batch begins.
    pub has_person_typed: AtomicBool,
    /// True while a command is being carried out.
    pub is_executing: AtomicBool,
    /// True while a screen check is waiting in the worker's queue.
    pub is_watch_queued: AtomicBool,
    /// True while the assistant is paused because of a sound: no new command may start.
    pub is_held: AtomicBool,
    /// True from the moment a reply is known to be coming until it starts.
    pub is_reply_expected: AtomicBool,
    /// True while the model is producing a reply. Kept for the cursor.
    pub is_replying: AtomicBool,
    /// True from the start of a sound in the microphone until it ends. Kept for the cursor.
    pub is_person_speaking: AtomicBool,
    /// True while a position is being looked up. Kept for the cursor.
    pub is_looking: AtomicBool,
    /// True while the assistant waits for its name (`--wake-word`): nothing from the
    /// microphone or the screen is sent.
    pub is_asleep: AtomicBool,
    pub inputs: UnboundedSender<EngineInput>,
    pub turn: AtomicU64,
    /// Set while the executor should stop what it is doing.
    pub cancel: Arc<AtomicBool>,
    /// The task being worked on, and what the model was told about it.
    pub task: Mutex<TaskDesk>,
    /// When the session began; task times count from here.
    pub started: Instant,
    /// When the chess tool was last called, in milliseconds since the session began, or
    /// the "no call" value.
    #[cfg(target_os = "macos")]
    pub last_chess_call: AtomicU64,
    /// How many times the model was told to carry on a chess game since its last move.
    #[cfg(target_os = "macos")]
    pub chess_nudges: std::sync::atomic::AtomicU32,
    /// The turn of the last chess call: once the person has spoken since, the model is not
    /// told to carry on.
    #[cfg(target_os = "macos")]
    pub chess_turn: AtomicU64,
    /// The person stopped: the next chess call forgets the game it was playing.
    #[cfg(target_os = "macos")]
    pub is_chess_stopped: AtomicBool,
    /// How loud the microphone last was, from 0 to 1, as the bits of an `f32`.
    #[cfg(target_os = "macos")]
    pub microphone_level: std::sync::atomic::AtomicU32,
    /// True while the menu-bar menu is open.
    #[cfg(target_os = "macos")]
    pub is_menu_open: AtomicBool,
    /// When the menu last opened or closed, in milliseconds of session time plus one; zero
    /// when it never has.
    #[cfg(target_os = "macos")]
    pub menu_seen: AtomicU64,
    /// Whether replies are spoken or written, as the menu or the model last set it. Each
    /// reply request reads it.
    #[cfg(target_os = "macos")]
    pub reply_mode: SharedReplyMode,
}

impl Shared {
    pub fn turn(&self) -> u64 {
        self.turn.load(Ordering::SeqCst)
    }

    pub fn send(&self, input: EngineInput) {
        // A closed channel means the session is over and the process is about to exit.
        let _ = self.inputs.send(input);
    }

    /// The task desk. A panic while it was held cannot leave it half changed in a way that
    /// matters more than losing the task, so a poisoned lock is used as it is.
    pub fn task(&self) -> MutexGuard<'_, TaskDesk> {
        self.task.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The time since the session began, the clock of its tasks.
    pub fn now(&self) -> Duration {
        self.started.elapsed()
    }
}

/// Sets a flag true for the life of the guard and clears it on drop.
pub(crate) struct ExecutingGuard<'a>(&'a AtomicBool);

impl<'a> ExecutingGuard<'a> {
    pub fn new(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self(flag)
    }
}

impl Drop for ExecutingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// How much the cursor's sound level must change before it is drawn again.
#[cfg(target_os = "macos")]
const LEVEL_STEP: f64 = 0.02;

/// Keeps the cursor showing what the assistant is doing, at `interval` between looks.
pub(crate) fn spawn_cursor_mood(
    overlay: OverlayHandle,
    shared: Arc<Shared>,
    playback: Option<Playback>,
    interval: Duration,
) {
    std::thread::spawn(move || {
        let mut shown = Mood::default();
        // The cursor's sound level, and what was last sent to it.
        #[cfg(target_os = "macos")]
        let (mut level, mut sent_level) = (0.0, 0.0);
        loop {
            std::thread::sleep(interval);
            let mood = Mood::from_signals(MoodSignals {
                is_person_heard: shared.is_person_speaking.load(Ordering::SeqCst)
                    || shared.is_held.load(Ordering::SeqCst),
                is_looking: shared.is_looking.load(Ordering::SeqCst),
                is_acting: shared.is_executing.load(Ordering::SeqCst),
                is_speaking: playback.as_ref().is_some_and(Playback::is_active),
                is_thinking: shared.is_replying.load(Ordering::SeqCst)
                    || shared.is_reply_expected.load(Ordering::SeqCst),
            });
            if mood != shown {
                shown = mood;
                overlay.set_cursor_mood(mood);
            }
            // Only macOS draws the cursor's level, from the microphone or the speech.
            #[cfg(target_os = "macos")]
            {
                let heard = match mood {
                    Mood::Listening => f32::from_bits(shared.microphone_level.load(Ordering::Relaxed)),
                    Mood::Speaking => playback.as_ref().map_or(0.0, Playback::level),
                    _ => 0.0,
                };
                level = osd_overlay::cursor::follow_level(level, f64::from(heard));
                if (level - sent_level).abs() >= LEVEL_STEP || (level == 0.0 && sent_level != 0.0) {
                    sent_level = level;
                    overlay.set_cursor_level(level);
                }
            }
        }
    });
}

/// Ends the process at once, taking down any MCP servers it started.
pub(crate) fn exit_process(status: i32) -> ! {
    osd_mcp::kill_all();
    std::process::exit(status)
}

/// Runs the connection on its own thread. When a session ends by itself (the service's
/// time limit, a dropped network) a new one is started on the same channels; the process
/// exits when the app closes its side or the connection keeps failing.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_network<S: EventSink + Send + 'static>(
    config: RealtimeConfig,
    reply_mode: SharedReplyMode,
    mut inputs: UnboundedReceiver<EngineInput>,
    should_renew: bool,
    executor: Arc<Mutex<Executor<S>>>,
    cancel: Arc<AtomicBool>,
    signals: mpsc::Sender<Signal>,
    is_shutting_down: &'static AtomicBool,
    exit_on_failure: fn(&str) -> !,
) {
    std::thread::spawn(move || {
        // `failure` is `None` for a session the app ended itself.
        let stop = |failure: Option<&str>| -> ! {
            // With no session behind them, running and queued commands must stop at once.
            is_shutting_down.store(true, Ordering::SeqCst);
            cancel.store(true, Ordering::SeqCst);
            release(&executor);
            match failure {
                Some(reason) => exit_on_failure(reason),
                None => exit_process(0),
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

/// How a session's run ended.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Ending {
    /// Something the session cannot go on without failed: end with this reason.
    Failed(String),
    /// End the process with this status and nothing more to say: done (0) or, with
    /// `--exit-when-idle`, a service error with nothing left running (1).
    Exit(i32),
    /// Every sender of signals is gone; nothing more will happen.
    Closed,
}

impl Ending {
    /// What the process does once its session ended this way.
    pub fn end_process(self, exit_on_failure: fn(&str) -> !) {
        match self {
            Self::Failed(reason) => exit_on_failure(&reason),
            Self::Exit(status) => exit_process(status),
            // The app returns on its own; added servers must not outlive it.
            Self::Closed => osd_mcp::kill_all(),
        }
    }
}

/// Reacts to the model's events. Platform behavior lives in the entry files'
/// extension impls and in the cfg-gated fields.
pub(crate) struct Conductor {
    pub shared: Arc<Shared>,
    pub work: mpsc::Sender<Work>,
    pub playback: Option<Playback>,
    /// Lifts every held key and button.
    pub let_go: Box<dyn Fn() + Send>,
    /// Set as the session ends, so nothing new starts.
    pub is_shutting_down: &'static AtomicBool,
    pub options: crate::StartOptions,
    pub is_ready: Arc<AtomicBool>,
    /// The turn in which each open batch began.
    pub call_turns: std::collections::HashMap<String, u64>,
    /// Decides whether a sound from the microphone stops the assistant.
    pub gate: crate::gate::Gate,
    /// For timers that report back to this conductor.
    pub signals: mpsc::Sender<Signal>,
    /// What was said lately, to hand to a renewed session.
    pub transcript: crate::batch::Transcript,
    /// True once the first session has been ready.
    pub has_started: bool,
    /// True while the model is producing a reply.
    pub is_reply_active: bool,
    /// True from an interruption until the interrupted reply has ended. Batches that
    /// begin in between belong to that reply and must not run.
    pub is_reply_interrupted: bool,
    /// Shows a written reply on the screen for a while; `None` where there is no overlay.
    #[cfg(target_os = "macos")]
    pub captions: Option<mpsc::Sender<String>>,
    /// Where the cost of the API use is added up.
    #[cfg(target_os = "macos")]
    pub meter: Arc<osd_engine::cost::Meter>,
}

impl Conductor {
    /// Records whether the model is producing a reply, here and for the cursor.
    pub fn set_reply_active(&mut self, is_active: bool) {
        self.is_reply_active = is_active;
        self.shared.is_replying.store(is_active, Ordering::SeqCst);
    }

    /// The turn a batch belongs to: the turn in which its first line arrived. A batch that
    /// begins while an interrupted reply is still winding down belongs to the turn before.
    pub fn turn_of(&mut self, call_id: &str) -> u64 {
        let current = self.shared.turn();
        let turn = if self.is_reply_interrupted { current.wrapping_sub(1) } else { current };
        *self.call_turns.entry(call_id.to_owned()).or_insert(turn)
    }

    /// True while the assistant is talking or acting, or is about to.
    pub fn is_busy(&self) -> bool {
        self.is_reply_active
            || !self.call_turns.is_empty()
            || self.shared.is_executing.load(Ordering::SeqCst)
            || self.shared.is_reply_expected.load(Ordering::SeqCst)
            || self.playback.as_ref().is_some_and(Playback::is_active)
    }

    /// Asks the model to answer the person. The request goes through the worker so that it
    /// follows the picture taken when they spoke; the model must see the screen as it is.
    pub fn ask_for_reply(&self) {
        self.shared.is_reply_expected.store(true, Ordering::SeqCst);
        self.send_work(Work::Reply);
    }

    /// Pauses or resumes the assistant's voice and its next commands, losing neither.
    pub fn set_held(&self, is_held: bool) {
        self.shared.is_held.store(is_held, Ordering::SeqCst);
        if let Some(playback) = &self.playback {
            playback.set_paused(is_held);
        }
    }

    /// The person started speaking: stop talking, stop acting, let go of everything.
    pub fn interrupt(&mut self) {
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
        (self.let_go)();
        // The model should see the screen as it is when the person speaks.
        self.send_work(Work::Picture);
    }

    pub fn send_work(&self, work: Work) {
        // The worker only stops when the process exits.
        let _ = self.work.send(work);
    }
}

/// Asks the worker at regular intervals to check whether the screen changed.
pub(crate) fn spawn_screen_watch(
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

/// Where a command will leave the pointer, when that is known in advance.
pub(crate) fn cursor_target(command: &Command) -> Option<Point> {
    match command {
        Command::Move { target: MoveTarget::Absolute(point), .. } => Some(*point),
        Command::Click { at: Some(point), .. } => Some(*point),
        Command::Drag { path, .. } => path.last().copied(),
        _ => None,
    }
}

/// Lifts every held key and button.
pub(crate) fn release<S: EventSink>(executor: &Arc<Mutex<Executor<S>>>) {
    if let Err(error) = executor.lock().expect("the executor lock is poisoned").release_all() {
        tracing::error!(%error, "could not release held input");
    }
}

/// Locks the shared executor. A panic while it was held cannot leave it half changed in a
/// way that matters, so a poisoned lock is used as it is.
pub(crate) fn lock<S: EventSink>(executor: &Arc<Mutex<Executor<S>>>) -> MutexGuard<'_, Executor<S>> {
    executor.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Prints a line of the transcript, without control characters from the service.
pub(crate) fn print_line(speaker: &str, text: &str) {
    use std::io::Write;
    // Text from the service goes to a terminal; control characters could drive it.
    let text: String = text.chars().filter(|character| !character.is_control()).collect();
    // A closed stdout only loses the transcript.
    let _ = writeln!(std::io::stdout().lock(), "{speaker}: {text}");
}
