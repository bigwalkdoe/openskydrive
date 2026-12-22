//! Linux input through the xdg-desktop-portal RemoteDesktop interface.
//!
//! The portal grants the app control of the pointer and keyboard once, with a
//! restore token; later sessions reuse the token so the person is not asked
//! again. The portal reports neither the pointer position nor a screen-cast
//! stream, so the sink tracks the position it sends and answers
//! `pointer_position` from that. The input session is a combined
//! RemoteDesktop+ScreenCast session, so absolute moves can use the screencast
//! stream on that same session; the worker supplies the picture size the
//! coordinates are scaled from.

use crate::linux::keymap::{SHIFT_KEYSYM, linux_keysym_for_keycode, modifier_keysyms, stroke_for_character};
use crate::{EventSink, InputError, MouseAction, MouseButton, ScreenPoint};
use ashpd::desktop::PersistMode;
use ashpd::desktop::Session;
use ashpd::desktop::remote_desktop::{
    DeviceType, KeyState, NotifyKeyboardKeysymOptions, NotifyPointerAxisOptions, NotifyPointerButtonOptions,
    NotifyPointerMotionAbsoluteOptions, NotifyPointerMotionOptions, RemoteDesktop, SelectDevicesOptions,
    StartOptions,
};
use ashpd::zbus;
use futures_util::StreamExt;
use osd_command::Modifiers;
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// The folder the restore token is kept in, under the XDG state directory.
fn restore_token_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("openskydrive/portal-restore-token")
}

/// Loads the saved restore token, if there is one.
fn load_restore_token() -> Option<String> {
    std::fs::read_to_string(restore_token_path())
        .ok()
        .map(|token| token.trim().to_owned())
        .filter(|token| !token.is_empty())
}

/// Saves the restore token for later sessions.
///
/// Written with mode 0600 so the token cannot be read by other users.
fn save_restore_token(token: &str) -> Result<(), InputError> {
    let path = restore_token_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            InputError::EventCreation(Box::leak(
                format!("could not create {}: {error}", parent.display()).into_boxed_str(),
            ))
        })?;
    }
    let mut file =
        std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&path).map_err(
            |error| {
                InputError::EventCreation(Box::leak(
                    format!("could not open the restore token file: {error}").into_boxed_str(),
                ))
            },
        )?;
    // `mode` only applies at creation, so tighten an existing file as well.
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(|error| {
        InputError::EventCreation(Box::leak(
            format!("could not set the restore token permissions: {error}").into_boxed_str(),
        ))
    })?;
    file.write_all(token.as_bytes()).map_err(|error| {
        InputError::EventCreation(Box::leak(
            format!("could not save the restore token: {error}").into_boxed_str(),
        ))
    })
}

/// Tracks the pointer position the sink has sent, for `pointer_position`.
#[derive(Debug)]
pub(crate) struct PointerTracker {
    current: ScreenPoint,
}

impl PointerTracker {
    pub(crate) fn new(start: ScreenPoint) -> Self {
        Self { current: start }
    }

    pub(crate) fn current(&self) -> ScreenPoint {
        self.current
    }

    pub(crate) fn absolutely_to(&mut self, point: ScreenPoint) {
        self.current = point;
    }

    #[allow(dead_code)] // exercised by the tracker tests
    pub(crate) fn relatively(&mut self, offset: ScreenPoint) {
        self.current = ScreenPoint { x: self.current.x + offset.x, y: self.current.y + offset.y };
    }
}

/// Where absolute pointer positions go: the screencast stream on the input
/// session, the picture size commands use, and the stream's size in the
/// compositor's own pixels. The input session supplies the stream; the worker
/// supplies the picture size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PointerSpace {
    /// The PipeWire node of the screencast stream.
    pub stream: u32,
    /// The picture's size, in the coordinates commands use.
    pub picture: (u32, u32),
    /// The monitor's size, in the compositor's own pixels.
    pub screen: (u32, u32),
}

/// A picture position in the stream's coordinate space. The picture is the screen
/// scaled, so each axis scales by its own ratio.
pub fn stream_position(at: ScreenPoint, space: PointerSpace) -> (f64, f64) {
    let scale = |value: f64, picture: u32, screen: u32| {
        if picture == 0 {
            return value;
        }
        value * f64::from(screen) / f64::from(picture)
    };
    (scale(at.x, space.picture.0, space.screen.0), scale(at.y, space.picture.1, space.screen.1))
}

/// Picks the screencast stream to move the pointer on: the largest stream the
/// session reported, since a session can expose more than one. Streams without
/// a usable positive size are ignored; none means absolute moves are not
/// available and the caller falls back to relative motion.
fn pick_pointer_stream(streams: &[(u32, Option<(i32, i32)>)]) -> Option<(u32, (u32, u32))> {
    streams
        .iter()
        .filter_map(|(node, size)| {
            size.and_then(|(width, height)| {
                let width = u32::try_from(width).ok();
                let height = u32::try_from(height).ok();
                match (width, height) {
                    (Some(width), Some(height)) if width > 0 && height > 0 => Some((*node, (width, height))),
                    _ => None,
                }
            })
        })
        .max_by_key(|(_, (width, height))| u64::from(*width) * u64::from(*height))
}

/// xdg-desktop-portal enum values for the combined session: monitor source,
/// embedded cursor, and a session that persists until explicitly revoked.
const SOURCE_TYPE_MONITOR: u32 = 1;
const CURSOR_MODE_EMBEDDED: u32 = 2;
const PERSIST_MODE_EXPLICITLY_REVOKED: u32 = 2;

/// ashpd 0.14.3 does not expose a handle token, and the portal only needs a
/// valid object-path element, so generate a fresh unique one per request.
fn handle_token() -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    format!("openskydrive{n}")
}

/// ashpd 0.14.3 keeps the session path private; its `Debug` output prints it.
/// Replace this with an API accessor when ashpd provides one.
fn session_path(session: &Session<RemoteDesktop>) -> Result<zbus::OwnedObjectPath, InputError> {
    let debug = format!("{session:?}");
    let inner = debug
        .strip_prefix("Session(\"")
        .and_then(|rest| rest.strip_suffix('"'))
        .ok_or(InputError::EventCreation("could not read the portal session path"))?;
    zbus::OwnedObjectPath::try_from(inner).map_err(|error| {
        InputError::EventCreation(Box::leak(format!("invalid portal session path: {error}").into_boxed_str()))
    })
}

/// Calls ScreenCast `SelectSources` on the RemoteDesktop session, so the session
/// has a stream before it is started. The RemoteDesktop Start response then
/// reports that stream, and absolute pointer moves use a stream from the session
/// that receives them.
async fn select_sources_on_session(
    connection: &zbus::Connection,
    session: &zbus::OwnedObjectPath,
    token: &str,
    restore_token: Option<&str>,
) -> Result<(), InputError> {
    let mut options: HashMap<String, zbus::Variant<'static>> = HashMap::new();
    options.insert("handle_token".into(), zbus::Variant::new(token.to_string()));
    // MONITOR, single source, embedded cursor, persist until explicitly revoked.
    options.insert("types".into(), zbus::Variant::new(SOURCE_TYPE_MONITOR));
    options.insert("multiple".into(), zbus::Variant::new(false));
    options.insert("cursor_mode".into(), zbus::Variant::new(CURSOR_MODE_EMBEDDED));
    options.insert("persist_mode".into(), zbus::Variant::new(PERSIST_MODE_EXPLICITLY_REVOKED));
    if let Some(token) = restore_token {
        options.insert("restore_token".into(), zbus::Variant::new(token.to_owned()));
    }

    let proxy = zbus::Proxy::new(
        connection,
        "org.freedesktop.portal.ScreenCast",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Desktop",
    )
    .await
    .map_err(|error| {
        InputError::EventCreation(Box::leak(
            format!("could not open the ScreenCast portal: {error}").into_boxed_str(),
        ))
    })?;
    let reply = proxy.call_method("SelectSources", &(session.clone(), &options)).await.map_err(|error| {
        InputError::EventCreation(Box::leak(
            format!("could not select screen sources: {error}").into_boxed_str(),
        ))
    })?;
    let request: zbus::OwnedObjectPath = reply.body().deserialize().map_err(|error| {
        InputError::EventCreation(Box::leak(
            format!("could not read the source request: {error}").into_boxed_str(),
        ))
    })?;

    let request_proxy = zbus::Proxy::new(
        connection,
        "org.freedesktop.portal.Request",
        request,
        "org.freedesktop.portal.Desktop",
    )
    .await
    .map_err(|error| {
        InputError::EventCreation(Box::leak(
            format!("could not open the portal request: {error}").into_boxed_str(),
        ))
    })?;
    let response = request_proxy
        .receive_signal("Response")
        .await
        .map_err(|error| {
            InputError::EventCreation(Box::leak(
                format!("could not wait for the source dialog: {error}").into_boxed_str(),
            ))
        })?
        .next()
        .await
        .ok_or(InputError::EventCreation("the source dialog ended without a response"))?;
    let (status, _results): (u32, HashMap<String, zbus::OwnedVariant>) =
        response.body().deserialize().map_err(|error| {
            InputError::EventCreation(Box::leak(
                format!("could not read the source dialog response: {error}").into_boxed_str(),
            ))
        })?;
    if status != 0 {
        return Err(InputError::EventCreation(Box::leak(
            format!("the person denied or closed the source selection ({status})").into_boxed_str(),
        )));
    }
    Ok(())
}

/// The portal-backed event sink.
pub struct LinuxEventSink {
    desktop: Option<RemoteDesktop>,
    session: Option<Session<RemoteDesktop>>,
    pointer: PointerTracker,
    started: bool,
    /// The async runtime used for all portal calls. Created once in `ensure_started`
    /// and reused so we never pay for a runtime per input event.
    runtime: Option<tokio::runtime::Runtime>,
    /// The screencast stream on this session, with its size, for absolute moves.
    pointer_stream: Option<(u32, (u32, u32))>,
    /// The picture size commands use, updated by the worker from the first frame.
    picture_size: (u32, u32),
}

impl LinuxEventSink {
    /// Creates the sink, connected lazily on first use. The async runtime is created once
    /// here and reused for every portal call, instead of a new runtime per event.
    pub fn new(pointer: ScreenPoint, picture: (u32, u32)) -> Result<Self, InputError> {
        let runtime =
            tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|error| {
                InputError::EventCreation(Box::leak(
                    format!("could not start the async runtime: {error}").into_boxed_str(),
                ))
            })?;
        Ok(Self {
            desktop: None,
            session: None,
            pointer: PointerTracker::new(pointer),
            started: false,
            runtime: Some(runtime),
            pointer_stream: None,
            picture_size: picture,
        })
    }

    /// Sets the picture size commands use, so absolute moves scale the picture's
    /// coordinates onto the stream. The worker updates this from the first frame;
    /// before that it is the size the session was opened with.
    pub fn set_picture_size(&mut self, size: (u32, u32)) {
        self.picture_size = size;
    }

    /// Opens the portal, selects keyboard and pointer devices, and starts the
    /// session. Runs on the async runtime created in `new`, reused for every
    /// portal call instead of a new runtime per event.
    fn ensure_started(&mut self) -> Result<(), InputError> {
        if self.started {
            return Ok(());
        }
        let runtime = self.runtime.as_ref().expect("runtime is created in `new`");
        runtime.block_on(async {
            let desktop = RemoteDesktop::new().await.map_err(|error| {
                InputError::EventCreation(Box::leak(
                    format!("the portal could not be opened: {error}").into_boxed_str(),
                ))
            })?;

            let session = desktop.create_session(Default::default()).await.map_err(|error| {
                InputError::EventCreation(Box::leak(
                    format!("the portal refused the session: {error}").into_boxed_str(),
                ))
            })?;

            // One combined session: select the monitor on this RemoteDesktop session
            // before starting it, so the stream Start reports belongs to the session
            // that receives input. Absolute moves use that stream, not a stream from
            // a separate capture session.
            let restore = load_restore_token();
            let session_path = session_path(&session)?;
            let connection = zbus::Connection::session().await.map_err(|error| {
                InputError::EventCreation(Box::leak(
                    format!("could not open the session bus: {error}").into_boxed_str(),
                ))
            })?;
            let token = handle_token();
            select_sources_on_session(&connection, &session_path, &token, restore.as_deref()).await?;
            drop(connection);

            let mut options = SelectDevicesOptions::default()
                .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
                .set_persist_mode(Some(PersistMode::ExplicitlyRevoked));
            if let Some(token) = &restore {
                options = options.set_restore_token(Some(token.as_str()));
            }
            let request = desktop.select_devices(&session, options).await.map_err(|error| {
                InputError::EventCreation(Box::leak(
                    format!("the portal refused the devices: {error}").into_boxed_str(),
                ))
            })?;
            request.response().map_err(|error| {
                InputError::EventCreation(Box::leak(
                    format!("the portal did not answer: {error}").into_boxed_str(),
                ))
            })?;

            let selected = desktop.start(&session, None, StartOptions::default()).await.map_err(|error| {
                InputError::EventCreation(Box::leak(
                    format!("the portal could not start: {error}").into_boxed_str(),
                ))
            })?;
            let selected = selected.response().map_err(|error| {
                InputError::EventCreation(Box::leak(
                    format!("the portal failed to start: {error}").into_boxed_str(),
                ))
            })?;
            if let Some(token) = selected.restore_token() {
                save_restore_token(token)?;
            }
            // The ScreenCast stream is on this session because SelectSources was
            // called on it; use its node/size for absolute moves.
            let streams: Vec<(u32, Option<(i32, i32)>)> =
                selected.streams().iter().map(|stream| (stream.pipe_wire_node_id(), stream.size())).collect();
            self.pointer_stream = pick_pointer_stream(&streams);

            self.desktop = Some(desktop);
            self.session = Some(session);
            Ok(())
        })?;
        self.started = true;
        Ok(())
    }

    /// Returns the async runtime created once in `ensure_started`, or an error
    /// if the portal has not been started yet.
    fn runtime(&self) -> Result<&tokio::runtime::Runtime, InputError> {
        self.runtime.as_ref().ok_or(InputError::EventCreation("the portal runtime is not ready"))
    }
}

impl EventSink for LinuxEventSink {
    fn pointer_position(&mut self) -> Result<ScreenPoint, InputError> {
        if !self.started {
            self.ensure_started()?;
        }
        Ok(self.pointer.current())
    }

    fn mouse(
        &mut self,
        action: MouseAction,
        button: MouseButton,
        at: ScreenPoint,
        _click_count: u8,
        _modifiers: Modifiers,
    ) -> Result<(), InputError> {
        if !self.started {
            self.ensure_started()?;
        }
        let desktop = self.desktop.as_ref().ok_or(InputError::EventCreation("the portal is not ready"))?;
        let session =
            self.session.as_ref().ok_or(InputError::EventCreation("the portal session is not ready"))?;
        let runtime = self.runtime()?;
        match action {
            MouseAction::Move | MouseAction::Drag => {
                // Absolute on the stream from this session: exact whatever the start
                // was and however the compositor accelerates relative motion. If the
                // portal did not provide a combined stream, fall back to relative.
                match self.pointer_stream {
                    Some((stream, screen)) => {
                        let space = PointerSpace { stream, picture: self.picture_size, screen };
                        let (x, y) = stream_position(at, space);
                        runtime.block_on(async {
                            desktop
                                .notify_pointer_motion_absolute(
                                    session,
                                    stream,
                                    x,
                                    y,
                                    NotifyPointerMotionAbsoluteOptions::default(),
                                )
                                .await
                                .map_err(|error| {
                                    InputError::EventCreation(Box::leak(
                                        format!("the portal refused an absolute pointer move: {error}")
                                            .into_boxed_str(),
                                    ))
                                })
                        })?;
                    }
                    None => {
                        let current = self.pointer.current();
                        let dx = at.x - current.x;
                        let dy = at.y - current.y;
                        if dx != 0.0 || dy != 0.0 {
                            runtime.block_on(async {
                                desktop
                                    .notify_pointer_motion(
                                        session,
                                        dx,
                                        dy,
                                        NotifyPointerMotionOptions::default(),
                                    )
                                    .await
                                    .map_err(|error| {
                                        InputError::EventCreation(Box::leak(
                                            format!("the portal refused a pointer move: {error}")
                                                .into_boxed_str(),
                                        ))
                                    })
                            })?;
                        }
                    }
                }
                self.pointer.absolutely_to(at);
            }
            MouseAction::Down | MouseAction::Up => {
                let button_code = match button {
                    // The portal documents Evdev codes: BTN_LEFT 272, BTN_RIGHT 273,
                    // BTN_MIDDLE 274. X11's 1/2/3 are not accepted.
                    MouseButton::Left => 272,
                    MouseButton::Right => 273,
                    MouseButton::Middle => 274,
                };
                let state = if matches!(action, MouseAction::Down | MouseAction::Drag) {
                    KeyState::Pressed
                } else {
                    KeyState::Released
                };
                runtime.block_on(async {
                    desktop
                        .notify_pointer_button(
                            session,
                            button_code,
                            state,
                            NotifyPointerButtonOptions::default(),
                        )
                        .await
                        .map_err(|error| {
                            InputError::EventCreation(Box::leak(
                                format!("the portal refused a pointer button: {error}").into_boxed_str(),
                            ))
                        })
                })?;
            }
        }
        Ok(())
    }

    fn key(&mut self, keycode: u16, is_down: bool, modifiers: Modifiers) -> Result<(), InputError> {
        if !self.started {
            self.ensure_started()?;
        }
        let desktop = self.desktop.as_ref().ok_or(InputError::EventCreation("the portal is not ready"))?;
        let session =
            self.session.as_ref().ok_or(InputError::EventCreation("the portal session is not ready"))?;
        let runtime = self.runtime()?;
        let keysym = linux_keysym_for_keycode(keycode)
            .ok_or_else(|| InputError::UnmappedKey(char::from(keycode as u8)))?;

        let held = modifier_keysyms(modifiers);
        if is_down {
            for keysym in &held {
                runtime.block_on(async {
                    desktop
                        .notify_keyboard_keysym(
                            session,
                            *keysym,
                            KeyState::Pressed,
                            NotifyKeyboardKeysymOptions::default(),
                        )
                        .await
                        .map_err(|error| {
                            InputError::EventCreation(Box::leak(
                                format!("the portal refused a modifier: {error}").into_boxed_str(),
                            ))
                        })
                })?;
            }
            runtime.block_on(async {
                desktop
                    .notify_keyboard_keysym(
                        session,
                        keysym,
                        KeyState::Pressed,
                        NotifyKeyboardKeysymOptions::default(),
                    )
                    .await
                    .map_err(|error| {
                        InputError::EventCreation(Box::leak(
                            format!("the portal refused a key: {error}").into_boxed_str(),
                        ))
                    })
            })?;
        } else {
            runtime.block_on(async {
                desktop
                    .notify_keyboard_keysym(
                        session,
                        keysym,
                        KeyState::Released,
                        NotifyKeyboardKeysymOptions::default(),
                    )
                    .await
                    .map_err(|error| {
                        InputError::EventCreation(Box::leak(
                            format!("the portal refused a key: {error}").into_boxed_str(),
                        ))
                    })
            })?;
            for keysym in held.iter().rev() {
                runtime.block_on(async {
                    desktop
                        .notify_keyboard_keysym(
                            session,
                            *keysym,
                            KeyState::Released,
                            NotifyKeyboardKeysymOptions::default(),
                        )
                        .await
                        .map_err(|error| {
                            InputError::EventCreation(Box::leak(
                                format!("the portal refused a modifier release: {error}").into_boxed_str(),
                            ))
                        })
                })?;
            }
        }
        Ok(())
    }

    fn type_character(&mut self, character: char) -> Result<(), InputError> {
        if !self.started {
            self.ensure_started()?;
        }
        let desktop = self.desktop.as_ref().ok_or(InputError::EventCreation("the portal is not ready"))?;
        let session =
            self.session.as_ref().ok_or(InputError::EventCreation("the portal session is not ready"))?;
        let runtime = self.runtime()?;
        let (keycode, needs_shift) =
            stroke_for_character(character).ok_or(InputError::UnmappedKey(character))?;
        let keysym = linux_keysym_for_keycode(keycode).ok_or(InputError::UnmappedKey(character))?;

        if needs_shift {
            runtime.block_on(async {
                desktop
                    .notify_keyboard_keysym(
                        session,
                        SHIFT_KEYSYM,
                        KeyState::Pressed,
                        NotifyKeyboardKeysymOptions::default(),
                    )
                    .await
                    .map_err(|error| {
                        InputError::EventCreation(Box::leak(
                            format!("the portal refused shift: {error}").into_boxed_str(),
                        ))
                    })
            })?;
        }
        runtime.block_on(async {
            desktop
                .notify_keyboard_keysym(
                    session,
                    keysym,
                    KeyState::Pressed,
                    NotifyKeyboardKeysymOptions::default(),
                )
                .await
                .map_err(|error| {
                    InputError::EventCreation(Box::leak(
                        format!("the portal refused a character: {error}").into_boxed_str(),
                    ))
                })
        })?;
        runtime.block_on(async {
            desktop
                .notify_keyboard_keysym(
                    session,
                    keysym,
                    KeyState::Released,
                    NotifyKeyboardKeysymOptions::default(),
                )
                .await
                .map_err(|error| {
                    InputError::EventCreation(Box::leak(
                        format!("the portal refused a character release: {error}").into_boxed_str(),
                    ))
                })
        })?;
        if needs_shift {
            runtime.block_on(async {
                desktop
                    .notify_keyboard_keysym(
                        session,
                        SHIFT_KEYSYM,
                        KeyState::Released,
                        NotifyKeyboardKeysymOptions::default(),
                    )
                    .await
                    .map_err(|error| {
                        InputError::EventCreation(Box::leak(
                            format!("the portal refused a shift release: {error}").into_boxed_str(),
                        ))
                    })
            })?;
        }
        Ok(())
    }

    fn scroll(&mut self, dy: i32, dx: i32, _modifiers: Modifiers) -> Result<(), InputError> {
        if !self.started {
            self.ensure_started()?;
        }
        let desktop = self.desktop.as_ref().ok_or(InputError::EventCreation("the portal is not ready"))?;
        let session =
            self.session.as_ref().ok_or(InputError::EventCreation("the portal session is not ready"))?;
        let runtime = self.runtime()?;
        let vertical = dy as f64 / 120.0;
        let horizontal = dx as f64 / 120.0;
        if vertical != 0.0 || horizontal != 0.0 {
            runtime.block_on(async {
                desktop
                    .notify_pointer_axis(session, horizontal, vertical, NotifyPointerAxisOptions::default())
                    .await
                    .map_err(|error| {
                        InputError::EventCreation(Box::leak(
                            format!("the portal refused a scroll: {error}").into_boxed_str(),
                        ))
                    })
            })?;
        }
        Ok(())
    }

    fn pause(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// A pure test double for the tracker, used without a portal.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picture_positions_scale_onto_the_stream() {
        let space = PointerSpace { stream: 7, picture: (1280, 720), screen: (1920, 1080) };
        assert_eq!(stream_position(ScreenPoint { x: 0.0, y: 0.0 }, space), (0.0, 0.0));
        // The middle of the picture is the middle of the screen.
        assert_eq!(stream_position(ScreenPoint { x: 640.0, y: 360.0 }, space), (960.0, 540.0));
        // Each axis scales by its own ratio (a 16:10 screen is not the picture's 16:9).
        let space = PointerSpace { stream: 7, picture: (1280, 800), screen: (1920, 1200) };
        assert_eq!(stream_position(ScreenPoint { x: 1280.0, y: 800.0 }, space), (1920.0, 1200.0));
    }

    #[test]
    fn picks_the_largest_sized_stream_for_absolute_moves() {
        let streams = [(11u32, Some((640, 480))), (12, Some((1920, 1080))), (13, None)];
        assert_eq!(pick_pointer_stream(&streams), Some((12, (1920, 1080))));
    }

    #[test]
    fn no_usable_stream_means_no_absolute_moves() {
        let streams = [(11u32, None), (12, Some((0, 0)))];
        assert_eq!(pick_pointer_stream(&streams), None);
    }

    #[test]
    fn the_tracker_follows_absolute_moves_and_relative_drags() {
        let mut t = PointerTracker::new(ScreenPoint { x: 10.0, y: 20.0 });
        t.absolutely_to(ScreenPoint { x: 100.0, y: 50.0 });
        assert_eq!(t.current(), ScreenPoint { x: 100.0, y: 50.0 });
        t.relatively(ScreenPoint { x: 5.0, y: -5.0 });
        assert_eq!(t.current(), ScreenPoint { x: 105.0, y: 45.0 });
    }
}
