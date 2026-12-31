# OpenRad

[English](README.md) · [简体中文](README.zh-CN.md)

OpenRad is an open-source Rust reimplementation of Radmin VPN. It provides a
virtual Ethernet interface, a native desktop client, a headless CLI, and
compatible clients plus a self-hosted coordination server in one monorepo.

OpenRad is an unofficial community project, not affiliated with Radmin or
Famatech. Linux is stable, Windows x64 is experimental (tested on Windows 10),
and macOS is not implemented.

**Current release: [2.5.0](docs/releases/2.5.0.md)** · [Changelog](CHANGELOG.md)

## Components

| Component | Path | Status |
| --- | --- | --- |
| Rust desktop and CLI | `src/`, `desktop/` | Stable, canonical |
| Android | [`clients/android/`](clients/android/README.md) | Stable |
| Python | [`clients/python/`](clients/python/README.md) | Beta |
| Self-hosted server (Go) | [`server/`](server/README.md) | Beta |
| Paper plugin (Minecraft) | [`clients/plugin/`](clients/plugin/README.md) | Beta, not in 2.5.0 packages |
| Fabric mod (Minecraft) | [`clients/mod/`](clients/mod/README.md) | Beta, not in 2.5.0 packages |

## Features

- Shared desktop and CLI VPN engine with one persistent per-user session.
- Network chat and private 1:1 chat in the desktop, CLI (`openrad chat`), and
  Python client.
- Public and password-protected private networks, favorites, saved join lists,
  and paced batch joins.
- Direct TCP, reliable UDP, and relay peer transports; relay-only mode.
- Peer RTT tests, outgoing broadcast inclusion/exclusion, and stealth blocking.
- Linux TAP and Windows TAP-Windows6 virtual Ethernet interfaces.
- English, Portuguese, Russian, and Vietnamese interfaces.
- OS-backed credential storage and a privacy-filtered diagnostic bundle.

See the [architecture guide](docs/architecture.md) for protocol and transport
details.

## Download

Get packages and SHA-256 checksums from the
[GitHub releases page](https://github.com/gringoestrangeiro/openrad/releases).
The current release is [2.5.0](docs/releases/2.5.0.md).

- **Linux:** extract `openrad-v2.5.0-linux-x86_64.tar.gz`, keeping `openrad`
  and `openrad-desktop` together, then follow the [Linux guide](docs/linux.md).
- **Windows:** run `OpenRad-Setup-2.5.0.exe` from the release package; see the
  [Windows guide](docs/windows.md) for installation, diagnostics and
  experimental-support limitations.
- **Android:** install `openrad-2.5.0-android.apk` (Android 8.0 or newer).
  2.5.0 uses a new signing certificate and requires a clean installation;
  back up data first. See the [release notes](docs/releases/2.5.0.md) and the
  [Android guide](clients/android/README.md).
- **Self-hosted server:** extract `openrad-server-v2.5.0-linux-x86_64.tar.gz`
  (or the experimental Windows ZIP) and run `openrad-server serve`; see the
  [server guide](server/README.md).

## Quick start

On Linux, run the desktop as your normal user:

```sh
./openrad-desktop
```

The TAP helper asks for authorization through Polkit (or `sudo` when using the
CLI from a terminal). Closing the desktop leaves the shared VPN service running;
use **Disconnect** or `./openrad stop` to stop it.

Headless CLI:

```sh
./openrad init --node-name my-device
./openrad start
./openrad status
./openrad ping PEER_RID
./openrad chat list
./openrad chat send --network "My network" hello
```

Use `--data-dir PATH` with either frontend for an isolated profile. See the
[CLI guide](docs/cli.md) and [desktop guide](docs/desktop.md) for networks,
private passwords, chat, broadcast targets and settings.

## Documentation

| Guide | Contents |
| --- | --- |
| [Linux setup](docs/linux.md) | Dependencies, permissions, TAP setup and troubleshooting |
| [Windows setup](docs/windows.md) | Installer, TAP driver and experimental limitations |
| [Desktop usage](docs/desktop.md) | Desktop operation, chat, profiles and diagnostics |
| [CLI usage](docs/cli.md) | Commands, service, profiles and network administration |
| [CLI em português](docs/cli-pt-BR.md) | Guia do CLI, serviço e chat |
| [Self-hosted server](server/README.md) | Running and administering the Go server |
| [Architecture](docs/architecture.md) | Components, protocol and transports |
| [Release 2.5.0](docs/releases/2.5.0.md) | Changes, packages, validation and limitations |

## Build from source

Requires Rust 1.95 or newer. On Debian or Ubuntu:

```sh
sudo apt install build-essential pkg-config libx11-dev libxkbcommon-dev \
  libwayland-dev libgl1-mesa-dev iproute2 sudo pkexec gnome-keyring curl
cargo build --workspace --release --locked
```

Formatting, tests and lint:

```sh
cargo fmt --all -- --check
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
```

The Go server builds with the toolchain named in `server/go.mod`; see the
[server guide](server/README.md). The privileged Linux TAP test is opt-in; see
[docs/linux.md](docs/linux.md#optional-interface-test).

## Security and data

Desktop credentials live in the OS credential store; the CLI keeps identity and
state in a private profile. Treat identity files as credentials and never commit
or share them. Diagnostics may include peer IDs, addresses and network names,
but not passwords, keys or packet contents. See [SECURITY.md](SECURITY.md) for
reporting and maintenance policy.

## Credits and license

Cryptography work is credited to asimplestray; see [CREDITS.md](CREDITS.md) for
all contributors. OpenRad is distributed under the [MIT License](LICENSE).
