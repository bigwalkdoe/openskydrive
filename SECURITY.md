# Security

OpenSkyDrive lets a language model see your screen and use your mouse and keyboard. Read
this before running it on a machine that matters.

## What leaves your Mac

While a session runs, the app sends to the model provider (OpenAI today):

- your microphone audio,
- pictures of your main display: after each batch of actions, when you start speaking, and
  whenever the screen changes by itself (checked every 3 seconds; `--watch-seconds 0` turns
  that off),
- the text outline of the frontmost app when the model asks for it,
- one more picture of your display each time the model aims at something it describes
  (`click on`, `move on`, `drag on`) or uses `find`, which is most clicks, sent to a second model
  at the same provider (`--locator-model`; an empty name turns this off).

Once at each start the app also asks GitHub whether a newer version exists. That request
carries no key, no picture and nothing about you or the session; like any request, it shows
GitHub your network address. `--no-update-check` turns it off.

Nothing is sent anywhere else. The app keeps a log of each session on your Mac, in
`~/Library/Logs/OpenSkyDrive` (the newest 30); on Linux it is under
`$XDG_STATE_HOME/openskydrive` (or `~/.local/state/openskydrive`). It holds what was said and
which commands ran. Text the model typed is recorded only as a length, but what you say is
recorded as the service transcribed it, so anything you dictate is in the log. `--no-log`
turns the log off. Pictures and audio are not stored.

## What the model can do

Anything you can do with a mouse and keyboard. The guards that exist:

- Commands are refused while a password manager, Keychain Access or a system password prompt
  is frontmost, and those apps' windows are left out of every picture.
- Speaking, pressing Escape twice, pressing any key or moving the mouse stops the running
  batch and releases every held key and button.
- The model has no shell, file or network tool of its own. The one command that starts a
  program, `open`, only accepts the plain name of an app in the system's or your own
  Applications folders. That still includes Terminal.
- Every result tells the model which app is frontmost, and it is instructed not to type
  until the app it means is in front.

These guards reduce accidents. They are **not a sandbox**. The model can still reach your
files, a terminal and the network through the apps on your screen. Text on your screen (a web
page, an email, a document) can instruct the model, and it may follow it. Do not leave a
session running unattended, and do not run one while sensitive material is visible.

## Known limits

- A click can land on a protected app's window that is visible behind another app.
- The model can type into the wrong app if the frontmost app changes between its looking
  and its typing.
- A key pasted into the app is stored by the app itself, so the keychain asks you before
  another program reads it. A key you add with the `security` tool can be read with that tool
  by any process running as you.
- Releases are not notarized yet and carry an ad hoc signature. The install script checks the
  download against the checksum published beside it, which guards against a damaged
  download, not against a compromised release. macOS asks for the permissions and for
  keychain access again after each update, because the signature changes.
- On Linux (Wayland), the protected-app guard cannot yet be enforced: a PipeWire screencast
  stream cannot exclude windows, so a password manager or system password prompt that is
  visible may appear in pictures. The app warns about this at session start (check the log
  for the Wayland warning), hides its overlay around each capture, and refuses `open`,
  `window`, `inspect` and typing outright, checking key rows between presses, since the
  frontmost app cannot be verified. This limits but does not eliminate the risk: close
  sensitive apps before starting a session. This gap is accepted for v1.
- On Linux, physical-key and pointer takeover are watched by reading the keyboard and
  pointer devices under `/dev/input` without grabbing them, which needs membership of
  the `input` group (or root). Without that access the monitor cannot start (the session
  log says so), so neither keyboard nor pointer takeover is caught. Pointer movement is
  watched the same way as key presses: the portal does not report the real pointer
  position, so takeover is detected from the physical devices rather than from where the
  app last sent the pointer. Devices are only watched when they look like real hardware
  (a physical path), so the assistant's own injected input is never mistaken for the
  person; keyboards and pointers plugged in mid-session are picked up by a periodic
  rescan. Run sessions in a controlled environment and stop the session if you need to
  take over.

## Reporting a vulnerability

Please do not open a public issue for a security problem. Use GitHub's private vulnerability
reporting on this repository ("Security" tab, "Report a vulnerability"). Include steps to
reproduce and the macOS or Linux version. You should get a reply within a week.
