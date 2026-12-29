# Headless CLI

[Guia em português](cli-pt-BR.md).

This guide describes the current source tree, including `broadcast-peer`.
Use the CLI and desktop binaries built from the same source. If a command is
missing from an installed binary's `--help`, use the newly built binaries and
restart an older running service once to load the new command protocol.

Build with `cargo build -p openrad-client --release --locked`. Run `openrad` as your normal user. The CLI now controls a persistent per-user service over a private Unix socket. Once started, the service keeps its server session, peer channels, and Linux TAP interface open when you close the terminal. It refreshes membership when the server reports a change and retries a lost server connection with bounded backoff. Peers that appear later are connected automatically; there is no 90-second run window.

On Windows 10/11 x64, run `OpenRad-Setup.exe --no-launch` to install the CLI and configure its dedicated TAP-Windows6 adapter without opening the desktop. Use the **OpenRad CLI** Start menu shortcut or an elevated PowerShell in `C:\Program Files\OpenRad`; see [Windows installation and testing](windows.md). The same commands control a detached per-user process over a local named pipe. The default profile is `%LOCALAPPDATA%\openrad`; the Windows process configures TAP directly, so its whole process requires elevation. Normal stopping removes session IP configuration while leaving the installed adapter. Windows support is experimental; successful Windows 10 operation has been reported by the tester. Other Windows versions and more networking configurations need validation.

## Syntax and global options

```text
openrad [OPTIONS] COMMAND [ARGUMENTS] [COMMAND_OPTIONS]
```

The examples below use `openrad` on `PATH`. In a Linux source checkout, use
`./target/release/openrad`; from an extracted archive, use `./openrad`. In
PowerShell, use `.\openrad.exe` from the binary's directory.

| Option | Purpose |
| --- | --- |
| `--data-dir PATH` | Select the profile shared by the CLI and desktop. Use it on every command for that profile. |
| `--language system\|en\|pt\|ru\|vi` | Select the display language for this invocation; default: `system`. |
| `--json` | Print a machine-readable reply. |
| `-h`, `--help` | Show general or command-specific help. |
| `-V`, `--version` | Show the binary version. |

```sh
openrad --help
openrad join --help
openrad broadcast-peer --help
openrad --version
```

## Command reference

Arguments in uppercase below are placeholders. Put names containing spaces in
quotes. Administration commands use a member RID, not an IP address.

| Command | Purpose |
| --- | --- |
| `init --node-name NAME` | Register and save a new identity once. |
| `init --identity FILE` | Import an existing identity without registering another device. |
| `start [--no-tap]` | Start or reuse the shared background service. |
| `status` | Show service, interface, peers, and traffic state. |
| `stop` | Stop the shared VPN session. |
| `networks` | List joined networks, IDs, and roles. |
| `peers` | List peers, their RIDs, VPN addresses, states, and transports. |
| `search [QUERY] [--cursor NUMBER]` | Search public networks or fetch a later page. |
| `join NETWORK [--password-file FILE]` | Join a public network or a private network using a password file. |
| `create NETWORK --password-file FILE` | Create a private network. |
| `leave NETWORK` | Leave a network by exact name or ID. |
| `delete NETWORK --yes` | Delete an administered network for all members. |
| `kick NETWORK MEMBER_RID` | Remove a member from an administered network. |
| `grant-admin NETWORK MEMBER_RID` | Grant administration to a member. |
| `revoke-admin NETWORK MEMBER_RID` | Revoke a member's administration. |
| `retry-peers` | Queue recovery attempts for failed peer connections. |
| `retry-interface` | Retry TAP setup after resolving interface/permission problems. |
| `ping PEER_RID` | Measure RTT through an authenticated peer channel. |
| `rename NAME` | Save the device name while preserving its identity. |
| `broadcast-peer [TARGET ...] [--exclude] [--all]` | Include selected outgoing broadcast recipients, exclude them, or restore all recipients. |
| `block VPN_IP [--incoming\|--outgoing]` | Stealth-block an address: drop its traffic while the peer stays connected. |
| `unblock VPN_IP` | Remove a stealth block. |
| `blocked` | List stealth-blocked addresses. |
| `force-relay true\|false` | Save or clear relay-only transport policy. |
| `server [show]` | Show the server this profile uses and whether it has a saved identity there. |
| `server set --host IPV4 [--port PORT] [--modulus FILE]` | Use a self-hosted, protocol-compatible server. |
| `server reset` | Go back to the official server and its saved identity. |
| `chat list` | List network chats and private chats. |
| `chat send TARGET TEXT...` | Send a message; `--rid` opens a private chat when needed. |
| `chat history TARGET [--count N] [--before ID\|--after ID]` | Fetch messages from the server. |
| `chat open RID` | Open or reopen a private chat with a peer. |
| `chat read TARGET [--message ID]` | Send a read receipt (default: the latest message). |
| `chat typing TARGET` | Send a typing notification. |
| `chat edit TARGET MESSAGE_ID TEXT...` | Edit one of your messages. |
| `chat delete TARGET MESSAGE_ID...` | Delete your messages. |
| `chat close TARGET` | Close a private chat. |
| `chat listen [--duration SECONDS]` | Print incoming chat events (JSON lines with `--json`). |

Aliases: `provision` for `init`, `public-networks` for `search`,
`create-network` for `create`, and `delete-network` for `delete`.

## Language

The CLI uses the same automatic language detection as the desktop and supports English, Portuguese, Russian, and Vietnamese. Select a language for a command with the global `--language` option, including for `--help`:

```sh
openrad --language pt status
openrad --language ru --help
openrad --language vi search
openrad --language en status
```

The default `system` follows `LC_ALL`, `LC_MESSAGES`, and `LANG`, with GNU `LANGUAGE` preference lists when the message locale is not C/POSIX. Unsupported locales fall back to English. Display language remains a frontend preference; the CLI selects its own language for each invocation. The desktop and CLI share the same VPN profile and session. Human-readable output and argument errors are translated, while command names, flags, user-provided names and paths, `--json` replies, and diagnostic records keep their stable values.

## First use

```sh
./target/release/openrad init --node-name my-device
./target/release/openrad start
./target/release/openrad status
```

`init` registers one identity and saves it under `$XDG_STATE_HOME/openrad/profile/identity.json`, or `~/.local/state/openrad/profile/identity.json` when `XDG_STATE_HOME` is unset. The profile directory is private (`0700`), and the identity file is private (`0600`). Keep a backup of the identity and do not share it. If you already have a CLI identity, import it without registering again:

```sh
./target/release/openrad init --identity profiles/main/identity.json
```

The shared registration flow retries transient connection and handshake failures before registration up to three times per server, with one- and two-second delays and a 90-second aggregate network budget. It never automatically resends a registration whose response was lost. Stages and full error chains are recorded in `cli-startup.log` in the OpenRad logs directory; `OPENRAD_LOG_DIR` overrides that directory. On Linux it is normally `~/.local/share/OpenRad/logs`. These diagnostics exclude reusable credentials and packet contents.

Use `--data-dir PATH` with **every command** for a separate profile. This includes the daemon process started by `start`. Both frontends use this same path. When no CLI profile has been initialized, an existing desktop profile with saved settings is reused to retain its credential-store identity. `init` refuses to overwrite an existing profile or a running session. A failed or interrupted registration can leave an incomplete profile; check whether an identity was issued before deciding to retry with a new profile.

Before registering a device, `init` must confirm that this profile has no saved
credential-store identity. Unlock/start the credential store if that check fails;
an unreadable store does not authorize registering another device. An explicit
`init --identity PATH` import still works without a credential store and does
not register a device. Password and identity files must be regular files;
password files are limited to 4 KiB and identity files to 64 KiB.
An incomplete private `profile/` directory or broken identity link is retained
for recovery and does not cause the desktop to register another identity.

`start` returns when the local service is ready to accept commands. Authentication can still be in progress; `status` shows `connecting`, `connected`, or `reconnecting` and the last connection error. The service continues reconnecting without a terminal, using the profile’s saved retry settings. Starting twice is safe, including while the desktop is open. Opening the desktop after `start` attaches to this same session; starting the CLI after the desktop connects reuses its session. Closing the desktop window leaves the service running. **Disconnect** in the desktop or `stop` affects both frontends. A service whose retry budget is exhausted can be restarted with `start`. `stop` closes the session and removes the nonpersistent TAP interface. `start --no-tap` keeps only the service and peer connections, useful when interface setup is unavailable.

The service runs as your user. Its short-lived TAP helper first tries `sudo -n`, then requests authorization through the desktop session's Polkit agent. Allow the system permission dialog. If interface setup fails or authorization is cancelled, run `openrad retry-interface`. A terminal-bound `sudo -v` timestamp does not reliably authorize the detached service. Headless systems without an authentication agent need administrator-managed helper authorization; see [Linux setup](linux.md#tap-permissions). Do not run the whole service as root.

## Networks and peers

```sh
./target/release/openrad networks
./target/release/openrad peers
./target/release/openrad ping PEER_RID
./target/release/openrad rename my-new-device-name
./target/release/openrad force-relay true
./target/release/openrad search minecraft
./target/release/openrad join 'Example Public Network'
```

`networks` shows the exact name, network ID, and your role. A role marked **pending approval** cannot forward traffic until an administrator approves it. `peers` shows live states such as online, connecting, connected, offline, and failed, including the chosen transport when connected. `search` supports `--cursor NUMBER` for later pages. Commands return after the server acknowledges their operation; a refusal exits nonzero. If an operation times out, check `status` and `networks` after reconnection before retrying, since the remote outcome may be unknown.

`ping` tests a connected peer’s authenticated tunnel path with a 3000 ms deadline. `rename` persists the node name while preserving identity, address, credentials, and memberships; an active session reconnects to advertise it. `force-relay true` persists relay-only transport policy and reconnects active channels; `force-relay false` restores normal direct transport selection. These changes are visible in the desktop.

The service keeps watching for presence and membership changes. One person can create a private network, then another can join it later by its exact name and password. Both devices must be online at the same time **to exchange traffic**, but neither needs to race a short CLI session just to manage membership. Server-side administrator approval, if required by that network, still applies.

## Outgoing broadcast recipient

```text
openrad broadcast-peer [TARGET ...] [--exclude]
openrad broadcast-peer --all
```

Select several peers to receive outgoing Ethernet broadcasts, or use
`--exclude` to send to every eligible peer except the selected ones. Each
invocation replaces the complete selection. The desktop shares this saved
preference under **Settings → Outgoing broadcasts**. Existing single-recipient
preferences are retained as a one-peer inclusion list.

```sh
openrad broadcast-peer                           # Query without changing the policy.
openrad broadcast-peer 123456 789012              # Send only to these RIDs.
openrad broadcast-peer --exclude 123456 789012    # Send to everyone except these RIDs.
openrad broadcast-peer --exclude 123456           # Exclude just one peer.
openrad broadcast-peer 26.1.2.3 'Synthetic friend' # Resolve two unique roster members.
openrad broadcast-peer --all                      # Restore normal distribution.
openrad broadcast-peer 0.0.0.0                    # The same restoration.
```

RIDs can be saved while disconnected; names and VPN IPv4 addresses require a
loaded peer roster. Names/IPs must uniquely identify another device. Numeric
names are interpreted as RIDs. Duplicate RIDs are deduplicated, and any invalid
or ambiguous target rejects the entire update without changing the saved policy.
There is a limit of 1024 targets, each 1–256 bytes. `0` is invalid;
`0.0.0.0` must be used alone and cannot be excluded. `--all` cannot be combined
with targets or `--exclude`. These commands do not start the service.

Changes apply without reconnecting, on the engine's next control-loop refresh.
Already queued frames retain the destinations selected when dispatched.
Unavailable, ineligible or unauthenticated peers receive no packets. In inclusion
mode there is no fallback to peers outside the list; excluded RIDs stay excluded
after reconnection. If no selected destination is usable, the frame is dropped.
All modes preserve normal queue bounds and backpressure.

The rule covers the Ethernet broadcast MAC `ff:ff:ff:ff:ff:ff`, valid IPv4
broadcasts (`26.255.255.255` and `255.255.255.255`) and generated gratuitous ARP.
Unicast, multicast and incoming broadcasts retain their existing routing. Frame
addresses and payloads are unchanged. Inclusion mode also sends directed ARP
requests with a broadcast MAC only to the inclusion list; exclusion mode keeps
normal ARP destination routing while omitting excluded RIDs. Either restriction
can prevent ARP resolution of other peers.

The client sends once through each selected eligible peer channel, using its
direct TCP/UDP or relay transport. Received broadcasts go to the local interface
and are not flooded to other peers. Recipients can span all networks shared by
this profile; a broadcast does not choose a named network.

## Stealth block

```text
openrad block VPN_IP [--incoming | --outgoing]
openrad unblock VPN_IP
openrad blocked
```

A stealth-blocked VPN address behaves as if it did not exist: packets from it
are ignored (`--incoming`), nothing is sent to it, including ARP and broadcasts
(`--outgoing`), or both (the default). The peer channel itself stays
authenticated and connected: keepalives continue, `openrad ping` still measures
RTT, and unblocking restores traffic at once without reconnecting.

```sh
openrad block 26.1.2.3              # Ignore it and send it nothing.
openrad block 26.1.2.3 --incoming   # Only ignore packets from it.
openrad block 26.1.2.3 --outgoing   # Only stop sending to it.
openrad blocked                     # List addresses and directions.
openrad unblock 26.1.2.3
```

Running `block` again on a blocked address changes its direction. Blocks are
saved in the profile and apply to whichever device holds the address, now or
later. They take effect live in a running service and work with the service
stopped. The desktop shares the list under **Settings → Stealth block**. Up to
1024 addresses; unspecified, broadcast, multicast and loopback addresses are
rejected. Blocked traffic is not counted as dropped. The data path pays nothing
for an outgoing block, which is compiled into the forwarding table. An incoming
block costs one flag check per received record, and the blocked frames are never
parsed or queued. Every record is still decrypted to keep the cipher chain.

## Private networks

Passwords are read from UTF-8 files, never command arguments. One trailing LF or CRLF is removed. The password must contain 6–256 characters. For example, in Bash:

```sh
umask 077
read -r -s -p 'Network password: ' network_password
printf '\n'
printf '%s\n' "$network_password" > network-password.txt
unset network_password

./target/release/openrad create 'Friends LAN' --password-file network-password.txt
```

The other device can later run:

```sh
./target/release/openrad join 'Friends LAN' --password-file network-password.txt
```

Share the password file securely and remove extra copies when they are no longer needed. Network names and passwords are used exactly as entered. The file is read by the CLI and sent only through its owner-only local socket to the service; the service does not save network passwords.

## Administration and lifecycle

```sh
./target/release/openrad grant-admin 'Friends LAN' MEMBER_RID
./target/release/openrad revoke-admin 'Friends LAN' MEMBER_RID
./target/release/openrad kick 'Friends LAN' MEMBER_RID
./target/release/openrad leave 'Friends LAN'
./target/release/openrad delete 'Friends LAN' --yes
./target/release/openrad retry-peers
./target/release/openrad stop
```

Names must match exactly; use the ID from `networks` when a name is ambiguous. The server enforces administrator permissions. Kicking a member does not permanently ban them if they still know the password. Deletion removes the network for everyone and requires `--yes`.

Use `--json` for scripts, for example `openrad --json status`. This includes a full connection snapshot. The local control endpoint, lock, and bounded rotating connection diagnostics belong to the private data directory. On Linux, startup errors are also written to `service.log` in that directory. On Windows, the detached daemon instead writes its startup diagnostics to `cli-daemon-startup.log` in the OpenRad log directory, without inheriting the CLI's output pipes. Connection diagnostics live under `diagnostics/`. These files can contain peer IDs, addresses, and network names, but should never contain passwords, session keys, or packet payloads.

`init --host IPV4_ADDRESS --modulus FILE` remains available for controlled deployments with a different registration endpoint and raw public RSA modulus. An imported identity can also use `--modulus FILE`. The modulus is saved with the profile so later `start` commands use the same key.

## Chat

Radmin VPN network chats (one per joined public or private network) and private
1:1 chats travel through the authenticated session with the coordination
server, not through peer channels, so they work without a TAP interface
(`start --no-tap`) and with peers that are offline from the VPN. `TARGET` is
exactly one of `--network NAME|ID` (a joined network), `--rid RID` (a private
chat with that peer) or `--chat ID` (from `chat list`).

```sh
./target/release/openrad chat list
./target/release/openrad chat send --network 'Friends LAN' hello everyone
./target/release/openrad chat history --network 'Friends LAN' --count 20
./target/release/openrad chat send --rid 123456789 hi
./target/release/openrad chat edit --rid 123456789 MESSAGE_ID 'hi again'
./target/release/openrad chat delete --rid 123456789 MESSAGE_ID
./target/release/openrad chat listen
```

History lines end with `#MESSAGE_ID` for `edit`, `delete` and `read`. Network
chats need no separate join; private chats are opened by the first `send` (or
`open`) and reopened by the next message after `close`. The server refuses a
second message within about two seconds, so the service paces sends and edits
2 s apart and retries a flood refusal automatically; deleting another member's
message is refused (`server error 20`). Incoming private messages are marked
delivered automatically; `read` (and the desktop, while a chat is open) sends
the read receipt. Message text is shown by `history`/`listen` and the desktop
but never written to diagnostics. `listen` long-polls the service's bounded
event log (256 events); an interrupted listener reports skipped events instead
of replaying them. The wire format is documented in
[`clients/python/docs/CHAT.md`](../clients/python/docs/CHAT.md).

## Custom server

A self-hosted server that speaks the OpenRad protocol can replace the official one. It needs the server's IPv4 address, its control port and its raw public RSA modulus file (for example the `modulus.bin` that this repository's [`openrad-server`](../server/README.md) writes next to its database):

```sh
./target/release/openrad stop
./target/release/openrad server set --host 192.0.2.10 --port 18301 --modulus modulus.bin
./target/release/openrad init --node-name my-device   # first time on this server only
./target/release/openrad start
./target/release/openrad server reset                 # back to the official server
```

The port (default 17301) applies to registration, the attached session and peer-coordinator sessions. The modulus must be 87–1024 bytes wide and is validated before anything is saved. The service must be stopped before changing servers.

Identities are only valid on the server that issued them, so each server keeps its own identity in the profile: the official server uses the usual `profile/` (or credential-store entry), and a custom server uses `servers/IPV4-PORT/` with the same storage rules. Switching only changes the selection saved in `server.json`; it never deletes or re-registers an identity, and switching back restores the previous one. `--modulus` can be omitted when returning to a server this profile used before. While a custom server is selected, `init` registers there and refuses `--host` or `--modulus`. The desktop shares the same selection and identity slots.

## JSON and exit status

Service replies have `ok`, `message`, and `data` fields. For example, querying a
saved synthetic recipient with `openrad --json broadcast-peer` returns:

```json
{"ok":true,"message":"Outgoing broadcasts: RID 123456","data":{"broadcast_peer":123456,"broadcast_peers":{"mode":"include","peers":[123456]}}}
```

`data.broadcast_peers` reports `{"mode":"all"}`, or `{"mode":"include","peers":[...]}` / `{"mode":"exclude","peers":[...]}`. The compatibility field `data.broadcast_peer` contains a RID only for a single-peer inclusion list; otherwise it is `null`. JSON keys
and messages retain their stable values regardless of `--language`. A
successful invocation exits with `0`; a failure exits nonzero. Errors before a
reply can be produced are written to stderr and may produce no JSON on stdout,
so scripts must check the process exit status too.

## Troubleshooting

| Symptom | Check or action |
| --- | --- |
| Service is stopped | Run `start`, then inspect `status`. |
| Interface is unavailable | Resolve the Linux helper authorization or Windows TAP/elevation requirement, then run `retry-interface`. |
| Broadcast target name/IP cannot be selected | Wait for the roster to load, inspect `peers`, or select a RID. |
| Broadcast target is ambiguous | Use its RID instead of a repeated name/IP. |
| Broadcasts no longer reach other peers | Inspect `broadcast-peer`; use `broadcast-peer --all` to restore distribution. |
| Configured recipient does not receive broadcasts | Confirm it is connected, authorized, and permitted by the traffic policy; frames are not held for later delivery. |
| Other peers' ARP resolution fails in restricted mode | Restore all recipients or account for directing ARP broadcasts to the selected peer. |
| New CLI command is rejected by the running service | Stop the older service and start the CLI/desktop binaries from the same new build. |
| `Network chat unavailable` | Join the network first, or use the ID from `chat list`. |
| `Sending too fast` | The server flood limit refused five paced attempts; wait a few seconds. |
