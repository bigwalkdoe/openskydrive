# OpenEye for Linux

This tarball is a standalone OpenEye build for Linux (x86_64). It contains:

- `openeye` — the app binary
- `oe` — a launcher that runs the binary (on Linux it runs the binary directly)
- `openeye.desktop` / `openeye.png` — desktop entry and icon
- `AppIcon.icns` — the macOS app icon (for reference)
- `README.md` — this file
- `setup-uinput.sh` — optional helper for the opt-in `/dev/uinput` input backend
- `linux-deps.sh` — prints the system packages needed to build from source

## Run it

Extract the tarball into an empty directory and run from there (the tarball is flat; its files land in the current directory):

```bash
tar -xzf openeye-linux-x86_64.tar.gz
./oe doctor   # permission/backend status
./oe start    # start a voice session
```

The binary can also be run directly: `./openeye doctor`, `./openeye start`.

No installation is required. To use the desktop entry, copy `openeye.desktop` into
`~/.local/share/applications/` and `openeye.png` into `~/.local/share/icons/hicolor/512x512/apps/`,
and put the `openeye` binary on your `PATH`.

## API key

OpenEye talks to OpenAI's Realtime API with your own key. Paste it into
`$XDG_CONFIG_HOME/openeye/openai-api-key` (or `~/.config/openeye/openai-api-key`) with mode
`0600`, or export `OPENAI_API_KEY`. The Secret Service keyring is supported on desktop sessions.

## Input backend

By default OpenEye uses the RemoteDesktop portal for input on Linux; the `/dev/uinput` backend is
opt-in: run `./setup-uinput.sh` once (it needs sudo) and log out and back in.
