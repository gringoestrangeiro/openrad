//! Chat page: network chats and private chats from the shared service.
//!
//! Requests and event polling run on backend threads; this module only keeps
//! bounded presentation state and renders it.
use super::{accent, badge, border, card, muted, primary, red, strong, surface, text};
use crate::backend::{Action, Backend, ChatNotice};
use eframe::egui::{self, Align, RichText, Stroke, Vec2};
use openrad::{
    chat::{
        time_label, unix_now_ms, ChatEntry, ChatMessage, ChatRequest, ChatTarget, ChatType,
        KIND_MEMBER_JOINED, KIND_MEMBER_LEFT, KIND_PRIVATE_CREATED, KIND_TEXT,
    },
    i18n::Language,
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::{Duration, Instant},
};

/// Messages kept per chat in the window; older ones reload from the server.
const UI_MESSAGE_LIMIT: usize = 300;
const RECEIPT_LIMIT: usize = 4096;
const TYPING_SHOWN: Duration = Duration::from_secs(6);
const TYPING_INTERVAL: Duration = Duration::from_secs(4);
const HISTORY_PAGE: u32 = 50;

#[derive(Default)]
pub(super) struct ChatPanel {
    own_rid: u64,
    chats: Vec<ChatEntry>,
    selected: Option<u64>,
    /// A peer chosen from the peer list whose private chat does not exist yet.
    draft_peer: Option<(u64, String)>,
    messages: HashMap<u64, BTreeMap<u64, ChatMessage>>,
    /// Latest status (2 delivered, 3 read) of our own messages.
    receipts: HashMap<u64, u32>,
    unread: HashMap<u64, u32>,
    typing: HashMap<u64, (String, Instant)>,
    draft: String,
    editing: Option<u64>,
    list_pending: bool,
    list_stale: bool,
    history_requested: HashSet<u64>,
    read_sent: HashMap<u64, u64>,
    last_typing: Option<Instant>,
    networks: Vec<String>,
    connected: bool,
    error: Option<String>,
}

fn message_from(value: &serde_json::Value) -> Option<ChatMessage> {
    serde_json::from_value(value.clone()).ok()
}

impl ChatPanel {
    fn request(&mut self, backend: &Backend, request: ChatRequest) {
        backend.send(Action::Chat(request));
    }
    pub(super) fn unread_total(&self) -> u32 {
        self.unread.values().sum()
    }
    /// Follow the connection and membership; the chat list reloads on change.
    pub(super) fn sync(&mut self, connected: bool, networks: &[openrad::protocol::Network]) {
        if connected != self.connected {
            self.connected = connected;
            self.list_stale = connected;
            self.history_requested.clear();
            self.typing.clear();
        }
        if networks.len() != self.networks.len()
            || networks
                .iter()
                .zip(&self.networks)
                .any(|(network, known)| &network.network_id != known)
        {
            self.networks = networks.iter().map(|n| n.network_id.clone()).collect();
            self.list_stale = connected;
        }
    }
    pub(super) fn select(&mut self, chat_id: u64) {
        self.selected = Some(chat_id);
        self.draft_peer = None;
        self.editing = None;
    }
    /// Open the private chat with a peer, or prepare one for the first message.
    pub(super) fn start_private(&mut self, rid: u64, name: &str) {
        self.editing = None;
        if let Some(chat) = self
            .chats
            .iter()
            .find(|c| c.kind == ChatType::Private && c.peer == Some(rid) && !c.closed)
        {
            self.selected = Some(chat.chat_id);
            self.draft_peer = None;
        } else {
            self.selected = None;
            self.draft_peer = Some((rid, name.to_owned()));
        }
    }
    fn store(&mut self, mut message: ChatMessage) {
        let log = self.messages.entry(message.chat_id).or_default();
        if message.author_name.is_none() {
            message.author_name = log
                .get(&message.message_id)
                .and_then(|old| old.author_name.clone());
        }
        log.insert(message.message_id, message);
        while log.len() > UI_MESSAGE_LIMIT {
            log.pop_first();
        }
    }
    /// Apply a backend notice; returns an error worth a notification.
    pub(super) fn handle(&mut self, notice: ChatNotice, viewing: bool) -> Option<String> {
        match notice {
            ChatNotice::Reply {
                request,
                ok,
                message,
                data,
            } => {
                if matches!(request, ChatRequest::List) {
                    self.list_pending = false;
                }
                if !ok {
                    if let ChatRequest::History {
                        target: ChatTarget::Chat(id),
                        ..
                    } = &request
                    {
                        self.history_requested.remove(id);
                    }
                    let quiet = matches!(
                        request,
                        ChatRequest::Typing { .. } | ChatRequest::Read { .. }
                    );
                    self.error = Some(message.clone());
                    return (!quiet).then_some(message);
                }
                self.error = None;
                match request {
                    ChatRequest::List => {
                        self.own_rid = data["rid"].as_u64().unwrap_or(self.own_rid);
                        self.chats =
                            serde_json::from_value(data["chats"].clone()).unwrap_or_default();
                        let known: HashSet<u64> = self.chats.iter().map(|c| c.chat_id).collect();
                        self.messages.retain(|id, _| known.contains(id));
                        self.unread.retain(|id, _| known.contains(id));
                        if self.selected.is_some_and(|id| !known.contains(&id)) {
                            self.selected = None;
                        }
                        if let Some((rid, name)) = self.draft_peer.clone() {
                            self.start_private(rid, &name);
                        }
                    }
                    ChatRequest::History { .. } => {
                        for message in data["messages"].as_array().into_iter().flatten() {
                            if let Some(message) = message_from(message) {
                                self.store(message);
                            }
                        }
                    }
                    ChatRequest::Send {
                        target: ChatTarget::Rid(_),
                        ..
                    }
                    | ChatRequest::Open { .. } => {
                        if let Some(id) = data["chat_id"].as_u64() {
                            self.selected = Some(id);
                            self.draft_peer = None;
                        }
                        self.list_stale = true;
                    }
                    ChatRequest::Close { .. } => self.list_stale = true,
                    _ => {}
                }
                None
            }
            ChatNotice::Events(events) => {
                for event in events {
                    self.event(&event, viewing);
                }
                None
            }
        }
    }
    fn event(&mut self, event: &serde_json::Value, viewing: bool) {
        let Some(chat_id) = event["chat_id"].as_u64() else {
            return;
        };
        match event["event"].as_str().unwrap_or_default() {
            "message" => {
                let Some(message) = message_from(event) else {
                    return;
                };
                let own = event["own"] == true;
                if let Some(chat) = self.chats.iter_mut().find(|c| c.chat_id == chat_id) {
                    chat.last_message_id = chat.last_message_id.max(message.message_id);
                } else {
                    self.list_stale = true;
                }
                let fresh = !self
                    .messages
                    .get(&chat_id)
                    .is_some_and(|log| log.contains_key(&message.message_id));
                if fresh
                    && !own
                    && message.kind == KIND_TEXT
                    && !message.deleted
                    && message.changed_ms.is_none()
                    && !(viewing && self.selected == Some(chat_id))
                {
                    *self.unread.entry(chat_id).or_default() += 1;
                }
                if !own {
                    self.typing.remove(&chat_id);
                }
                self.store(message);
            }
            "status" => {
                if let (Some(id), Some(status)) =
                    (event["message_id"].as_u64(), event["status"].as_u64())
                {
                    if self.receipts.len() >= RECEIPT_LIMIT {
                        self.receipts.clear();
                    }
                    let entry = self.receipts.entry(id).or_default();
                    *entry = (*entry).max(status as u32);
                }
            }
            "typing" if event["own"] != true => {
                let name = event["author_name"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("RID {}", event["rid"]));
                self.typing.insert(chat_id, (name, Instant::now()));
            }
            "private_chat" | "chat_left" => self.list_stale = true,
            _ => {}
        }
    }
    fn target(&self) -> Option<ChatTarget> {
        match (self.selected, &self.draft_peer) {
            (Some(id), _) => Some(ChatTarget::Chat(id)),
            (None, Some((rid, _))) => Some(ChatTarget::Rid(*rid)),
            _ => None,
        }
    }
    fn submit(&mut self, backend: &Backend) {
        let text = self.draft.trim().to_owned();
        let Some(target) = self.target() else { return };
        if text.is_empty() {
            return;
        }
        let request = match self.editing.take() {
            Some(message_id) => ChatRequest::Edit {
                target,
                message_id,
                text,
            },
            None => ChatRequest::Send { target, text },
        };
        self.draft.clear();
        self.request(backend, request);
    }
    fn author(&self, message: &ChatMessage, names: &dyn Fn(u64) -> Option<String>) -> String {
        message
            .author_name
            .clone()
            .or_else(|| names(message.author))
            .unwrap_or_else(|| format!("RID {}", message.author))
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        backend: &Backend,
        language: Language,
        names: &dyn Fn(u64) -> Option<String>,
    ) {
        if self.connected && self.list_stale && !self.list_pending {
            self.list_stale = false;
            self.list_pending = true;
            self.request(backend, ChatRequest::List);
        }
        if !self.connected {
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(
                    RichText::new(language.text("Connect to chat with your networks and peers."))
                        .color(muted()),
                );
            });
            return;
        }
        if let Some(error) = &self.error {
            ui.label(
                RichText::new(language.message(error))
                    .size(12.)
                    .color(red()),
            );
            ui.add_space(6.);
        }
        let height = (ui.ctx().content_rect().height() - 210.).clamp(300., 1400.);
        let narrow = ui.available_width() < 640.;
        let list_width = if narrow {
            ui.available_width()
        } else {
            (ui.available_width() * 0.3).clamp(190., 280.)
        };
        if narrow {
            self.chat_list(ui, language, list_width, 180.);
            ui.add_space(10.);
            let height = (height - 190.).max(300.);
            self.conversation(ui, backend, language, names, height);
        } else {
            ui.horizontal_top(|ui| {
                ui.vertical(|ui| self.chat_list(ui, language, list_width, height));
                ui.add_space(4.);
                ui.vertical(|ui| self.conversation(ui, backend, language, names, height));
            });
        }
    }

    fn chat_list(&mut self, ui: &mut egui::Ui, language: Language, width: f32, height: f32) {
        egui::Frame::new()
            .fill(surface())
            .stroke(Stroke::new(1., border()))
            .corner_radius(14)
            .inner_margin(10)
            .show(ui, |ui| {
                ui.set_width(width - 22.);
                ui.set_min_height(height - 22.);
                egui::ScrollArea::vertical()
                    .id_salt("chat-list")
                    .max_height(height - 22.)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        let mut network: Vec<&ChatEntry> = self
                            .chats
                            .iter()
                            .filter(|c| c.kind == ChatType::Network)
                            .collect();
                        network.sort_by(|a, b| a.name.cmp(&b.name));
                        let private: Vec<&ChatEntry> = self
                            .chats
                            .iter()
                            .filter(|c| c.kind == ChatType::Private)
                            .collect();
                        let mut clicked = None;
                        for (title, chats) in [
                            (language.text("NETWORK CHATS"), network),
                            (language.text("PRIVATE CHATS"), private),
                        ] {
                            ui.label(RichText::new(title).size(10.).color(muted()));
                            ui.add_space(2.);
                            if chats.is_empty() {
                                ui.label(
                                    RichText::new(language.text("None yet"))
                                        .size(12.)
                                        .color(muted()),
                                );
                            }
                            for chat in chats {
                                let name = chat.name.clone().unwrap_or_else(|| {
                                    chat.peer.map_or_else(
                                        || chat.chat_id.to_string(),
                                        |rid| format!("RID {rid}"),
                                    )
                                });
                                let label = match (chat.kind, chat.closed) {
                                    (ChatType::Network, _) => format!("# {name}"),
                                    (ChatType::Private, true) => {
                                        format!("{name} · {}", language.text("closed"))
                                    }
                                    (ChatType::Private, false) => name.clone(),
                                };
                                let unread = self.unread.get(&chat.chat_id).copied().unwrap_or(0);
                                let selected = self.selected == Some(chat.chat_id);
                                let (label, color) = match unread {
                                    0 if chat.closed => (label, muted()),
                                    0 => (label, text()),
                                    count => (format!("{label}  ({})", count.min(99)), accent()),
                                };
                                let response = ui
                                    .push_id(chat.chat_id, |ui| {
                                        ui.add(
                                            egui::Button::new(
                                                RichText::new(label).size(12.5).color(color),
                                            )
                                            .selected(selected)
                                            .frame_when_inactive(selected)
                                            .truncate()
                                            .min_size(Vec2::new(ui.available_width(), 28.)),
                                        )
                                    })
                                    .inner
                                    .on_hover_text(&name);
                                if response.clicked() {
                                    clicked = Some(chat.chat_id);
                                }
                            }
                            ui.add_space(10.);
                        }
                        if let Some((_, name)) = &self.draft_peer {
                            ui.label(
                                RichText::new(
                                    language.format("New chat with {name}", &[("name", name)]),
                                )
                                .size(12.)
                                .color(accent()),
                            );
                        }
                        if let Some(id) = clicked {
                            self.select(id);
                        }
                    });
            });
    }

    fn conversation(
        &mut self,
        ui: &mut egui::Ui,
        backend: &Backend,
        language: Language,
        names: &dyn Fn(u64) -> Option<String>,
        height: f32,
    ) {
        card().inner_margin(14).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_min_height(height - 28.);
            let entry = self
                .selected
                .and_then(|id| self.chats.iter().find(|c| c.chat_id == id))
                .cloned();
            if entry.is_none() && self.draft_peer.is_none() {
                ui.label(
                    RichText::new(
                        language.text(
                            "Select a chat, or use Message on a peer to start a private chat.",
                        ),
                    )
                    .color(muted()),
                );
                return;
            }
            let title = match (&entry, &self.draft_peer) {
                (Some(chat), _) => chat
                    .name
                    .clone()
                    .unwrap_or_else(|| chat.chat_id.to_string()),
                (None, Some((_, name))) => name.clone(),
                _ => String::new(),
            };
            let private = entry
                .as_ref()
                .is_none_or(|chat| chat.kind == ChatType::Private);
            ui.horizontal(|ui| {
                ui.add(
                    egui::Label::new(RichText::new(&title).size(17.).color(strong())).truncate(),
                );
                badge(
                    ui,
                    language.text(if private {
                        "Private chat"
                    } else {
                        "Network chat"
                    }),
                    muted(),
                );
                if let Some(chat) = &entry {
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        if chat.kind == ChatType::Private
                            && !chat.closed
                            && ui.small_button(language.text("Close chat")).clicked()
                        {
                            self.request(
                                backend,
                                ChatRequest::Close {
                                    target: ChatTarget::Chat(chat.chat_id),
                                },
                            );
                        }
                        let oldest = self
                            .messages
                            .get(&chat.chat_id)
                            .and_then(|log| log.keys().next().copied());
                        if let Some(oldest) = oldest {
                            if ui.small_button(language.text("Load older")).clicked() {
                                self.request(
                                    backend,
                                    ChatRequest::History {
                                        target: ChatTarget::Chat(chat.chat_id),
                                        count: HISTORY_PAGE,
                                        before: Some(oldest),
                                        after: None,
                                    },
                                );
                            }
                        }
                    });
                }
            });
            ui.separator();
            if let Some(chat) = &entry {
                let id = chat.chat_id;
                if self.history_requested.insert(id) {
                    self.request(
                        backend,
                        ChatRequest::History {
                            target: ChatTarget::Chat(id),
                            count: HISTORY_PAGE,
                            before: None,
                            after: None,
                        },
                    );
                }
                self.unread.remove(&id);
                // Read receipts for the newest message from the peer.
                let newest = self.messages.get(&id).and_then(|log| {
                    log.values()
                        .rev()
                        .find(|m| m.author != self.own_rid && m.kind == KIND_TEXT)
                        .map(|m| m.message_id)
                });
                if let Some(newest) = newest.filter(|_| chat.kind == ChatType::Private) {
                    if self.read_sent.get(&id) != Some(&newest) && !chat.closed {
                        self.read_sent.insert(id, newest);
                        self.request(
                            backend,
                            ChatRequest::Read {
                                target: ChatTarget::Chat(id),
                                message_id: Some(newest),
                                delivered: false,
                            },
                        );
                    }
                }
            }
            let messages: Vec<ChatMessage> = entry
                .as_ref()
                .and_then(|chat| self.messages.get(&chat.chat_id))
                .map(|log| log.values().cloned().collect())
                .unwrap_or_default();
            let now = unix_now_ms();
            let mut action = None;
            egui::ScrollArea::vertical()
                .id_salt(("chat-messages", self.selected))
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .max_height((height - 150.).max(140.))
                .show(ui, |ui| {
                    if messages.is_empty() {
                        ui.label(
                            RichText::new(language.text("No messages yet. Say hello!"))
                                .color(muted()),
                        );
                    }
                    for message in &messages {
                        if let Some(clicked) = self.message_row(ui, message, language, names, now) {
                            action = Some(clicked);
                        }
                    }
                });
            match action {
                Some(RowAction::Edit(message)) => {
                    self.editing = Some(message.message_id);
                    self.draft = message.text.unwrap_or_default();
                }
                Some(RowAction::Delete(message)) => self.request(
                    backend,
                    ChatRequest::Delete {
                        target: ChatTarget::Chat(message.chat_id),
                        message_ids: vec![message.message_id],
                    },
                ),
                None => {}
            }
            let typing = self
                .selected
                .and_then(|id| self.typing.get(&id))
                .filter(|(_, at)| at.elapsed() < TYPING_SHOWN)
                .map(|(name, _)| name.clone());
            ui.add_space(4.);
            ui.label(
                RichText::new(typing.map_or_else(String::new, |name| {
                    language.format("{name} is typing…", &[("name", &name)])
                }))
                .size(11.)
                .color(muted()),
            );
            if typing_visible(&self.typing) {
                ui.ctx().request_repaint_after(Duration::from_secs(1));
            }
            let closed = entry.as_ref().is_some_and(|chat| chat.closed);
            if closed {
                ui.label(
                    RichText::new(
                        language.text("This private chat is closed. Sending a message reopens it."),
                    )
                    .size(11.)
                    .color(muted()),
                );
            }
            if self.editing.is_some() {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(language.text("Editing your message"))
                            .size(11.)
                            .color(accent()),
                    );
                    if ui.small_button(language.text("Cancel")).clicked() {
                        self.editing = None;
                        self.draft.clear();
                    }
                });
            }
            let compose = Vec2::new(ui.available_width(), 36.);
            let layout = egui::Layout::right_to_left(Align::Center);
            ui.allocate_ui_with_layout(compose, layout, |ui| {
                let label = language.text(if self.editing.is_some() {
                    "Save"
                } else {
                    "Send"
                });
                let clicked = ui
                    .add_enabled(!self.draft.trim().is_empty(), primary(label))
                    .clicked();
                let response = ui.add(
                    egui::TextEdit::singleline(&mut self.draft)
                        .hint_text(language.text("Write a message…"))
                        .char_limit(openrad::chat::CHAT_TEXT_LIMIT / 4)
                        .desired_width(ui.available_width()),
                );
                if response.changed()
                    && !self.draft.is_empty()
                    && self.selected.is_some()
                    && self
                        .last_typing
                        .is_none_or(|at| at.elapsed() >= TYPING_INTERVAL)
                {
                    self.last_typing = Some(Instant::now());
                    if let Some(target) = self.target() {
                        self.request(backend, ChatRequest::Typing { target });
                    }
                }
                let enter = response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if enter || clicked {
                    self.submit(backend);
                    response.request_focus();
                }
            });
        });
    }

    fn message_row(
        &self,
        ui: &mut egui::Ui,
        message: &ChatMessage,
        language: Language,
        names: &dyn Fn(u64) -> Option<String>,
        now: u64,
    ) -> Option<RowAction> {
        let own = message.author == self.own_rid;
        let author = if own {
            language.text("You").to_owned()
        } else {
            self.author(message, names)
        };
        let time = time_label(message.time_ms, now);
        let system = match message.kind {
            KIND_PRIVATE_CREATED => Some(language.text("Private chat started").to_owned()),
            KIND_MEMBER_LEFT => Some(language.format("{name} left", &[("name", &author)])),
            KIND_MEMBER_JOINED => Some(language.format("{name} joined", &[("name", &author)])),
            _ => None,
        };
        if let Some(system) = system {
            ui.label(
                RichText::new(format!("{time} · {system}"))
                    .size(11.)
                    .italics()
                    .color(muted()),
            );
            ui.add_space(4.);
            return None;
        }
        let mut action = None;
        ui.push_id(message.message_id, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().interact_size.y = 16.;
                ui.label(RichText::new(&author).size(12.5).strong().color(if own {
                    accent()
                } else {
                    strong()
                }));
                ui.label(RichText::new(&time).size(11.).color(muted()));
                if message.edited {
                    ui.label(
                        RichText::new(language.text("edited"))
                            .size(11.)
                            .italics()
                            .color(muted()),
                    );
                }
                if own && !message.deleted {
                    match self.receipts.get(&message.message_id) {
                        Some(3) => {
                            ui.label(
                                RichText::new(language.text("Read"))
                                    .size(11.)
                                    .color(muted()),
                            );
                        }
                        Some(2) => {
                            ui.label(
                                RichText::new(language.text("Delivered"))
                                    .size(11.)
                                    .color(muted()),
                            );
                        }
                        _ => {}
                    }
                    let link = |label: &str| {
                        egui::Button::new(RichText::new(label).size(11.).color(muted()))
                            .frame(false)
                            .small()
                    };
                    if ui.add(link(language.text("Edit"))).clicked() {
                        action = Some(RowAction::Edit(message.clone()));
                    }
                    if ui.add(link(language.text("Delete"))).clicked() {
                        action = Some(RowAction::Delete(message.clone()));
                    }
                }
            });
            if message.deleted {
                ui.label(
                    RichText::new(language.text("Message deleted"))
                        .size(13.)
                        .italics()
                        .color(muted()),
                );
            } else {
                ui.add(
                    egui::Label::new(
                        RichText::new(message.text.as_deref().unwrap_or_default())
                            .size(13.5)
                            .color(text()),
                    )
                    .wrap(),
                );
            }
        });
        ui.add_space(6.);
        action
    }
}

enum RowAction {
    Edit(ChatMessage),
    Delete(ChatMessage),
}

fn typing_visible(typing: &HashMap<u64, (String, Instant)>) -> bool {
    typing.values().any(|(_, at)| at.elapsed() < TYPING_SHOWN)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn message(id: u64, chat: u64, author: u64, text: &str) -> serde_json::Value {
        json!({
            "event": "message", "chat_id": chat, "message_id": id, "kind": 0,
            "author": author, "text": text, "time_ms": openrad::chat::time_ms(id),
            "deleted": false, "edited": false, "own": author == 1, "author_name": "Synthetic",
        })
    }

    #[test]
    fn events_count_unread_only_for_other_chats_and_edits_replace_text() {
        let mut panel = ChatPanel {
            own_rid: 1,
            connected: true,
            ..Default::default()
        };
        panel.chats = vec![ChatEntry {
            chat_id: 7,
            kind: ChatType::Network,
            name: Some("Synthetic".into()),
            network_id: Some("ab".repeat(16)),
            peer: None,
            last_message_id: 0,
            closed: false,
        }];
        panel.handle(
            ChatNotice::Events(vec![
                message(1 << 22, 7, 2, "hi"),
                message(2 << 22, 7, 1, "mine"),
            ]),
            false,
        );
        assert_eq!(panel.unread_total(), 1);
        let mut edited = message(1 << 22, 7, 2, "hi (edited)");
        edited["edited"] = json!(true);
        panel.handle(ChatNotice::Events(vec![edited]), false);
        assert_eq!(panel.unread_total(), 1, "an edit is not a new message");
        assert_eq!(
            panel.messages[&7][&(1 << 22)].text.as_deref(),
            Some("hi (edited)")
        );
        panel.selected = Some(7);
        panel.handle(
            ChatNotice::Events(vec![message(3 << 22, 7, 2, "seen")]),
            true,
        );
        assert_eq!(panel.unread_total(), 1, "the open chat is read");
        assert_eq!(panel.chats[0].last_message_id, 3 << 22);
    }

    #[test]
    fn a_peer_without_a_chat_becomes_a_draft_until_the_first_send_returns_its_chat() {
        let mut panel = ChatPanel::default();
        panel.start_private(5, "Synthetic peer");
        assert_eq!(panel.target(), Some(ChatTarget::Rid(5)));
        panel.handle(
            ChatNotice::Reply {
                request: ChatRequest::Send {
                    target: ChatTarget::Rid(5),
                    text: "hello".into(),
                },
                ok: true,
                message: "Message sent".into(),
                data: json!({"chat_id": 9, "message_id": 4 << 22}),
            },
            true,
        );
        assert_eq!(panel.target(), Some(ChatTarget::Chat(9)));
        assert!(panel.list_stale, "the new chat is listed after a reload");
    }
}
