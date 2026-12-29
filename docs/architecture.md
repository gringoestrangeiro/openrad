# Architecture

OpenRad is a Cargo workspace with a reusable library (`openrad`), a CLI (`openrad`), and a desktop executable (`openrad-desktop`). The engine has no GUI dependency.

| Module | Responsibility |
| --- | --- |
| `config` | Shared public bootstrap endpoint and RSA modulus |
| `crypto` | Registration/session cryptography and mutual peer authentication |
| `protocol` | Bounded message parsing, memberships, and candidate validation |
| `network` | Shared public/private join authentication and correlated network administration commands |
| `chat` | Network and private chat on the control session: bounded builders/parsers, chat state, paced send queue and event publication |
| `session` | Framed service connection and session lifecycle |
| `peer` | Outgoing transport selection, authentication, and relay fallback |
| `incoming` | Bounded incoming offers, candidate setup, and acceptor authentication |
| `udp` | UDP endpoint discovery, rendezvous, and reliable datagrams |
| `tunnel` | Ethernet envelopes, address checks, and forwarding rules |
| `tap` / `platform` | Linux TAP descriptor lifecycle and Windows TAP-Windows6 overlapped I/O, IP configuration and cleanup |
| `runtime` | Long-lived engine shared by the desktop and CLI service, with live snapshots |
| `wake` | Private, coalesced queue/cancellation notifications for socket and TAP waits |
| `client` | Bounded diagnostic sessions retained in the library |
| `output` | Private JSON reports and explicit identity persistence |
| `daemon` | Shared per-user service, profile/identity/preferences, Unix-socket/Windows named-pipe commands, startup locks, and reconnection supervisor |
| `releases` / `platform/release_http` | Optional bounded HTTPS release checks and semantic version comparison |
| `platform/resource_limits` | Unprivileged Unix descriptor-budget setup inherited by the service |

## Peer transport lifecycle

The authenticated service connection supplies membership, peer identities, connection credentials, and direct candidates. Candidates are validated and correlated with the intended peer/connection before use. Incoming offers are restricted to eligible joined-network members, with pending-offer and worker limits.

Direct TCP and UDP candidates start as they arrive, within time budgets. Four outgoing TCP lanes diversify the first wave across IPv4/IPv6 and public/LAN candidates. Incoming TCP validates up to four rendezvous preambles concurrently within an eight-socket admission limit, then serializes TCP peer/service authentication. UDP endpoint discovery runs independently, queries two service-provided hosts concurrently with bounded resends, and compares their observations: agreement, a lone answer at the deadline, or disagreement (endpoint-dependent NAT) are reported separately, and the first host's observation is advertised in each case. UDP punches go to authenticated candidates; a punch carrying the correlated nonce from another port on an authenticated candidate's IP address (at most eight learned ports) is also admitted, because an endpoint-dependent NAT gives the peer a port it could not advertise. There is no arbitrary host scanning or predicted-port search. A service-issued relay ticket starts bounded TCP/ticket preparation immediately, but relay peer authentication waits for the existing four-second direct-path head start (extended to at most eight seconds for late direct attempts), or outgoing direct-path exhaustion. While a running direct attempt has already heard from the peer (a valid punch, or a matching TCP rendezvous), relay authentication waits up to 16 seconds after the ticket instead. The service does not push a relay ticket to the accepting side, so an incoming setup that has not won directly after two seconds requests one itself on the shared session (after 300 ms when relay is the only allowed path); a refusal or disconnect within five seconds of such a request disables these requests for the rest of the process. An incoming offer that receives no candidate, ticket or TCP connection for 15 seconds is abandoned so the peer can be retried. Preparation alone does not establish a tunnel. The first admitted path to complete peer authentication and the Ethernet service handshake wins; losing workers, including unused relay preparation, are cancelled and joined. See [performance](performance.md) for limits and timing.

Both incoming and outgoing channels perform mutual authentication and the tunnel service handshake. A socket that merely connects does not become an authenticated peer channel. Transport reports separate path, authentication, service-handshake completion, and transferred traffic. Simultaneous incoming/outgoing attempts are resolved deterministically while retaining a working channel.

A path reported as Direct TCP or Direct UDP identifies the selected peer socket. Measuring useful direct connectivity also requires observing traffic on that channel; a login indicator or empty socket is insufficient. Local tests cannot predict direct success rates across live NATs and firewalls.

## Traffic processing and local notifications

The engine dispatches TAP frames and address announcements to one FIFO forwarding worker through a nonblocking, 64-entry mailbox. That worker validates outbound Ethernet frames and selects recipients from immutable queue endpoints. Hash indexes select unicast/directed ARP by virtual IP; compiled broadcast indexes contain only selected recipients, and group traffic and duplicate IP bindings retain RID order. Endpoint tables are rebuilt on membership/channel changes, include only authenticated eligible traffic recipients, and share cancellation flags with peer workers. Packet fan-out needs no engine-state lock or per-target worker lookup. A full dispatcher or peer queue drops work without blocking orchestration.

The attachment worker parses incoming peer setup records; their owned byte buffers move through the engine and setup mailboxes. Incoming offer admission, rejection, and completion use CID/RID hash indexes, with the existing bounded expiration sweeps. Each peer worker owns its transport and CBC state, reuses an envelope/encryption buffer, and decrypts received records in their owned transport buffer. All incoming Ethernet envelopes are validated before any frame is released. Source/destination checks run on that peer worker before publication; the engine rechecks current membership, policy, cancellation, and channel generation before TAP I/O. Queued frames retain the original record buffer; multiple frames share its immutable allocation. Traffic counters are published once per send batch, including successful sends before an error.

The shared outgoing broadcast policy supports all peers, a RID inclusion list,
or a RID exclusion list. It covers the Ethernet broadcast MAC and generated
ARP announcements. The engine checks one atomic policy revision per control-loop
iteration and rebuilds immutable endpoint tables only on policy, membership or
channel changes. Broadcast fan-out traverses only preselected destination indexes;
it does not acquire a policy lock, scan excluded peers, or look up RIDs per packet.
Exclusion mode also compiles an IP index so directed ARP keeps its normal routing.
Inclusion mode preserves the previous single-recipient ARP override for all
selected peers. Queued work owns its original table and keeps FIFO ordering;
receive admission is independent of broadcast selection. Stale frontend settings
cannot overwrite a selection made through its dedicated command.

Reliable UDP caches the oldest unacknowledged data sequence and next retry deadline. A due retry pass captures the clock once. In-order payloads bypass the reorder map, while fragmented messages use one bounded payload allocation and fixed-size receipt tracking. Sequence wraparound, acknowledgement admission, fragment coverage checks, command ordering, and the existing retransmission limits remain enforced.

TCP and relay channels read up to 8 KiB per system call and hand out one length-prefixed record at a time; the framing bytes are unchanged. Readiness checks include already-read bytes, so a record buffered with its predecessor is never stranded behind an idle socket. A kernel send buffer that is full on a nonblocking UDP socket is treated as congestion: the reliable layer keeps the command pending and retransmits it after 10 ms without counting a failed attempt, and lost ACKs or punch replies are simply resent by the peer. Other socket errors still end the channel.

A panic in the engine loop, control worker, peer worker or transport setup task is converted into an ordinary error. The engine's cleanup still stops and joins its workers, a peer worker still reports `Closed` so the retry queue schedules it, and the service supervisor reconnects like it does for any engine failure. The service stops answering its control socket if the supervisor itself dies. Panic payloads are not copied into errors; the panic hook records the location and backtrace. Service state, the broadcast policy and event logs recover from lock poisoning, and the service state lock is not held while settings or the credential store are written, so a slow disk or a locked keyring cannot stall packet delivery.

On Linux, established workers wait on their socket and a coalesced `eventfd` notification. Queued frames and cancellation wake the same wait; reliable UDP retransmission and keepalive deadlines bound it. The engine similarly waits for TAP readiness and peer/control events. Windows uses manual-reset events for local notifications and TAP overlapped-read completion, with `WaitForMultipleObjects` in the engine; established socket workers retain bounded portable polling. External command and cancellation checks remain bounded by 50 ms outside interface setup. Other control-only platforms use a condition-variable notification fallback. These notifications are local and add no network bytes.

Desktop peer lists borrow the current snapshot. The daemon shares immutable snapshots and serializes status after releasing the state lock; the desktop moves received JSON subtrees into their parsers. Consecutive queued state snapshots are coalesced, preserving phase transitions and operation results as ordered barriers. Peer presentation data and list ordering are cached. Peer rows and long network lists build only the rows in view; offscreen rows reserve their measured, or same-kind estimated, height without rebuilding their controls. See [performance](performance.md) for isolated measurements and validation scope.

## Chat

Chat uses only the authenticated control session (client ops 48/49, server
ops 47/48/49; see [the protocol reference](../clients/python/docs/CHAT.md)).
Network chat IDs come from membership snapshots, join/create replies and
membership changes; existing private chats come from the login snapshot. The
control worker owns a `ChatService` beside, not inside, the correlated
network-operation slot, so a pending join or search never delays chat and chat
never blocks a network operation. Frontend chat commands use a separate
32-entry queue; the service paces sends/edits 2 s apart (at most 64 waiting,
30 s queue wait), retries flood refusals up to five times, completes status and
typing commands locally because the server does not answer them, and expires
other requests after 15 s. Per-chat message logs, names and chats are bounded.
Chat records that fail validation are logged by operation and size only and
never end the VPN session. Incoming events reach frontends through a bounded
256-event daemon log polled by `chat_events` with a cursor (waits at most 20 s).

## Privileges and persistence

The CLI and desktop use the same `NetworkOperation` state machine for creation, joining, leaving, deleting, kicking, and changing admin roles. The CLI service tags each operation so its result reaches the requesting command. Private joins verify the network's SH server proof before accepting membership. Administration acknowledgements must match the request, action, context, network, and member. Role and removal notifications update both clients' snapshots and forwarding membership. A kick only removes the affected network relationship; peers sharing another approved network remain eligible. Pending applicants are not eligible for traffic through that network.

Network passwords use masked desktop fields or a CLI password file, are redacted from command debugging, and are not stored in settings or operational reports. A timeout leaves a mutation's outcome unknown; the desktop disconnects and reloads service state before accepting further operations.

On Linux the application runs unprivileged. The Linux adapter invokes a short-lived helper through `sudo` to create a nonpersistent TAP interface, configure it, and pass its file descriptor back over a Unix socket. Closing the last descriptor removes the interface and associated routes. Existing interfaces are not replaced.

Windows requires an elevated application and an installed, dedicated TAP-Windows6 adapter named `OpenRad`. SetupAPI device software keys verify the `tap0901` component and obtain its GUID without scanning protected unrelated registry children; an exclusive overlapped handle opens the documented `.tap` device. The backend reads the driver version/MAC/MTU, uses its media-status IOCTL, and retains Layer 2 mode. Ethernet/IPv4 ARP header MAC translation adapts the installed adapter MAC to the protocol's deterministic VPN MAC. Outbound translation runs directly in the persistent overlapped-write buffer before submission. IP Helper APIs add the session's IPv4 address and on-link routes. Cleanup cancels and completes pending I/O, removes only addresses/routes created by this instance, restores adjusted interface/group-route metrics, and disconnects media. The installed adapter remains. Forced termination can leave ActiveStore configuration and temporary metrics; see [Windows recovery and validation](windows.md).

The offline Windows setup embeds application files and the signed TAP package with its corresponding source and licenses. A short-lived native worker stages the INF through SetupAPI and installs one dedicated root-enumerated device. Adapter selection, payload hashes and ownership records make repeated setup reuse or repair the installation. The NSIS launcher checks registration, opens/focuses the desktop by default and accepts `--no-launch` for CLI use. Uninstall removes only the recorded adapter created by setup. GUI startup requests UAC automatically; this build has no persistent privileged networking service.

The desktop stores identities in the platform credential store (Windows Credential Manager or Linux Secret Service) and settings in its profile directory. Provisioning and reset logic are isolated from the GUI; tests use an in-memory vault. The CLI saves a provisioned or imported identity under its private data directory. A per-user Unix socket or Windows named pipe accepts bounded local commands; a lock prevents a second service for the same profile. Windows profile ACLs and pipe ACLs grant access to the current user and SYSTEM, pipe clients use identification-level SQOS, and the pipe rejects remote clients. Windows control messages are length-prefixed and acknowledge replies; reads/writes have bounded deadlines. The library owns the service, runtime, profile resolution, and local command protocol. The desktop is a client of this same service: it polls snapshots and issues commands off the UI thread. Startup locks serialize simultaneous launches, and the service lock permits only one engine per profile. Closing a frontend keeps peer channels and TAP alive; stopping the service disconnects both frontends. Saved names and transport preferences are applied by the service and retained across restarts. Existing identities keep their original credential-store or private-file storage.

RTT probes reuse authenticated tunnel keepalives with distinct sequence numbers, match only the intended reply, and expire after 3000 ms. They do not change packet forwarding or require ICMP sockets. Relay-only sessions suppress outgoing direct candidate requests, local UDP discovery, and direct attempts; incoming setup uses `Policy::Relay`. Changing this preference cancels and joins existing workers before starting another session. Release checks are separate from the VPN runtime and use bounded HTTPS requests and semantic version comparison.

Operational reporting does not log session keys, authentication passwords, handshake secrets, or Ethernet payloads. Synthetic fixtures exercise protocol and cryptographic behavior without real accounts or live recordings.

The service admits at most 32 concurrent local control workers and queues at most
128 engine commands. Excess connections wait in the OS backlog; a full command
queue returns an error so a frontend can retry. Unix request reads and reply
writes have five-second aggregate deadlines. Password-bearing control requests
use zeroizing storage, including serialized buffers. Windows overlapped buffers
are cleared only after completion or cancellation has finished.

Remote peer candidates cannot name loopback destinations unless the local
control-server connection itself uses a loopback route. IPv4-mapped IPv6
addresses are normalized before applying destination checks. Private IPv4 and
IPv6 LAN candidates remain available for direct connections. Remote display
names replace terminal control characters without rejecting ordinary Unicode
or a member's truncated emoji. Local identity and preference readers check the
opened regular file and cap the actual read, even if the file grows after the
size check; Unix FIFOs cannot block those readers.

Release checks use `/usr/bin/curl` on Linux and the Windows system directory's
`curl.exe`, without executable lookup through PATH or the current directory.
Elevated Windows setup/recovery uses system PowerShell and system modules.
Adapter configuration executes the script embedded at build time; it does not
execute a script from the installation directory after checking its hash.

## Current scope

Linux TAP is runtime-tested. Windows TAP-Windows6 is experimental and cross-built on Linux. The tester reports successful operation on Windows 10; other Windows versions and broader networking configurations still need validation. Windows dual-stack TCP/UDP listeners explicitly permit IPv4-mapped traffic, and interface inventory uses `GetAdaptersAddresses`. Relay is a valid outcome for peers that cannot establish a direct channel. Difficult NAT combinations, long-running recovery behavior, Windows deployment, and other operating-system data planes remain areas for further testing/work. Protocol compatibility is not a claim of a completed security audit.

Linux interface setup runs in a single cancellable worker so permission dialogs
do not stall engine commands, snapshots, or peer forwarding. The helper sends a
startup marker over the inherited Unix socket after elevation, distinguishing an
authorization refusal (sudo-to-Polkit fallback) from setup errors (no fallback).
Polkit uses the session agent; the socket is never used for administrator
passwords. Stop cancels pending setup; a descriptor completed during shutdown is
dropped with its ephemeral interface. Duplicate retries while setup is pending
are ignored.
