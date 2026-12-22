//! Live-session pieces used by the Linux port. macOS keeps its own implementation for now;
//! the goal is to converge on this shared code.
//!
//! The parts of the session that are the same on both platforms: the state the conductor
//! and the worker share, the messages between them, the timings, and small helpers. What
//! differs stays in the entry files, and the few enum variants only one platform has are
//! gated by `cfg`.

use crate::batch;
use crate::gate;
#[cfg(target_os = "macos")]
use crate::live::ChessWatch;
#[cfg(target_os = "macos")]
use crate::live::{TAKEN_OVER, TASK_RETRY, arm_task_check, is_question, log_service_error};
#[cfg(target_os = "macos")]
use crate::runner;
use crate::session_log;
#[cfg(target_os = "macos")]
use crate::task_words;
use osd_audio::Playback;
use osd_capture::{ChangeDetector, Frame, SettleRule, Settler};
use osd_command::{AimedAction, Command, MoveTarget, Point, parse_line};
use osd_engine::locate::LocateClient;
use osd_engine::realtime::{RealtimeConfig, SessionEnd};
use osd_engine::reply_mode::SharedReplyMode;
#[cfg(target_os = "macos")]
use osd_engine::reply_mode::{self, ReplyMode};
#[cfg(target_os = "macos")]
use osd_engine::task_desk::Nudge;
use osd_engine::task_desk::TaskDesk;
use osd_engine::{EngineEvent, EngineInput};
use osd_input::{EventSink, Executor, PictureGeometry, ScreenPoint};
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
    /// Set when the person moves the real pointer; cleared when a new batch begins.
    pub has_person_moved_pointer: AtomicBool,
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

/// Decides, from an app's bundle identifier, whether its windows are left out of pictures.
pub(crate) type HiddenApp = fn(&str) -> bool;

/// Takes pictures of the primary display. Implemented per platform because the
/// capturer type differs (macOS ScreenCaptureKit vs Linux PipeWire/portal).
///
/// The capturer is created and used on the worker thread and never moved between
/// threads, so it need not be `Send` (macOS's is not).
pub(crate) trait Capture: 'static {
    /// Prepares capture scaled to at most `max_width` pixels wide.
    fn new(max_width: u32, is_hidden: HiddenApp) -> Result<Self, osd_capture::CaptureError>
    where
        Self: Sized;
    /// Takes one picture of the full display.
    fn capture(&self) -> Result<osd_capture::Frame, osd_capture::CaptureError>;
    /// Takes one picture of `region` (in picture pixels), enlarged to a full picture.
    /// `shows_cursor` is honoured where the platform can draw the pointer into a picture.
    fn capture_region(
        &self,
        region: osd_capture::Region,
        shows_cursor: bool,
    ) -> Result<osd_capture::Frame, osd_capture::CaptureError>;
}

impl<S: EventSink + Send + 'static, H: SessionHooks + ConfirmRisky, C: Capture> Worker<S, H, C> {
    pub(crate) fn is_stale(&self, turn: u64) -> bool {
        turn != self.shared.turn()
    }

    /// The current picture geometry. It is replaced from the first captured frame.
    pub(crate) fn geometry(&self) -> PictureGeometry {
        *self.geometry.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn capture(&self, capturer: &mut Option<C>) -> Option<Frame> {
        if self.shared.is_asleep.load(Ordering::SeqCst) {
            tracing::info!("no picture taken while asleep");
            return None;
        }
        if let Some(app) = H::protected_frontmost_app() {
            tracing::info!(app, "no picture taken while a protected app is frontmost");
            return None;
        }
        H::exit_if_display_changed(&self.geometry(), &self.executor);
        if capturer.is_none() {
            match C::new(self.picture_width, batch::is_hidden_from_pictures) {
                Ok(created) => *capturer = Some(created),
                Err(error) => tracing::error!(%error, "screen capture is unavailable"),
            }
        }
        match capturer.as_ref()?.capture() {
            Ok(frame) => {
                // The first frame reports the real display aspect ratio; use it for
                // every later coordinate mapping instead of the initial 16:9 guess.
                let geometry = PictureGeometry {
                    display_origin: ScreenPoint { x: 0.0, y: 0.0 },
                    points_per_pixel: 1.0,
                    width: f64::from(frame.width),
                    height: f64::from(frame.height),
                };
                *self.geometry.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = geometry;
                lock(&self.executor).set_geometry(geometry);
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

    pub(crate) fn capture_zoom(&self, capturer: &Option<C>, region: osd_capture::Region) -> Option<Frame> {
        if self.shared.is_asleep.load(Ordering::SeqCst) || H::protected_frontmost_app().is_some() {
            return None;
        }
        match capturer.as_ref()?.capture_region(region, true) {
            Ok(frame) => Some(frame),
            Err(error) => {
                tracing::error!(%error, "could not take an enlarged picture");
                None
            }
        }
    }

    pub(crate) fn settled_picture(&self, turn: u64, capturer: &mut Option<C>) -> Option<Frame> {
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

    pub(crate) fn wait_while_held(&self, turn: u64) -> Duration {
        let started = Instant::now();
        while self.shared.is_held.load(Ordering::SeqCst)
            // A key or button held down must not stay down for the length of a pause: the
            // batch goes on until it has let go.
            && !lock(&self.executor).is_holding()
            && !self.is_stale(turn)
            && !H::is_shutting_down().load(Ordering::SeqCst)
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        started.elapsed()
    }
}

impl<S: EventSink + Send + 'static, H: SessionHooks + ConfirmRisky, C: Capture> Worker<S, H, C> {
    pub(crate) fn locate(
        &self,
        targets: &[String],
        turn: u64,
        capturer: &mut Option<C>,
    ) -> Result<Vec<Option<(u32, u32)>>, String> {
        #[cfg(target_os = "macos")]
        const UNAVAILABLE: &str = "finding things by description is not available in this session; do not use `find`, `click on`, `move on` or `drag on` again. Take positions from `inspect` boxes instead, and use `zoom` for small targets";
        #[cfg(not(target_os = "macos"))]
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
        if self.is_stale(turn) || H::is_shutting_down().load(Ordering::SeqCst) {
            return Err(batch::INTERRUPTED.to_owned());
        }
        let _looking = ExecutingGuard::new(&self.shared.is_looking);
        // The request runs on its own thread so that an interruption is noticed at once
        // instead of after the service answers.
        let (sender, receiver) = mpsc::channel();
        let (client, api_key) = (locator.client.clone(), locator.api_key.clone());
        let (model, wanted) = (locator.model.clone(), targets.to_vec());
        #[cfg(target_os = "macos")]
        let meter = Arc::clone(&locator.meter);
        std::thread::spawn(move || {
            let on_usage = |usage: &osd_engine::cost::TextUsage| {
                #[cfg(target_os = "macos")]
                meter.add(&model, &osd_engine::cost::Usage::Text(*usage));
                #[cfg(not(target_os = "macos"))]
                let _ = usage;
            };
            let result =
                client.locate(&api_key, &model, &frame.jpeg, frame.width, frame.height, &wanted, &on_usage);
            // The receiver is gone when the lookup was abandoned.
            let _ = sender.send(result);
        });
        let positions = loop {
            if self.is_stale(turn) || H::is_shutting_down().load(Ordering::SeqCst) {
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

    pub(crate) fn aim(
        &self,
        action: AimedAction,
        targets: &[String],
        turn: u64,
        log: &mut batch::CallLog,
        capturer: &mut Option<C>,
    ) -> Result<Command, String> {
        if self.is_stale(turn) || H::is_shutting_down().load(Ordering::SeqCst) {
            return Err(batch::INTERRUPTED.to_owned());
        }
        // A lookup takes a second or two; nothing may stay held down for that long.
        if lock(&self.executor).is_holding() {
            return Err("release what is held before aiming at a description".to_owned());
        }
        // Refuse before the lookup when this platform cannot aim safely; macOS
        // checks the protected app here and again after the lookup.
        H::preflight_aim()?;
        if !log.is_untouched() {
            // Earlier lines of this call may have changed the screen; look once it is still.
            std::thread::sleep(SETTLE);
        }
        let started = Instant::now();
        let pointer_before = lock(&self.executor).pointer_in_picture().map_err(|error| error.to_string())?;
        let positions = self.locate(targets, turn, capturer)?;
        // A sound during the lookup pauses the assistant like it does between lines.
        let paused_for = self.wait_while_held(turn);
        if self.is_stale(turn) || H::is_shutting_down().load(Ordering::SeqCst) {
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
        H::refuse_protected_app()?;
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

    pub(crate) fn finish(
        &self,
        call_id: String,
        turn: u64,
        mut log: batch::CallLog,
        capturer: &mut Option<C>,
        detector: &mut ChangeDetector,
        heading: Option<String>,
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
            let geometry = self.geometry();
            let region = osd_capture::zoom_region(point.x, point.y, geometry.width, geometry.height);
            let frame = self.capture_zoom(capturer, region)?;
            log.set_zoom_note(batch::zoom_note(region));
            Some(frame.jpeg)
        });
        let pointer = lock(&self.executor).pointer_in_picture().ok();
        let frontmost = H::frontmost_app_name();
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
        let mut report = log.report(pointer, picture.is_some(), frontmost.as_deref());
        if let Some(heading) = heading {
            report = format!("{heading}\n\n{report}");
        }
        #[cfg(target_os = "macos")]
        if let Some(card) = self.shared.task().card_for_result(self.shared.now()) {
            report.push_str("\n\n");
            report.push_str(&card);
        }
        self.shared.send(EngineInput::CallResult {
            call_id,
            report,
            picture: picture.map(|frame| {
                detector.remember(&frame);
                frame.jpeg
            }),
            zoom,
            should_reply: !is_stale,
        });
    }

    /// Asks before a risky step with the platform's rules. Returns the pointer the
    /// platform put the cursor back to, when it did.
    pub(crate) fn confirm_if_risky(
        &self,
        command: &Command,
        turn: u64,
        log: &batch::CallLog,
    ) -> Result<Option<Point>, String> {
        <H as crate::live_shared::ConfirmRisky>::confirm(self, command, turn, log)
    }
}

impl<S: EventSink + Send + 'static, H: SessionHooks + ConfirmRisky, C: Capture> Worker<S, H, C> {
    pub(crate) fn act(
        &self,
        command: &Command,
        turn: u64,
        log: &mut batch::CallLog,
        linger: Duration,
    ) -> Result<(), String> {
        // Before the executor is locked: the question can wait for the person a while.
        let approved_at = self.confirm_if_risky(command, turn, log)?;
        if let Some(pointer) = approved_at {
            // The person moved the pointer to answer, and it was put back: not a takeover.
            log.set_expected_pointer(pointer);
        }
        let mut executor = lock(&self.executor);
        let _executing = ExecutingGuard::new(&self.shared.is_executing);
        // An interruption from an earlier turn is over once work from the current turn starts.
        // Checking again after clearing closes the gap in which a new interruption, or the
        // process shutting down, could set the flag just before it is cleared here.
        self.shared.cancel.store(false, Ordering::SeqCst);
        if self.is_stale(turn) || H::is_shutting_down().load(Ordering::SeqCst) {
            self.shared.cancel.store(true, Ordering::SeqCst);
            return Err(batch::INTERRUPTED.to_owned());
        }
        if self.shared.has_person_typed.load(Ordering::SeqCst) {
            return Err(batch::PERSON_TYPED.to_owned());
        }
        if self.shared.has_person_moved_pointer.load(Ordering::SeqCst) {
            return Err(batch::MOUSE_MOVED.to_owned());
        }
        let before = executor.pointer_in_picture().map_err(|error| error.to_string())?;
        if batch::has_pointer_drifted(log.expected_pointer(), before) {
            return Err(batch::MOUSE_MOVED.to_owned());
        }
        #[cfg(target_os = "macos")]
        {
            // The frontmost app was checked already; this covers a protected window that is
            // visible behind or beside it.
            runner::touched_places(&mut executor, command, self.geometry())
                .and_then(|places| runner::refuse_protected_window(&places))
                .map_err(|error| error.to_string())?;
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

impl<S: EventSink + Send + 'static, H: SessionHooks + ConfirmRisky, C: Capture> Worker<S, H, C> {
    pub(crate) fn execute(
        &self,
        command: &Command,
        turn: u64,
        log: &mut batch::CallLog,
        capturer: &mut Option<C>,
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
        if let Some(result) = (self.pre)(self, command, turn, log, capturer) {
            return result;
        }
        if let Command::Find(text) = command {
            if self.is_stale(turn) || H::is_shutting_down().load(Ordering::SeqCst) {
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
        log: &mut batch::CallLog,
    ) -> Result<(), String> {
        let mut is_first = true;
        for _ in 0..times {
            for chord in chords {
                if !std::mem::take(&mut is_first) {
                    self.wait_while_held(turn);
                    // macOS rechecks the frontmost app between keys. Linux confirms
                    // each key through act(), and its protected-app guard is not
                    // per-key: refusing it here aborted a row after the first press.
                    #[cfg(target_os = "macos")]
                    H::refuse_protected_app()?;
                }
                self.act(&Command::Press(*chord), turn, log, osd_input::KEY_GAP)?;
            }
        }
        Ok(())
    }
}

impl<S: EventSink + Send + 'static, H: SessionHooks + ConfirmRisky, C: Capture> Worker<S, H, C> {
    pub(crate) fn run_line(&self, line: &str, turn: u64, log: &mut batch::CallLog, capturer: &mut Option<C>) {
        if log.has_failed() {
            return;
        }
        let parsed = {
            #[cfg(target_os = "macos")]
            {
                match self.grids.borrow().resolve(line) {
                    Ok(resolved) => parse_line(&resolved),
                    Err(error) => {
                        session_log::record("command", &batch::loggable(line));
                        session_log::record("failed", "unknown grid or cell");
                        release(&self.executor);
                        return log.fail(&format!("`{line}`: {error}"));
                    }
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                parse_line(line)
            }
        };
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
        // A `#N` line names a number from a reading, which prose does not.
        let is_stray_text =
            log.follows_text() && matches!(parsed, Ok(Command::Aimed { .. } | Command::Find(_)));
        let fill_follows_text = {
            #[cfg(target_os = "macos")]
            {
                matches!(parsed, Ok(Command::Element { action: osd_command::ElementAction::Fill(_), .. }))
            }
            #[cfg(not(target_os = "macos"))]
            {
                false
            }
        };
        log.set_follows_text(matches!(parsed, Ok(Command::Text(_))) || fill_follows_text);
        let shown = if is_stray_text { batch::hidden(line) } else { batch::loggable(line) };
        tracing::info!(command = %shown, "command");
        session_log::record("command", &shown);
        if is_stray_text {
            release(&self.executor);
            session_log::record("failed", batch::AIMED_AFTER_TEXT);
            return log.fail(batch::AIMED_AFTER_TEXT);
        }
        #[cfg(target_os = "macos")]
        if (log.has_read() || self.are_refs_pending.get()) && matches!(parsed, Ok(Command::Element { .. })) {
            release(&self.executor);
            session_log::record("failed", batch::ELEMENT_AFTER_READ);
            return log.fail(batch::ELEMENT_AFTER_READ);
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
}

impl<S: EventSink + Send + 'static, H: SessionHooks + ConfirmRisky, C: Capture> Worker<S, H, C> {
    /// Runs a call to an added app's tool, after the person's click when it reads as risky
    /// or its app is set to ask first, and returns the report for the model.
    pub(crate) fn use_tool(&self, name: &str, arguments: &str, turn: u64) -> String {
        let Some(toolbox) = &self.toolbox else {
            return crate::toolbox::failure("no apps were added");
        };
        let arguments = match crate::toolbox::parse_arguments(arguments) {
            Ok(arguments) => arguments,
            Err(report) => return report,
        };
        let should_stop = || self.is_stale(turn) || H::is_shutting_down().load(Ordering::SeqCst);
        // A sound may be the person interrupting: wait to know, as a batch does between lines.
        self.wait_while_held(turn);
        if should_stop() {
            return batch::INTERRUPTED.to_owned();
        }
        let question = toolbox.borrow().question(name, &arguments);
        if let Some(question) = question {
            session_log::record("confirm", &format!("asked about {name}"));
            let is_allowed = self.overlay.ask(&question, CONFIRM_WAIT, &should_stop);
            session_log::record("confirm", if is_allowed { "allowed" } else { "not allowed" });
            if should_stop() {
                return batch::INTERRUPTED.to_owned();
            }
            if !is_allowed {
                return crate::toolbox::failure(
                    "the person did not allow this call; do not try it another way, ask them instead",
                );
            }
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
}

/// Platform pieces the shared session code needs.
pub(crate) trait SessionHooks {
    /// Whether the process is shutting down.
    fn is_shutting_down() -> &'static AtomicBool;
    /// Ends the process after a fatal session failure.
    fn exit_on_failure(reason: &str) -> !;
    /// Refuses a risky action when a protected app is frontmost (or unknown on Linux).
    fn refuse_protected_app() -> Result<(), String>;
    /// Refuses aimed work before a lookup when the platform cannot do it safely.
    /// The default applies the protected-app guard; Linux overrides it because it
    /// offers no aimed commands at all.
    fn preflight_aim() -> Result<(), String> {
        Self::refuse_protected_app()
    }

    /// The frontmost app's name when it holds secrets; its windows must not be captured.
    fn protected_frontmost_app() -> Option<String> {
        None
    }
    /// The frontmost app's name for the result, when the platform can tell it.
    fn frontmost_app_name() -> Option<String> {
        None
    }
    /// Ends the session if the main display changed since it was set up.
    fn exit_if_display_changed<S: EventSink>(
        _geometry: &PictureGeometry,
        _executor: &Arc<Mutex<Executor<S>>>,
    ) {
    }
}

/// Asks before a risky step, with the platform's own rules and UI. macOS can show a label
/// and put the pointer back where it was; Linux only has the confirmation chip and no label,
/// so its answer carries no pointer.
pub(crate) trait ConfirmRisky: SessionHooks + Sized {
    fn confirm<S: EventSink + Send + 'static, C: Capture>(
        worker: &Worker<S, Self, C>,
        command: &Command,
        turn: u64,
        log: &batch::CallLog,
    ) -> Result<Option<Point>, String>;
}

/// What `find` needs to ask a vision model where things are.
pub(crate) struct Locator {
    pub api_key: osd_engine::realtime::ApiKey,
    pub model: String,
    /// Where the cost of each lookup is added up.
    #[cfg(target_os = "macos")]
    pub meter: Arc<osd_engine::cost::Meter>,
    /// Kept for the whole session, so only the first lookup opens a connection.
    pub client: LocateClient,
    /// Set once the service has refused the model or the key, so it is not asked again.
    pub is_broken: AtomicBool,
    /// Requests refused in a row for a reason that may lie in the request itself.
    pub refusals: std::sync::atomic::AtomicU32,
}

/// Per-platform dispatch before the shared command tail: `Some` when the platform
/// handled the command, `None` to fall through to the shared tail.
pub(crate) type PreExecute<S, H, C> =
    fn(&Worker<S, H, C>, &Command, u64, &mut batch::CallLog, &mut Option<C>) -> Option<Result<(), String>>;

/// Executes commands and takes pictures, one thing at a time.
pub(crate) struct Worker<S: EventSink + Send + 'static, H: SessionHooks + ConfirmRisky, C: Capture> {
    pub locator: Option<Locator>,
    /// The picture geometry, updated from the first frame so a non-16:9 screen
    /// does not leave coordinates mapped with the wrong height.
    pub geometry: Mutex<PictureGeometry>,
    pub executor: Arc<Mutex<Executor<S>>>,
    pub overlay: OverlayHandle,
    pub shared: Arc<Shared>,
    pub picture_width: u32,
    /// The controls the last `read` numbered, for `press #N`, `fill #N` and `pick #N`, and
    /// the process id of the app they belong to.
    #[cfg(target_os = "macos")]
    pub refs: std::cell::RefCell<(runner::ReadFrom, Vec<osd_inspect::read::Ref>)>,
    /// True from a `read` until its call's result has gone to the model: its numbers are
    /// not usable before, by any call.
    #[cfg(target_os = "macos")]
    pub are_refs_pending: std::cell::Cell<bool>,
    /// How many readings have been taken: the last one's number is that of the stored refs.
    #[cfg(target_os = "macos")]
    pub readings_taken: std::cell::Cell<u64>,
    /// The grids the model has named this session, so `board:e4` needs no lookup.
    #[cfg(target_os = "macos")]
    pub grids: std::cell::RefCell<osd_command::grid::Grids>,
    /// The MCP servers the person added, if any.
    /// Per-platform dispatch before the shared command tail.
    pub pre: PreExecute<S, H, C>,
    pub toolbox: Option<std::cell::RefCell<crate::toolbox::Toolbox>>,
    /// The chess tool, unless `--no-chess-engine`; it starts Stockfish at its first use.
    #[cfg(target_os = "macos")]
    pub chess: Option<std::cell::RefCell<osd_chess::ChessTool>>,
    /// The last chess move whose reply was not seen in time, to look for it at the next call.
    #[cfg(target_os = "macos")]
    pub chess_watch: std::cell::RefCell<Option<ChessWatch>>,
    // Function pointers, so the worker stays `Send` whatever the hooks or capturer hold.
    pub _hooks: std::marker::PhantomData<fn() -> (H, C)>,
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

    pub fn run(mut self, signals: mpsc::Receiver<Signal>) -> Ending {
        let mut spoken = String::new();
        let mut had_call = false;
        // True once the reply sent any sound; a reply with words and no sound was written.
        #[cfg(target_os = "macos")]
        let mut had_audio = false;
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
                    // A reply cut off while speaking says nothing about the next one.
                    #[cfg(target_os = "macos")]
                    {
                        had_audio = false;
                    }
                    self.send_work(Work::Reset);
                    continue;
                }
                #[cfg(target_os = "macos")]
                Signal::Asleep => {
                    // Asleep, nothing goes on: what was being said or done stops, as when
                    // the person interrupts, and so does the task, so no round wakes the
                    // model. No picture follows, because pictures are not taken while asleep.
                    self.shared.task().go_to_sleep(self.shared.now());
                    self.interrupt();
                    self.set_reply_active(false);
                    // The sound in progress was cut off and cleared, so its end never comes.
                    self.shared.is_person_speaking.store(false, Ordering::SeqCst);
                    continue;
                }
                Signal::WordsOverdue(item_id) => {
                    let step = self.gate.on_timeout(&item_id);
                    self.follow(step);
                    continue;
                }
                #[cfg(target_os = "macos")]
                Signal::Failed(reason) => {
                    // As for the other failures: nothing may keep running or stay held down.
                    self.is_shutting_down.store(true, Ordering::SeqCst);
                    self.shared.cancel.store(true, Ordering::SeqCst);
                    (self.let_go)();
                    session_log::record("error", &reason);
                    tracing::error!(reason, "the session cannot go on");
                    return Ending::Failed(reason);
                }
                #[cfg(target_os = "macos")]
                Signal::StopKey => {
                    session_log::record("stop", "asked for by the keyboard or the menu bar");
                    tracing::info!("stopped by the person");
                    // Stopping everything stops the task too, so nothing nudges it on.
                    self.shared.task().stop_by_person(self.shared.now());
                    self.interrupt();
                    continue;
                }
                #[cfg(target_os = "macos")]
                Signal::TakenOver { at } => {
                    if self.shared.is_menu_click(at) {
                        session_log::record("task", "a click on the menu bar is not taking over");
                        continue;
                    }
                    if self.shared.task().take_over(self.shared.now()) {
                        session_log::record("task", "paused: the person took over the keyboard or mouse");
                        // What the assistant was doing stops with it, clicks and keys included,
                        // and the person hears why it went quiet.
                        self.interrupt();
                        self.follow_nudge(Nudge::Tell(TAKEN_OVER.to_owned()));
                    }
                    continue;
                }
                #[cfg(target_os = "macos")]
                Signal::TaskToggle(shown) => {
                    let word = match shown {
                        crate::status_item::TaskShown::Paused => task_words::TaskWord::Continue,
                        crate::status_item::TaskShown::Running => task_words::TaskWord::Pause,
                        crate::status_item::TaskShown::None => continue,
                    };
                    session_log::record("task", &format!("{word:?} from the menu"));
                    self.on_task_word(word, None);
                    continue;
                }
                #[cfg(target_os = "macos")]
                Signal::TaskStop => {
                    if self.shared.task().is_open() {
                        session_log::record("task", "stopped from the menu");
                        self.on_task_word(task_words::TaskWord::Stop, None);
                    }
                    continue;
                }
                #[cfg(target_os = "macos")]
                Signal::TaskCheck => {
                    // Nothing to do for a task that ended or waits for the person.
                    if !self.shared.task().is_running() {
                        continue;
                    }
                    // The person's words and the model's own work come first: look again later.
                    if self.is_busy() || self.is_person_heard() || !self.is_ready.load(Ordering::SeqCst) {
                        arm_task_check(&self.signals, TASK_RETRY);
                        continue;
                    }
                    let nudge = self.shared.task().check(self.shared.now());
                    self.follow_nudge(nudge);
                    continue;
                }
            };
            match event {
                EngineEvent::Ready => {
                    self.is_ready.store(true, Ordering::SeqCst);
                    tracing::info!("ready");
                    session_log::record("ready", "");
                    // The person chose written replies: each connection is told. Without sound
                    // (evaluations) the model is not, so their prompts stay as they were.
                    #[cfg(target_os = "macos")]
                    {
                        let mode = self.shared.reply_mode.get();
                        if mode == ReplyMode::Text && !self.options.no_audio {
                            self.shared.send(EngineInput::Context(mode.note().to_owned()));
                        }
                    }
                    if std::mem::replace(&mut self.has_started, true) {
                        // A renewed session: give it the recent conversation, and on macOS
                        // the open task's card, then the screen.
                        #[cfg(target_os = "macos")]
                        {
                            let card = self.shared.task().card_for_renewal(self.shared.now());
                            if let Some(context) = batch::renewal_context(self.transcript.as_context(), card)
                            {
                                session_log::record("renewal", "handed the conversation and the task");
                                self.shared.send(EngineInput::Context(context));
                            }
                            // A running task lost the reply it was waiting for: look at it again.
                            if self.shared.task().is_running() {
                                arm_task_check(&self.signals, TASK_RETRY);
                            }
                        }
                        #[cfg(not(target_os = "macos"))]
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
                #[cfg(target_os = "macos")]
                EngineEvent::Audio(_) if self.is_reply_interrupted => had_audio = true,
                #[cfg(not(target_os = "macos"))]
                EngineEvent::Audio(_) if self.is_reply_interrupted => {}
                EngineEvent::Audio(samples) => {
                    #[cfg(target_os = "macos")]
                    {
                        had_audio = true;
                    }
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
                    // "Stop", "pause" or "continue" about an open task acts at once, without
                    // waiting for the model to understand it.
                    // Not while the model waits for the answer to its own question: then a word
                    // like "Cancel" or "Continue" is that answer.
                    // Nor while the person is still speaking: their words are not over, and
                    // acting now would talk over them.
                    #[cfg(target_os = "macos")]
                    {
                        let is_answer = self.shared.task().is_awaiting_answer();
                        if is_answer && !is_noise {
                            self.shared.task().answer_heard();
                        }
                        let task_word = if is_noise || is_answer || self.gate.is_sound_coming_in() {
                            None
                        } else {
                            task_words::task_word(&text)
                        };
                        let is_done = match task_word {
                            Some(word) if self.shared.task().is_open() => {
                                session_log::record("task", &format!("the person said {word:?}"));
                                self.on_task_word(word, Some(&item_id))
                            }
                            _ => false,
                        };
                        // A word that changed nothing is handled like any other words.
                        if !is_done {
                            self.follow(step);
                        }
                    }
                    #[cfg(not(target_os = "macos"))]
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
                #[cfg(target_os = "macos")]
                EngineEvent::ToolCall { call_id, name, arguments } if name == reply_mode::TOOL_NAME => {
                    had_call = true;
                    let turn = self.turn_of(&call_id);
                    self.call_turns.remove(&call_id);
                    let should_reply = expects_reply_for_call(turn, self.shared.turn());
                    let report = if should_reply {
                        self.answer_reply_mode(&arguments)
                    } else {
                        format!("Not done: {}.", batch::INTERRUPTED)
                    };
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
                    let did_speak = !spoken.trim().is_empty();
                    #[cfg(target_os = "macos")]
                    let is_question = is_question(&spoken);
                    #[cfg(target_os = "macos")]
                    let was_written = !std::mem::take(&mut had_audio);
                    if did_speak {
                        session_log::record("assistant", spoken.trim());
                        self.transcript.push("Assistant", &spoken);
                        print_line("OpenSkyDrive", spoken.trim());
                        // A written reply is shown on the screen, unless it was stopped.
                        #[cfg(target_os = "macos")]
                        if was_written
                            && status != "cancelled"
                            && let Some(captions) = &self.captions
                        {
                            let _ = captions.send(spoken.trim().to_owned());
                        }
                    }
                    if status != "completed" {
                        session_log::record("reply", &format!("ended as {status}"));
                    }
                    spoken.clear();
                    tracing::debug!(status, "reply ended");
                    // A reply without commands means the model is done and waiting for the person.
                    let is_idle = !had_call && !is_followup_requested && status == "completed";
                    // Unless a task is still running: a silent stall is reminded to carry on,
                    // while words to the person wait for their answer.
                    #[cfg(target_os = "macos")]
                    {
                        if is_idle && !self.is_person_heard() {
                            // A model that went quiet in a chess game, not to ask the person
                            // something, is told to carry on.
                            if !(did_speak && is_question)
                                && let Some(text) = self.shared.chess_nudge()
                            {
                                had_call = false;
                                self.follow_nudge(Nudge::Continue(text));
                                continue;
                            }
                            let now = self.shared.now();
                            let nudge = if did_speak {
                                self.shared.task().after_spoken_reply(now, is_question)
                            } else {
                                self.shared.task().after_idle_reply(now)
                            };
                            if nudge != Nudge::Nothing {
                                had_call = false;
                                self.follow_nudge(nudge);
                                continue;
                            }
                        } else if !had_call && !is_followup_requested && self.shared.task().is_running() {
                            // A reply that failed, or ended while the person was heard, leaves a
                            // running task with nothing to move it on: look at it again soon.
                            arm_task_check(&self.signals, TASK_RETRY);
                        }
                    }
                    if self.options.exit_when_idle && is_idle {
                        #[cfg(target_os = "macos")]
                        {
                            self.wait_for_playback();
                            return Ending::Exit(0);
                        }
                        #[cfg(not(target_os = "macos"))]
                        self.exit_after_playback();
                    }
                    had_call = false;
                }
                EngineEvent::Error(message) if !self.is_ready.load(Ordering::SeqCst) => {
                    let message = batch::without_key(&message);
                    session_log::record("error", &format!("the service rejected the session: {message}"));
                    tracing::error!(message, "the service rejected the session");
                    return Ending::Failed(format!("the service rejected the session: {message}"));
                }
                #[cfg(target_os = "macos")]
                EngineEvent::Usage(usage) => {
                    self.meter.add(&self.options.model, &osd_engine::cost::Usage::Reply(usage));
                }
                #[cfg(target_os = "macos")]
                EngineEvent::TranscriptionUsage(usage) => {
                    let model = osd_engine::cost::TRANSCRIPTION_MODEL;
                    self.meter.add(model, &osd_engine::cost::Usage::Transcription(usage));
                }
                // Counted only by the evaluations.
                #[cfg(not(target_os = "macos"))]
                EngineEvent::Usage(_) => {}
                #[cfg(not(target_os = "macos"))]
                EngineEvent::TranscriptionUsage(_) => {}
                EngineEvent::Error(message) => {
                    // The error may be a refused reply, which then never starts.
                    self.shared.is_reply_expected.store(false, Ordering::SeqCst);
                    #[cfg(target_os = "macos")]
                    {
                        log_service_error(&message);
                        // A refused reply leaves a running task with nothing to move it on.
                        if !self.is_reply_active && self.shared.task().is_running() {
                            arm_task_check(&self.signals, TASK_RETRY);
                        }
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        session_log::record("error", &message);
                        tracing::warn!(message, "the service reported an error");
                    }
                    // With nothing running, no reply will end and trigger the exit below.
                    if self.options.exit_when_idle && !self.is_reply_active {
                        return Ending::Exit(1);
                    }
                }
            }
        }
        Ending::Closed
    }

    pub(crate) fn follow(&mut self, step: gate::Step) {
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
            // The person spoke while the assistant was idle, perhaps between the rounds of a
            // task: it waits for the answer to them. If that answer is silence, the sound was
            // not for the assistant and the task goes on.
            gate::Step::Reply => {
                #[cfg(target_os = "macos")]
                self.shared.task().pause_for_sound(self.shared.now());
                self.ask_for_reply();
            }
            gate::Step::Interrupt { should_reply } => {
                #[cfg(target_os = "macos")]
                self.shared.task().pause_for_person(self.shared.now());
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

/// True when a finished tool call still belongs to the active turn and should ask for a reply.
pub(crate) fn expects_reply_for_call(call_turn: u64, current_turn: u64) -> bool {
    call_turn == current_turn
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

/// The worker's main loop, used by the Linux port. Platform-only arms (the chess tool,
/// task nudges and news, and the read-ref bookkeeping) are cfg-gated and resolve in the
/// impl that expands this, so macOS keeps its own helpers and Linux keeps its fail-closed
/// path; converging on this shared code is the goal.
macro_rules! worker_run {
    () => {
        fn run(self, queue: mpsc::Receiver<Work>) {
            let mut capturer: Option<ScreenCapturer> = None;
            let mut detector = ChangeDetector::default();
            let mut pace = batch::WatchPace::default();
            let mut calls: HashMap<String, CallLog> = HashMap::new();
            for work in queue {
                match work {
                    // Asleep, the screen stays on like the microphone.
                    Work::Picture | Work::Watch if self.shared.is_asleep.load(Ordering::SeqCst) => {
                        self.shared.is_watch_queued.store(false, Ordering::SeqCst);
                    }
                    Work::Picture => {
                        if let Some(frame) = self.capture(&mut capturer) {
                            detector.remember(&frame);
                            #[cfg(target_os = "macos")]
                            // The model's picture is what a `wait until changed` compares with.
                            for log in calls.values_mut() {
                                log.set_before(detector.last());
                            }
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
                    #[cfg(target_os = "macos")]
                    Work::Tool { call_id, name, arguments, turn }
                        if name == osd_chess::TOOL_NAME && self.chess.is_some() =>
                    {
                        self.chess_move(call_id, &arguments, turn, &mut capturer, &mut detector);
                    }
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
                    #[cfg(target_os = "macos")]
                    // A reminder that waited in the queue may be for a task the person has since
                    // stopped, or come while asleep: then nothing is looked at or asked.
                    Work::Nudge(_)
                        if self.shared.is_asleep.load(Ordering::SeqCst)
                            || !self.shared.task().is_running() =>
                    {
                        session_log::record("task", "reminder dropped: the task no longer runs");
                    }
                    #[cfg(target_os = "macos")]
                    Work::Tell { .. } if self.shared.is_asleep.load(Ordering::SeqCst) => {
                        session_log::record("task", "news dropped: asleep");
                    }
                    #[cfg(target_os = "macos")]
                    // Something newer overtook it, such as Esc Esc after a takeover.
                    Work::Tell { turn, .. } if self.is_stale(turn) => {
                        session_log::record("task", "news dropped: overtaken");
                    }
                    #[cfg(target_os = "macos")]
                    Work::Tell { text, .. } => self.shared.send(EngineInput::Announce(text)),
                    #[cfg(target_os = "macos")]
                    Work::Nudge(text) => {
                        // Sent even if the person has just started speaking: like any reply, its
                        // answer is paused or cut off for them by the gate.
                        // The reminder asks the model to look: it gets the screen as it is now.
                        if let Some(frame) = self.capture(&mut capturer) {
                            detector.remember(&frame);
                            self.shared.send(EngineInput::Picture(frame.jpeg));
                        }
                        self.shared.send(EngineInput::Remind(text));
                    }
                    Work::Line { call_id, line, turn } => {
                        let is_new_call = !calls.contains_key(&call_id);
                        if is_new_call {
                            // Keys/pointer moves before this batch began say nothing about it.
                            self.shared.has_person_typed.store(false, Ordering::SeqCst);
                            self.shared.has_person_moved_pointer.store(false, Ordering::SeqCst);
                        }
                        let log = calls.entry(call_id).or_default();
                        #[cfg(target_os = "macos")]
                        if is_new_call {
                            log.set_before(detector.last());
                        }
                        self.wait_while_held(turn);
                        #[cfg(target_os = "macos")]
                        if self.is_stale(turn) || self.shared.is_asleep.load(Ordering::SeqCst) {
                            log.fail(batch::INTERRUPTED);
                        } else {
                            self.run_line(&line, turn, log, &mut capturer);
                        }
                        #[cfg(not(target_os = "macos"))]
                        if self.is_stale(turn) {
                            log.fail(batch::INTERRUPTED);
                        } else {
                            self.run_line(&line, turn, log, &mut capturer);
                        }
                    }
                    Work::Reset => {
                        calls.clear();
                        #[cfg(target_os = "macos")]
                        self.forget_refs();
                        release(&self.executor);
                    }
                    Work::Abort { call_id } => {
                        calls.remove(&call_id);
                        #[cfg(target_os = "macos")]
                        self.forget_refs();
                        release(&self.executor);
                    }
                    Work::Finish { call_id, turn, is_complete } => {
                        let mut log = calls.remove(&call_id).unwrap_or_default();
                        #[cfg(target_os = "macos")]
                        if log.last_read() == Some(self.readings_taken.get()) {
                            self.are_refs_pending.set(false);
                        }
                        if !is_complete {
                            log.fail(batch::CUT_OFF);
                        }
                        self.finish(call_id, turn, log, &mut capturer, &mut detector, None);
                    }
                }
            }
        }
    };
}

pub(crate) use worker_run;
