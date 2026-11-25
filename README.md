# myssh

A lightweight graphical SSH client with built-in file transfer and **native Google Cloud IAP tunnels**.
It ships as one self-contained Windows executable (about 11 MB) and needs no installer, gcloud CLI or Python.

Written in Rust with [egui](https://github.com/emilk/egui), [russh](https://github.com/Eugeny/russh) and
[alacritty_terminal](https://github.com/alacritty/alacritty). It uses no GTK or Qt.

## Features

- **Tabs.** Many sessions at once, each connecting, reconnecting and closing independently. Duplicate a tab
  (Ctrl+Shift+T) to open another shell on the same connection without logging in again.
- **Terminal.** xterm-256color, mouse reporting (works in htop, vim and mc), find in scrollback, colour schemes,
  light/dark theme, font zoom, AltGr input, copy on select and bracketed paste.
- **Authentication.** Key files (OpenSSH/PEM, with passphrase), SSH agent (Windows OpenSSH agent or Pageant),
  password, and keyboard-interactive (OTP/MFA). Passwords and passphrases can be saved; on Windows they are
  encrypted with DPAPI for your user account.
- **Google Cloud IAP.** Connects to VMs through Identity-Aware Proxy TCP forwarding by speaking the relay
  protocol directly. It reuses your existing `gcloud auth login` credentials but never runs gcloud.
  Includes a VM picker that lists projects and instances.
- **Files pane** (Ctrl+Shift+E). Browse, upload, download, rename, delete, mkdir and chmod over SFTP, with an
  automatic SCP fallback for servers without SFTP. Has a transfer queue with progress and drag & drop from Explorer.
- **Port forwarding.** Local (`-L`), remote (`-R`) and dynamic SOCKS4/5 (`-D`) forwards per profile.
  **Tunnel-only profiles** open a local listening port through IAP, replacing `gcloud compute start-iap-tunnel`.
- **tmux / screen tabs.** Set a profile's multiplexer and each tab becomes one tmux or screen session on the
  server: attached if it exists, created if not. After a network drop the tab reconnects and reattaches, so
  long-running work is not lost. Right-click a tab to list, open, create or kill sessions on that host.
- **Auto-reconnect** with back-off, a host-key check against myssh's own `known_hosts`, and session folders.
- Tab icons show what each tab is: 🖧 SSH, ☁ IAP, ⬌ tunnel, ⊞ tmux, 🗐 screen, 🔗 shared connection.

## Install

Download `myssh-<version>-windows-x64.exe` from [Releases](https://github.com/masaykh/myssh/releases) and run it.
The binary is not code-signed, so Windows SmartScreen may ask you to confirm.

Settings, profiles, `known_hosts` and saved secrets live in `%APPDATA%\myssh`.

## Usage

```
myssh                       open the window
myssh <profile> [...]       open the window and connect the named profiles
myssh iap ...               command-line IAP tools (see below)
```

### IAP from the command line

```
myssh iap --instance VM [--project P] [--zone Z] [--port 22] [--account A] [--listen ADDR]
myssh iap --list-projects | --list-instances [--project P]
myssh iap --accounts
myssh iap --print-token [--account A]
myssh iap --register-key --instance VM [--project P] [--zone Z] [--key PATH] [--user NAME] [--dry-run]
```

Without `--listen`, the tunnel is piped to stdin/stdout, so it can serve as an OpenSSH `ProxyCommand`:

```
ssh -o ProxyCommand="myssh iap --instance %h --project my-project --zone europe-west1-b --port %p" user@my-vm
```

With `--listen 127.0.0.1:2222` it accepts local connections and opens one IAP stream for each.
`--register-key` adds your public key through OS Login, or through project/instance `ssh-keys` metadata,
the way `gcloud compute ssh` does.

Project, zone and account default to your active gcloud configuration.

### Keyboard shortcuts

| Keys | Action |
|---|---|
| Ctrl+Shift+T | Duplicate tab (a new tmux/screen session for multiplexer tabs) |
| Ctrl+Shift+W | Close tab |
| Ctrl+Tab, Ctrl+1…9 | Switch tabs |
| Ctrl+Shift+F | Find in scrollback |
| Ctrl+Shift+E | Files pane |
| Ctrl+Shift+B | Show/hide the session list |
| Ctrl+C (with a selection) / Ctrl+V, right-click | Copy / paste (Ctrl+C without a selection sends interrupt) |
| Shift+PageUp / PageDown, wheel | Scroll back |
| Ctrl+= / Ctrl+- / Ctrl+0, Ctrl+wheel | Font size |
| Enter on a closed tab | Reconnect |
| Esc on a closed tab | Cancel pending auto-reconnect |

## Building

Requires Rust (stable). The release profile uses LTO and strips symbols.

```
cargo build --release
```

The output is `target/release/myssh.exe`.

**Windows GNU toolchain.** The repository is set up for `x86_64-pc-windows-gnu` with
[MSYS2](https://www.msys2.org/) UCRT64 installed at `C:\tools\msys64`. You need its `gcc` (used for ring's C
code, through `tools/gcc.cmd`), `ar` and `dlltool`. If MSYS2 is installed elsewhere, adjust
`.cargo/config.toml` and `tools/gcc.cmd`. With the MSVC toolchain these settings are not needed.

**Linux / macOS.** The code is written to be portable: TLS uses rustls instead of Schannel, but saving passwords and
passphrases is Windows-only for now. `sh tools/cross-check.sh` type-checks both targets. They have not been built or run on
those systems yet.

Tests:

```
cargo test --workspace
cargo run -p session --example smoke -- <project> <zone> <instance> <key> [user]   # live end-to-end test against a VM
```

## Project layout

| Crate | Contents |
|---|---|
| `crates/iap` | IAP relay WebSocket transport, gcloud credential loader, Compute API helpers, `myssh iap` CLI |
| `crates/session` | SSH connection, authentication, shells, SFTP/SCP, port forwards, tmux/screen helpers |
| `crates/app` | The `myssh` binary: egui window, terminal widget, files pane, profiles, vault |

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
