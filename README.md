# wakeup

A small Linux daemon that sends desktop notifications when long-running work
finishes, so you can switch away from the terminal without missing the result.

It watches three things:

- **Shell tasks** - `ffmpeg`, `make`, `rsync`, `tar`, `wget`, and `xz`
  processes discovered via `/proc`. A notification is sent when one exits,
  provided it ran for at least 60 seconds.
- **opencode sessions** - top-level [opencode](https://opencode.ai) sessions
  that have finished and are waiting for input while an interactive opencode
  instance is still running in the session's directory. An opencode instance
  counts as interactive only when it runs under a terminal, directly or through
  shell-launched wrappers, so sessions started by automation tools (such as
  `weiran`) are ignored while wrapper-launched sessions are still detected. A
  notification is sent immediately when the result arrives, unless the
  session's opencode window is focused. If the window was focused when the
  result arrived, no notification is sent for that turn. Notifications are also
  suppressed when a subagent completion wakes the top-level session. Clicking
  the notification switches to the session's window (Sway only, when the window
  can be identified).
- **Codex sessions** - top-level interactive Codex CLI sessions that have
  finished a turn or need user action and are waiting for input. Wakeup watches
  the Codex window title: Codex prefixes it with an animated Braille spinner
  while working and removes the spinner when it is waiting for input. It
  applies the same focused-window and Sway switching behavior as opencode.

Notifications are delivered through `notify-send`, with the application name
`wakeup`.

## Requirements

- Linux (uses `/proc`)
- `notify-send` from libnotify
- Rust 1.99 or newer (edition 2024)
- `opencode` on `PATH` for session monitoring (optional)
- `codex` with terminal-title activity indicators and progress animations
  enabled (the default) for Codex session monitoring (optional)
- `swaymsg` on `PATH` for Codex session monitoring and focused-window detection
  (Sway only; required for Codex monitoring)

## Build

```sh
cargo build --release
```

The binary is written to `target/release/wakeup`.

## Usage

```sh
./target/release/wakeup
```

The program takes no command-line arguments and enforces a single running
instance. In particular, do not configure a Codex `notify` hook to invoke
`wakeup`; Codex sessions are monitored directly. An unexpected argument is
rejected instead of silently starting another daemon.

The process checks opencode and Codex every 5 seconds and shell tasks every 30
seconds, and logs to stderr. It does not fork into the background, so run it
under your init system or a terminal multiplexer.

Codex notifications rely on the `activity` terminal-title item and progress
animations. Removing that item from `tui.terminal_title` or disabling
`tui.animations`/`tui.effects.progress` disables waiting-for-input detection.

## License

Apache 2.0
