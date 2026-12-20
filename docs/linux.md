# Linux setup

Use Rust 1.95 or newer. Build both binaries with:

```sh
cargo build --workspace --release --locked
```

A typical Debian/Ubuntu development setup needs these packages:

```sh
sudo apt install build-essential pkg-config libx11-dev libxkbcommon-dev libwayland-dev libgl1-mesa-dev iproute2 sudo pkexec gnome-keyring curl
```

Equivalent distribution packages are fine. X11 or Wayland, a usable OpenGL driver, and a desktop D-Bus session are required for the GUI. GNOME Keyring or a compatible unlocked Secret Service provider must be running. The headless CLI does not need a display. A CLI-initialized private file profile works without a credential-store service; using an existing desktop identity requires its unlocked Secret Service store. The desktop uses the system `curl` HTTPS client for background release checks.

## Application menu entry

From an extracted release archive, add OpenRad to your application menu with:

```sh
./install-desktop-entry.sh
```

It installs `org.openrad.desktop.desktop` and the icons under
`~/.local/share` for the current user only, pointing at this folder's
`openrad-desktop` by absolute path. Run it again after moving the folder.

## TAP permissions

Confirm that `/dev/net/tun` is available. If the kernel module is not loaded, the system administrator can load it with `sudo modprobe tun`.

```sh
./target/release/openrad-desktop
```

Connect normally and authorize the short-lived TAP helper in the system's
permission dialog. OpenRad first tries existing noninteractive sudo authorization
and, if the helper was not authorized, invokes `/usr/bin/pkexec` with the desktop
session's Polkit authentication agent. The desktop and shared VPN service keep
running as your normal user. OpenRad never reads or saves your administrator
password. The detached service has no controlling terminal, so a `sudo -v`
timestamp tied to the launching terminal cannot authorize it reliably.

Install Polkit/pkexec and ensure your desktop's authentication agent is running.
KDE and GNOME normally provide an agent; standalone window managers may need one
started with the session. Debian/Ubuntu provide `pkexec` and, where needed,
`polkit-gnome`. If authorization is cancelled or fails, use **Retry interface
setup** or `openrad retry-interface`. The dialog has a 120-second budget; after
authorization, setup has a separate 15-second budget. The service continues
processing status, peer traffic, and stop commands while awaiting permission;
Disconnect/Stop cancels pending authorization. An actual setup failure is reported
with its error chain and does not open a second permission dialog.

From a terminal (including SSH and text consoles without a Polkit agent),
`openrad start` and `openrad retry-interface` ask for sudo directly: the CLI runs
the short-lived helper with interactive `sudo`, which prompts on your terminal,
then passes the resulting TAP descriptor to the service over its private local
socket (`SCM_RIGHTS`). A service started this way does not open its own
permission dialog for that first setup. The service only accepts a descriptor
attached to `radminvpn0`. If you refuse or cancel the prompt, the service keeps
running and reports that the interface needs permission; run
`openrad retry-interface` in a terminal to try again. Set
`OPENRAD_NO_TERMINAL_SUDO=1` to keep the previous behavior (noninteractive sudo,
then Polkit) even in a terminal. Later reconnects that recreate the interface use
the service's normal sudo/Polkit path.

For an unattended service without a terminal or graphical authentication agent,
an administrator must arrange narrowly scoped helper authorization that works for
a detached service. Do not run the GUI/service as root or grant blanket
passwordless access to a user-writable executable. `sudo -v` alone is
insufficient with terminal-bound sudo timestamps. For a control-only session, use
`openrad start --no-tap`; that mode cannot forward application traffic.

The helper uses standard system paths `/usr/bin/sudo`, `/usr/bin/pkexec`, and
`/usr/bin/ip`; release checks use `/usr/bin/curl`. Distributions with different
layouts must adapt the platform adapters. Keep the matching-version CLI beside
the desktop; relative installation paths are resolved before elevation.

By default, the Linux interface is named `radminvpn0`. You can choose another name in **Settings > Connection > Linux VPN interface name** in the desktop app or in the CLI:

```sh
openrad interface-name                 # show the saved name
openrad interface-name openrad0        # save a custom name
openrad start                          # start with that name
openrad interface-name radminvpn0      # restore the default
ip address show dev openrad0
```

The name is shared by the desktop and CLI for the same profile, persisted in `service.json`, and must contain 1–15 ASCII characters. The first character must be a letter or digit; the rest may also include `-`, `_` and `.`. Invalid names are rejected before privilege elevation. If changed while connected, OpenRad reconnects and recreates the nonpersistent TAP under the new name. If the name is already occupied by another interface, setup fails without touching that interface; choose a different name. The interface uses MTU 1500 and the assigned `26.x.x.x` address. The desktop and persistent CLI service add a connected `/8` LAN and broadcast/multicast routes. Other applications using overlapping routes may affect traffic selection.

## Open-file limit

The desktop and CLI automatically raise their per-process soft open-file limit
to at least 8,192 at startup. A higher inherited limit is preserved, and the VPN
service inherits the desktop's limit. Sockets and peer wakeup descriptors count
towards this budget, so large peer rosters need more than the usual low shell
limit.

This adjustment needs no sudo and does not change system-wide settings or the
hard limit. If the hard limit is below 8,192, OpenRad uses the highest allowed
value and records a warning. Startup logs record the previous, effective, and
hard limits; failure to adjust the limit does not prevent startup. An already
running service must be restarted to use the new startup behavior.

## Troubleshooting

- **Credential store unavailable:** start and unlock Secret Service in the same user session, then restart OpenRad. Existing identities are not silently replaced.
- **TAP helper executable missing:** build the whole workspace and keep `openrad` next to `openrad-desktop`.
- **TAP helper failed:** verify `/dev/net/tun`, the `ip` command, and sudo authorization. Launch from a terminal to see helper errors.
- **Interface already exists:** identify the interface's owner. The desktop and CLI share one service per profile; a different active profile or another application may own it. The client deliberately leaves existing interfaces alone.
- **Connected but no peer traffic:** inspect each peer's path and counters, membership, application interface selection, and firewall rules. The service connection indicator does not prove a peer channel or a working direct path.

## Optional interface test

Ordinary workspace tests are headless and unprivileged. The following ignored test creates an ephemeral TAP interface, checks routes, and verifies cleanup. Run it only on a host where changing temporary network interfaces is appropriate and no OpenRad interface is active:

```sh
cargo build -p openrad-client --locked
sudo -v
cargo test -p openrad-client --test linux_interface --locked -- --ignored
```

It does not contact public peers. No GUI is required.

### Restricted launchers

When the service inherits Linux NoNewPrivs, neither sudo nor pkexec can
elevate the TAP helper. Retrying inside that service cannot open a dialog.
Disconnect, close the desktop and run `openrad stop` for the same profile
if the service is still running. Reopen OpenRad from your desktop application
menu and connect again. Keep the app unprivileged. Do not change permissions
on pkexec or disable system security policies. On a managed workstation,
ask the administrator about an approved TAP setup.
