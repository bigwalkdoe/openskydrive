# OpenSkyDrive on Linux: Design

Date: 2026-12-19
Status: for approval
Target machine: Fedora 45 Workstation, KDE Plasma on Wayland (no X11 session installed)

## Intent and why

OpenSkyDrive is a full voice assistant for macOS: it talks with you, sees your
screen, works the real mouse and keyboard, and draws on a see-through overlay.
The person running this fork uses Fedora KDE on Wayland and wants the full
assistant there, not a reduced toy.

The port should keep the macOS app working, keep the shared logic shared, and
keep every platform backend behind `cfg` gates the way upstream already does,
so the work stays reviewable and PR-able upstream.

## What exists today (recon findings)

The workspace is 8 crates, ~21.9k lines of Rust, release 0.1.0 (2026-12-19).
macOS-only dependencies are already isolated per-crate with
`[target.'cfg(target_os = "macos")'.dependencies]` sections.

Already portable, no changes needed for Linux:

- `osd-command`: the whole command language (types, parser, keys, drawing shapes).
- `osd-engine`: the whole realtime session (WebSocket protocol, session state,
  line stream, wake matcher logic, update check). It has no macOS dependencies.
- `osd-input` logic: `executor.rs`, `geometry.rs`, `motion.rs`, `keymap.rs`,
  `sink.rs` (`EventSink` trait), `key_watch.rs`.
- `osd-capture` pure parts: `Frame`, `thumbnail`, `has_changed`, `is_same_screen`,
  `picture_size`, `ChangeDetector`, `SettleRule`, `Settler`.
- `osd-overlay` bookkeeping: `scene.rs` (`Scene`, `ShapeKey`), `cursor::Mood`.
- `osd-audio` device streams: `device.rs` already has a non-macOS path
  (`start_plain`) built on `cpal`; only echo cancellation (`voice_processing`)
  and speech recognition (`speech`) are macOS-only.

macOS-only today, each needing a Linux sibling:

- `osd-input/src/macos.rs` (CGEvent sink, key monitor, display geometry, window list).
- `osd-capture/src/macos.rs` (ScreenCaptureKit).
- `osd-overlay/src/{window.rs,cursor_layer.rs}` and the `handle` module in `lib.rs`.
- `osd-inspect/src/macos.rs` (AXUIElement accessibility tree).
- `osd-audio/src/{voice_processing.rs,speech.rs}`.
- The whole `openskydrive` app crate: every subcommand module is
  `#[cfg(target_os = "macos")]` in `main.rs`, and `main` bails with
  "OpenSkyDrive only runs on macOS" elsewhere.
- `packaging/`, `scripts/bundle.sh`, `scripts/osd`, `scripts/install.sh`.

Two findings that shape the work:

1. `cargo check --workspace` on this Fedora box already fails at `alsa-sys`
   (`alsa.pc` not found). The ALSA development package is a hard build
   dependency of cpal on Linux; GTK4, PipeWire and xkbcommon headers will be
   needed as the port grows.
2. The model's instructions are Mac-flavored: `cmd` modifiers, `spotlight`,
   Applications folders, `hotkey` names like `mission_control`. They must
   become platform-aware or the assistant will behave wrong on Linux.

## Goals

- The full assistant works on Fedora KDE Wayland: `start` with voice in/out,
  screen vision, mouse/keyboard control, drawing overlay, agent cursor, tray
  item, session log, API key storage, `doctor`.
- v1 is that core loop (stage M5). The parity extras (inspect, window
  commands, hotkeys, AEC, wake word) follow in M6; this scope was the
  person's call on 2026-12-19.
- `run` (model-free command runner), `capture`, `inspect`, `logs` work too.
- macOS keeps building and behaving exactly as before.
- Staged delivery, each stage usable and tested on the Fedora machine.
- Hermetic unit tests stay hermetic; all new logic is testable without a
  compositor.

## Non-goals

- X11 sessions. None is installed, and XWayland cannot inject input into
  Wayland windows anyway.
- GNOME support. The portal pieces would work, but GNOME does not support
  layer-shell, so the overlay cannot be done the same way. Not targeted.
- A sandbox or parity with macOS TCC protections. On Wayland a screencast
  stream cannot exclude arbitrary windows, for example.
- Wake word on Linux in the first delivery (needs a Linux speech recognizer).
- Echo cancellation in the first delivery (the app already supports the
  "mute the microphone while speaking" mode).
- Packaging (rpm/flatpak) beyond a `.desktop` entry and a run script.

## Anti-goals (would make this a failure even if it "works")

- Typing into the wrong window, or leaving a key or button held after a failure.
- A session that silently can't see the screen or can't inject input.
- Breaking the macOS build or the hermetic test suite.
- Requiring root for the default path.

## Constraints

- Wayland security model: the compositor owns input and capture. An app can
  capture only through the ScreenCast portal (PipeWire), inject input only
  through the RemoteDesktop portal or a privileged device (`/dev/uinput`), and
  position windows only through compositor-supported protocols
  (`wlr-layer-shell` on KWin).
- KWin (Plasma 6) supports `zwlr_layer_shell_v1` for third-party clients and
  `xdg-desktop-portal-kde` provides ScreenCast and RemoteDesktop.
- Rust 1.90+, edition 2024, workspace lints (no `unwrap` outside tests,
  `unsafe_op_in_unsafe_fn = deny`, docs warnings).
- CI uses `RUSTFLAGS: -D warnings` on `macos-latest`; a Linux job must be added
  or Linux-only code could rot.
- Only the primary display is captured today on macOS; Linux keeps that scope
  (the user picks a monitor in the portal dialog once, and it is remembered).

## Approaches considered

### Input injection

| | A. Portal only | B. uinput only | C. Hybrid |
|---|---|---|---|
| Mechanism | `org.freedesktop.portal.RemoteDesktop` | virtual devices via `/dev/uinput` | both, portal default |
| Setup | none | udev rule, sudo once | both paths |
| Each session | consent dialog | none | dialog unless flagged |
| Typing text | keysym mapping; awkward beyond ASCII | reliable with a keymap | best of both |
| Games / odd apps | mostly works | works | depends on backend |

X11-style XTEST injection is not an option: there is no X11 session, and
XTEST would not reach Wayland windows anyway.

Decision: C. Build A first so the loop works with zero setup, add B as
`--input-backend uinput` once its udev rule exists. B is also the only path
that can later read your own mouse/keyboard events for the "grab to stop"
gesture.

### Overlay

- GTK4 + `gtk4-layer-shell`, cairo drawing, `gdk_surface_set_input_region`
  for click-through. Dialogs for setup come for free, GDK gives monitor
  geometry, and the main loop matches the app's existing main-thread UI shape.
- Raw Wayland via `smithay-client-toolkit` + shm buffers. Full control, much
  more code (event loop, rendering, animations), no dialogs.

Decision: GTK4 + layer-shell. KDE runs GTK apps fine; the dependency is worth
the saved complexity.

### Capture

- ScreenCast portal + PipeWire stream (`ashpd` + `pipewire`). Standard, has a
  restore token so it asks once, works on GNOME too.
- KWin's `org.kde.KWin.ScreenShot2` D-Bus interface (what Spectacle uses).
  Synchronous and dialog-free, but KDE-specific and permission-gated in
  Plasma 6 as well.

Decision: portal first; KWin D-Bus is a later optimization only if the portal
proves slow.

## Design

### Platform module convention

Each crate keeps its macOS module and gains a sibling Linux one, both cfg-gated:

```text
osd-input/src/{macos.rs, linux/mod.rs, linux/portal.rs, linux/uinput.rs, ...}
osd-capture/src/{macos.rs, linux.rs}
osd-overlay/src/{window.rs (mac), cursor_layer.rs (mac), linux/...}
osd-inspect/src/{macos.rs, linux.rs}
```

The public API of each crate stays the same on both platforms (e.g.
`osd_capture::platform::ScreenCapturer`), with `platform` a cfg alias in
`lib.rs`. Portable logic is never forked per platform.

### osd-input (Linux)

- `linux/portal.rs`: `EventSink` over RemoteDesktop. Pointer motion (absolute
  and relative), buttons, axis (scroll), keycode and keysym injection, via
  `ashpd`. Keysyms come from `xkbcommon`. The pointer position is tracked
  internally (portal cannot report it); user-driven pointer movement is
  invisible until the evdev monitor exists. Text: ASCII through the keymap;
  characters with no key are reported back to the model as an error line
  instead of being dropped silently.
- `linux/uinput.rs`: `EventSink` over `evdev::uinput`, creating a virtual
  keyboard and pointer. Needs a udev rule (`scripts/setup-uinput.sh`, sudo
  once) granting the logged-in user access to `/dev/uinput`. Typing uses the
  XKB keymap for arbitrary characters.
- `linux/keywatch.rs` (later stage, needs read access to `/dev/input`): Escape
  twice, "person pressed a key / moved the mouse" cancellation. v1 relies on
  voice interruption and the tray Stop item.
- Geometry: the app passes display geometry in (GDK monitors), instead of a
  CGDisplay call inside `osd-input`.
- Frontmost app ("which app is in front", protected-app guard): a KWin
  scripting helper over D-Bus. v1 reports "unknown" until it lands; `doctor`
  says the protected-app guard is unavailable on Linux until then.
  `owners_under` (window list under the pointer) has no Wayland equivalent
  without KWin access; Linux returns only the app's own window.

### osd-capture (Linux)

- `linux.rs`: ScreenCast portal session, PipeWire stream, SHM buffers only
  (dmabuf later), negotiate BGRx/BGRA, convert into RGBA, downscale to
  `picture_width`, encode JPEG (`image` crate with the jpeg feature), build a
  `Frame` with the existing thumbnail code.
- Restore token stored under the state directory so the monitor choice and
  permission persist across runs.
- Monitor matching (my call): the portal stream is matched to a GDK monitor by
  pixel size, first match wins, falling back to the primary monitor, and the
  match is written to the session log so a wrong picture is diagnosable.
- The overlay is the app's own layer-shell surface and the screencast sees it.
  Unlike macOS, there is no window exclusion. The app hides the overlay for
  the instant of each capture and shows it again after (a guard type), so the
  model never sees its own drawings.
- The capture includes everything else on screen, including other apps'
  windows. Protected windows cannot be filtered; the protected-app guard is
  therefore a frontmost-app check, and `SECURITY.md` gets a Linux section
  saying so. Decision (approved 2026-12-19): this gap is accepted for v1;
  frontmost detection lands later with the KWin helper.

### osd-overlay (Linux)

- `linux/window.rs`: GTK4 `Application` + layer-shell window anchored to all
  edges on the Overlay layer, keyboard mode None, background transparent,
  input region empty (click-through), cairo drawing of `Scene` shapes.
- `linux/cursor_layer.rs`: the agent cursor and its moods, animated with
  `glib` timeouts, drawn with cairo.
- The `OverlayHandle` API stays identical: `apply`, `set_cursor`,
  `hide_cursor`, `click_cursor`, `set_cursor_mood`, `set_cursor_enabled`,
  `set_visible_in_recordings`, `set_points_per_pixel`, `snapshot_png`,
  `snapshot_moment_png`. `window_number` moves behind a macOS-only cfg; the
  capture-exclusion guard replaces it (see above).
- `--record`: on Linux the overlay is always visible to recordings, so the
  flag is a no-op with a log line.

### osd-audio (Linux)

- Plain cpal streams already work (ALSA host, which Fedora routes to
  PipeWire). Build needs `alsa-lib-devel`; runtime needs PipeWire.
- Without echo cancellation the app mutes the microphone while the assistant
  speaks (existing behavior when `is_echo_cancelled()` is false).
- Later stage: WebRTC AEC (`webrtc-audio-processing` crate) behind an `aec`
  feature, exposed as `Backend::EchoCancelled` on Linux.
- Wake word later (whisper.cpp or Vosk); `speech.rs` stays macOS-only.

### osd-inspect (Linux)

- v1: returns an "unsupported on this system" error the model can read.
- Later: AT-SPI2 via the `atspi` crate, when accessibility is enabled on KDE.

### osd-engine and instructions

- No code port needed. `instructions::build` gains platform-aware text and
  hotkey vocabulary: `ctrl` instead of `cmd`, `Super`/`meta`, KRunner instead
  of Spotlight, `.desktop` apps instead of Applications folders. The hotkey
  table in instructions matches what `osd-input` can actually do per platform.

### The app crate (openskydrive)

- `main.rs` un-gated: every subcommand compiles on Linux; ones that cannot
  work (e.g. cursor-demo on macOS-only pieces) return a clear error instead of
  being absent.
- `doctor` (Linux): D-Bus portals present (ScreenCast, RemoteDesktop),
  PipeWire running, microphone via cpal, `/dev/uinput` access when the uinput
  backend is configured, layer-shell availability, and the session type.
- API key: Secret Service first (`secret-service` crate; Plasma's KWallet
  provides it on Fedora KDE; if not available, fall back to a 0600 file under
  the config directory with a clear warning - the fallback was approved on
  2026-12-19), `OPENAI_API_KEY` as override.
- Session log: `$XDG_STATE_HOME/openskydrive` (default
  `~/.local/state/openskydrive`), same file format and pruning.
- Tray: `ksni` StatusNotifierItem with Stop, Quit, Show Cursor, matching the
  macOS menu-bar item.
- `open APP NAME`: resolve `.desktop` files in the user and system application
  folders, launch via GIO, verify the app came to the front where possible.
- `hotkey`: a KDE mapping table (KRunner, Overview, Show Desktop, ...);
  names with no KDE equivalent return `UnknownHotkey`.
- `window` commands later via KWin scripting over D-Bus.
- `live.rs` split into portable pieces (conductor, worker, batch handling)
  and platform UI modules (`live/macos.rs`, `live/linux.rs`). The macOS
  AppKit run loop and the Linux GTK run loop are each the platform's `run()`.
  Threads keep their current roles; on Linux the GTK main loop owns the main
  thread, the ksni tray runs on its own thread, and audio streams stay on the
  main thread as they do today.
- `scripts/osd`: a Linux branch that runs the binary directly (environment
  passed through, unlike macOS), resolves relative paths, forwards stdin for
  `run`, and handles Ctrl-C. `scripts/bundle.sh` stays macOS-only; add
  `packaging/openskydrive.desktop`.

## Stages and acceptance criteria

- **M0 - Linux build baseline.** Install Fedora build packages
  (`alsa-lib-devel`, `gtk4-devel`, `gtk4-layer-shell-devel`, `pipewire-devel`,
  `libxkbcommon-devel`, `pkgconf-pkg-config`), add Linux target-specific
  dependency sections as each stage needs them, and make
  `cargo check --workspace` and `cargo test --workspace` pass on Fedora.
  macOS compile is checked by CI. Add an Ubuntu CI job with the same apt deps.
- **M1 - Capture.** `osd capture /tmp/screen.jpg` writes a JPEG of the chosen
  monitor through the portal, with unit tests for pixel conversion and
  sizing.
- **M2 - Overlay and `run`.** Layer-shell click-through overlay with shapes
  and the cursor; `osd run --no-input < drawing.txt` draws on screen;
  `--snapshot` writes a PNG. This stage is also the spike for click-through
  and positioning.
- **M3 - Input.** Portal sink first: `osd run` moves the real pointer, clicks,
  scrolls, types ASCII, presses keys. Then the uinput sink behind
  `--input-backend uinput` plus the udev rule script.
- **M4 - App shell.** `doctor`, key setup and storage, tray item, logs in the
  XDG state dir, `open` app, Linux instructions to the model.
- **M5 - Voice loop.** `osd start` end to end: talk, it hears you, sees the
  screen, executes commands, answers out loud, with mic muting during speech.
- **M6 - Parity extras**, in any order: `window` commands (KWin), `hotkey`
  table, AT-SPI `inspect`, WebRTC AEC, Linux wake word, `.desktop` packaging.

Each stage must leave the macOS build green and the hermetic tests passing.

## Testing

- Unit tests for all new pure logic: keysym mapping, coordinate mapping from
  portal stream size to picture size, `.desktop` entry parsing, hotkey table,
  instruction text per platform, portal response parsing.
- Manual checklist per stage on the Fedora machine (this one): capture a
  picture, draw shapes, click a target, type text, interrupt, check the log.
- CI: keep the macOS job; add Ubuntu for the Linux side
  (`cargo fmt --all --check`, clippy, test) with system deps installed.

## Risks and open questions

1. Click-through and stacking of a layer-shell window on KWin. Resolved by
   the M2 spike before anything depends on it.
2. RemoteDesktop absolute pointer motion support in the KDE portal. Checked
   at the start of M3; fallback is relative motion from a tracked position.
3. Text typing fidelity through portals (no unicode layout control). Mitigated
   by the uinput backend; the model is told what failed.
4. Frontmost-app detection on KDE Wayland. KWin scripting is the likely path;
   until then the protected-app guard is unavailable and documented (accepted
   for v1).
5. No key/mouse watch in v1 (Escape twice, grab-to-stop). Voice and tray stop
   remain; evdev monitoring is a later opt-in.
6. Overlay appearing in its own captures. Mitigated by hiding it around the
   capture instant; verified in M2/M5.
7. GTK main loop integration with the existing thread model in `live.rs`.
   Mitigated by splitting `live.rs` along the existing conductor/worker lines.
8. AEC quality with WebRTC on Linux versus Apple's built-in voice processing.
   Deferred to M6; the mute-while-speaking mode is the fallback.

## What is left to the builder

Exact crate versions, PipeWire buffer negotiation details, GTK application
lifecycle details, udev rule contents, the precise portal option sets, and
which KWin scripting API version to target. These are implementation choices
that do not change the shape above.
