//! Commands for the persistent per-user VPN service.
#[cfg(any(unix, windows))]
use openrad::daemon;

use anyhow::{ensure, Context, Result};
use clap::{Args, Parser, Subcommand};
use openrad::{
    early_log::{self, Stage},
    i18n::{self, Language, LanguagePreference},
    output::ReportDirectory,
    runtime::BlockDirection,
    session::Session,
    tap,
};
use serde_json::{json, Value};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::{
    fs::OpenOptions,
    io::Write,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

#[derive(Parser)]
#[command(
    version,
    about = "OpenRad VPN: one persistent connection, simple local commands"
)]
struct Cli {
    /// Display language: system, en, pt, ru or vi.
    #[arg(long, global = true, default_value = "system")]
    language: LanguagePreference,
    /// Profile directory (Windows: %LOCALAPPDATA%/openrad; Unix: $XDG_STATE_HOME/openrad).
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    /// Print machine-readable JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create or import an identity once for this profile.
    #[command(alias = "provision")]
    Init {
        #[arg(
            long,
            conflicts_with = "identity",
            required_unless_present = "identity"
        )]
        node_name: Option<String>,
        /// Import an existing OpenRad identity file.
        #[arg(long, conflicts_with = "node_name")]
        identity: Option<PathBuf>,
        /// Registration server override, for controlled deployments.
        #[arg(long)]
        host: Option<String>,
        /// Public RSA modulus override, for controlled deployments.
        #[arg(long)]
        modulus: Option<PathBuf>,
    },
    /// Show or change the server this profile uses.
    Server {
        #[command(subcommand)]
        action: Option<ServerAction>,
    },
    /// Start the VPN service in the background.
    Start {
        /// Connect without creating a TAP interface.
        #[arg(long)]
        no_tap: bool,
    },
    /// Show connection, interface, network, and peer summary.
    Status,
    /// Show a privacy-filtered support bundle as JSON.
    Diagnostics,
    /// Stop the VPN service and remove its TAP interface.
    Stop,
    /// Show or change the Linux TAP interface name (persisted across restarts).
    #[cfg(target_os = "linux")]
    InterfaceName { name: Option<String> },
    /// List joined networks and your role in each.
    Networks,
    /// List current peers and their live connection states.
    Peers,
    /// Search public networks.
    #[command(alias = "public-networks")]
    Search {
        #[arg(default_value = "")]
        query: String,
        #[arg(long, default_value_t = 0)]
        cursor: u64,
    },
    /// Join a public or private network.
    Join {
        network: String,
        /// Private-network password stored in a UTF-8 file.
        #[arg(long)]
        password_file: Option<PathBuf>,
    },
    /// Create a private network.
    #[command(alias = "create-network")]
    Create {
        network: String,
        #[arg(long)]
        password_file: PathBuf,
    },
    /// Leave a network by exact name or ID.
    Leave { network: String },
    /// Delete a network for all members.
    #[command(alias = "delete-network")]
    Delete {
        network: String,
        #[arg(long, required = true)]
        yes: bool,
    },
    /// Remove a member from a network you administer.
    Kick { network: String, member: u64 },
    /// Grant network administration to a member.
    GrantAdmin { network: String, member: u64 },
    /// Revoke network administration from a member.
    RevokeAdmin { network: String, member: u64 },
    /// Retry failed peer channels now.
    RetryPeers,
    /// Retry interface setup after fixing driver or privilege requirements.
    /// On Linux, from a terminal, sudo asks for the password right here.
    RetryInterface,
    /// Test the RTT of a connected peer (RID from `openrad peers`).
    Ping { peer: u64 },
    /// Change the node name without replacing the identity.
    Rename { node_name: String },
    /// Include or exclude outgoing broadcast peers by RID, IP or name.
    #[command(alias = "broadcast-peers")]
    BroadcastPeer {
        targets: Vec<String>,
        /// Send outgoing broadcasts to all eligible peers except these targets.
        #[arg(long, requires = "targets", conflicts_with = "all")]
        exclude: bool,
        /// Restore outgoing broadcasts to all eligible peers.
        #[arg(long, conflicts_with = "targets")]
        all: bool,
    },
    /// Stealth-block a VPN IP: drop its traffic as if it did not exist, while
    /// keeping the peer connected. Blocks both directions unless one is chosen.
    Block {
        address: Ipv4Addr,
        /// Ignore only packets coming from this address.
        #[arg(long, conflicts_with = "outgoing")]
        incoming: bool,
        /// Send nothing to this address, but keep receiving from it.
        #[arg(long)]
        outgoing: bool,
    },
    /// Remove a stealth block.
    Unblock { address: Ipv4Addr },
    /// List stealth-blocked addresses.
    #[command(alias = "blocks")]
    Blocked,
    /// Use relays only, without direct UDP or TCP attempts.
    ForceRelay {
        #[arg(action = clap::ArgAction::Set)]
        enabled: bool,
    },
    /// Radmin VPN network chat and private chat.
    Chat {
        #[command(subcommand)]
        action: ChatAction,
    },
    #[command(name = "__daemon", hide = true)]
    __Daemon {
        #[arg(long)]
        no_tap: bool,
        /// Leave the first interface setup to the terminal that started it.
        #[arg(long, conflicts_with = "no_tap")]
        await_interface: bool,
    },
    #[command(hide = true)]
    TapHelper {
        /// TAP name chosen by the unprivileged client and verified by the daemon.
        #[arg(long, default_value = tap::DEFAULT_LINUX_INTERFACE_NAME)]
        interface_name: String,
        #[arg(long)]
        vip: Ipv4Addr,
        #[arg(long)]
        owner: u32,
        #[arg(long)]
        peer: Vec<Ipv4Addr>,
        #[arg(long)]
        lan: bool,
    },
}

#[derive(Args)]
#[group(required = true, multiple = false)]
struct ChatTargetArgs {
    /// Network chat, by joined network name or ID.
    #[arg(long)]
    network: Option<String>,
    /// Private chat with a peer RID.
    #[arg(long)]
    rid: Option<u64>,
    /// Chat ID from `openrad chat list`.
    #[arg(long = "chat")]
    chat_id: Option<u64>,
}
impl ChatTargetArgs {
    fn target(self) -> openrad::chat::ChatTarget {
        use openrad::chat::ChatTarget;
        match (self.network, self.rid, self.chat_id) {
            (Some(network), _, _) => ChatTarget::Network(network),
            (_, Some(rid), _) => ChatTarget::Rid(rid),
            (_, _, chat) => ChatTarget::Chat(chat.unwrap_or(0)),
        }
    }
}

#[derive(Subcommand)]
enum ChatAction {
    /// List network and private chats.
    List,
    /// Send a message (opens a private chat when needed).
    Send {
        #[command(flatten)]
        target: ChatTargetArgs,
        #[arg(required = true, num_args = 1.., allow_hyphen_values = true)]
        text: Vec<String>,
    },
    /// Fetch messages from the server.
    History {
        #[command(flatten)]
        target: ChatTargetArgs,
        #[arg(long, default_value_t = 50)]
        count: u32,
        /// Messages older than this message ID.
        #[arg(long, conflicts_with = "after")]
        before: Option<u64>,
        /// Messages newer than this message ID.
        #[arg(long)]
        after: Option<u64>,
    },
    /// Open (or reopen) a private chat with a peer.
    Open { rid: u64 },
    /// Send a read receipt (defaults to the latest message).
    Read {
        #[command(flatten)]
        target: ChatTargetArgs,
        #[arg(long = "message")]
        message_id: Option<u64>,
    },
    /// Send a typing notification.
    Typing {
        #[command(flatten)]
        target: ChatTargetArgs,
    },
    /// Edit one of your messages.
    Edit {
        #[command(flatten)]
        target: ChatTargetArgs,
        message_id: u64,
        #[arg(required = true, num_args = 1.., allow_hyphen_values = true)]
        text: Vec<String>,
    },
    /// Delete your messages.
    Delete {
        #[command(flatten)]
        target: ChatTargetArgs,
        #[arg(required = true, num_args = 1..)]
        message_ids: Vec<u64>,
    },
    /// Close a private chat.
    Close {
        #[command(flatten)]
        target: ChatTargetArgs,
    },
    /// Print incoming chat events until interrupted.
    Listen {
        /// Stop after this many seconds (0 waits until interrupted).
        #[arg(long, default_value_t = 0)]
        duration: u64,
    },
}

#[derive(Subcommand)]
enum ServerAction {
    /// Show the server this profile uses.
    Show,
    /// Use a custom server. Each server keeps its own identity in this profile.
    Set {
        /// Server IPv4 address.
        #[arg(long)]
        host: Ipv4Addr,
        /// Server control port.
        #[arg(long, default_value_t = openrad::DEFAULT_CONTROL_PORT)]
        port: u16,
        /// Server public RSA modulus file (optional when switching back to a server used before).
        #[arg(long)]
        modulus: Option<PathBuf>,
    },
    /// Go back to the official OpenRad server.
    Reset,
}

impl Command {
    fn kind(&self) -> &'static str {
        match self {
            Self::Init { .. } => "init",
            Self::Server { .. } => "server",
            Self::Start { .. } => "start",
            Self::Status => "status",
            Self::Diagnostics => "diagnostics",
            Self::Stop => "stop",
            #[cfg(target_os = "linux")]
            Self::InterfaceName { .. } => "interface_name",
            Self::Networks => "networks",
            Self::Peers => "peers",
            Self::Search { .. } => "search",
            Self::Join { .. } => "join",
            Self::Create { .. } => "create",
            Self::Leave { .. } => "leave",
            Self::Delete { .. } => "delete",
            Self::Kick { .. } => "kick",
            Self::GrantAdmin { .. } => "grant_admin",
            Self::RevokeAdmin { .. } => "revoke_admin",
            Self::RetryPeers => "retry_peers",
            Self::RetryInterface => "retry_interface",
            Self::Ping { .. } => "ping",
            Self::Rename { .. } => "rename",
            Self::BroadcastPeer { .. } => "broadcast_peer",
            Self::Block { .. } => "block",
            Self::Unblock { .. } => "unblock",
            Self::Blocked => "blocked",
            Self::ForceRelay { .. } => "force_relay",
            Self::Chat { .. } => "chat",
            Self::__Daemon { .. } => "daemon",
            Self::TapHelper { .. } => "tap_helper",
        }
    }
}

fn password_file(path: &Path) -> Result<openrad::network::NetworkPassword> {
    let bytes = openrad::file_io::read_bounded(path, 4096)?;
    let mut contents = Zeroizing::new(std::str::from_utf8(&bytes)?.to_owned());
    if contents.ends_with('\n') {
        contents.pop();
        if contents.ends_with('\r') {
            contents.pop();
        }
    }
    openrad::network::NetworkPassword::new(contents.to_string())
}

/// A locked/unavailable store is not evidence that the profile has no device.
/// Explicit imports remain possible without a store and never register a device.
fn saved_identity_present(stored: Result<Vec<u8>>, importing: bool) -> Result<bool> {
    match stored {
        Ok(bytes) => {
            let _secret = Zeroizing::new(bytes);
            Ok(true)
        }
        Err(error) if matches!(error.downcast_ref::<keyring::Error>(), Some(keyring::Error::NoEntry)) => Ok(false),
        Err(_) if importing => Ok(false),
        Err(_) => anyhow::bail!("Could not read the saved identity. Unlock your credential store; your identity has not been replaced."),
    }
}

#[cfg(any(unix, windows))]
fn initialize(
    dir: &daemon::DataDir,
    name: Option<String>,
    source: Option<PathBuf>,
    host: Option<String>,
    modulus_path: Option<PathBuf>,
) -> Result<daemon::Reply> {
    let _profile_lock = dir.profile_lock()?;
    // A custom server supplies its own host, port and modulus.
    let custom = dir.server();
    ensure!(
        custom.is_none() || (host.is_none() && modulus_path.is_none()),
        "This profile uses a custom server. Change it with `openrad server set` instead of --host or --modulus"
    );
    ensure!(
        !dir.identity_file_present()
            && daemon::request(dir, &daemon::Request::Status).is_err()
            && !saved_identity_present(
                dir.entry()
                    .and_then(|entry| entry.get_secret().map_err(anyhow::Error::from)),
                source.is_some()
            )?,
        "Profile already exists at {}. Use `openrad start` or choose another --data-dir",
        dir.path.display()
    );
    let modulus = if let Some(path) = modulus_path {
        let bytes = openrad::file_io::read_bounded(&path, 4096)?;
        openrad::crypto::validate_modulus(&bytes)?;
        Some(bytes.to_vec())
    } else {
        None
    };
    let endpoint = if source.is_none() {
        Some(dir.use_server()?)
    } else {
        None
    };
    let imported = source
        .as_ref()
        .map(|path| openrad::protocol::Identity::load(path))
        .transpose()?;
    if let Some(endpoint) = &endpoint {
        openrad::crypto::validate_modulus(modulus.as_deref().unwrap_or(&endpoint.modulus))?;
        openrad::protocol::validate_node_name(name.as_deref().context("--node-name is required")?)?;
    }
    let reports = ReportDirectory::new(&dir.identity_root().join("profile"))?;
    let mut committed = false;
    let result = (|| -> Result<_> {
        if let Some(modulus) = &modulus {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            let mut file = options.open(dir.modulus())?;
            file.write_all(modulus)?;
            file.sync_all()?;
        }
        if let Some(id) = imported {
            id.save(&reports)?;
            return Ok(id);
        }
        let endpoint = endpoint.context("Missing registration endpoint")?;
        Session::provision_controlled_at_port(
            modulus.as_deref().unwrap_or(&endpoint.modulus),
            name.as_deref().context("--node-name is required")?,
            host.as_deref().unwrap_or(&endpoint.host),
            endpoint.port,
            &reports,
            &mut || {
                committed = true;
                Ok(())
            },
            None,
            &mut |_| {},
        )
    })();
    let identity = match result {
        Ok(identity) => identity,
        Err(error) if !committed => {
            std::fs::remove_dir_all(&reports.directory)
                .context("Could not remove incomplete local profile; inspect it before retrying")?;
            return Err(error);
        }
        Err(error) => {
            return Err(error.context(
                "Registration may have reached the server; preserve this profile for recovery",
            ))
        }
    };
    Ok(daemon::Reply {
        ok: true,
        message: "Identity saved. Run `openrad start` to connect.".into(),
        data: json!({"rid":identity.rid,"vip":identity.vip,"identity":dir.identity()}),
    })
}

#[cfg(any(unix, windows))]
fn server_reply(dir: &daemon::DataDir, message: &str) -> daemon::Reply {
    let server = dir.server();
    let identity = dir.load_identity().ok();
    daemon::Reply {
        ok: true,
        message: message.into(),
        data: json!({
            "server": server.as_ref().map_or_else(
                || format!("{}:{}", openrad::DEFAULT_BOOTSTRAP_HOST, openrad::DEFAULT_CONTROL_PORT),
                daemon::CustomServer::address,
            ),
            "custom": server.is_some(),
            "rid": identity.as_ref().map(|identity| identity.rid),
        }),
    }
}

/// Switching servers changes only the selection: each server's identity stays
/// in its own slot of this profile, so nothing is deleted or re-registered.
#[cfg(any(unix, windows))]
fn change_server(dir: &daemon::DataDir, action: ServerAction) -> Result<daemon::Reply> {
    let change = match action {
        ServerAction::Show => {
            return Ok(server_reply(
                dir,
                if dir.server().is_some() {
                    "Using a custom server"
                } else {
                    "Using the official OpenRad server"
                },
            ))
        }
        ServerAction::Set {
            host,
            port,
            modulus,
        } => Some((
            daemon::CustomServer::new(host, port)?,
            modulus
                .as_deref()
                .map(daemon::read_modulus_file)
                .transpose()?,
        )),
        ServerAction::Reset => None,
    };
    let _profile_lock = dir.profile_lock()?;
    ensure!(
        !dir.endpoint_exists(),
        "Stop the VPN service before changing servers: run `openrad stop`"
    );
    let _service_lock = dir
        .stopped_lock()
        .context("Stop the VPN service before changing servers: run `openrad stop`")?;
    dir.set_server(change)?;
    let has_identity = dir.load_identity().is_ok();
    Ok(server_reply(
        dir,
        match (dir.server().is_some(), has_identity) {
            (true, true) => "Custom server saved. Its saved identity will be used; run `openrad start` to connect.",
            (true, false) => "Custom server saved. Register on it with `openrad init --node-name NAME`, then run `openrad start`.",
            (false, true) => "Official server restored with its saved identity. Run `openrad start` to connect.",
            (false, false) => "Official server restored. Run `openrad init --node-name NAME` to register.",
        },
    ))
}

#[cfg(any(unix, windows))]
fn chat_command(
    dir: &daemon::DataDir,
    action: ChatAction,
    machine: bool,
    language: Language,
) -> Result<daemon::Reply> {
    use openrad::chat::ChatRequest;
    let request = match action {
        ChatAction::Listen { duration } => return chat_listen(dir, duration, machine, language),
        ChatAction::List => ChatRequest::List,
        ChatAction::Open { rid } => ChatRequest::Open { rid },
        ChatAction::Send { target, text } => ChatRequest::Send {
            target: target.target(),
            text: text.join(" "),
        },
        ChatAction::History {
            target,
            count,
            before,
            after,
        } => ChatRequest::History {
            target: target.target(),
            count,
            before,
            after,
        },
        ChatAction::Read { target, message_id } => ChatRequest::Read {
            target: target.target(),
            message_id,
            delivered: false,
        },
        ChatAction::Typing { target } => ChatRequest::Typing {
            target: target.target(),
        },
        ChatAction::Edit {
            target,
            message_id,
            text,
        } => ChatRequest::Edit {
            target: target.target(),
            message_id,
            text: text.join(" "),
        },
        ChatAction::Delete {
            target,
            message_ids,
        } => ChatRequest::Delete {
            target: target.target(),
            message_ids,
        },
        ChatAction::Close { target } => ChatRequest::Close {
            target: target.target(),
        },
    };
    if let ChatRequest::Send { text, .. } | ChatRequest::Edit { text, .. } = &request {
        openrad::chat::validate_text(text)?;
    }
    daemon::request_with_timeout(
        dir,
        &daemon::Request::Chat { request },
        daemon::CHAT_REQUEST_TIMEOUT,
    )
}

/// Stream chat events: JSON lines with `--json`, readable lines otherwise.
#[cfg(any(unix, windows))]
fn chat_listen(
    dir: &daemon::DataDir,
    duration: u64,
    machine: bool,
    language: Language,
) -> Result<daemon::Reply> {
    use daemon::Request;
    let reply = daemon::request(
        dir,
        &Request::ChatEvents {
            after: None,
            wait_ms: 0,
        },
    )?;
    ensure!(reply.ok, "{}", reply.message);
    let mut cursor = reply.data["next"].as_u64().unwrap_or(0);
    if machine {
        println!("{}", json!({"event": "chat_listening", "next": cursor}));
    } else {
        eprintln!(
            "{}",
            language.text("Listening for chat events. Press Ctrl+C to stop.")
        );
    }
    let until = (duration > 0).then(|| Instant::now() + Duration::from_secs(duration));
    loop {
        let wait = match until {
            Some(until) => until.saturating_duration_since(Instant::now()),
            None => daemon::CHAT_EVENT_WAIT_LIMIT,
        }
        .min(daemon::CHAT_EVENT_WAIT_LIMIT);
        if wait.is_zero() {
            break;
        }
        let reply = daemon::request_with_timeout(
            dir,
            &Request::ChatEvents {
                after: Some(cursor),
                wait_ms: wait.as_millis() as u64,
            },
            wait + Duration::from_secs(10),
        )?;
        if !reply.ok {
            return Ok(reply);
        }
        cursor = reply.data["next"].as_u64().unwrap_or(cursor);
        if let Some(missed) = reply.data["missed"].as_u64().filter(|n| *n > 0) {
            eprintln!(
                "{}",
                language.format(
                    "{count} older chat events were skipped",
                    &[("count", &missed.to_string())]
                )
            );
        }
        let mut stdout = std::io::stdout().lock();
        for event in reply.data["events"].as_array().into_iter().flatten() {
            if machine {
                writeln!(stdout, "{event}")?;
            } else {
                writeln!(stdout, "{}", chat_event_line(event, language))?;
            }
        }
        stdout.flush()?;
    }
    Ok(daemon::Reply {
        ok: true,
        message: "Stopped listening for chat events".into(),
        data: Value::Null,
    })
}

#[cfg(any(unix, windows))]
fn chat_author(message: &Value, language: Language) -> String {
    if message["own"] == true {
        return language.text("You").to_owned();
    }
    message["author_name"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("RID {}", message["author"]))
}

/// One readable chat message line, with its ID for `chat edit`/`chat delete`.
#[cfg(any(unix, windows))]
fn chat_message_line(message: &Value, chat: Option<&str>, language: Language) -> String {
    let author = chat_author(message, language);
    let system = match message["kind"].as_u64() {
        Some(1) => Some(language.text("Private chat started").to_owned()),
        Some(137) => Some(language.format("{name} left", &[("name", &author)])),
        Some(138) => Some(language.format("{name} joined", &[("name", &author)])),
        _ => None,
    };
    let time = openrad::chat::time_label(
        message["time_ms"].as_u64().unwrap_or(0),
        openrad::chat::unix_now_ms(),
    );
    let id = message["message_id"].to_string();
    if let Some(text) = system {
        return match chat {
            Some(chat) => format!("[{time}] {chat} · {text}  #{id}"),
            None => format!("[{time}] {text}  #{id}"),
        };
    }
    let text = if message["deleted"] == true {
        language.text("Message deleted").to_owned()
    } else {
        let text = message["text"].as_str().unwrap_or_default();
        if message["edited"] == true {
            format!("{text} ({})", language.text("edited"))
        } else {
            text.to_owned()
        }
    };
    match chat {
        Some(chat) => format!("[{time}] {chat} · {author}: {text}  #{id}"),
        None => format!("[{time}] {author}: {text}  #{id}"),
    }
}

#[cfg(any(unix, windows))]
fn chat_event_line(event: &Value, language: Language) -> String {
    let chat = event["chat_name"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| event["chat_id"].to_string());
    let id = event["message_id"].to_string();
    match event["event"].as_str().unwrap_or_default() {
        "message" => chat_message_line(event, Some(&chat), language),
        "status" if event["status"] == 3 => language.format(
            "{chat}: message {id} was read",
            &[("chat", &chat), ("id", &id)],
        ),
        "status" => language.format(
            "{chat}: message {id} was delivered",
            &[("chat", &chat), ("id", &id)],
        ),
        "typing" => language.format(
            "{chat}: {name} is typing…",
            &[
                ("chat", &chat),
                (
                    "name",
                    &event["author_name"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("RID {}", event["rid"])),
                ),
            ],
        ),
        "private_chat" => language.format(
            "Private chat with {name} is open (chat {id})",
            &[("name", &chat), ("id", &event["chat_id"].to_string())],
        ),
        "chat_left" => language.format("{chat}: private chat closed", &[("chat", &chat)]),
        _ => event.to_string(),
    }
}

#[cfg(any(unix, windows))]
fn chat_human(reply: &daemon::Reply, language: Language) -> String {
    let data = &reply.data;
    let mut lines = Vec::new();
    if let Some(chats) = data["chats"].as_array() {
        if chats.is_empty() {
            lines.push(
                language
                    .text("No chats yet. Join a network or message a peer.")
                    .to_owned(),
            );
        }
        for chat in chats {
            let (kind, target) = if chat["type"] == "network" {
                (
                    language.text("network"),
                    chat["network_id"].as_str().unwrap_or("?").to_owned(),
                )
            } else {
                (language.text("private"), format!("RID {}", chat["peer"]))
            };
            let mut line = format!(
                "{}  {kind}  {}  [{target}]",
                chat["chat_id"],
                chat["name"].as_str().unwrap_or("?"),
            );
            if chat["closed"] == true {
                line.push_str(&format!("  ({})", language.text("closed")));
            }
            lines.push(line);
        }
    } else if let Some(messages) = data["messages"].as_array() {
        if messages.is_empty() {
            lines.push(language.text("No messages.").to_owned());
        }
        let own = data["own_rid"].as_u64();
        for message in messages {
            let mut message = message.clone();
            message["own"] = json!(own.is_some() && message["author"].as_u64() == own);
            lines.push(chat_message_line(&message, None, language));
        }
    } else if let Some(id) = data["message_id"].as_u64() {
        lines.push(language.format("Message sent (#{id})", &[("id", &id.to_string())]));
    } else if data.get("type").is_some() {
        lines.push(language.format(
            "Private chat with {name} is open (chat {id})",
            &[
                ("name", data["name"].as_str().unwrap_or("?")),
                ("id", &data["chat_id"].to_string()),
            ],
        ));
    } else {
        lines.push(language.message(&reply.message));
    }
    lines.join("\n")
}

#[cfg(any(unix, windows))]
fn run_command(cli: Cli, language: Language) -> Result<daemon::Reply> {
    use daemon::{MemberActionWire, Request};
    let machine = cli.json;
    early_log::checkpoint(Stage::ProfileOpen);
    let dir = daemon::DataDir::open(cli.data_dir)?;
    early_log::checkpoint(Stage::ProfileReady);
    Ok(match cli.command {
        Command::Init {
            node_name,
            identity,
            host,
            modulus,
        } => initialize(&dir, node_name, identity, host, modulus)?,
        Command::Server { action } => change_server(&dir, action.unwrap_or(ServerAction::Show))?,
        Command::Start { no_tap } => {
            let terminal = !no_tap && terminal_authorization_available();
            #[cfg(target_os = "linux")]
            let started = if terminal {
                daemon::spawn_awaiting_interface(&dir)?
            } else {
                daemon::spawn(&dir, no_tap)?
            };
            #[cfg(not(target_os = "linux"))]
            let started = daemon::spawn(&dir, no_tap)?;
            let mut status = daemon::request(&dir, &Request::Status)?;
            if status.data["phase"] == "error" {
                let reply = daemon::request(&dir, &Request::Reconnect)?;
                ensure!(reply.ok, "{}", reply.message);
            }
            if terminal {
                authorize_interface_in_terminal(&dir, started)?;
                status = daemon::request(&dir, &Request::Status)?;
            }
            let mut data = status.data;
            data["started"] = Value::Bool(started);
            data["start_command"] = Value::Bool(true);
            daemon::Reply {
                ok: true,
                message: if started {
                    "Service started. It stays open after this terminal closes."
                } else {
                    "Service is already running."
                }
                .into(),
                data,
            }
        }
        #[cfg(target_os = "linux")]
        Command::InterfaceName { name } => {
            if let Some(name) = name {
                tap::validate_linux_interface_name(&name)?;
                if dir.endpoint_exists() {
                    daemon::request(&dir, &Request::SetInterfaceName { name })?
                } else {
                    let _profile_lock = dir.try_profile_lock()?;
                    let _service_lock = dir.stopped_lock()?;
                    let mut preferences = dir.preferences()?;
                    preferences.interface_name = name.clone();
                    dir.save_preferences(&preferences)?;
                    daemon::Reply {
                        ok: true,
                        message: format!("Linux interface name saved: {name}"),
                        data: json!({"interface_name": name}),
                    }
                }
            } else {
                let name = if dir.endpoint_exists() {
                    let reply = daemon::request(&dir, &Request::Status)?;
                    reply.data["preferences"]["interface_name"]
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("Service did not return an interface name"))?
                        .to_owned()
                } else {
                    dir.preferences()?.interface_name
                };
                daemon::Reply {
                    ok: true,
                    message: format!("Linux interface name: {name}"),
                    data: json!({"interface_name": name}),
                }
            }
        }
        Command::Diagnostics => daemon::Reply {
            ok: true,
            message: "Diagnostic bundle ready".into(),
            data: daemon::support_bundle(&dir)?,
        },
        Command::Status => match daemon::request(&dir, &Request::Status) {
            Ok(reply) => reply,
            Err(_) if !dir.endpoint_exists() => daemon::Reply {
                ok: true,
                message: "Service stopped".into(),
                data: json!({"phase":"stopped"}),
            },
            Err(error) => return Err(error),
        },
        Command::Stop => match daemon::request(&dir, &Request::Stop) {
            Ok(reply) => {
                let until = Instant::now() + Duration::from_secs(10);
                while dir.endpoint_exists() && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(50));
                }
                if reply.ok && dir.endpoint_exists() {
                    daemon::Reply {
                        ok: false,
                        message: "Stop was accepted but the service has not stopped yet".into(),
                        data: json!({"phase": "stopping"}),
                    }
                } else {
                    reply
                }
            }
            Err(_) if !dir.endpoint_exists() => daemon::Reply {
                ok: true,
                message: "Service already stopped".into(),
                data: Value::Null,
            },
            Err(error) => return Err(error),
        },
        Command::Networks => daemon::request(&dir, &Request::Networks)?,
        Command::Peers => daemon::request(&dir, &Request::Peers)?,
        Command::Search { query, cursor } => {
            daemon::request(&dir, &Request::Search { query, cursor })?
        }
        Command::Join {
            network,
            password_file: path,
        } => {
            let password = path.as_deref().map(password_file).transpose()?;
            daemon::request(
                &dir,
                &Request::Join {
                    name: network,
                    password,
                },
            )?
        }
        Command::Create {
            network,
            password_file: path,
        } => {
            let password = password_file(&path)?;
            daemon::request(
                &dir,
                &Request::Create {
                    name: network,
                    password,
                },
            )?
        }
        Command::Leave { network } => daemon::request(&dir, &Request::Leave { network })?,
        Command::Delete { network, yes } => {
            ensure!(yes, "network deletion requires --yes");
            daemon::request(&dir, &Request::Delete { network })?
        }
        Command::Kick { network, member } => daemon::request(
            &dir,
            &Request::Member {
                network,
                member,
                action: MemberActionWire::Kick,
            },
        )?,
        Command::GrantAdmin { network, member } => daemon::request(
            &dir,
            &Request::Member {
                network,
                member,
                action: MemberActionWire::GrantAdmin,
            },
        )?,
        Command::RevokeAdmin { network, member } => daemon::request(
            &dir,
            &Request::Member {
                network,
                member,
                action: MemberActionWire::RevokeAdmin,
            },
        )?,
        Command::RetryPeers => daemon::request(&dir, &Request::RetryPeers)?,
        Command::RetryInterface if terminal_authorization_available() => {
            if authorize_interface_in_terminal(&dir, false)? {
                let status = daemon::request(&dir, &Request::Status)?;
                if status.data["snapshot"]["interface_ready"] != true {
                    daemon::Reply {
                        ok: false,
                        message: "Interface setup did not complete; check service status".into(),
                        data: status.data,
                    }
                } else {
                    status
                }
            } else {
                daemon::request(&dir, &Request::RetryInterface)?
            }
        }
        Command::RetryInterface => daemon::request(&dir, &Request::RetryInterface)?,
        Command::Ping { peer } => daemon::request(&dir, &Request::Ping { peer })?,
        Command::BroadcastPeer {
            targets,
            exclude,
            all,
        } => daemon::broadcast_peers(
            &dir,
            if all {
                Some(Vec::new())
            } else if targets.is_empty() {
                None
            } else {
                Some(targets)
            },
            exclude,
        )?,
        Command::Block {
            address,
            incoming,
            outgoing,
        } => daemon::stealth_block(
            &dir,
            Some((
                address.to_string(),
                Some(match (incoming, outgoing) {
                    (true, _) => BlockDirection::Incoming,
                    (_, true) => BlockDirection::Outgoing,
                    _ => BlockDirection::Both,
                }),
            )),
        )?,
        Command::Unblock { address } => {
            daemon::stealth_block(&dir, Some((address.to_string(), None)))?
        }
        Command::Blocked => daemon::stealth_block(&dir, None)?,
        Command::Rename { node_name } => {
            openrad::protocol::validate_node_name(&node_name)?;
            if dir.endpoint_exists() {
                daemon::request(&dir, &Request::Rename { node_name })?
            } else {
                let _profile_lock = dir.try_profile_lock()?;
                let _service_lock = dir.stopped_lock()?;
                let mut identity = dir.load_identity()?;
                identity.node_name = node_name;
                dir.save_identity(&identity)?;
                daemon::Reply {
                    ok: true,
                    message: "Device name saved".into(),
                    data: Value::Null,
                }
            }
        }
        Command::ForceRelay { enabled } => {
            if dir.endpoint_exists() {
                let reply = daemon::request(&dir, &Request::Status)?;
                let mut preferences: daemon::ServicePreferences =
                    serde_json::from_value(reply.data["preferences"].clone())?;
                preferences.force_relay = enabled;
                daemon::request(&dir, &Request::Configure { preferences })?
            } else {
                let _profile_lock = dir.try_profile_lock()?;
                let _service_lock = dir.stopped_lock()?;
                let mut preferences = dir.preferences()?;
                preferences.force_relay = enabled;
                dir.save_preferences(&preferences)?;
                daemon::Reply {
                    ok: true,
                    message: "Settings saved".into(),
                    data: Value::Null,
                }
            }
        }
        Command::__Daemon {
            no_tap,
            await_interface,
        } => {
            #[cfg(unix)]
            daemon::run_with(dir, no_tap, await_interface)?;
            #[cfg(windows)]
            {
                let _ = await_interface;
                daemon::run(dir, no_tap)?;
            }
            daemon::Reply {
                ok: true,
                message: "Service stopped".into(),
                data: Value::Null,
            }
        }
        Command::Chat { action } => chat_command(&dir, action, machine, language)?,
        Command::TapHelper { .. } => unreachable!(),
    })
}

/// Linux terminals ask for sudo directly instead of relying on a graphical
/// Polkit agent, which terminals, SSH and TTY sessions usually lack.
fn terminal_authorization_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::io::IsTerminal;
        std::env::var_os("OPENRAD_NO_TERMINAL_SUDO").is_none()
            && std::io::stdin().is_terminal()
            && std::io::stderr().is_terminal()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Wait for the service to need an interface, then create it with interactive
/// sudo here and attach its descriptor. Returns whether an attempt was made;
/// a refused or failed attempt is reported but leaves the service running.
#[cfg(target_os = "linux")]
fn authorize_interface_in_terminal(dir: &daemon::DataDir, started: bool) -> Result<bool> {
    use daemon::Request;
    use std::sync::atomic::AtomicBool;
    let language = i18n::language_for_args(
        &std::env::args_os().collect::<Vec<_>>(),
        LanguagePreference::System,
    );
    // A fresh service connects first; an existing one answers immediately.
    let until = Instant::now() + Duration::from_secs(if started { 50 } else { 3 });
    let (vip, generation, interface_name) = loop {
        let status = daemon::request(dir, &Request::Status)?;
        let snapshot = &status.data["snapshot"];
        if status.data["interface_disabled"] == true || snapshot["interface_ready"] == true {
            return Ok(false);
        }
        // Only a finished (failed or deferred) setup may be replaced; a running
        // service attempt may be showing its own permission dialog.
        if status.data["phase"] == "connected" && snapshot["interface_error"].is_string() {
            if let Some(vip) = snapshot["vip"]
                .as_str()
                .and_then(|v| v.parse::<Ipv4Addr>().ok())
            {
                let generation = status.data["session_generation"]
                    .as_u64()
                    .context("Service did not return a session generation")?;
                let name = status.data["preferences"]["interface_name"]
                    .as_str()
                    .context("Service did not return an interface name")?
                    .to_owned();
                break (vip, generation, name);
            }
        }
        if status.data["phase"] == "error" || Instant::now() >= until {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    eprintln!(
        "{}",
        language.text(
            "The VPN interface needs administrator permission; sudo will ask for your password."
        )
    );
    tap::validate_linux_interface_name(&interface_name)?;
    let authorized_at = Instant::now();
    let attached = tap::authorize_lan_in_terminal(
        vip,
        &std::env::current_exe()?,
        &AtomicBool::new(false),
        &interface_name,
    )
    .and_then(|file| {
        ensure!(
            authorized_at.elapsed() < Duration::from_secs(120),
            "Interface authorization expired; retry"
        );
        daemon::attach_interface(dir, file, generation, vip, interface_name)
    });
    match attached {
        Ok(reply) if reply.ok => {
            let until = Instant::now() + Duration::from_secs(15);
            while Instant::now() < until {
                let status = daemon::request(dir, &Request::Status)?;
                let snapshot = &status.data["snapshot"];
                if snapshot["interface_ready"] == true
                    || (snapshot["interface_error"].is_string()
                        && snapshot["interface_error"]
                            != openrad::runtime::AWAITING_TERMINAL_INTERFACE)
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        Ok(reply) => eprintln!("openrad: {}", language.message(&reply.message)),
        Err(error) => eprintln!("openrad: {}", language.message(&format!("{error:#}"))),
    }
    Ok(true)
}
#[cfg(not(target_os = "linux"))]
fn authorize_interface_in_terminal(_: &daemon::DataDir, _: bool) -> Result<bool> {
    Ok(false)
}

#[cfg(any(unix, windows))]
fn print_reply(reply: &daemon::Reply, machine: bool, language: Language) -> Result<()> {
    if machine {
        println!("{}", serde_json::to_string(reply)?);
    } else if !reply.ok {
        eprintln!("openrad: {}", language.message(&reply.message));
    } else if reply.data["format"] == "openrad-support-v1" {
        println!("{}", serde_json::to_string_pretty(&reply.data)?);
    } else {
        println!("{}", human_reply(reply, language));
    }
    Ok(())
}

#[cfg(any(unix, windows))]
fn human_reply(reply: &daemon::Reply, language: Language) -> String {
    if reply.data.get("chat_id").is_some() || reply.data.get("chats").is_some() {
        return chat_human(reply, language);
    }
    if let Some(rtt_ms) = reply.data["rtt_ms"].as_f64() {
        return language.format("RTT: {ms} ms", &[("ms", &format!("{rtt_ms:.1}"))]);
    }
    let mut lines = Vec::new();
    if let Some(phase) = reply.data.get("phase").and_then(Value::as_str) {
        if reply.data["start_command"] == true {
            lines.push(language.message(&reply.message));
        }
        lines.push(language.format("Service: {phase}", &[("phase", language.text(phase))]));
        if let Some(rid) = reply.data.get("rid") {
            lines.push(
                language.format(
                    "Device: {0} (RID {rid})",
                    &[
                        (
                            "0",
                            reply.data["node_name"]
                                .as_str()
                                .unwrap_or(language.text("unknown")),
                        ),
                        ("rid", &rid.to_string()),
                    ],
                ),
            );
        }
        if let Some(snapshot) = reply.data.get("snapshot").filter(|v| !v.is_null()) {
            lines.push(language.format(
                "VPN address: {0}",
                &[(
                    "0",
                    snapshot["vip"].as_str().unwrap_or(language.text("unknown")),
                )],
            ));
            let interface = if reply.data["interface_disabled"] == true {
                "disabled"
            } else if snapshot["interface_ready"] == true {
                "ready"
            } else {
                "unavailable"
            };
            lines.push(language.format("Interface: {0}", &[("0", language.text(interface))]));
            if let Some(error) = snapshot["interface_error"].as_str() {
                lines.push(language.format(
                    "Interface error: {error}",
                    &[("error", &language.message(error))],
                ));
            }
            let connected = snapshot["peers"]
                .as_object()
                .map(|peers| {
                    peers
                        .values()
                        .filter(|p| p["status"] == "Connected")
                        .count()
                })
                .unwrap_or(0);
            lines.push(
                language.format(
                    "Networks: {0} · Peers connected: {connected}",
                    &[
                        (
                            "0",
                            &snapshot["networks"]
                                .as_array()
                                .map_or(0, Vec::len)
                                .to_string(),
                        ),
                        ("connected", &connected.to_string()),
                    ],
                ),
            );
        }
        if let Some(error) = reply.data["error"].as_str() {
            lines.push(language.format(
                "Last error: {error}",
                &[("error", &language.message(error))],
            ));
        }
    } else if let Some(networks) = reply.data.as_array() {
        if networks.is_empty() {
            lines.push(language.text("No joined networks. Use `openrad join NAME` or `openrad create NAME --password-file FILE`.").to_owned());
        }
        for network in networks {
            let role = match network["role"].as_u64() {
                Some(0) => "pending approval",
                Some(1) => "member",
                Some(2) => "admin",
                _ => "unknown",
            };
            lines.push(format!(
                "{}  [{}]  {}",
                network["name"].as_str().unwrap_or("?"),
                network["id"].as_str().unwrap_or("?"),
                language.text(role),
            ));
        }
    } else if reply.data.get("id").is_some() {
        lines.push(language.message(&reply.message));
    } else if let Some(blocked) = reply.data.get("blocked").and_then(Value::as_object) {
        lines.push(language.message(&reply.message));
        for (address, direction) in blocked {
            let direction = serde_json::from_value::<BlockDirection>(direction.clone())
                .map_or("?", BlockDirection::label);
            lines.push(format!("{address}  {}", language.text(direction)));
        }
    } else if let Some(data) = reply.data.as_object() {
        if let Some(networks) = data.get("networks").and_then(Value::as_array) {
            if networks.is_empty() {
                lines.push(language.text("No public networks found.").to_owned());
            }
            for network in networks {
                lines.push(language.format(
                    "{0}  ({1} members reported)",
                    &[
                        ("0", network["name"].as_str().unwrap_or("?")),
                        (
                            "1",
                            &network["reported_count"].as_u64().unwrap_or(0).to_string(),
                        ),
                    ],
                ));
            }
            if data["cursor"] != 0 {
                lines.push(language.format(
                    "Next page: --cursor {0}",
                    &[("0", &data["cursor"].to_string())],
                ));
            }
        } else if let Some(server) = data.get("server").and_then(Value::as_str) {
            lines.push(language.message(&reply.message));
            lines.push(language.format("Server: {address}", &[("address", server)]));
            if let Some(rid) = data["rid"].as_u64() {
                lines.push(language.format(
                    "Saved identity for this server: RID {rid}",
                    &[("rid", &rid.to_string())],
                ));
            }
        } else if data.contains_key("identity") {
            lines.push(language.message(&reply.message));
            lines.push(language.format(
                "Identity: {path}",
                &[("path", &data["identity"].to_string())],
            ));
        } else {
            if data.is_empty() {
                lines.push(language.text("No peers in joined networks yet.").to_owned());
            }
            for (rid, peer) in data {
                lines.push(format!(
                    "{rid}  {}  {}  {}  {}",
                    peer["peer"]["name"].as_str().unwrap_or("?"),
                    peer["peer"]["vip"].as_str().unwrap_or("?"),
                    language.text(peer["status"].as_str().unwrap_or("?")),
                    language.message(peer["detail"].as_str().unwrap_or("")),
                ));
            }
        }
    } else {
        lines.push(language.message(&reply.message));
    }
    lines.join("\n")
}

fn execute() -> Result<()> {
    let (cli, language) = i18n::parse_localized::<Cli>(LanguagePreference::System);
    early_log::command(cli.command.kind());
    if let Command::TapHelper {
        vip,
        owner,
        ref peer,
        lan,
        ref interface_name,
    } = cli.command
    {
        #[cfg(target_os = "linux")]
        return tap::helper_with_lan_named(vip, owner, peer, lan, interface_name);
        #[cfg(not(target_os = "linux"))]
        {
            let _ = interface_name;
            return tap::helper_with_lan(vip, owner, peer, lan);
        }
    }
    ensure!(
        !tap::is_privileged(),
        "run OpenRad as your normal user; only the TAP helper uses sudo"
    );
    #[cfg(any(unix, windows))]
    {
        let machine = cli.json;
        let reply = run_command(cli, language)?;
        early_log::reply(reply.ok, reply.data["error"].as_str());
        print_reply(&reply, machine, language)?;
        if !reply.ok {
            std::process::exit(1);
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        anyhow::bail!("persistent CLI service currently requires Unix")
    }
}

fn main() {
    let args: Vec<_> = std::env::args_os().collect();
    early_log::init(if args.iter().any(|arg| arg == "__daemon") {
        "cli-daemon"
    } else {
        "cli"
    });
    #[cfg(unix)]
    {
        openrad::resource_limits::configure_allocator();
        openrad::resource_limits::configure_open_file_limit();
    }
    let language = i18n::language_for_args(&args, LanguagePreference::System);
    if let Err(error) = execute() {
        early_log::fatal_error(&error);
        eprintln!("openrad: {}", language.message(&format!("{error:#}")));
        std::process::exit(1);
    }
    early_log::checkpoint(Stage::ProcessReturned);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unreadable_credential_storage_cannot_authorize_another_registration() {
        assert!(!saved_identity_present(Err(keyring::Error::NoEntry.into()), false).unwrap());
        assert!(saved_identity_present(Err(keyring::Error::NoDefaultStore.into()), false).is_err());
        assert!(
            saved_identity_present(Err(anyhow::anyhow!("synthetic locked store")), false).is_err()
        );
        assert!(saved_identity_present(Ok(b"synthetic-existing-identity".to_vec()), true).unwrap());
        assert!(!saved_identity_present(Err(keyring::Error::NoDefaultStore.into()), true).unwrap());
    }
    #[test]
    fn deletion_requires_explicit_confirmation() {
        assert!(Cli::try_parse_from(["openrad", "delete", "Example"]).is_err());
        assert!(matches!(
            Cli::try_parse_from(["openrad", "delete", "Example", "--yes"])
                .unwrap()
                .command,
            Command::Delete { yes: true, .. }
        ));
    }
    #[test]
    fn server_commands_parse_with_the_default_port_and_require_a_host() {
        assert!(Cli::try_parse_from(["openrad", "server", "set", "--port", "18301"]).is_err());
        assert!(
            Cli::try_parse_from(["openrad", "server", "set", "--host", "server.example"]).is_err()
        );
        assert!(matches!(
            Cli::try_parse_from(["openrad", "server", "set", "--host", "192.0.2.10"])
                .unwrap()
                .command,
            Command::Server {
                action: Some(ServerAction::Set {
                    port: openrad::DEFAULT_CONTROL_PORT,
                    modulus: None,
                    ..
                })
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["openrad", "server"]).unwrap().command,
            Command::Server { action: None }
        ));
        assert!(matches!(
            Cli::try_parse_from(["openrad", "server", "reset"])
                .unwrap()
                .command,
            Command::Server {
                action: Some(ServerAction::Reset)
            }
        ));
    }
    #[test]
    fn chat_commands_require_exactly_one_target_and_join_message_words() {
        assert!(Cli::try_parse_from(["openrad", "chat", "send", "hello"]).is_err());
        assert!(Cli::try_parse_from([
            "openrad",
            "chat",
            "send",
            "--rid",
            "5",
            "--network",
            "Example",
            "hi"
        ])
        .is_err());
        let Command::Chat {
            action: ChatAction::Send { target, text },
        } = Cli::try_parse_from([
            "openrad",
            "chat",
            "send",
            "--network",
            "Example",
            "hi",
            "-there",
        ])
        .unwrap()
        .command
        else {
            panic!("expected chat send");
        };
        assert_eq!(
            target.target(),
            openrad::chat::ChatTarget::Network("Example".into())
        );
        assert_eq!(text.join(" "), "hi -there");
        assert!(matches!(
            Cli::try_parse_from(["openrad", "chat", "delete", "--chat", "9", "1", "2"])
                .unwrap()
                .command,
            Command::Chat {
                action: ChatAction::Delete { ref message_ids, .. }
            } if message_ids == &[1, 2]
        ));
        assert!(Cli::try_parse_from([
            "openrad", "chat", "history", "--rid", "5", "--before", "1", "--after", "2"
        ])
        .is_err());
    }
    #[test]
    fn private_passwords_do_not_enter_arguments() {
        assert!(
            Cli::try_parse_from(["openrad", "join", "Example", "--password", "secret"]).is_err()
        );
        assert!(matches!(
            Cli::try_parse_from([
                "openrad",
                "join",
                "Example",
                "--password-file",
                "private-file"
            ])
            .unwrap()
            .command,
            Command::Join {
                password_file: Some(_),
                ..
            }
        ));
    }
}
