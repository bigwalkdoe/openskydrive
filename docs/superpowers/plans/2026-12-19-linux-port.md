# Linux (Fedora KDE Wayland) Port Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make the full OpenSkyDrive assistant work on Fedora KDE Wayland, starting with a clean Linux build, then real capture, overlay, input, and finally the voice loop, while leaving macOS building and behaving unchanged.

**Architecture:** Add Linux backend modules beside the existing macOS ones, behind the same `cfg` gates, with the public API of each crate unchanged. Pure logic (command language, engine, executor) stays untouched. The app crate un-gates and splits its macOS-only UI parts into a Linux sibling that runs a GTK main loop instead of AppKit. Input is the RemoteDesktop portal first, with an opt-in `/dev/uinput` backend.

**Tech Stack:** Rust 1.90, edition 2024, GTK4, gtk4-layer-shell, cairo, glib, ashpd, pipewire, xkbcommon, evdev, ksni, secret-service, zbus. Fedora build packages: gtk4-devel, gtk4-layer-shell-devel (pkg-config name `gtk4-layer-shell-0` on Fedora), libxkbcommon-devel, alsa-lib-devel, pkgconf-pkg-config.

**Spec:** docs/superpowers/specs/2026-12-19-linux-support-design.md

## Global Constraints

- Rust 1.90+, edition 2024; workspace lints: `unsafe_op_in_unsafe_fn = deny`, `missing_docs = warn`, `unwrap_used = warn`, `dbg_macro = deny`, `print_stdout = warn`.
- Every `unsafe` block has a `// SAFETY:` comment. No `unwrap` outside tests; return errors with context.
- Every public item has doc comments (`missing_docs` is warn).
- Tests are hermetic: no network, no compositor, no permissions, no live service unless the task says so.
- Pure logic stays in modules with no I/O; macOS calls only in `macos.rs`, `device.rs`, `voice_processing.rs`, `window.rs`, `doctor.rs`, `status_item.rs`, and new Linux backends.
- macOS must keep building and behaving unchanged; all new code is `cfg(target_os = "linux")` or app-side split.
- One logical change per commit, conventional commit title, and a line under `Unreleased` in CHANGELOG.md for anything a user would notice, with the pull request number (add the number when known; write `(#TBD)` if not).
- Do not copy code, prompts, or material from proprietary products.

## Review Focus

1. **Wayland input silently fails.** If the portal refuses or does not support absolute motion, the executor must return an error that the model reads and the app logs, not hang or drop the command. Test: `osd run` with a click command reports a clear `InputError` when the portal is denied (simulate with the portal disabled) and succeeds when it is allowed.
2. **Overlay is not click-through.** Clicks must reach the window under the layer surface. Test: manual click through to a normal window; unit test that the input region is set empty (exposed by the Linux window factory) if it can be reached without a display.
3. **Pointer position drift.** The portal cannot report the pointer, so relative moves must use an internal tracker that only changes when the app moves it. Test: unit test the tracker across a sequence of moves/clicks; manual drag returns near the start.
4. **Keymap gaps.** macOS keycodes must map to Linux keysyms for every named key and printable ASCII; unmapped characters must error to the model instead of being dropped. Test: table tests for all named keys, ASCII letters/digits/punctuation, and a few Latin-1 characters; manual typing of a sentence.
5. **Drawings leak into model pictures.** The overlay must be hidden around each capture. Test: capture while a drawing exists and confirm the JPEG has no overlay pixels (manual on the live session; the hide/show sequence is the code under test).

---

### Task 1: Linux build baseline

**Files:**
- Modify: `Cargo.toml` (workspace), `crates/osd-audio/Cargo.toml`, `crates/osd-input/Cargo.toml`, `crates/osd-overlay/Cargo.toml`, `crates/osd-inspect/Cargo.toml`, `crates/osd-capture/Cargo.toml`, `crates/openskydrive/Cargo.toml` (add Linux target sections as each needs them; none may add macOS-only crates)
- Modify: `.github/workflows/ci.yml` (add an Ubuntu job with apt packages and the same `fmt`/`clippy`/`test` steps)
- Create: `scripts/linux-deps.sh` (prints the Fedora/Debian package names; not used by CI)
- Modify: `crates/openskydrive/src/main.rs` (un-gate the app crate on Linux: dispatch the existing subcommands, with macOS-only implementations kept behind `cfg` and Linux commands returning a clear "not available yet" message until their task lands)
- Test: none new (build is the test)

**Interfaces:**
- Consumes: nothing.
- Produces: `cargo check --workspace` and `cargo test --workspace` pass on Linux with `RUSTFLAGS="-D warnings"`; the existing macOS CI job still passes.

- [ ] **Step 1: Make the Linux build warning-free**

The current Linux build compiles but emits manifest warnings for unused dependencies (`tracing` in `osd-overlay`, `tracing-subscriber` in `openskydrive`) and must be warning-clean under `-D warnings`. Add the Linux-only code skeleton: an empty `crates/osd-input/src/linux.rs` that is declared in `lib.rs` behind `#[cfg(target_os = "linux")]` and currently just `//! Linux input backend, not implemented yet.`; the same for `crates/osd-overlay/src/linux.rs` and `crates/osd-capture/src/linux.rs`. Fix the unused-dependency warnings by either using the crates on Linux or adding the crate-level allow with a comment explaining the macOS-only use. Do not remove macOS functionality.

- [ ] **Step 2: Run the checks**

Run: `RUSTFLAGS="-D warnings" cargo check --workspace` and `RUSTFLAGS="-D warnings" cargo test --workspace`.
Expected: both finish with no warnings or errors.

- [ ] **Step 3: Add the Linux CI job**

Add a job to `.github/workflows/ci.yml` on `ubuntu-latest` that installs `libgtk-4-dev libgtk-layer-shell-dev libxkbcommon-dev libasound2-dev pkg-config` and runs `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --locked`, and `cargo test --workspace --locked`. Note in a comment that gtk4-layer-shell's pkg-config name differs per distro and the job pins the name it tested.

- [ ] **Step 4: Commit**

```bash
git add -A && git commit -m "build(linux): make the workspace build and test warning-free on Linux"
```

### Task 2: osd-capture on Linux (M1)

**Files:**
- Create: `crates/osd-capture/src/linux.rs`
- Modify: `crates/osd-capture/src/lib.rs` (cfg alias exposing `macos::ScreenCapturer` as `ScreenCapturer` on both targets; add a `platform` module doc)
- Modify: `crates/osd-capture/Cargo.toml` (Linux deps: `ashpd`, `pipewire`, `image` with `jpeg`, `thiserror`, `tracing`; keep the macOS section as is)
- Modify: `crates/openskydrive/src/main.rs` (un-gate `Capture` on Linux so `osd capture` works)
- Test: `crates/osd-capture/src/linux.rs` unit tests for buffer conversion and token handling

**Interfaces:**
- Consumes: `Frame`, `thumbnail`, `picture_size`, `CaptureError` from `osd-capture` itself; `MIN_PICTURE_WIDTH`.
- Produces: `ScreenCapturer::new(max_width: u32, is_hidden_from_pictures: bool)` and `capture() -> Result<Frame, CaptureError>` on Linux, matching the macOS signature. The app calls it exactly as it does on macOS.

- [ ] **Step 1: Write the failing tests**

In `crates/osd-capture/src/linux.rs` (or a new `convert.rs` compiled on Linux), add:

```rust
#[test]
fn bgrx_to_rgba_swaps_channels() {
    // one pixel, B=10, G=20, R=30, X=255
    let out = bgrx_to_rgba(&[10, 20, 30, 255]);
    assert_eq!(out, [30, 20, 10, 255]);
}

#[test]
fn bgra_to_rgba_keeps_order_and_pads_alpha() {
    assert_eq!(bgra_to_rgba(&[10, 20, 30, 0]), [10, 20, 30, 255]);
}

#[test]
fn a_short_buffer_yields_an_error_not_a_panic() {
    assert!(bgra_to_rgba(&[1, 2]).is_err());
}

#[test]
fn restore_token_round_trips_in_a_temp_directory() {
    let dir = std::env::temp_dir().join(format!("osd-token-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("restore");
    save_restore_token(&path, "token-123").unwrap();
    assert_eq!(load_restore_token(&path).unwrap().as_deref(), Some("token-123"));
    let _ = std::fs::remove_dir_all(&dir);
}
```

Also a test for the portal monitor match: `matches_monitor(stream_width, stream_height, monitor_width, monitor_height)` returns true for equal aspect within a tolerance and false otherwise; feed it the picture size and the stream size.

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p osd-capture bgrx_to_rgba -- --nocapture`
Expected: FAIL with "cannot find function `bgrx_to_rgba`".

- [ ] **Step 3: Implement the Linux capturer**

In `crates/osd-capture/src/linux.rs`, implement `ScreenCapturer`:

1. `new(max_width, is_hidden_from_pictures)` stores the options; `is_hidden_from_pictures` is recorded for the app-side overlay guard (the Linux capturer cannot hide our own surface; the app hides the overlay around each call instead).
2. `capture()` opens (or reuses, keyed on the restore token) a ScreenCast portal session via `ashpd` for `Screenshot`/ScreenCast with `desired_streams` for one monitor and `restore_token` persisted under `$XDG_STATE_HOME/openskydrive/portal-restore`; negotiates a PipeWire stream, picks the largest monitor stream, reads SHM buffers (`BGRx` or `BGRA`, any stride), converts to RGBA, downscales to `picture_size(display_width, display_height, max_width)`, encodes JPEG with `image`, and returns a `Frame` whose thumbnail is computed by the existing `thumbnail` helper.
3. Errors map: portal denial or no stream -> `CaptureError::PermissionDenied` with a Linux hint; no display -> `NoDisplay`; read/encode failure -> `System` or `Encoding`.
4. Use `tokio` runtime for the async portal call inside the sync `capture()`, with a timeout; if it times out, return `CaptureError::TimedOut`.

Keep the conversion helpers public but unit-tested as above.

- [ ] **Step 4: Run the tests and the manual check**

Run: `cargo test -p osd-capture` (all pass).
Manual: build the app (`cargo build -p openskydrive`) and run `target/debug/openskydrive capture /tmp/screen.jpg`; check the file exists, is a JPEG, and its dimensions match `picture_width`. Because this session has a live KWin Wayland and the KDE portal, this must actually work here, not just compile.

- [ ] **Step 5: Commit**

```bash
git add -A && git commit -m "feat(capture): add Linux ScreenCast portal capture with JPEG frames"
```

### Task 3: osd-overlay on Linux (M2)

**Files:**
- Create: `crates/osd-overlay/src/linux/mod.rs`, `crates/osd-overlay/src/linux/window.rs`, `crates/osd-overlay/src/linux/cursor_layer.rs`
- Modify: `crates/osd-overlay/src/lib.rs` (cfg alias: `pub use linux::handle::{OverlayHandle, install}` on Linux, macOS keeps its own)
- Modify: `crates/osd-overlay/Cargo.toml` (Linux deps: `gtk4`, `gtk4-layer-shell-0`, `cairo`, `glib`, `once_cell`; keep macOS)
- Test: `crates/osd-overlay/src/linux/window.rs` unit tests for the pure parts (layer constraints, input-region decision, snapshot path construction)

**Interfaces:**
- Consumes: `Scene`, `ShapeKey`, `Mood`, `Command`, `Point` from `osd-overlay`/`osd-command`; the existing `scene.rs` and `cursor.rs` pure drawing logic.
- Produces: `install(points_per_pixel: f64) -> Option<OverlayHandle>` and the same `OverlayHandle` methods as macOS (`apply`, `set_cursor`, `hide_cursor`, `click_cursor`, `set_cursor_mood`, `set_cursor_enabled`, `set_visible_in_recordings`, `set_points_per_pixel`, `snapshot_png`, `snapshot_moment_png`). The app calls it unchanged.

- [ ] **Step 1: Write the failing tests**

In `crates/osd-overlay/src/linux/window.rs`, add pure tests that do not need a display:

```rust
#[test]
fn the_input_region_is_empty_for_click_through() {
    assert!(input_region_is_empty());
}

#[test]
fn layer_constraints_anchor_all_edges_on_the_overlay_layer() {
    let (anchor, layer, keyboard) = layer_constraints();
    assert_eq!(anchor, gtk4_layer_shell::Anchor::All);
    assert_eq!(layer, gtk4_layer_shell::Layer::Overlay);
    assert!(!keyboard);
}

#[test]
fn snapshot_paths_are_written_next_to_the_requested_file() {
    let path = std::path::Path::new("/tmp/out.png");
    assert_eq!(snapshot_parent(path), std::path::Path::new("/tmp"));
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p osd-overlay input_region_is_empty`
Expected: FAIL with "cannot find function".

- [ ] **Step 3: Implement the overlay**

Implement `linux/window.rs` with a GTK4 `Application`/window approach:

1. A layer-shell surface anchored to all edges on the `Overlay` layer, keyboard mode none, background transparent, input region empty (click-through). The source of truth for drawing is a Cairo `ImageSurface` at the monitor size in picture pixels; every scene change paints to that surface and blits it to the window.
2. `linux/cursor_layer.rs`: a second layer surface for the agent cursor, drawn with cairo from the existing `cursor.rs` animation logic, with the same moods and the same `Mood` transitions. Keep the animation on the GTK main loop via timeouts, one frame at a time, no unbounded work.
3. `linux/mod.rs` exposes `install` and the `OverlayHandle` with the macOS method set; `apply`, `set_cursor`, moods, and snapshots go through the same channels as macOS (a small queue to the GTK main thread, because GTK widgets must be touched on its main thread). `snapshot_png` writes the Cairo surface to the path and returns when the write finishes; `snapshot_moment_png` captures the surface with the animation at its current frame.
4. `set_visible_in_recordings` on Linux is a no-op for compositor capture but must still compile and behave (the app documents that recordings always include the overlay; the `--record` flag logs a line saying so).

- [ ] **Step 4: Run the tests and the manual check**

Run: `cargo test -p osd-overlay` (unit tests pass).
Manual in this live KDE session: `printf 'rect 100,100,300,200 orange\nlabel hello 120,140\n' | target/debug/openskydrive run --no-input` draws a rectangle and label; clicking at a point under the rectangle still reaches the window underneath; `target/debug/openskydrive run --no-input --snapshot /tmp/shot.png` writes a PNG containing the drawing; `cursor-demo` shows the cursor in every mood (if `cursor-demo` is un-gated in Task 5, otherwise test the moods via `run`).

- [ ] **Step 5: Commit**

```bash
git add -A && git commit -m "feat(overlay): add GTK4 layer-shell overlay and agent cursor on Linux"
```

### Task 4: osd-input on Linux (M3)

**Files:**
- Create: `crates/osd-input/src/linux/mod.rs`, `crates/osd-input/src/linux/portal.rs`, `crates/osd-input/src/linux/uinput.rs`, `crates/osd-input/src/linux/keymap.rs`, `crates/osd-input/src/linux/frontmost.rs`
- Modify: `crates/osd-input/src/lib.rs` (cfg alias for the macOS `macos` module; add a `linux` module doc)
- Modify: `crates/osd-input/Cargo.toml` (Linux deps: `ashpd`, `xkbcommon`, `evdev`, `zbus`, `thiserror`, `tracing`; keep macOS)
- Modify: `crates/openskydrive/Cargo.toml` and `src/runner.rs` (expose `--input-backend portal|uinput`, default `portal`; pass the chosen sink into the executor)
- Test: `crates/osd-input/src/linux/keymap.rs` and `crates/osd-input/src/linux/portal.rs` pure tests; `crates/osd-input/src/linux/uinput.rs` tests for device name/permissions errors

**Interfaces:**
- Consumes: `EventSink`, `MouseAction`, `RecordedEvent`, `InputError`, `ScreenPoint`, `PictureGeometry` from `osd-input`; `osd_command::{Modifiers, MouseButton, KeyChord}`.
- Produces: a `LinuxEventSink` implementing `EventSink` (portal backend) and a `UinputEventSink` implementing `EventSink` (uinput backend). The executor is unchanged. `pointer_position` on the portal backend returns the app's tracked pointer; on uinput it reads the virtual device's position.
- Produces: `InputError::EventCreation`/`PointerUnavailable` messages that name Linux and the portal/uinput backend, replacing the macOS-specific text.

- [ ] **Step 1: Write the failing tests**

In `crates/osd-input/src/linux/keymap.rs`, using the keycodes from `osd_input`'s keymap (`RETURN = 0x24`, `TAB = 0x30`, `COMMAND = 0x37`, `CONTROL = 0x3B`, `SHIFT = 0x38`, `a = 0x00`, `1 = 0x12`, space = `0x31`):

```rust
#[test]
fn every_named_key_in_the_command_language_maps() {
    // Codes from osd_input's keymap: 0x24 return, 0x30 tab, 0x31 space, 0x33 delete,
    // 0x35 escape, 0x73 home, 0x74 page_up, 0x75 forward_delete, 0x77 end, 0x79 page_down,
    // 0x7B left, 0x7C right, 0x7D down, 0x7E up.
    for code in [0x24u16, 0x30, 0x31, 0x33, 0x35, 0x73, 0x74, 0x75, 0x77, 0x79, 0x7B, 0x7C,
                 0x7D, 0x7E] {
        assert!(linux_keysym_for_keycode(code).is_some(), "keycode 0x{code:x} did not map");
    }
}

#[test]
fn printable_ascii_maps_through_the_keysym_table() {
    for (code, ch) in [(0x00u16, 'a'), (0x12, '1'), (0x31, ' '), (0x18, '='), (0x2B, ',')] {
        assert_eq!(char_for_keysym(linux_keysym_for_keycode(code).unwrap()), Some(ch));
    }
}

#[test]
fn modifiers_map_to_their_linux_modifiers() {
    assert_eq!(modifier_for_keycode(0x37), Some(Modifier::Super)); // cmd
    assert_eq!(modifier_for_keycode(0x3B), Some(Modifier::Control)); // ctrl
    assert_eq!(modifier_for_keycode(0x3A), Some(Modifier::Alt)); // opt
    assert_eq!(modifier_for_keycode(0x38), Some(Modifier::Shift));
}

#[test]
fn an_unmapped_character_reports_instead_of_guessing() {
    assert!(linux_keysym_for_keycode(0x66).is_none()); // not a US ANSI keycode
}
```

In `portal.rs`, add a pure test for the pointer tracker:

```rust
#[test]
fn the_tracker_follows_absolute_moves_and_relative_drags() {
    let mut t = PointerTracker::new(ScreenPoint { x: 10.0, y: 20.0 });
    t.absolutely_to(ScreenPoint { x: 100.0, y: 50.0 });
    assert_eq!(t.current(), ScreenPoint { x: 100.0, y: 50.0 });
    t.relatively(ScreenPoint { x: 5.0, y: -5.0 });
    assert_eq!(t.current(), ScreenPoint { x: 105.0, y: 45.0 });
}
```

And a test that the portal option negotiation requests the keyboard and pointer devices and the correct types.

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p osd-input mac_keycode_to_keysym`
Expected: FAIL with "cannot find function".

- [ ] **Step 3: Implement the keymap and the portal sink**

1. `keymap.rs`: a static table from the macOS virtual keycodes (the US ANSI table in `osd-input`'s keymap: `0x00` = a, `0x24` = return, `0x37` = command, and so on) to Linux keysyms, plus `char_for_keysym` for the reverse. Modifiers: `cmd` (0x37) -> Super, `ctrl` (0x3B) -> Control, `opt` (0x3A) -> Alt, `shift` (0x38) -> Shift, `fn` (0x3F) -> no Linux modifier (documented as unsupported; it reports an error to the model). Free text keeps working through the same keycode table, so the executor needs no changes.
2. `portal.rs`: implement `EventSink` over `org.freedesktop.portal.RemoteDesktop` via `ashpd` and `zbus`:
   - On first use, create a session, request the pointer and keyboard devices, and call `select_devices`/`start` with the restore token; persist the token under the state directory.
   - `mouse`: `pointer_move` (absolute with the screen coordinates) or `pointer_motion_relative` for drags; `pointer_button` for down/up with click counts handled by the executor; `pointer_axis` for scroll with the same sign convention (positive dy scrolls down).
   - `key`: map the keycode to a keysym and press/release it with the modifiers; `type_character` uses the keysym for the character with no modifier.
   - Keep the tracker from Task 1's test current; return `InputError::EventCreation` with a Linux/portal message when the session is not started or denied.
3. `uinput.rs`: create a virtual keyboard and pointer with `evdev`, write events to `/dev/uinput`, and expose the same `EventSink`. Add `scripts/setup-uinput.sh` that asks once for the udev rule and group membership; the plan records that the rule file content is the builder's choice (the builder check leaves it open) but the script must be idempotent.
4. `frontmost.rs`: implement `frontmost_app() -> Option<String>` using the KWin D-Bus interface that this Plasma 6 session exposes; verify the exact interface during implementation (the design leaves the exact call open) and return `None` when unavailable. Add a unit test for the parser of the response and for the `None` path.

- [ ] **Step 4: Run the tests and the manual check**

Run: `cargo test -p osd-input` (all pass, including the existing executor tests).
Manual: `target/debug/openskydrive run` with `move 200,200`, `click 200,200`, `scroll 300`, `text hello world`, `press cmd+shift+z` (or the Linux equivalent) moves the real pointer, clicks, scrolls, types into a Text Editor, and presses a shortcut. Then `target/debug/openskydrive run --input-backend uinput` with the udev rule does the same without a portal dialog. Run with the portal disabled to see the clear error.

- [ ] **Step 5: Commit**

```bash
git add -A && git commit -m "feat(input): add Linux portal and uinput event sinks"
```

### Task 5: App shell on Linux (M4)

**Files:**
- Modify: `crates/openskydrive/src/main.rs` (un-gate app modules on Linux; keep the macOS-only branches cfg-gated; `run`, `capture`, `inspect`, `doctor`, `logs`, `audio-check` compile on Linux; `cursor-demo` on Linux when the overlay exists)
- Modify: `crates/openskydrive/src/session_log.rs` (Linux: `$XDG_STATE_HOME/openskydrive`, same file format and pruning)
- Modify: `crates/openskydrive/src/key_store.rs` (Linux: Secret Service via `secret-service`, fallback to a 0600 file under `$XDG_CONFIG_HOME/openskydrive`; `OPENAI_API_KEY` still wins; the keychain service/account flags are ignored on Linux with a log line)
- Create: `crates/openskydrive/src/linux/{doctor,setup,status_item,open_app,instructions_hook}.rs`
- Modify: `crates/openskydrive/Cargo.toml` (Linux deps: `gtk4`, `gio`, `secret-service`, `ksni`, `zbus`, `open`, `tracing-subscriber`; keep macOS)
- Modify: `scripts/osd` (Linux branch: run the binary directly with the environment, stdin for `run`, signal forwarding)
- Create: `packaging/openskydrive.desktop`
- Modify: `SECURITY.md` and `README.md` (Linux section; the design says add the accepted guard gap)
- Test: `crates/openskydrive/src/session_log.rs` Linux tests (XDG path and pruning), `crates/openskydrive/src/key_store.rs` Linux tests (file fallback content and 0600), `crates/openskydrive/src/linux/open_app.rs` tests for `.desktop` parsing

**Interfaces:**
- Consumes: `osd_capture`, `osd_input`, `osd_overlay`, `osd_audio`, `osd_engine`, `osd_inspect` public APIs; the app's `runner`, `batch`, `gate` modules.
- Produces: `openskydrive doctor` that reports portal/audio/uinput/layer status; `openskydrive start` on Linux with the same `StartOptions`; a tray with Stop/Quit/Show Cursor; logs in the XDG state dir; the API key stored per the approved fallback; `open APP NAME` launching from `.desktop` files.

- [ ] **Step 1: Write the failing tests**

In `session_log.rs` (Linux-only test module): with `XDG_STATE_HOME` set to a temp dir, `directory()` equals `<xdg>/openskydrive`, and pruning keeps the newest 30 files. In `key_store.rs` (Linux): with the Secret Service unavailable, `store` writes a file with mode 0600 under the config dir and `load` reads it back; with a corrupt file, `load` returns `None` and logs. In `open_app.rs`: parse a minimal `.desktop` with `Exec=firefox %u` and `DBusActivatable=true` and return the expected launch argv or `None`.

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p openskydrive xdg_state_directory`
Expected: FAIL with "cannot find function".

- [ ] **Step 3: Implement the app shell**

1. Un-gate the app modules on Linux with `cfg(target_os = "linux")` siblings for `doctor`, `setup`, `status_item`, and add `open_app`. Keep `main.rs`'s macOS-only setup dialogs where they are and write Linux dialogs with GTK (key paste, permission/status text, restart-on-change). The app must run without a display for `doctor`-style queries only if they do not need GTK; `start` requires a display and exits with a clear message otherwise.
2. `status_item`: a `ksni` tray on its own thread with the same actions as the macOS menu item (Stop, Quit, Show Cursor, update title). The tray callbacks post to the conductor signal queue.
3. `setup::launch` on Linux: check the key, then start a session; if the key is missing, show a GTK dialog to paste it, store it per the fallback, and continue. Reuse the existing readiness logic.
4. `runner::run` on Linux: use the Linux executor sink and the overlay handle; keep the command line behavior (`--no-input`, `--linger`, `--snapshot`) identical.
5. `scripts/osd`: on Linux, exec the binary with `--working-dir "$PWD"` and forwarded env (no macOS `open`), pass stdin for `run`, and forward INT/TERM.
6. Docs: add a "Linux" section to `SECURITY.md` that states the accepted gap (no protected-window exclusion, no frontmost guard until M6) and the data that leaves the machine; add install/build notes to `README.md` pointing at the Linux package list and the `--input-backend` choice.

- [ ] **Step 4: Run the tests and the manual check**

Run: `cargo test -p openskydrive` (all pass) and `RUSTFLAGS="-D warnings" cargo check --workspace`.
Manual: `target/debug/openskydrive doctor` reports the portal, PipeWire, microphone, uinput (if chosen) and layer-shell status; `target/debug/openskydrive logs --list` shows the session file under `~/.local/state/openskydrive`; the tray icon appears with Stop/Quit/Show Cursor; `open` launches a `.desktop` app; `start --say "..."` runs a full session with the macOS-free path (voice comes in M5, so at this point `start` may refuse audio and say so).

- [ ] **Step 5: Commit**

```bash
git add -A && git commit -m "feat(app): add Linux doctor, tray, logs, key store and app launcher"
```

### Task 6: Platform-aware instructions (M4, small)

**Files:**
- Modify: `crates/osd-engine/src/instructions.rs`
- Test: `crates/osd-engine/src/instructions.rs` tests

**Interfaces:**
- Consumes: nothing new.
- Produces: a new `instructions::build_with_platform(width, height, locator: bool, platform: Platform)` where `Platform` is `Mac` or `Linux`, and the existing `instructions::build(width, height, locator)` stays a thin wrapper that calls it with `Mac`. The app passes `Platform::Linux` from `live/linux.rs`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn linux_instructions_use_ctrl_not_cmd() {
    let text = instructions::build_with_platform(1280, 800, false, Platform::Linux);
    assert!(text.contains("ctrl"));
    assert!(!text.contains("cmd+"));
}

#[test]
fn linux_instructions_name_krunner_and_the_desktop_folders() {
    let text = instructions::build_with_platform(1280, 800, false, Platform::Linux);
    assert!(text.contains("KRunner"));
    assert!(text.contains(".desktop"));
}

#[test]
fn mac_instructions_are_unchanged() {
    let text = instructions::build(1280, 800, false);
    assert!(text.contains("cmd"));
    assert!(text.contains("Spotlight"));
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p osd-engine linux_instructions_use_ctrl_not_cmd`
Expected: FAIL with "cannot find function".

- [ ] **Step 3: Implement**

Add the `Platform` parameter and a `build_with_platform`; branch the text: modifier names (`ctrl` vs `cmd`), hotkey vocabulary (KRunner/Overview/Show Desktop vs Spotlight/Mission Control), app lookup (`.desktop` vs Applications folders), and window commands (on Linux v1, do not advertise window commands). Keep every other instruction byte-identical for `Mac`, and keep `build` delegating so macOS behavior does not change.

- [ ] **Step 4: Run the tests and commit**

Run: `cargo test -p osd-engine` (all pass).
Commit: `feat(instructions): make the model's instructions platform-aware`.

### Task 7: Voice loop on Linux (M5, v1)

**Files:**
- Modify: `crates/openskydrive/src/live.rs` (extract the conductor/worker/batch logic into platform-neutral pieces if needed; keep the macOS `run` path intact)
- Create: `crates/openskydrive/src/live/linux.rs` (GTK main loop, tray, audio with mic mute while speaking, capture with the overlay hidden around each capture, executor with the chosen input backend, status item wiring)
- Modify: `crates/openskydrive/src/live/macos.rs` (only to move the existing macOS body behind the cfg alias; behavior unchanged)
- Modify: `crates/openskydrive/Cargo.toml` (Linux deps already added in Task 5)
- Test: none new I/O; rely on the manual checklist and the pure tests already written

**Interfaces:**
- Consumes: the app's `runner`, `batch`, `gate`, `session_log`, `key_store`, `status_item`, `doctor`, `setup`, `open_app`; `osd_engine::{EngineInput, EngineEvent, realtime, instructions}`; `osd_input::{Executor, ExecutorConfig, PersonKey, PictureGeometry}`; `osd_capture::ScreenCapturer`; `osd_overlay::{install, OverlayHandle, Mood}`.
- Produces: `live::run(options) -> anyhow::Result<()>` on Linux with the same observable behavior as macOS: talks, sees the screen, acts, draws, interrupts, logs, renews sessions, and honors `StartOptions`.

- [ ] **Step 1: Set up the split**

Move the macOS `live` body into `live/macos.rs` behind `#[cfg(target_os = "macos")]`, and write `live/linux.rs` with the Linux equivalents. Keep `live.rs`'s `run` dispatching on the target. The conductor, worker, turn handling, batch execution, logging, renewal, and update check must be shared code, not copied twice.

- [ ] **Step 2: Implement the Linux session loop**

1. GTK application on the main thread with the layer-shell overlay and tray; audio streams started with the mic muted while the assistant speaks (since Linux has no echo cancellation in v1): pass a callback that sends silence when the playback is active. This mirrors the existing wake-listener mute logic.
2. Capture on a worker, hidden from pictures: before each capture, call `overlay.set_visible_in_recordings(false)`, capture, then set it back; on Linux this is a no-op visually but keeps the call shape and the `--record` behavior honest.
3. Input: choose the sink by `--input-backend` (portal default, uinput when configured); pass the executor the same picture geometry as macOS.
4. Keep the engine, session renewal, update check, and logging exactly as macOS; reuse `instructions::build` with `Platform::Linux`.
5. `--no-audio`, `--exit-when-idle`, `--watch-seconds`, `--record` and the other flags keep their documented semantics; `--record` logs that Linux recordings include the overlay.

- [ ] **Step 3: Manual end-to-end checklist**

Run with a real OpenAI key on this Fedora machine: `scripts/osd start --say "Open Text Editor and type hello"`; verify the app opens Text Editor, types, speaks an answer, the overlay shows the wing and a drawing if any, the log contains the session, Escape twice stops, and the tray shows Stop/Quit. Then repeat with `--wake-word` if implemented (v1: not implemented, so skip), and with `--no-audio --say` to confirm the no-audio path. Confirm `cargo test --workspace` and `RUSTFLAGS="-D warnings" cargo check --workspace` still pass and the macOS CI job is green.

- [ ] **Step 4: Commit and update the changelog**

```bash
git add -A && git commit -m "feat(live): run the voice assistant on Linux"
```

Add a CHANGELOG line under `Unreleased`.

### Task 8: M6 parity extras (after v1)

**Files:** `crates/osd-input/src/linux/frontmost.rs` (KWin frontmost detection and the protected-app refusal), `crates/osd-inspect/src/linux.rs` (AT-SPI), `crates/osd-input/src/linux/uinput.rs` (full keymap and unicode), `crates/osd-audio/src/aec.rs` (WebRTC AEC), `crates/openskydrive/src/live/linux.rs` (wake word), `crates/openskydrive/src/linux/window.rs` (KWin window commands).

- [ ] **Step 1: Frontmost guard first**

Implement KWin frontmost detection, wire `InputError::ProtectedApp` when a protected app is frontmost, and add a unit test for the parser. Manual: with a password manager frontmost, `run` refuses typing/clicks and says why.

- [ ] **Step 2: inspect via AT-SPI**

Implement `osd-inspect` for Linux behind a feature or unconditionally, with a test for the pure text rendering (already exists) and a manual `inspect` on KDE with accessibility enabled.

- [ ] **Step 3: remaining parity**

uinput unicode/keymap completion, WebRTC AEC, Linux wake word (whisper.cpp/Vosk), KWin window commands, `.desktop` packaging.

- [ ] **Step 4: Commit per logical change, with CHANGELOG lines.**
