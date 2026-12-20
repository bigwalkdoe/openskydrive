# OpenEye for Linux

This tarball is a standalone OpenEye build for Linux (x86_64). It contains:

- `openeye` — the app binary
- `oe` — a launcher that runs the binary as its own app (`./oe doctor`, `./oe start`)
- `openeye.desktop` / `openeye.png` — desktop entry and icon
- `setup-uinput.sh` — optional helper for the opt-in `/dev/uinput` input backend
- `linux-deps.sh` — prints the system packages needed to build from source

## Run it

Extract the tarball and run the binary, or use the launcher:

```bash
tar -xzf openeye-linux-x86_64.tar.gz
cd openeye-linux-x86_64   # or whatever folder you extracted into
./oe doctor               # check permissions and backends
./oe start                # start a voice session
```

No installation is required. To use the desktop entry, copy `openeye.desktop` into
`~/.local/share/applications/` and `openeye.png` into `~/.local/share/icons/hicolor/512x512/apps/`,
then put the `openeye` binary on your `PATH`.

## API key

OpenEye talks to OpenAI's Realtime API with your own key. Paste it into
`$XDG_CONFIG_HOME/openeye/openai-api-key` (or `~/.config/openeye/openai-api-key`) with mode
`0600`, or export `OPENAI_API_KEY`. The Secret Service keyring is supported on desktop sessions.

## Input backend

By default OpenEye uses the RemoteDesktop portal on Wayland. The `/dev/uinput` backend is
opt-in: run `./setup-uinput.sh` once to grant access, then select uinput in the app's settings.
