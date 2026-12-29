//! Radmin VPN chat on the authenticated control session.
//!
//! Network chats (public and private networks) and private 1:1 chats travel on
//! the same encrypted control channel as memberships; there is no peer-to-peer
//! chat traffic. Client op 48 is a ChatCommand and op 49 resolves node names;
//! the service answers with op 47 replies, op 48 events and op 49 nodes. The
//! layouts and quirks are documented in `clients/python/docs/CHAT.md`.
//!
//! [`ChatService`] is a pure state machine owned by the control worker: it
//! queues outgoing packets and results, so it never blocks the correlated
//! network-operation slot and is testable without a socket. Message text may
//! reach frontends, but it never enters diagnostics.
use crate::protocol::{
    display_text, field, int32, int64, optional, records, tlv, u32v, u64v, CLIENT_OP,
};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    net::Ipv4Addr,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const CHAT_COMMAND: u32 = 48;
pub const CHAT_GET_NODES: u32 = 49;
pub const CHAT_REPLY: u32 = 47;
pub const CHAT_EVENTS: u32 = 48;
pub const CHAT_NODES: u32 = 49;
/// Message and chat IDs are snowflakes: milliseconds since 2022-01-01 << 22.
pub const CHAT_EPOCH_MS: u64 = 1_640_995_200_000;
pub const CHAT_TEXT_LIMIT: usize = 4096;
pub const MAX_MESSAGE_IDS: usize = 64;
pub const NODE_LOOKUP_LIMIT: usize = 50;
pub const HISTORY_LIMIT: u32 = 200;
/// Messages retained per chat (live events plus fetched history).
pub const MESSAGE_LOG_LIMIT: usize = 200;
const CHAT_LIMIT: usize = 1024;
const NAME_LIMIT: usize = 8192;
const FILETIME_UNIX_MS: u64 = 11_644_473_600_000;
/// The service refuses a second message within about 1–2 s (error 30), and a
/// refused attempt restarts that window. Two seconds was always accepted.
pub const CHAT_SPACING: Duration = Duration::from_secs(2);
pub const CHAT_TIMEOUT: Duration = Duration::from_secs(15);
pub const CHAT_QUEUE_WAIT: Duration = Duration::from_secs(30);
pub const CHAT_ATTEMPTS: u32 = 5;
const ERROR_NOT_PERMITTED: u32 = 20;
const ERROR_FLOOD: u32 = 30;
const DEFERRED_LIMIT: usize = 64;
const PENDING_LIMIT: usize = 128;
const LOOKUP_LIMIT: usize = 16;

/// CChatCommand types (`0x01000380`) used by OpenRad. 5–8, 13 and 14 exist in
/// the service but are unused; 12 is invalid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandKind {
    OpenPrivate = 0,
    Close = 1,
    Send = 2,
    Edit = 3,
    Delete = 4,
    History = 9,
    Status = 10,
    Typing = 11,
}
impl CommandKind {
    fn paced(self) -> bool {
        matches!(self, Self::Send | Self::Edit)
    }
    /// Status and typing commands receive no reply.
    fn unacknowledged(self) -> bool {
        matches!(self, Self::Status | Self::Typing)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChatCommand {
    pub kind: CommandKind,
    pub rid: u64,
    pub chat_id: u64,
    pub local_id: u32,
    pub message_ids: Vec<u64>,
    pub text: Option<String>,
    pub status: Option<u32>,
    pub direction: Option<u32>,
    pub include: bool,
}
impl ChatCommand {
    pub fn new(kind: CommandKind, chat_id: u64) -> Self {
        Self {
            kind,
            rid: 0,
            chat_id,
            local_id: 0,
            message_ids: Vec::new(),
            text: None,
            status: None,
            direction: None,
            include: false,
        }
    }
    /// Client op 48: `0x1348 { request, sequence, 0x1352 CChatCommand }`.
    pub fn encode(&self, request_id: u64, sequence: u32) -> Result<Vec<u8>> {
        ensure!(request_id != 0 && sequence != 0, "invalid chat command");
        ensure!(
            self.message_ids.len() <= MAX_MESSAGE_IDS,
            "At most 64 message IDs per chat command"
        );
        let mut body = u32v(0x01000380, self.kind as u32);
        if self.rid != 0 {
            body.extend(u64v(0x020001e1, self.rid));
        }
        if self.chat_id != 0 {
            body.extend(u64v(0x02000381, self.chat_id));
        }
        if self.local_id != 0 {
            body.extend(u32v(0x01000384, self.local_id));
        }
        for id in &self.message_ids {
            body.extend(u64v(0x02000383, *id));
        }
        if let Some(text) = &self.text {
            body.extend(utf8z(0x0e000386, text)?);
        }
        if let Some(status) = self.status {
            body.extend(u32v(0x01000385, status));
        }
        if let Some(direction) = self.direction {
            body.extend(u32v(0x01000397, direction));
        }
        if self.include {
            // Kind 0x0B booleans are four-byte big-endian integers.
            body.extend(u32v(0x0b00039e, 1));
        }
        Ok([
            u32v(CLIENT_OP, CHAT_COMMAND),
            tlv(
                0x1348,
                &[
                    u64v(0x02000340, request_id),
                    u32v(0x0100034a, sequence),
                    tlv(0x1352, &body),
                ]
                .concat(),
            ),
        ]
        .concat())
    }
}

/// Client op 49: resolve the names of 1–50 RIDs (public-chat authors).
pub fn get_nodes(request_id: u64, rids: &[u64]) -> Result<Vec<u8>> {
    ensure!(
        request_id != 0 && (1..=NODE_LOOKUP_LIMIT).contains(&rids.len()),
        "invalid chat command"
    );
    let mut body = [u64v(0x02000340, request_id), u64v(0x0200030f, 0)].concat();
    for rid in rids {
        body.extend(u64v(0x020001e1, *rid));
    }
    Ok([u32v(CLIENT_OP, CHAT_GET_NODES), tlv(0x1358, &body)].concat())
}

pub fn validate_text(text: &str) -> Result<()> {
    ensure!(
        !text.is_empty() && !text.contains('\0') && text.len() <= CHAT_TEXT_LIMIT,
        "Chat text must be 1–4096 UTF-8 bytes without NUL characters"
    );
    Ok(())
}

/// Kind-0x0E string: UTF-8 bytes and one NUL terminator (not UTF-16).
pub fn utf8z(tag: u32, text: &str) -> Result<Vec<u8>> {
    validate_text(text)?;
    let mut value = Vec::with_capacity(text.len() + 1);
    value.extend_from_slice(text.as_bytes());
    value.push(0);
    Ok(tlv(tag, &value))
}

/// Remote text reaches terminals too: keep line breaks and tabs, and replace
/// other control characters as remote display names do.
fn decode_utf8z(value: &[u8]) -> Result<String> {
    ensure!(
        value.last() == Some(&0) && value.len() <= 65536,
        "invalid chat record"
    );
    let text = std::str::from_utf8(&value[..value.len() - 1]).context("invalid chat record")?;
    ensure!(!text.contains('\0'), "invalid chat record");
    Ok(text
        .replace("\r\n", "\n")
        .chars()
        .map(|c| match c {
            '\n' | '\t' => c,
            c if c.is_control() => '\u{fffd}',
            c => c,
        })
        .collect())
}

pub fn time_ms(id: u64) -> u64 {
    (id >> 22) + CHAT_EPOCH_MS
}

/// The largest snowflake of a millisecond: the history anchor for now.
pub fn now_id(unix_ms: u64) -> u64 {
    (unix_ms.saturating_sub(CHAT_EPOCH_MS) << 22) | 0x3f_ffff
}

pub fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Kind-0x04 timestamp: FILETIME (100 ns since 1601-01-01 UTC).
fn filetime_ms(value: &[u8]) -> Result<Option<i64>> {
    let value = int64(value)?;
    Ok((value != 0).then(|| (value / 10_000) as i64 - FILETIME_UNIX_MS as i64))
}

fn u64s(fields: &[crate::protocol::Record<'_>], tag: u32) -> Result<Vec<u64>> {
    fields
        .iter()
        .filter(|r| r.tag == tag)
        .map(|r| int64(r.value))
        .collect()
}

fn network_id(value: &[u8]) -> Result<String> {
    ensure!(value.len() == 16, "invalid chat record");
    Ok(hex::encode(value))
}

fn lenient_text(value: Option<&[u8]>) -> Option<String> {
    // Nested private-chat nodes may carry an empty UTF-16 value (only 00 01).
    value
        .and_then(|value| display_text(value).ok())
        .filter(|text| !text.is_empty())
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ChatNode {
    pub rid: u64,
    pub name: Option<String>,
    pub vip: Option<Ipv4Addr>,
    pub state: Option<u32>,
    pub server: Option<String>,
}
fn chat_node(value: &[u8]) -> Result<ChatNode> {
    let f = records(value)?;
    Ok(ChatNode {
        rid: int64(field(&f, 0x020001e1)?)?,
        name: lenient_text(optional(&f, 0x03000304)?),
        vip: optional(&f, 0x01000305)?
            .map(int32)
            .transpose()?
            .map(Ipv4Addr::from),
        state: optional(&f, 0x010003a0)?.map(int32).transpose()?,
        server: lenient_text(optional(&f, 0x030001c9)?),
    })
}

pub const KIND_TEXT: u32 = 0;
pub const KIND_PRIVATE_CREATED: u32 = 1;
pub const KIND_MEMBER_LEFT: u32 = 137;
pub const KIND_MEMBER_JOINED: u32 = 138;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub chat_id: u64,
    pub message_id: u64,
    /// 0 text, 1 private chat created, 137 member left, 138 member joined.
    pub kind: u32,
    pub author: u64,
    #[serde(default)]
    pub flags: u32,
    #[serde(default)]
    pub text: Option<String>,
    /// Send time from the snowflake ID; events carry no other timestamp.
    pub time_ms: u64,
    #[serde(default, skip_serializing_if = "is_none")]
    pub related_message_id: Option<u64>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub subject: Option<u64>,
    #[serde(default)]
    pub deleted: bool,
    #[serde(default)]
    pub edited: bool,
    /// Time of the last edit or deletion.
    #[serde(default, skip_serializing_if = "is_none")]
    pub changed_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub author_name: Option<String>,
}
fn chat_message(value: &[u8]) -> Result<ChatMessage> {
    let f = records(value)?;
    let ids = u64s(&f, 0x02000383)?;
    let authors = u64s(&f, 0x020001e1)?;
    ensure!(
        (1..=2).contains(&ids.len()) && (1..=2).contains(&authors.len()),
        "invalid chat record"
    );
    let chat_id = int64(field(&f, 0x02000381)?)?;
    let kind = int32(field(&f, 0x01000382)?)?;
    let flags = optional(&f, 0x01000387)?
        .map(int32)
        .transpose()?
        .unwrap_or(0);
    let text = optional(&f, 0x0e000386)?.map(decode_utf8z).transpose()?;
    let changed_ms = optional(&f, 0x04000389)?
        .map(filetime_ms)
        .transpose()?
        .flatten();
    ensure!(
        chat_id != 0 && ids[0] != 0 && authors[0] != 0,
        "invalid chat record"
    );
    let deleted = flags & 1 != 0;
    Ok(ChatMessage {
        chat_id,
        message_id: ids[0],
        kind,
        author: authors[0],
        flags,
        text,
        time_ms: time_ms(ids[0]),
        related_message_id: ids.get(1).copied(),
        subject: authors.get(1).copied(),
        deleted,
        edited: changed_ms.is_some() && !deleted && kind == KIND_TEXT,
        changed_ms,
        author_name: None,
    })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PrivateChat {
    pub chat_id: u64,
    pub message_ids: Vec<u64>,
    pub peer: Option<ChatNode>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub option: Option<u32>,
}
fn private_chat(value: &[u8]) -> Result<PrivateChat> {
    let f = records(value)?;
    let chat_id = int64(field(&f, 0x02000381)?)?;
    ensure!(chat_id != 0, "invalid chat record");
    let mut message_ids = u64s(&f, 0x02000383)?;
    message_ids.truncate(3);
    Ok(PrivateChat {
        chat_id,
        message_ids,
        peer: optional(&f, 0x1317)?.map(chat_node).transpose()?,
        option: optional(&f, 0x01000388)?.map(int32).transpose()?,
    })
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChatReply {
    pub request_id: u64,
    pub sequence: u32,
    pub error: u32,
    pub kind: Option<u32>,
    pub chat_id: Option<u64>,
    pub message_ids: Vec<u64>,
    pub changed_ms: Option<i64>,
    pub messages: Vec<ChatMessage>,
    pub nodes: Vec<ChatNode>,
}
/// Server op 47: `0x1349 { request, sequence, error, 0x1351 body }`.
pub fn chat_reply(data: &[u8]) -> Result<ChatReply> {
    let outer = records(field(&records(data)?, 0x1349)?)?;
    let mut reply = ChatReply {
        request_id: int64(field(&outer, 0x02000340)?)?,
        sequence: optional(&outer, 0x0100034a)?
            .map(int32)
            .transpose()?
            .unwrap_or(0),
        error: optional(&outer, 0x010001d2)?
            .map(int32)
            .transpose()?
            .unwrap_or(0),
        ..ChatReply::default()
    };
    let Some(body) = optional(&outer, 0x1351)? else {
        return Ok(reply);
    };
    let f = records(body)?;
    reply.kind = optional(&f, 0x01000380)?.map(int32).transpose()?;
    reply.chat_id = optional(&f, 0x02000381)?.map(int64).transpose()?;
    reply.message_ids = u64s(&f, 0x02000383)?;
    reply.changed_ms = optional(&f, 0x04000389)?
        .map(filetime_ms)
        .transpose()?
        .flatten();
    for r in &f {
        match r.tag {
            0x1346 => reply.messages.push(chat_message(r.value)?),
            0x1317 => reply.nodes.push(chat_node(r.value)?),
            _ => {}
        }
    }
    Ok(reply)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ChatEvent {
    PrivateChat(PrivateChat),
    Message(ChatMessage),
    Status {
        chat_id: u64,
        message_id: u64,
        /// 1 sent, 2 delivered, 3 read.
        status: u32,
    },
    Typing {
        chat_id: u64,
        rid: u64,
    },
    ChatLeft {
        chat_id: u64,
    },
}
impl ChatEvent {
    pub fn chat_id(&self) -> u64 {
        match self {
            Self::PrivateChat(chat) => chat.chat_id,
            Self::Message(message) => message.chat_id,
            Self::Status { chat_id, .. }
            | Self::Typing { chat_id, .. }
            | Self::ChatLeft { chat_id } => *chat_id,
        }
    }
}
/// Server op 48. A new private chat's first message precedes its `0x1347`
/// record, so chat records are ordered first (stable for everything else).
pub fn chat_events(data: &[u8]) -> Result<Vec<ChatEvent>> {
    let fields = records(field(&records(data)?, 0x134c)?)?;
    let mut events = Vec::new();
    for r in &fields {
        events.push(match r.tag {
            0x1347 => ChatEvent::PrivateChat(private_chat(r.value)?),
            0x1346 => ChatEvent::Message(chat_message(r.value)?),
            0x134a => {
                let f = records(r.value)?;
                let status = int32(field(&f, 0x01000385)?)?;
                ensure!(status <= 3, "invalid chat record");
                ChatEvent::Status {
                    chat_id: int64(field(&f, 0x02000381)?)?,
                    message_id: int64(field(&f, 0x02000383)?)?,
                    status,
                }
            }
            0x134b => {
                let f = records(r.value)?;
                ChatEvent::Typing {
                    chat_id: int64(field(&f, 0x02000381)?)?,
                    rid: int64(field(&f, 0x020001e1)?)?,
                }
            }
            0x1357 => ChatEvent::ChatLeft {
                chat_id: int64(field(&records(r.value)?, 0x02000381)?)?,
            },
            _ => continue,
        });
    }
    events.sort_by_key(|event| !matches!(event, ChatEvent::PrivateChat(_)));
    Ok(events)
}

/// Server op 49: `0x1359 { request, cursor, 0x1317 nodes }`.
pub fn chat_nodes(data: &[u8]) -> Result<(u64, Vec<ChatNode>)> {
    let f = records(field(&records(data)?, 0x1359)?)?;
    let nodes = f
        .iter()
        .filter(|r| r.tag == 0x1317)
        .map(|r| chat_node(r.value))
        .collect::<Result<_>>()?;
    Ok((int64(field(&f, 0x02000340)?)?, nodes))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatType {
    Network,
    Private,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatEntry {
    pub chat_id: u64,
    #[serde(rename = "type")]
    pub kind: ChatType,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub network_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub peer: Option<u64>,
    #[serde(default)]
    pub last_message_id: u64,
    #[serde(default)]
    pub closed: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatTarget {
    /// A joined network by exact name or hex network ID.
    Network(String),
    /// A private chat with this peer; sending opens one if needed.
    Rid(u64),
    Chat(u64),
}

fn is_none<T>(value: &Option<T>) -> bool {
    value.is_none()
}

fn default_count() -> u32 {
    50
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ChatRequest {
    List,
    Open {
        rid: u64,
    },
    Send {
        target: ChatTarget,
        text: String,
    },
    History {
        target: ChatTarget,
        #[serde(default = "default_count")]
        count: u32,
        #[serde(default)]
        before: Option<u64>,
        #[serde(default)]
        after: Option<u64>,
    },
    /// Read receipt (status 3), or a delivery receipt (status 2).
    Read {
        target: ChatTarget,
        #[serde(default)]
        message_id: Option<u64>,
        #[serde(default)]
        delivered: bool,
    },
    Typing {
        target: ChatTarget,
    },
    Edit {
        target: ChatTarget,
        message_id: u64,
        text: String,
    },
    Delete {
        target: ChatTarget,
        message_ids: Vec<u64>,
    },
    Close {
        target: ChatTarget,
    },
}
impl ChatRequest {
    fn target(&self) -> Option<&ChatTarget> {
        match self {
            Self::List | Self::Open { .. } => None,
            Self::Send { target, .. }
            | Self::History { target, .. }
            | Self::Read { target, .. }
            | Self::Typing { target }
            | Self::Edit { target, .. }
            | Self::Delete { target, .. }
            | Self::Close { target } => Some(target),
        }
    }
}

/// Authenticated chat metadata plus a bounded, de-duplicated message log.
#[derive(Default)]
pub struct ChatState {
    pub own_rid: u64,
    chats: BTreeMap<u64, ChatEntry>,
    messages: HashMap<u64, BTreeMap<u64, ChatMessage>>,
    names: HashMap<u64, String>,
}
impl ChatState {
    pub fn new(own_rid: u64, own_name: &str) -> Self {
        let mut state = Self {
            own_rid,
            ..Self::default()
        };
        state.set_name(own_rid, own_name);
        state
    }
    pub fn name(&self, rid: u64) -> Option<&str> {
        self.names.get(&rid).map(String::as_str)
    }
    fn set_name(&mut self, rid: u64, name: &str) {
        if rid != 0
            && !name.is_empty()
            && (self.names.len() < NAME_LIMIT || self.names.contains_key(&rid))
        {
            self.names.insert(rid, name.to_owned());
        }
    }
    pub fn chat(&self, chat_id: u64) -> Option<&ChatEntry> {
        self.chats.get(&chat_id)
    }
    /// Insert a chat, evicting the least recent private chat at the limit.
    fn entry(&mut self, chat_id: u64, kind: ChatType) -> &mut ChatEntry {
        if !self.chats.contains_key(&chat_id) && self.chats.len() >= CHAT_LIMIT {
            if let Some(old) = self
                .chats
                .values()
                .filter(|c| c.kind == ChatType::Private)
                .min_by_key(|c| (!c.closed, c.last_message_id))
                .map(|c| c.chat_id)
            {
                self.chats.remove(&old);
                self.messages.remove(&old);
            }
        }
        self.chats.entry(chat_id).or_insert_with(|| ChatEntry {
            chat_id,
            kind,
            name: None,
            network_id: None,
            peer: None,
            last_message_id: 0,
            closed: false,
        })
    }
    fn network(&mut self, value: &[u8]) -> Result<()> {
        let f = records(value)?;
        let Some(chat_id) = optional(&f, 0x02000381)?.map(int64).transpose()? else {
            return Ok(());
        };
        if chat_id == 0 {
            return Ok(());
        }
        let nid = network_id(field(&f, 0x0d000309)?)?;
        let name = optional(&f, 0x03000306)?.map(display_text).transpose()?;
        let last = u64s(&f, 0x02000383)?.first().copied().unwrap_or(0);
        self.chats
            .retain(|id, chat| *id == chat_id || chat.network_id.as_deref() != Some(nid.as_str()));
        let entry = self.entry(chat_id, ChatType::Network);
        entry.network_id = Some(nid);
        if name.is_some() {
            entry.name = name;
        }
        entry.last_message_id = entry.last_message_id.max(last);
        Ok(())
    }
    fn private(&mut self, chat: &PrivateChat) {
        if let Some(peer) = &chat.peer {
            if let Some(name) = &peer.name {
                self.set_name(peer.rid, name);
            }
        }
        let fallback = chat
            .peer
            .as_ref()
            .and_then(|peer| self.names.get(&peer.rid).cloned());
        let entry = self.entry(chat.chat_id, ChatType::Private);
        if let Some(peer) = &chat.peer {
            entry.peer = Some(peer.rid);
            if peer.name.is_some() {
                entry.name.clone_from(&peer.name);
            } else if entry.name.is_none() {
                entry.name = fallback;
            }
        }
        if let Some(last) = chat.message_ids.first() {
            entry.last_message_id = entry.last_message_id.max(*last);
        }
        entry.closed = false;
    }
    fn node_name(&mut self, value: &[u8]) -> Result<()> {
        let f = records(value)?;
        if let Some(name) = optional(&f, 0x03000304)? {
            let name = display_text(name)?;
            self.set_name(int64(field(&f, 0x020001e1)?)?, &name);
        }
        Ok(())
    }
    fn root(&mut self, root: &[u8]) -> Result<()> {
        for r in records(root)? {
            match r.tag {
                0x1315 => self.network(r.value)?,
                0x1347 => self.private(&private_chat(r.value)?),
                0x1317 => self.node_name(r.value)?,
                _ => {}
            }
        }
        Ok(())
    }
    /// Op 38 membership snapshot: network chats and existing private chats.
    pub fn snapshot(&mut self, data: &[u8]) -> Result<()> {
        match optional(&records(data)?, 0x1316)? {
            Some(root) => self.root(root),
            None => Ok(()),
        }
    }
    /// Op 41/42 membership changes.
    pub fn changes(&mut self, data: &[u8]) -> Result<()> {
        let Some(root) = optional(&records(data)?, 0x131f)? else {
            return Ok(());
        };
        for r in records(root)? {
            match r.tag {
                0x1329 | 0x1323 => self.network(r.value)?,
                0x132e => {
                    let nid = network_id(field(&records(r.value)?, 0x0d000309)?)?;
                    self.remove_network(&nid);
                }
                0x131e => self.node_name(r.value)?,
                _ => {}
            }
        }
        Ok(())
    }
    /// Op 37 join/create replies carry the network entry with its chat ID.
    pub fn operation_reply(&mut self, data: &[u8]) -> Result<()> {
        let Some(body) = optional(&records(data)?, 0x131a)? else {
            return Ok(());
        };
        let f = records(body)?;
        if let Some(root) = optional(&f, 0x1316)? {
            self.root(root)?;
        }
        if let Some(network) = optional(&f, 0x1315)? {
            self.network(network)?;
        }
        Ok(())
    }
    fn remove_network(&mut self, nid: &str) {
        let removed: Vec<u64> = self
            .chats
            .values()
            .filter(|c| c.network_id.as_deref() == Some(nid))
            .map(|c| c.chat_id)
            .collect();
        for id in removed {
            self.chats.remove(&id);
            self.messages.remove(&id);
        }
    }
    /// Drop network chats whose network is no longer an authenticated membership.
    pub fn prune(&mut self, joined: impl Fn(&str) -> bool) {
        let removed: Vec<u64> = self
            .chats
            .values()
            .filter(|c| c.kind == ChatType::Network)
            .filter(|c| !c.network_id.as_deref().is_some_and(&joined))
            .map(|c| c.chat_id)
            .collect();
        for id in removed {
            self.chats.remove(&id);
            self.messages.remove(&id);
        }
    }
    pub fn register_private(&mut self, chat_id: u64, rid: u64, nodes: &[ChatNode]) -> ChatEntry {
        for node in nodes {
            if let Some(name) = &node.name {
                self.set_name(node.rid, name);
            }
        }
        let name = self.names.get(&rid).cloned();
        let entry = self.entry(chat_id, ChatType::Private);
        entry.peer = Some(rid);
        entry.closed = false;
        if name.is_some() {
            entry.name = name;
        }
        entry.clone()
    }
    fn bump(&mut self, chat_id: u64, message_id: u64) {
        if let Some(entry) = self.chats.get_mut(&chat_id) {
            entry.last_message_id = entry.last_message_id.max(message_id);
        }
    }
    /// Store a message; false for an unchanged duplicate (live/history
    /// overlap). Edits and deletions reuse the ID, so a changed copy counts.
    pub fn add_message(&mut self, message: &ChatMessage) -> bool {
        self.bump(message.chat_id, message.message_id);
        if !self.messages.contains_key(&message.chat_id) && self.messages.len() >= CHAT_LIMIT {
            return true;
        }
        let log = self.messages.entry(message.chat_id).or_default();
        if let Some(old) = log.get(&message.message_id) {
            if old.text == message.text
                && old.deleted == message.deleted
                && old.changed_ms == message.changed_ms
            {
                return false;
            }
        }
        log.insert(message.message_id, message.clone());
        while log.len() > MESSAGE_LOG_LIMIT {
            log.pop_first();
        }
        true
    }
    /// Apply an event; false only for an unchanged duplicate message.
    pub fn apply(&mut self, event: &ChatEvent) -> bool {
        match event {
            ChatEvent::PrivateChat(chat) => self.private(chat),
            ChatEvent::Message(message) => return self.add_message(message),
            ChatEvent::ChatLeft { chat_id } => {
                if let Some(entry) = self.chats.get_mut(chat_id) {
                    if entry.kind == ChatType::Private {
                        entry.closed = true;
                    }
                }
            }
            ChatEvent::Status { .. } | ChatEvent::Typing { .. } => {}
        }
        true
    }
    /// Resolve a target. `Ok(None)` is a peer without an open private chat.
    pub fn find(&self, target: &ChatTarget) -> Result<Option<&ChatEntry>> {
        match target {
            ChatTarget::Chat(id) => Ok(Some(self.chats.get(id).context("Unknown chat ID")?)),
            ChatTarget::Network(network) => {
                let lower = network.to_ascii_lowercase();
                let matches: Vec<_> = self
                    .chats
                    .values()
                    .filter(|c| c.kind == ChatType::Network)
                    .filter(|c| {
                        c.name.as_deref() == Some(network.as_str())
                            || c.network_id.as_deref() == Some(lower.as_str())
                    })
                    .collect();
                ensure!(
                    matches.len() == 1,
                    "Network chat unavailable; join the network first"
                );
                Ok(Some(matches[0]))
            }
            ChatTarget::Rid(rid) => {
                ensure!(*rid != 0 && *rid != self.own_rid, "Invalid peer RID");
                Ok(self
                    .chats
                    .values()
                    .find(|c| c.kind == ChatType::Private && c.peer == Some(*rid) && !c.closed))
            }
        }
    }
    /// Network chats and private chats, most recent first.
    pub fn list(&self) -> Vec<ChatEntry> {
        let mut chats: Vec<_> = self.chats.values().cloned().collect();
        chats.sort_by_key(|c| std::cmp::Reverse(c.last_message_id));
        chats
    }
    pub fn history(&self, chat_id: u64, count: usize) -> Vec<ChatMessage> {
        let Some(log) = self.messages.get(&chat_id) else {
            return Vec::new();
        };
        log.values()
            .skip(log.len().saturating_sub(count))
            .cloned()
            .collect()
    }
}

/// A finished frontend request, or an event for every chat listener.
#[derive(Clone, Debug, PartialEq)]
pub enum ChatOutput {
    Result {
        id: u64,
        ok: bool,
        message: String,
        data: Value,
    },
    Event(Value),
}

enum Then {
    Open {
        rid: u64,
        next: Option<Box<ChatRequest>>,
    },
    Sent {
        chat_id: u64,
        kind: ChatType,
    },
    History {
        chat_id: u64,
        count: usize,
        after: bool,
    },
    Done {
        chat_id: u64,
        message: &'static str,
    },
    /// Automatic delivery receipts have no requester.
    Ignore,
    NamedHistory {
        entry: ChatEntry,
        messages: Vec<ChatMessage>,
    },
    NamedEvent(Box<ChatEvent>),
}

struct Outgoing {
    client: Option<u64>,
    command: ChatCommand,
    then: Then,
    attempts: u32,
    queued: Instant,
}

struct Pending {
    outgoing: Outgoing,
    until: Instant,
}

/// Chat engine for one authenticated session. Packets and outputs are queued
/// for the control worker, which owns the session and the event outbox.
pub struct ChatService {
    pub state: ChatState,
    pending: HashMap<u64, Pending>,
    deferred: VecDeque<Outgoing>,
    next_request: u32,
    local_id: u32,
    next_send: Instant,
    packets: Vec<Vec<u8>>,
    outputs: VecDeque<ChatOutput>,
}
impl ChatService {
    pub fn new(state: ChatState, now: Instant) -> Self {
        Self {
            state,
            pending: HashMap::new(),
            deferred: VecDeque::new(),
            next_request: 0,
            local_id: 0,
            next_send: now,
            packets: Vec::new(),
            outputs: VecDeque::new(),
        }
    }
    pub fn take_packets(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.packets)
    }
    pub fn next_output(&mut self) -> Option<ChatOutput> {
        self.outputs.pop_front()
    }
    pub fn busy(&self) -> bool {
        !self.pending.is_empty() || !self.deferred.is_empty()
    }
    fn finish(&mut self, client: Option<u64>, result: Result<(&str, Value)>) {
        let Some(id) = client else { return };
        self.outputs.push_back(match result {
            Ok((message, data)) => ChatOutput::Result {
                id,
                ok: true,
                message: message.into(),
                data,
            },
            Err(error) => ChatOutput::Result {
                id,
                ok: false,
                message: format!("{error:#}"),
                data: Value::Null,
            },
        });
    }
    /// Start a frontend request; validation failures complete it immediately.
    pub fn request(&mut self, client: Option<u64>, request: ChatRequest, now: Instant) {
        if let Err(error) = self.start(client, request, now) {
            self.finish(client, Err(error));
        }
    }
    fn start(&mut self, client: Option<u64>, request: ChatRequest, now: Instant) -> Result<()> {
        match request {
            ChatRequest::List => {
                let data = json!({"rid": self.state.own_rid, "chats": self.state.list()});
                self.finish(client, Ok(("Chats loaded", data)));
                Ok(())
            }
            ChatRequest::Open { rid } => {
                ensure!(rid != 0 && rid != self.state.own_rid, "Invalid peer RID");
                let mut command = ChatCommand::new(CommandKind::OpenPrivate, 0);
                command.rid = rid;
                self.issue(client, command, Then::Open { rid, next: None }, now)
            }
            request => {
                let target = request.target().cloned().context("invalid chat command")?;
                match self.state.find(&target)?.cloned() {
                    Some(entry) => self.run(client, request, entry, now),
                    None => {
                        let ChatTarget::Rid(rid) = target else {
                            bail!("Unknown chat ID");
                        };
                        ensure!(
                            matches!(request, ChatRequest::Send { .. }),
                            "No private chat with this peer; send a message first"
                        );
                        if let ChatRequest::Send { text, .. } = &request {
                            validate_text(text)?;
                        }
                        let mut command = ChatCommand::new(CommandKind::OpenPrivate, 0);
                        command.rid = rid;
                        let next = Some(Box::new(request));
                        self.issue(client, command, Then::Open { rid, next }, now)
                    }
                }
            }
        }
    }
    fn run(
        &mut self,
        client: Option<u64>,
        request: ChatRequest,
        entry: ChatEntry,
        now: Instant,
    ) -> Result<()> {
        let chat_id = entry.chat_id;
        let done = |message| Then::Done { chat_id, message };
        let (command, then) = match request {
            ChatRequest::Send { text, .. } => {
                validate_text(&text)?;
                self.local_id = self.local_id % u32::MAX + 1;
                let mut command = ChatCommand::new(CommandKind::Send, chat_id);
                command.local_id = self.local_id;
                command.text = Some(text);
                let then = Then::Sent {
                    chat_id,
                    kind: entry.kind,
                };
                (command, then)
            }
            ChatRequest::History {
                count,
                before,
                after,
                ..
            } => {
                ensure!(
                    (1..=HISTORY_LIMIT).contains(&count),
                    "History count must be 1–200"
                );
                ensure!(
                    before.is_none() || after.is_none(),
                    "Use before or after, not both"
                );
                let last = entry.last_message_id;
                // Public snapshots may omit the latest message ID; anchor at "now".
                let anchor = after.or(before).unwrap_or(if last != 0 {
                    last
                } else {
                    now_id(unix_now_ms())
                });
                let mut command = ChatCommand::new(CommandKind::History, chat_id);
                command.message_ids = vec![anchor];
                command.direction = Some(u32::from(after.is_some()));
                command.include = last != 0 && before.is_none() && after.is_none();
                let then = Then::History {
                    chat_id,
                    count: count as usize,
                    after: after.is_some(),
                };
                (command, then)
            }
            ChatRequest::Read {
                message_id,
                delivered,
                ..
            } => {
                let id = message_id
                    .or((entry.last_message_id != 0).then_some(entry.last_message_id))
                    .context("A read receipt needs a message ID")?;
                let mut command = ChatCommand::new(CommandKind::Status, chat_id);
                command.message_ids = vec![id];
                command.status = Some(if delivered { 2 } else { 3 });
                (command, done("Read receipt sent"))
            }
            ChatRequest::Typing { .. } => (
                ChatCommand::new(CommandKind::Typing, chat_id),
                done("Typing notification sent"),
            ),
            ChatRequest::Edit {
                message_id, text, ..
            } => {
                validate_text(&text)?;
                ensure!(message_id != 0, "Message ID required");
                let mut command = ChatCommand::new(CommandKind::Edit, chat_id);
                command.message_ids = vec![message_id];
                command.text = Some(text);
                (command, done("Message edited"))
            }
            ChatRequest::Delete { message_ids, .. } => {
                ensure!(
                    !message_ids.is_empty() && !message_ids.contains(&0),
                    "Message ID required"
                );
                let mut command = ChatCommand::new(CommandKind::Delete, chat_id);
                command.message_ids = message_ids;
                (command, done("Messages deleted"))
            }
            ChatRequest::Close { .. } => {
                ensure!(
                    entry.kind == ChatType::Private,
                    "Only private chats can be closed"
                );
                (
                    ChatCommand::new(CommandKind::Close, chat_id),
                    done("Private chat closed"),
                )
            }
            ChatRequest::List | ChatRequest::Open { .. } => bail!("invalid chat command"),
        };
        self.issue(client, command, then, now)
    }
    fn issue(
        &mut self,
        client: Option<u64>,
        command: ChatCommand,
        then: Then,
        now: Instant,
    ) -> Result<()> {
        // Reject invalid input before it waits in the paced queue.
        command.encode(1, 1)?;
        let outgoing = Outgoing {
            client,
            command,
            then,
            attempts: 0,
            queued: now,
        };
        if outgoing.command.kind.paced() && (now < self.next_send || !self.deferred.is_empty()) {
            ensure!(
                self.deferred.len() < DEFERRED_LIMIT,
                "Chat send queue is full; retry shortly"
            );
            self.deferred.push_back(outgoing);
            return Ok(());
        }
        self.transmit(outgoing, now)
    }
    fn request_id(&mut self) -> u64 {
        self.next_request = self.next_request % u32::MAX + 1;
        u64::from(self.next_request)
    }
    fn transmit(&mut self, outgoing: Outgoing, now: Instant) -> Result<()> {
        ensure!(
            self.pending.len() < PENDING_LIMIT,
            "Too many chat requests are waiting. Try again shortly."
        );
        let request = self.request_id();
        self.packets
            .push(outgoing.command.encode(request, request as u32)?);
        if outgoing.command.kind.paced() {
            self.next_send = now + CHAT_SPACING;
        }
        if outgoing.command.kind.unacknowledged() {
            self.complete(outgoing.client, outgoing.then, ChatReply::default(), now);
            return Ok(());
        }
        self.pending.insert(
            request,
            Pending {
                outgoing,
                until: now + CHAT_TIMEOUT,
            },
        );
        Ok(())
    }
    fn can_lookup(&self) -> bool {
        let lookups = self
            .pending
            .values()
            .filter(|p| {
                matches!(
                    p.outgoing.then,
                    Then::NamedHistory { .. } | Then::NamedEvent(_)
                )
            })
            .count();
        lookups < LOOKUP_LIMIT && self.pending.len() < PENDING_LIMIT
    }
    /// Op 49 name lookup; names are optional, so any failure completes unnamed.
    fn lookup(&mut self, client: Option<u64>, rids: Vec<u64>, then: Then, now: Instant) {
        let request = self.request_id();
        match get_nodes(request, &rids) {
            Ok(packet) if self.can_lookup() => {
                self.packets.push(packet);
                self.pending.insert(
                    request,
                    Pending {
                        outgoing: Outgoing {
                            client,
                            command: ChatCommand::new(CommandKind::History, 0),
                            then,
                            attempts: CHAT_ATTEMPTS,
                            queued: now,
                        },
                        until: now + CHAT_TIMEOUT,
                    },
                );
            }
            _ => self.complete(client, then, ChatReply::default(), now),
        }
    }
    fn complete(&mut self, client: Option<u64>, then: Then, reply: ChatReply, now: Instant) {
        match then {
            Then::Open { rid, next } => {
                let Some(chat_id) = reply.chat_id.filter(|id| *id != 0) else {
                    self.finish(
                        client,
                        Err(anyhow::anyhow!("Server did not return a private chat")),
                    );
                    return;
                };
                let entry = self.state.register_private(chat_id, rid, &reply.nodes);
                for message in &reply.messages {
                    self.state.add_message(message);
                }
                match next {
                    Some(request) => {
                        if let Err(error) = self.run(client, *request, entry, now) {
                            self.finish(client, Err(error));
                        }
                    }
                    None => {
                        let data = json!(entry);
                        self.finish(client, Ok(("Private chat opened", data)));
                    }
                }
            }
            Then::Sent { chat_id, kind } => {
                let message_id = reply.message_ids.first().copied();
                if let Some(id) = message_id {
                    self.state.bump(chat_id, id);
                }
                let data = json!({
                    "chat_id": chat_id, "type": kind, "message_id": message_id,
                    "time_ms": message_id.map(time_ms),
                });
                self.finish(client, Ok(("Message sent", data)));
            }
            Then::History {
                chat_id,
                count,
                after,
            } => {
                let mut messages = reply.messages;
                messages.sort_by_key(|m| m.message_id);
                for message in &messages {
                    self.state.add_message(message);
                }
                if after {
                    messages.truncate(count);
                } else {
                    messages.drain(..messages.len().saturating_sub(count));
                }
                let entry = self.state.chat(chat_id).cloned().unwrap_or(ChatEntry {
                    chat_id,
                    kind: ChatType::Network,
                    name: None,
                    network_id: None,
                    peer: None,
                    last_message_id: 0,
                    closed: false,
                });
                let mut unknown: Vec<u64> = messages
                    .iter()
                    .flat_map(|m| [Some(m.author), m.subject])
                    .flatten()
                    .filter(|rid| self.state.name(*rid).is_none())
                    .collect();
                unknown.sort_unstable();
                unknown.dedup();
                unknown.truncate(NODE_LOOKUP_LIMIT);
                let then = Then::NamedHistory { entry, messages };
                if unknown.is_empty() {
                    self.complete(client, then, ChatReply::default(), now);
                } else {
                    self.lookup(client, unknown, then, now);
                }
            }
            Then::NamedHistory {
                entry,
                mut messages,
            } => {
                for message in &mut messages {
                    message.author_name = self.state.name(message.author).map(str::to_owned);
                }
                let data = json!({
                    "chat_id": entry.chat_id, "type": entry.kind, "name": entry.name,
                    "own_rid": self.state.own_rid, "messages": messages,
                });
                self.finish(client, Ok(("History loaded", data)));
            }
            Then::NamedEvent(event) => self.publish(*event),
            Then::Done { chat_id, message } => {
                self.finish(client, Ok((message, json!({"chat_id": chat_id}))));
            }
            Then::Ignore => {}
        }
    }
    /// Server ops 47, 48 and 49. Other operations are ignored.
    pub fn receive(&mut self, operation: u32, data: &[u8], now: Instant) -> Result<()> {
        match operation {
            CHAT_REPLY => {
                let reply = chat_reply(data)?;
                let Some(pending) = self.pending.remove(&reply.request_id) else {
                    return Ok(());
                };
                let mut outgoing = pending.outgoing;
                if reply.error == ERROR_FLOOD && outgoing.attempts + 1 < CHAT_ATTEMPTS {
                    // The refusal restarted the flood window; retry first.
                    outgoing.attempts += 1;
                    self.next_send = now + CHAT_SPACING;
                    self.deferred.push_front(outgoing);
                    return Ok(());
                }
                if reply.error != 0 {
                    let code = reply.error;
                    let error = match code {
                        ERROR_NOT_PERMITTED => anyhow::anyhow!(
                            "Not permitted for this message or chat (server error {code})"
                        ),
                        ERROR_FLOOD => anyhow::anyhow!(
                            "Sending too fast: server flood limit (server error {code})"
                        ),
                        _ => anyhow::anyhow!("Chat request refused (server error {code})"),
                    };
                    self.finish(outgoing.client, Err(error));
                    return Ok(());
                }
                self.complete(outgoing.client, outgoing.then, reply, now);
            }
            CHAT_NODES => {
                let (request, nodes) = chat_nodes(data)?;
                for node in &nodes {
                    if let Some(name) = &node.name {
                        self.state.set_name(node.rid, name);
                    }
                }
                if let Some(pending) = self.pending.remove(&request) {
                    let outgoing = pending.outgoing;
                    self.complete(outgoing.client, outgoing.then, ChatReply::default(), now);
                }
            }
            CHAT_EVENTS => {
                for event in chat_events(data)? {
                    self.event(event, now);
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn event(&mut self, mut event: ChatEvent, now: Instant) {
        if !self.state.apply(&event) {
            return;
        }
        let entry = self.state.chat(event.chat_id()).cloned();
        if let ChatEvent::Message(message) = &mut event {
            let private = entry.as_ref().is_some_and(|e| e.kind == ChatType::Private);
            if private
                && message.author != self.state.own_rid
                && message.kind == KIND_TEXT
                && message.changed_ms.is_none()
                && !message.deleted
            {
                // Delivery receipt (status 2); "read" is relayed only after it.
                let mut command = ChatCommand::new(CommandKind::Status, message.chat_id);
                command.message_ids = vec![message.message_id];
                command.status = Some(2);
                let _ = self.issue(None, command, Then::Ignore, now);
            }
            message.author_name = self.state.name(message.author).map(str::to_owned);
            if message.author_name.is_none() {
                let rids = vec![message.author];
                self.lookup(None, rids, Then::NamedEvent(Box::new(event)), now);
                return;
            }
        }
        self.publish(event);
    }
    fn publish(&mut self, mut event: ChatEvent) {
        if let ChatEvent::Message(message) = &mut event {
            if message.author_name.is_none() {
                message.author_name = self.state.name(message.author).map(str::to_owned);
            }
        }
        let own = match &event {
            ChatEvent::Message(message) => message.author == self.state.own_rid,
            ChatEvent::Typing { rid, .. } => *rid == self.state.own_rid,
            _ => false,
        };
        let entry = self.state.chat(event.chat_id());
        let mut value = json!(event);
        value["own"] = json!(own);
        value["chat_type"] = json!(entry.map(|e| e.kind));
        value["chat_name"] = json!(entry.and_then(|e| e.name.clone()));
        if let Some(network) = entry.and_then(|e| e.network_id.clone()) {
            value["network_id"] = json!(network);
        }
        if let Some(peer) = entry.and_then(|e| e.peer) {
            value["peer"] = json!(peer);
        }
        if let ChatEvent::Typing { rid, .. } = &event {
            value["author_name"] = json!(self.state.name(*rid));
        }
        self.outputs.push_back(ChatOutput::Event(value));
    }
    /// Release paced sends and expire requests; call every control iteration.
    pub fn tick(&mut self, now: Instant) {
        while self
            .deferred
            .front()
            .is_some_and(|o| now.duration_since(o.queued) > CHAT_QUEUE_WAIT)
        {
            let expired = self.deferred.pop_front().unwrap();
            self.finish(
                expired.client,
                Err(anyhow::anyhow!("Chat send queue timed out")),
            );
        }
        while now >= self.next_send {
            let Some(outgoing) = self.deferred.pop_front() else {
                break;
            };
            let client = outgoing.client;
            if let Err(error) = self.transmit(outgoing, now) {
                self.finish(client, Err(error));
            }
        }
        let expired: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, p)| now >= p.until)
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            let outgoing = self.pending.remove(&id).unwrap().outgoing;
            match outgoing.then {
                // Names are optional: publish or answer without them.
                then @ (Then::NamedHistory { .. } | Then::NamedEvent(_)) => {
                    self.complete(outgoing.client, then, ChatReply::default(), now)
                }
                Then::Ignore => {}
                _ => self.finish(
                    outgoing.client,
                    Err(anyhow::anyhow!("Chat request timed out")),
                ),
            }
        }
    }
}

/// Seconds east of UTC for local wall-clock display.
fn local_offset_seconds(unix_seconds: i64) -> i64 {
    #[cfg(unix)]
    {
        let time = unix_seconds as libc::time_t;
        // SAFETY: localtime_r writes only into the provided, zeroed struct.
        unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            if libc::localtime_r(&time, &mut tm).is_null() {
                0
            } else {
                tm.tm_gmtoff as i64
            }
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::FILETIME, Storage::FileSystem::FileTimeToLocalFileTime,
        };
        let value = (unix_seconds.max(0) as u64 * 1000 + FILETIME_UNIX_MS) * 10_000;
        let utc = FILETIME {
            dwLowDateTime: value as u32,
            dwHighDateTime: (value >> 32) as u32,
        };
        let mut local = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        // SAFETY: both pointers reference live FILETIME values.
        if unsafe { FileTimeToLocalFileTime(&utc, &mut local) } == 0 {
            return 0;
        }
        let local = (u64::from(local.dwHighDateTime) << 32) | u64::from(local.dwLowDateTime);
        (local as i64 - value as i64) / 10_000_000
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = unix_seconds;
        0
    }
}

/// Civil date from days since 1970-01-01 (proleptic Gregorian).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// Local hour and minute for today, otherwise the date as well.
pub fn time_label(unix_ms: u64, now_ms: u64) -> String {
    let local = |ms: u64| {
        let seconds = (ms / 1000) as i64;
        seconds + local_offset_seconds(seconds)
    };
    let (when, now) = (local(unix_ms), local(now_ms));
    let (minute, hour) = ((when / 60).rem_euclid(60), (when / 3600).rem_euclid(24));
    if when.div_euclid(86_400) == now.div_euclid(86_400) {
        format!("{hour:02}:{minute:02}")
    } else {
        let (year, month, day) = civil(when.div_euclid(86_400));
        format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::text as utf16_text;

    const OWN: u64 = 20;
    const PEER: u64 = 10;
    const STRANGER: u64 = 30;
    const NID: [u8; 16] = [0xab; 16];
    const NET_CHAT: u64 = 650_869_716_771_930_128;
    const PRIVATE_CHAT: u64 = 650_869_882_123_976_720;
    const MSG: u64 = 650_869_887_119_392_784;

    fn text16(tag: u32, value: &str) -> Vec<u8> {
        crate::protocol::textv(tag, value).unwrap()
    }
    fn node(rid: u64, name: &str, server: &str) -> Vec<u8> {
        let mut server: Vec<u8> = server.encode_utf16().flat_map(u16::to_be_bytes).collect();
        server.extend([0, 1]);
        tlv(
            0x1317,
            &[
                u64v(0x020001e1, rid),
                u32v(0x01000305, 0x1a00_0000 + rid as u32),
                text16(0x03000304, name),
                tlv(0x030001c9, &server),
                u32v(0x010003a0, 1),
            ]
            .concat(),
        )
    }
    fn message_with(
        id: u64,
        chat: u64,
        author: u64,
        text: Option<&str>,
        kind: u32,
        flags: u32,
        extra: &[u8],
    ) -> Vec<u8> {
        let mut body = [
            u64v(0x02000381, chat),
            u32v(0x01000382, kind),
            u64v(0x02000383, id),
            u64v(0x020001e1, author),
            u32v(0x01000387, flags),
        ]
        .concat();
        if let Some(text) = text {
            let mut value = text.as_bytes().to_vec();
            value.push(0);
            body.extend(tlv(0x0e000386, &value));
        }
        body.extend_from_slice(extra);
        tlv(0x1346, &body)
    }
    fn message() -> Vec<u8> {
        message_with(MSG, PRIVATE_CHAT, PEER, Some("olá ✓"), 0, 2, &[])
    }
    fn events(records: &[Vec<u8>]) -> Vec<u8> {
        [
            u32v(crate::protocol::SERVER_OP, 48),
            tlv(0x134c, &[u32v(0x010003a6, 1), records.concat()].concat()),
        ]
        .concat()
    }
    fn reply(request: u64, kind: u32, body: &[u8], error: u32) -> Vec<u8> {
        [
            u32v(crate::protocol::SERVER_OP, 47),
            tlv(
                0x1349,
                &[
                    u64v(0x02000340, request),
                    u32v(0x0100034a, request as u32),
                    u32v(0x010001d2, error),
                    tlv(0x1351, &[u32v(0x01000380, kind), body.to_vec()].concat()),
                ]
                .concat(),
            ),
        ]
        .concat()
    }
    fn private_record(last: u64, server: &str) -> Vec<u8> {
        tlv(
            0x1347,
            &[
                u64v(0x02000381, PRIVATE_CHAT),
                u64v(0x02000383, last),
                node(PEER, "peer", server),
            ]
            .concat(),
        )
    }
    fn snapshot(with_latest: bool) -> Vec<u8> {
        let mut network = [
            tlv(0x0d000309, &NID),
            u32v(0x0100030a, 2),
            text16(0x03000306, "fixture"),
            u64v(0x02000381, NET_CHAT),
        ]
        .concat();
        if with_latest {
            network.extend(u64v(0x02000383, MSG - 1));
        }
        [
            u32v(crate::protocol::SERVER_OP, 38),
            tlv(
                0x1316,
                &[
                    tlv(0x1315, &network),
                    node(PEER, "peer", "192.0.2.1"),
                    private_record(MSG - 2, ""),
                ]
                .concat(),
            ),
        ]
        .concat()
    }
    /// (request id, body fields) of a sent ChatCommand.
    fn decode_sent(packet: &[u8]) -> (u64, Vec<(u32, Vec<u8>)>) {
        let outer = records(field(&records(packet).unwrap(), 0x1348).unwrap()).unwrap();
        let body = records(field(&outer, 0x1352).unwrap()).unwrap();
        (
            int64(field(&outer, 0x02000340).unwrap()).unwrap(),
            body.iter().map(|r| (r.tag, r.value.to_vec())).collect(),
        )
    }
    fn value(fields: &[(u32, Vec<u8>)], tag: u32) -> &[u8] {
        &fields.iter().find(|(t, _)| *t == tag).unwrap().1
    }
    fn service() -> ChatService {
        let mut state = ChatState::new(OWN, "own");
        state.snapshot(&snapshot(true)).unwrap();
        ChatService::new(state, Instant::now())
    }
    fn results(service: &mut ChatService) -> Vec<ChatOutput> {
        std::iter::from_fn(|| service.next_output()).collect()
    }

    #[test]
    fn send_command_layout_uses_utf8_with_one_nul_terminator() {
        let mut command = ChatCommand::new(CommandKind::Send, PRIVATE_CHAT);
        command.local_id = 3;
        command.text = Some("olá".into());
        let packet = command.encode(7, 7).unwrap();
        assert_eq!(
            int32(field(&records(&packet).unwrap(), CLIENT_OP).unwrap()).unwrap(),
            48
        );
        let outer = records(field(&records(&packet).unwrap(), 0x1348).unwrap()).unwrap();
        assert_eq!(int32(field(&outer, 0x0100034a).unwrap()).unwrap(), 7);
        let (_, body) = decode_sent(&packet);
        assert_eq!(
            body.iter().map(|(tag, _)| *tag).collect::<Vec<_>>(),
            [0x01000380, 0x02000381, 0x01000384, 0x0e000386]
        );
        assert_eq!(value(&body, 0x0e000386), "olá\0".as_bytes());
    }

    #[test]
    fn history_command_uses_direction_and_a_four_byte_bool() {
        let mut command = ChatCommand::new(CommandKind::History, NET_CHAT);
        command.message_ids = vec![MSG];
        command.direction = Some(0);
        command.include = true;
        let (_, body) = command_fields(&command);
        assert_eq!(value(&body, 0x01000397), [0, 0, 0, 0]);
        assert_eq!(value(&body, 0x0b00039e), [0, 0, 0, 1]);
    }
    fn command_fields(command: &ChatCommand) -> (u64, Vec<(u32, Vec<u8>)>) {
        decode_sent(&command.encode(1, 1).unwrap())
    }

    #[test]
    fn invalid_text_and_lookups_are_rejected() {
        for text in ["", "a\0b", &"x".repeat(CHAT_TEXT_LIMIT + 1)] {
            let mut command = ChatCommand::new(CommandKind::Send, 1);
            command.local_id = 1;
            command.text = Some(text.into());
            assert!(command.encode(1, 1).is_err());
        }
        assert!(get_nodes(1, &(1..52).collect::<Vec<_>>()).is_err());
        assert!(get_nodes(1, &[]).is_err());
        assert!(ChatCommand::new(CommandKind::Typing, 1)
            .encode(0, 1)
            .is_err());
    }

    #[test]
    fn snowflake_and_filetime_clocks() {
        assert_eq!(time_ms(5 << 22), CHAT_EPOCH_MS + 5);
        assert_eq!(time_ms(now_id(CHAT_EPOCH_MS + 9)), CHAT_EPOCH_MS + 9);
        let filetime = (CHAT_EPOCH_MS + FILETIME_UNIX_MS) * 10_000;
        assert_eq!(
            filetime_ms(&filetime.to_be_bytes()).unwrap(),
            Some(CHAT_EPOCH_MS as i64)
        );
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(19_358), (2023, 1, 1));
    }

    #[test]
    fn events_cover_all_five_lists_and_order_new_private_chats_first() {
        let parsed = chat_events(&events(&[
            message(),
            private_record(MSG, ""),
            tlv(
                0x134a,
                &[
                    u64v(0x02000381, PRIVATE_CHAT),
                    u64v(0x02000383, MSG),
                    u32v(0x01000385, 3),
                ]
                .concat(),
            ),
            tlv(
                0x134b,
                &[u64v(0x02000381, PRIVATE_CHAT), u64v(0x020001e1, PEER)].concat(),
            ),
            tlv(0x1357, &u64v(0x02000381, PRIVATE_CHAT)),
        ]))
        .unwrap();
        assert!(
            matches!(&parsed[0], ChatEvent::PrivateChat(chat) if chat.peer.as_ref().unwrap().server.is_none())
        );
        assert!(matches!(&parsed[1], ChatEvent::Message(m) if m.text.as_deref() == Some("olá ✓")));
        assert!(matches!(parsed[2], ChatEvent::Status { status: 3, .. }));
        assert!(matches!(parsed[3], ChatEvent::Typing { rid: PEER, .. }));
        assert!(matches!(
            parsed[4],
            ChatEvent::ChatLeft {
                chat_id: PRIVATE_CHAT
            }
        ));
        let json = serde_json::to_value(&parsed[1]).unwrap();
        assert_eq!(json["event"], "message");
        assert_eq!(json["time_ms"], time_ms(MSG));
    }

    #[test]
    fn system_edit_and_delete_messages() {
        let stamp = tlv(
            0x04000389,
            &((CHAT_EPOCH_MS + FILETIME_UNIX_MS) * 10_000).to_be_bytes(),
        );
        let parse = |record: Vec<u8>| match chat_events(&events(&[record])).unwrap().remove(0) {
            ChatEvent::Message(message) => message,
            _ => unreachable!(),
        };
        let created = parse(message_with(
            MSG,
            PRIVATE_CHAT,
            PEER,
            None,
            1,
            2,
            &u64v(0x020001e1, OWN),
        ));
        assert_eq!(
            (created.kind, created.subject),
            (KIND_PRIVATE_CREATED, Some(OWN))
        );
        let edited = parse(message_with(
            MSG,
            PRIVATE_CHAT,
            PEER,
            Some("new"),
            0,
            0,
            &stamp,
        ));
        assert!(edited.edited && !edited.deleted);
        let deleted = parse(message_with(MSG, PRIVATE_CHAT, PEER, None, 0, 1, &stamp));
        assert!(deleted.deleted && !deleted.edited && deleted.text.is_none());
        let controls = parse(message_with(
            MSG,
            PRIVATE_CHAT,
            PEER,
            Some("a\r\nb\u{1b}[2J"),
            0,
            0,
            &[],
        ));
        assert_eq!(controls.text.as_deref(), Some("a\nb\u{fffd}[2J"));
    }

    #[test]
    fn reply_parsing_and_errors() {
        let parsed = chat_reply(&reply(4, 2, &u64v(0x02000383, MSG), 0)).unwrap();
        assert_eq!(
            (parsed.request_id, parsed.kind, parsed.message_ids),
            (4, Some(2), vec![MSG])
        );
        assert_eq!(chat_reply(&reply(5, 2, &[], 30)).unwrap().error, 30);
    }

    #[test]
    fn snapshot_private_chats_tolerate_an_empty_utf16_server_and_membership_still_parses() {
        let data = snapshot(false);
        let mut membership = crate::protocol::Membership {
            own_rid: OWN,
            ..Default::default()
        };
        membership.snapshot(&data).unwrap();
        assert_eq!(membership.peers[&PEER].name, "peer");
        assert_eq!(utf16_text(&[0, 1]).unwrap(), "");
        let mut state = ChatState::new(OWN, "own");
        state.snapshot(&data).unwrap();
        let network = state
            .find(&ChatTarget::Network("fixture".into()))
            .unwrap()
            .unwrap();
        assert_eq!((network.chat_id, network.last_message_id), (NET_CHAT, 0));
        let private = state.find(&ChatTarget::Rid(PEER)).unwrap().unwrap();
        assert_eq!(
            (private.chat_id, private.name.as_deref()),
            (PRIVATE_CHAT, Some("peer"))
        );
    }

    #[test]
    fn chat_state_dedup_edit_close_and_prune() {
        let mut state = ChatState::new(OWN, "own");
        state.snapshot(&snapshot(true)).unwrap();
        let upper = hex::encode_upper(NID);
        assert_eq!(
            state
                .find(&ChatTarget::Network(upper))
                .unwrap()
                .unwrap()
                .chat_id,
            NET_CHAT
        );
        let first = chat_events(&events(&[message()])).unwrap().remove(0);
        assert!(state.apply(&first));
        assert!(!state.apply(&first), "live/history overlap is a duplicate");
        let ChatEvent::Message(mut changed) = first else {
            unreachable!()
        };
        changed.text = Some("edited".into());
        changed.changed_ms = Some(1);
        assert!(state.apply(&ChatEvent::Message(changed)));
        assert_eq!(state.chat(PRIVATE_CHAT).unwrap().last_message_id, MSG);
        state.apply(&ChatEvent::ChatLeft {
            chat_id: PRIVATE_CHAT,
        });
        assert!(state.find(&ChatTarget::Rid(PEER)).unwrap().is_none());
        state.prune(|_| false);
        assert!(state.find(&ChatTarget::Network("fixture".into())).is_err());
        assert_eq!(state.history(PRIVATE_CHAT, 10).len(), 1);
    }

    #[test]
    fn first_private_message_opens_the_chat_then_sends() {
        let mut service = ChatService::new(ChatState::new(OWN, "own"), Instant::now());
        let now = Instant::now();
        service.request(
            Some(1),
            ChatRequest::Send {
                target: ChatTarget::Rid(PEER),
                text: "hello".into(),
            },
            now,
        );
        let packets = service.take_packets();
        let (request, body) = decode_sent(&packets[0]);
        assert_eq!(value(&body, 0x01000380), [0, 0, 0, 0]);
        let opened = [u64v(0x02000381, PRIVATE_CHAT), node(PEER, "peer", "")].concat();
        service
            .receive(47, &reply(request, 0, &opened, 0), now)
            .unwrap();
        let packets = service.take_packets();
        let (request, body) = decode_sent(&packets[0]);
        assert_eq!(value(&body, 0x01000380), [0, 0, 0, 2]);
        assert_eq!(value(&body, 0x02000381), PRIVATE_CHAT.to_be_bytes());
        assert!(results(&mut service).is_empty());
        let later = now + CHAT_SPACING;
        service
            .receive(47, &reply(request, 2, &u64v(0x02000383, MSG), 0), later)
            .unwrap();
        let outputs = results(&mut service);
        assert!(
            matches!(&outputs[0], ChatOutput::Result { id: 1, ok: true, data, .. } if data["message_id"] == MSG)
        );
        let entry = service.state.find(&ChatTarget::Rid(PEER)).unwrap().unwrap();
        assert_eq!(entry.name.as_deref(), Some("peer"));
    }

    #[test]
    fn flood_limit_is_paced_and_retried_in_order() {
        let mut service = service();
        let now = Instant::now();
        for (id, text) in [(1, "one"), (2, "two")] {
            service.request(
                Some(id),
                ChatRequest::Send {
                    target: ChatTarget::Network("fixture".into()),
                    text: text.into(),
                },
                now,
            );
        }
        let packets = service.take_packets();
        assert_eq!(packets.len(), 1, "the second send waits for spacing");
        let (request, _) = decode_sent(&packets[0]);
        service
            .receive(47, &reply(request, 2, &[], 30), now)
            .unwrap();
        service.tick(now + Duration::from_millis(1_999));
        assert!(service.take_packets().is_empty());
        let now = now + CHAT_SPACING;
        service.tick(now);
        let packets = service.take_packets();
        let (request, body) = decode_sent(&packets[0]);
        assert_eq!(value(&body, 0x0e000386), b"one\0", "retried first");
        service
            .receive(47, &reply(request, 2, &u64v(0x02000383, MSG), 0), now)
            .unwrap();
        service.tick(now + CHAT_SPACING);
        let (_, body) = decode_sent(&service.take_packets()[0]);
        assert_eq!(value(&body, 0x0e000386), b"two\0");
        assert!(matches!(
            &results(&mut service)[0],
            ChatOutput::Result {
                id: 1,
                ok: true,
                ..
            }
        ));
    }

    #[test]
    fn status_and_typing_complete_without_a_server_reply() {
        let mut service = service();
        let now = Instant::now();
        service.request(
            Some(1),
            ChatRequest::Typing {
                target: ChatTarget::Rid(PEER),
            },
            now,
        );
        service.request(
            Some(2),
            ChatRequest::Read {
                target: ChatTarget::Rid(PEER),
                message_id: None,
                delivered: false,
            },
            now,
        );
        let outputs = results(&mut service);
        assert!(outputs
            .iter()
            .all(|o| matches!(o, ChatOutput::Result { ok: true, .. })));
        let packets = service.take_packets();
        let (_, body) = decode_sent(&packets[1]);
        assert_eq!(value(&body, 0x01000380), [0, 0, 0, 10]);
        assert_eq!(value(&body, 0x01000385), [0, 0, 0, 3]);
        assert!(!service.busy());
    }

    #[test]
    fn history_anchors_at_now_without_a_latest_id_and_names_unknown_authors() {
        let mut state = ChatState::new(OWN, "own");
        state.snapshot(&snapshot(false)).unwrap();
        let mut service = ChatService::new(state, Instant::now());
        let now = Instant::now();
        service.request(
            Some(9),
            ChatRequest::History {
                target: ChatTarget::Network("fixture".into()),
                count: 10,
                before: None,
                after: None,
            },
            now,
        );
        let (request, body) = decode_sent(&service.take_packets()[0]);
        assert!(value(&body, 0x02000383) > &MSG.to_be_bytes()[..]);
        assert!(!body.iter().any(|(tag, _)| *tag == 0x0b00039e));
        service
            .receive(
                47,
                &reply(
                    request,
                    9,
                    &message_with(MSG, NET_CHAT, STRANGER, Some("hi"), 0, 0, &[]),
                    0,
                ),
                now,
            )
            .unwrap();
        let lookup = service.take_packets().remove(0);
        let lookup = records(field(&records(&lookup).unwrap(), 0x1358).unwrap()).unwrap();
        assert_eq!(
            int64(field(&lookup, 0x020001e1).unwrap()).unwrap(),
            STRANGER
        );
        let request = int64(field(&lookup, 0x02000340).unwrap()).unwrap();
        let nodes = [
            u32v(crate::protocol::SERVER_OP, 49),
            tlv(
                0x1359,
                &[
                    u64v(0x02000340, request),
                    u64v(0x0200030f, 0),
                    node(STRANGER, "stranger", ""),
                ]
                .concat(),
            ),
        ]
        .concat();
        service.receive(49, &nodes, now).unwrap();
        let outputs = results(&mut service);
        assert!(matches!(&outputs[0], ChatOutput::Result { id: 9, data, .. }
            if data["messages"][0]["author_name"] == "stranger"));
    }

    #[test]
    fn incoming_private_message_is_published_and_acknowledged_once() {
        let mut service = service();
        let now = Instant::now();
        for _ in 0..2 {
            service.receive(48, &events(&[message()]), now).unwrap();
        }
        let outputs = results(&mut service);
        assert_eq!(outputs.len(), 1);
        let ChatOutput::Event(event) = &outputs[0] else {
            unreachable!()
        };
        assert_eq!(
            (&event["author_name"], &event["own"], &event["chat_type"]),
            (&json!("peer"), &json!(false), &json!("private"))
        );
        let packets = service.take_packets();
        assert_eq!(packets.len(), 1);
        let (_, body) = decode_sent(&packets[0]);
        assert_eq!(value(&body, 0x01000380), [0, 0, 0, 10]);
        assert_eq!(value(&body, 0x01000385), [0, 0, 0, 2]);
    }

    #[test]
    fn unknown_targets_and_timeouts_fail_without_hanging() {
        let mut service = service();
        let now = Instant::now();
        for request in [
            ChatRequest::Send {
                target: ChatTarget::Network("missing".into()),
                text: "x".into(),
            },
            ChatRequest::Read {
                target: ChatTarget::Rid(STRANGER),
                message_id: None,
                delivered: false,
            },
            ChatRequest::Send {
                target: ChatTarget::Chat(1),
                text: "x".into(),
            },
            ChatRequest::Close {
                target: ChatTarget::Network("fixture".into()),
            },
        ] {
            service.request(Some(1), request, now);
        }
        assert!(service.take_packets().is_empty());
        assert_eq!(results(&mut service).len(), 4);
        service.request(
            Some(2),
            ChatRequest::Delete {
                target: ChatTarget::Chat(NET_CHAT),
                message_ids: vec![MSG],
            },
            now,
        );
        assert_eq!(service.take_packets().len(), 1);
        service.tick(now + CHAT_TIMEOUT);
        assert!(
            matches!(&results(&mut service)[0], ChatOutput::Result { id: 2, ok: false, message, .. } if message == "Chat request timed out")
        );
        assert!(!service.busy());
    }

    #[test]
    fn requests_round_trip_through_json() {
        let request = ChatRequest::History {
            target: ChatTarget::Network("Synthetic".into()),
            count: 5,
            before: Some(MSG),
            after: None,
        };
        let json = serde_json::to_string(&request).unwrap();
        assert_eq!(serde_json::from_str::<ChatRequest>(&json).unwrap(), request);
        let parsed: ChatRequest =
            serde_json::from_str(r#"{"action":"history","target":{"rid":5}}"#).unwrap();
        assert!(matches!(parsed, ChatRequest::History { count: 50, .. }));
    }
}
