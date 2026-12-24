#![recursion_limit = "256"]

#[cfg(not(unix))]
compile_error!("Maternix requires Unix profile permissions.");

mod attachments;
mod completion;
mod editor;
mod matrix;
mod message_action;
mod notification;
mod oauth;
mod paste;
mod preview;
mod raw_event;
mod receipts;
mod rich_text;
mod room_picker;
mod slash;
mod slash_hints;
mod slash_messages;
mod slash_permissions;
mod slash_rooms;
mod slash_security;
mod slash_ui;
mod store;
mod verification;
mod view;

use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use anyhow::{Context, Result};
use base64::Engine as _;
use completion::{Completion, Member};
use editor::{Editor, Secret};
use matrix::{Command, Connection, Entries, Room, Selection};
use matrix_sdk::ruma::{OwnedDeviceId, OwnedEventId, OwnedMxcUri, OwnedRoomId, OwnedUserId};
use matrix_sdk_ui::timeline::TimelineEventItemId;
use room_picker::{Outcome as PickerOutcome, RoomPicker};
use store::{AuthMethod, SendKey};
use tern_sdk::{
    Font, Input, Options, Session, SurfaceOptions,
    wire::{Event, RevealAt, ScrollBy, feature},
};
use tokio::sync::{mpsc, oneshot, watch};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Field {
    Homeserver,
    Username,
    Password,
    Callback,
    Recovery,
    RoomPicker,
    SlashSecret,
    SlashPath,
    GlobalCommand,
    Compose(u64),
}

impl Field {
    fn id(self) -> Cow<'static, str> {
        match self {
            Self::Homeserver => "main.signin.homeserver".into(),
            Self::Username => "main.signin.username".into(),
            Self::Password => "main.signin.password".into(),
            Self::Callback => "main.browser.callback".into(),
            Self::Recovery => "layer.settings.recovery.key".into(),
            Self::RoomPicker => "layer.room-picker.query".into(),
            Self::SlashSecret => "layer.slash-dialog.secret".into(),
            Self::SlashPath => "layer.slash-dialog.path".into(),
            Self::GlobalCommand => "dock.global-command.entry".into(),
            Self::Compose(generation) => format!("dock.composer.editor-{generation}").into(),
        }
    }
}

#[derive(Clone)]
pub(crate) enum Msg {
    Focus(Field),
    Edit(Field),
    Login,
    Browser,
    SubmitCallback,
    CancelBrowser,
    Restore,
    Open(OwnedRoomId),
    BrowseRooms,
    OpenRoomPicker,
    CloseRoomPicker,
    HighlightRoom(String),
    PickRoom(String),
    Complete(Field, String),
    ToggleSendKey,
    Send(u64),
    RemoveAttachment(u64, u64),
    SubmitSlashDialog,
    CloseSlashDialog,
    RunGlobalCommand,
    OpenImage(u64, String),
    CloseImage,
    Message(u64, Arc<str>, message_action::MessageAction),
    CancelReply(u64),
    History,
    RetrySend(TimelineEventItemId),
    OpenSettings,
    CloseSettings,
    RefreshDevices,
    Verify(OwnedDeviceId),
    Accept(u64),
    Confirm(u64),
    Cancel(u64),
    Recover,
}

#[derive(Default)]
pub(crate) struct Login {
    homeserver: Editor,
    username: Editor,
    password: Secret,
    retry_restore: bool,
    reauth: Option<AuthMethod>,
    browser: Option<BrowserLogin>,
}

#[derive(Default)]
struct BrowserLogin {
    url: Option<url::Url>,
    callback: Secret,
    submitting: bool,
}

#[derive(Default)]
pub(crate) struct Draft {
    editor: Editor,
    attachments: Vec<attachments::Pending>,
    next_attachment: u64,
    reading_files: bool,
    sending: bool,
    reply: Option<ReplyTarget>,
    editing: Option<message_action::MessageEdit>,
    mentions: BTreeSet<OwnedUserId>,
}

struct ReplyTarget {
    event: OwnedEventId,
    author: String,
    excerpt: String,
}

struct ImageBlob {
    id: String,
    original: bool,
}

struct ImageViewer {
    key: String,
    uri: OwnedMxcUri,
    filename: String,
    state: ImageState,
}

enum ImageState {
    Loading(oneshot::Receiver<Result<matrix::Preview, &'static str>>),
    Ready(String),
    Failed(&'static str),
}

impl ImageViewer {
    fn update(&mut self, publish: impl FnOnce(matrix::Preview) -> Option<String>) -> bool {
        let ImageState::Loading(rx) = &mut self.state else {
            return false;
        };
        self.state = match rx.try_recv() {
            Err(oneshot::error::TryRecvError::Empty) => return false,
            Err(oneshot::error::TryRecvError::Closed) => ImageState::Failed("Download cancelled."),
            Ok(Err(reason)) => ImageState::Failed(reason),
            Ok(Ok(preview)) => match publish(preview) {
                Some(id) => ImageState::Ready(id),
                None => ImageState::Failed("Could not display the original image."),
            },
        };
        true
    }
}

pub(crate) struct Selected {
    token: Selection,
    entries: Option<Entries>,
    members: Vec<Member>,
    loading_members: bool,
    permissions: Option<slash_permissions::RoomPermissions>,
    previews: HashMap<String, (OwnedMxcUri, Option<ImageBlob>)>,
    viewer: Option<ImageViewer>,
    avatars: HashMap<OwnedMxcUri, String>,
    loading_history: bool,
    history_error: Option<&'static str>,
    scroll: Option<ScrollBy>,
    start_reached: bool,
    reader: TimelineReader,
    read: receipts::ReadState,
    target: Option<OwnedEventId>,
}

fn current_image<'a>(
    entries: &'a Entries,
    key: &str,
    uri: &matrix_sdk::ruma::MxcUri,
) -> Option<&'a matrix_sdk::ruma::events::room::message::ImageMessageEventContent> {
    entries
        .iter()
        .find(|item| item.unique_id().0 == key)
        .and_then(|item| matrix::image(item))
        .filter(|image| preview::uri(&image.source) == uri)
}

impl Selected {
    fn can_load_history(&self) -> bool {
        !self.loading_history && !self.start_reached && self.entries.is_some()
    }

    fn slash_sender(
        &self,
        name: &str,
        args: &str,
        selected: Option<&matrix_sdk::ruma::EventId>,
    ) -> Option<&matrix_sdk::ruma::UserId> {
        if name != "redact" {
            return None;
        }
        let event = match args.split_whitespace().next() {
            Some(id) if id.starts_with('$') => <&matrix_sdk::ruma::EventId>::try_from(id).ok(),
            _ => selected,
        }?;
        self.entries
            .as_ref()?
            .iter()
            .filter_map(|item| item.as_event())
            .find(|item| item.event_id() == Some(event))
            .map(|item| item.sender())
    }
}

enum TimelineReveal {
    Selection,
    Anchor(String),
}

#[derive(Default)]
struct TimelineReader {
    key: Option<String>,
    reveal: Option<TimelineReveal>,
    // None until a scroll report: older terminals only have the keyboard cursor.
    at_top: Option<bool>,
}

impl TimelineReader {
    // True only when an upward step runs out of loaded messages.
    fn step<'a>(&mut self, mut keys: impl Iterator<Item = &'a str>, older: bool) -> bool {
        let mut previous = None;
        while let Some(key) = keys.next() {
            if self.key.as_deref() == Some(key) {
                if let Some(next) = if older { previous } else { keys.next() } {
                    self.select(next);
                    return false;
                }
                return older;
            }
            previous = Some(key);
        }
        if let Some(latest) = previous {
            self.select(latest);
            false
        } else {
            older
        }
    }

    fn select(&mut self, key: &str) {
        self.key = Some(key.to_owned());
        self.reveal = Some(TimelineReveal::Selection);
        self.at_top = None;
    }

    fn update<'a>(
        &mut self,
        mut before: impl Iterator<Item = &'a str>,
        mut after: impl Iterator<Item = &'a str>,
        reading: bool,
    ) {
        // Native anchoring handles every offset except zero. Preserve the
        // previously visible first message, not the keyboard selection.
        let first = match self.at_top {
            Some(true) => before.next(),
            None if reading => self
                .key
                .as_deref()
                .filter(|&key| before.next() == Some(key)),
            _ => return,
        };
        if let Some(key) = first
            && after.next().is_some_and(|head| head != key)
            && after.any(|entry| entry == key)
        {
            self.reveal = Some(TimelineReveal::Anchor(key.to_owned()));
            self.at_top = Some(false);
        }
    }
}

fn message_keys(entries: &Entries) -> impl DoubleEndedIterator<Item = &str> {
    entries
        .iter()
        .filter_map(|item| matrix::entry(item).map(|entry| entry.key))
}

#[derive(Default)]
struct Settings {
    recovery: Secret,
    editing_key: bool,
}

pub(crate) struct Chat {
    user: String,
    connection: Connection,
    rooms: Arc<Vec<Room>>,
    room_avatars: HashMap<OwnedMxcUri, Option<String>>,
    selected: Option<Selected>,
    drafts: HashMap<OwnedRoomId, Draft>,
    global_command: Draft,
    browsing_rooms: bool,
    settings: Option<Settings>,
    security: mpsc::Sender<verification::Command>,
    security_state: watch::Receiver<verification::Snapshot>,
}

pub(crate) struct App {
    tx: mpsc::Sender<Command>,
    chat: Option<Chat>,
    login: Login,
    room_picker: Option<RoomPicker>,
    native_attachments: bool,
    completion: Completion,
    slash_dialog: Option<slash_ui::Dialog>,
    clipboard: Option<String>,
    notifications: notification::Inbox,
    quitting: bool,
    busy: bool,
    notice: Option<String>,
    focused: Option<Field>,
    shortcut_notice: Option<&'static str>,
    focus_pending: bool,
    send_key: SendKey,
    time_zone: jiff::tz::TimeZone,
    hour12: bool,
    pane_visible: bool,
    columns: u32,
    styles: bool,
    native_messages: bool,
    avatars: bool,
    images: bool,
    hide_image_previews: bool,
    markdown_input: bool,
    show_room_sidebar: bool,
    generation: u64,
}

impl App {
    fn focus(&mut self, field: Option<Field>) {
        self.completion = Completion::default();
        self.focused = field;
        self.focus_pending = true;
    }

    fn narrow(&self) -> bool {
        self.columns < 88
    }

    fn show_room_list(&self, chat: &Chat) -> bool {
        chat.selected.is_none() || (self.narrow() && chat.browsing_rooms)
    }

    fn resize(&mut self, columns: u32) {
        let was_narrow = self.narrow();
        self.columns = columns;
        if was_narrow != self.narrow()
            && let Some(chat) = self.chat.as_ref()
            && chat.browsing_rooms
            && let Some(selected) = chat.selected.as_ref().filter(|s| s.entries.is_some())
        {
            self.focus((!self.narrow()).then_some(Field::Compose(selected.token.generation)));
        }
    }

    fn timeline_scroll(&mut self, surface: &str, event: &Event) -> bool {
        if event.name() != "scroll" || event.sf() != Some(surface) || self.timeline_obscured() {
            return false;
        }
        let narrow = self.narrow();
        let Some(selected) = self
            .chat
            .as_mut()
            .filter(|chat| !(narrow && chat.browsing_rooms))
            .and_then(|chat| chat.selected.as_mut())
        else {
            return false;
        };
        if event.id() != Some(view::timeline_id(selected.token.generation).as_str()) {
            return false;
        }
        let Some(value) = event.raw().get("value") else {
            return false;
        };
        let (Some(top), Some(view), Some(content)) = (
            value["top"].as_f64(),
            value["view"]["h"].as_f64(),
            value["content"]["h"].as_f64(),
        ) else {
            return false;
        };
        if top < 0.0 || view <= 0.0 {
            return false;
        }
        // Scroll positions can be fractional while viewport and content
        // heights round to CSS pixels. Ignore programmatic jumps to the end.
        let at_end = content - view - top <= 1.0;
        selected.reader.at_top = Some(top == 0.0 && !at_end);
        selected.read.at_end = at_end;
        if at_end
            || top >= 200.0
            || !selected.can_load_history()
            || selected.history_error.is_some()
        {
            return false;
        }
        self.action(Msg::History);
        true
    }

    fn take_timeline_scroll(&mut self) -> Option<(String, ScrollBy)> {
        let narrow = self.narrow();
        let chat = self.chat.as_mut()?;
        let selected = chat.selected.as_mut()?;
        let by = selected.scroll.take()?;
        if narrow && chat.browsing_rooms {
            return None;
        }
        selected.read.at_end = by == ScrollBy::End;
        if matches!(by, ScrollBy::PageDown | ScrollBy::End) {
            selected.reader.at_top = Some(false);
            selected.reader.reveal = None;
        }
        Some((view::timeline_id(selected.token.generation), by))
    }

    fn take_timeline_reveal(&mut self) -> Option<(String, RevealAt)> {
        let narrow = self.narrow();
        let chat = self.chat.as_mut()?;
        let selected = chat.selected.as_mut()?;
        let reveal = selected.reader.reveal.take()?;
        if narrow && chat.browsing_rooms {
            return None;
        }
        let (key, at) = match &reveal {
            TimelineReveal::Anchor(key) => (key.as_str(), RevealAt::Start),
            TimelineReveal::Selection if self.focused.is_none() => {
                (selected.reader.key.as_deref()?, RevealAt::Nearest)
            }
            TimelineReveal::Selection => return None,
        };
        if at == RevealAt::Start
            || selected
                .entries
                .as_ref()
                .and_then(|entries| message_keys(entries).next_back())
                != Some(key)
        {
            selected.read.at_end = false;
        }
        let generation = selected.token.generation;
        let timeline = view::timeline_id(generation);
        let key = view::message_key(generation, key);
        Some((format!("{timeline}.{key}"), at))
    }

    fn queue(&mut self, command: Command) -> bool {
        if self.tx.try_send(command).is_ok() {
            self.notice = None;
            true
        } else {
            self.notice = Some("Matrix is busy. Try again.".into());
            false
        }
    }

    fn open(&mut self, room: OwnedRoomId) {
        self.open_room(room, None, false);
    }

    fn open_room(&mut self, room: OwnedRoomId, target: Option<OwnedEventId>, force: bool) {
        let Some(chat) = self.chat.as_ref() else {
            return;
        };
        if chat.settings.is_some() || !chat.rooms.iter().any(|r| r.id == room) {
            return;
        }
        if let Some(selected) = chat
            .selected
            .as_ref()
            .filter(|s| !force && s.token.room == room && s.entries.is_some() && s.target == target)
        {
            let generation = selected.token.generation;
            self.chat.as_mut().unwrap().browsing_rooms = false;
            self.focus(Some(Field::Compose(generation)));
            return;
        }
        self.generation += 1;
        let token = Selection {
            room,
            generation: self.generation,
        };
        if self.queue(Command::Open(token.clone(), target.clone())) {
            let chat = self.chat.as_mut().unwrap();
            chat.browsing_rooms = false;
            chat.selected = Some(Selected {
                token,
                entries: None,
                members: Vec::new(),
                loading_members: false,
                permissions: None,
                previews: HashMap::new(),
                viewer: None,
                avatars: HashMap::new(),
                loading_history: false,
                history_error: None,
                scroll: None,
                start_reached: false,
                reader: TimelineReader::default(),
                read: receipts::ReadState::default(),
                target,
            });
            self.focus(None);
        }
    }

    fn timeline_obscured(&self) -> bool {
        self.slash_dialog.is_some()
            || self.room_picker.is_some()
            || self.viewer().is_some()
            || self
                .chat
                .as_ref()
                .is_some_and(|chat| chat.settings.is_some())
    }

    fn viewer(&self) -> Option<&ImageViewer> {
        self.chat.as_ref()?.selected.as_ref()?.viewer.as_ref()
    }

    fn open_image(&mut self, generation: u64, key: String) {
        let Some(selected) = self.chat.as_mut().and_then(|chat| chat.selected.as_mut()) else {
            return;
        };
        if selected.token.generation != generation || self.hide_image_previews {
            return;
        }
        let Some((
            uri,
            Some(ImageBlob {
                original: false, ..
            }),
        )) = selected.previews.get(&key)
        else {
            return;
        };
        let Some(image) = selected
            .entries
            .as_ref()
            .and_then(|entries| current_image(entries, &key, uri))
        else {
            return;
        };
        let (tx, rx) = oneshot::channel();
        if self
            .tx
            .try_send(Command::Original(matrix::original_request(image), tx))
            .is_err()
        {
            self.notice = Some("Matrix is busy. Try again.".into());
            return;
        }
        selected.viewer = Some(ImageViewer {
            key,
            uri: uri.clone(),
            filename: image.filename().to_owned(),
            state: ImageState::Loading(rx),
        });
        self.focus_pending = true;
    }

    fn close_room_picker(&mut self) {
        if self.room_picker.take().is_some() {
            self.focus_pending = true;
        }
    }

    fn cancel_reply(&mut self, generation: u64) -> bool {
        let Some(chat) = self.chat.as_mut() else {
            return false;
        };
        let Some(selected) = chat
            .selected
            .as_ref()
            .filter(|s| s.token.generation == generation)
        else {
            return false;
        };
        chat.drafts
            .get_mut(&selected.token.room)
            .filter(|draft| !draft.sending)
            .is_some_and(|draft| draft.finish_edit() || draft.reply.take().is_some())
    }

    fn event(
        &mut self,
        event: matrix::Event,
        mut publish: impl FnMut(matrix::Preview) -> Option<String>,
    ) {
        let narrow = self.narrow();
        use matrix::Event::*;
        match event {
            Login {
                error,
                retry_restore,
                prefill,
                reauth,
            } => {
                self.close_slash_dialog();
                self.notifications.clear();
                self.chat = None;
                self.close_room_picker();
                self.busy = false;
                self.notice = error;
                self.login.retry_restore = retry_restore;
                self.login.reauth = reauth;
                self.login.browser = None;
                if let Some((homeserver, username)) = prefill {
                    self.login.homeserver = Editor {
                        cursor: homeserver.encode_utf16().count(),
                        text: homeserver,
                    };
                    self.login.username = Editor {
                        cursor: username.encode_utf16().count(),
                        text: username,
                    };
                    self.focus(Some(if reauth == Some(AuthMethod::Browser) {
                        Field::Homeserver
                    } else {
                        Field::Password
                    }));
                } else {
                    self.focus(Some(Field::Homeserver));
                }
            }
            BrowserLink(url) => {
                if let Some(browser) = &mut self.login.browser {
                    browser.url = Some(url);
                    self.focus(Some(Field::Callback));
                }
            }
            BrowserRejected(error) => {
                if let Some(browser) = &mut self.login.browser {
                    browser.submitting = false;
                    self.notice = Some(error);
                    self.focus(Some(Field::Callback));
                }
            }
            BrowserFinishing => {
                self.login.browser = None;
                self.notice = None;
                self.focus(None);
            }
            Ready {
                user,
                security,
                security_state,
            } => {
                self.notice = None;
                self.busy = false;
                self.login.browser = None;
                self.chat = Some(Chat {
                    user,
                    connection: matrix::Connection::Syncing,
                    rooms: Arc::default(),
                    room_avatars: HashMap::new(),
                    selected: None,
                    drafts: HashMap::new(),
                    global_command: Draft::default(),
                    browsing_rooms: false,
                    settings: None,
                    security,
                    security_state,
                });
                self.focus(None);
            }
            Connection(state) => {
                if let Some(chat) = &mut self.chat {
                    chat.connection = state;
                }
            }
            Rooms(rooms) => {
                let Some(chat) = &mut self.chat else { return };
                self.notifications.retain_rooms(&rooms);
                if chat
                    .selected
                    .as_ref()
                    .is_some_and(|s| !rooms.iter().any(|room| room.id == s.token.room))
                {
                    chat.selected = None;
                    if matches!(
                        self.slash_dialog,
                        Some(slash_ui::Dialog::Raw(_) | slash_ui::Dialog::Delete { .. })
                    ) {
                        self.slash_dialog = None;
                    }
                    self.focused = None;
                    self.focus_pending = true;
                }
                if let Some(picker) = &mut self.room_picker {
                    picker.update_rooms(&rooms);
                }
                let mut avatars = HashMap::new();
                for uri in rooms.iter().filter_map(|room| room.avatar.as_ref()) {
                    avatars.entry(uri.clone()).or_insert_with(|| {
                        chat.room_avatars
                            .remove(uri)
                            .flatten()
                            .or_else(|| chat.selected.as_ref()?.avatars.get(uri).cloned())
                    });
                }
                chat.room_avatars = avatars;
                chat.rooms = rooms;
                if chat.selected.is_none()
                    && self.room_picker.is_none()
                    && !chat.global_command.sending
                    && chat.global_command.editor.text.is_empty()
                    && self.focused != Some(Field::GlobalCommand)
                    && !chat.drafts.values().any(|draft| draft.sending)
                    && self.slash_dialog.is_none()
                    && chat.settings.is_none()
                    && !narrow
                {
                    let first = chat.rooms.first().map(|r| r.id.clone());
                    if let Some(room) = first {
                        self.open(room);
                    }
                }
            }
            RoomAvatar(uri, preview, _permit) => {
                if let Some(chat) = &mut self.chat
                    && let Some(slot) = chat.room_avatars.get_mut(&uri)
                    && slot.is_none()
                {
                    *slot = publish(preview);
                }
            }
            Notification(id, message) => {
                if let Some(chat) = &self.chat
                    && let Some(room) = chat.rooms.iter().find(|room| room.id == id)
                {
                    self.notifications.push(id, &room.name, message);
                }
            }
            Timeline(token, entries) => {
                let Some(chat) = &mut self.chat else { return };
                if let Some(selected) = chat.selected.as_mut().filter(|s| s.token == token) {
                    let first = selected.entries.is_none();
                    if !(narrow && chat.browsing_rooms)
                        && let Some(previous) = &selected.entries
                    {
                        selected.reader.update(
                            message_keys(previous),
                            message_keys(&entries),
                            self.focused.is_none(),
                        );
                    }
                    let jump = if first {
                        selected.target.as_ref().and_then(|target| {
                            entries
                                .iter()
                                .filter_map(|item| matrix::entry(item))
                                .find(|entry| entry.event.event_id() == Some(&**target))
                                .map(|entry| entry.key)
                        })
                    } else {
                        None
                    };
                    if let Some(key) = jump {
                        selected.reader.select(key);
                    }
                    let has_jump = jump.is_some();
                    if let Some(viewer) = &selected.viewer
                        && current_image(&entries, &viewer.key, &viewer.uri).is_none()
                    {
                        selected.viewer = None;
                        self.focus_pending = true;
                    }
                    selected.entries = Some(entries);
                    if first {
                        if has_jump {
                            self.focus(None);
                            return;
                        }
                        selected.scroll = Some(ScrollBy::End);
                        if !(narrow && chat.browsing_rooms) {
                            self.focus(Some(Field::Compose(token.generation)));
                        }
                    }
                }
            }
            Preview(token, key, preview, _permit) => {
                let Some(chat) = self.chat.as_mut() else {
                    return;
                };
                let Some(selected) = chat
                    .selected
                    .as_mut()
                    .filter(|selected| selected.token == token)
                else {
                    return;
                };
                match key {
                    matrix::PreviewKey::Image(key, uri) => {
                        if selected
                            .entries
                            .as_ref()
                            .is_some_and(|entries| current_image(entries, &key, &uri).is_some())
                        {
                            let blob = preview.and_then(|preview| {
                                let original = preview.original;
                                publish(preview).map(|id| ImageBlob { id, original })
                            });
                            selected.previews.insert(key, (uri, blob));
                        }
                    }
                    matrix::PreviewKey::Avatar(uri) => {
                        if selected.entries.as_ref().is_some_and(|entries| {
                            entries.iter().any(|item| {
                                matrix::entry(item).is_some_and(|entry| entry.avatar == Some(&*uri))
                            })
                        }) && let Some(blob) = chat
                            .room_avatars
                            .get(&uri)
                            .cloned()
                            .flatten()
                            .or_else(|| preview.and_then(publish))
                        {
                            if let Some(slot) = chat.room_avatars.get_mut(&uri)
                                && slot.is_none()
                            {
                                *slot = Some(blob.clone());
                            }
                            selected.avatars.insert(uri, blob);
                        }
                    }
                }
            }
            AttachmentOpenFailed(token) => {
                if self
                    .chat
                    .as_ref()
                    .and_then(|chat| chat.selected.as_ref())
                    .is_some_and(|s| s.token == token)
                {
                    self.notice = Some(
                        "Could not open the attachment in Tern. Use /download to save it.".into(),
                    );
                }
            }
            OpenFailed(token) => {
                if self
                    .chat
                    .as_ref()
                    .and_then(|c| c.selected.as_ref())
                    .is_some_and(|s| s.token == token)
                {
                    self.notice =
                        Some("Could not open this room. Select it again to retry.".into());
                }
            }
            FilesRead(room, result) => {
                let Some(chat) = self.chat.as_mut() else {
                    return;
                };
                let Some(draft) = chat.drafts.get_mut(&room) else {
                    return;
                };
                draft.reading_files = false;
                match result {
                    Ok(files) => {
                        draft.stage(files, publish);
                        if chat.selected.as_ref().is_some_and(|s| s.token.room == room) {
                            self.completion = Completion::default();
                        }
                    }
                    Err(error) => self.notice = Some(error),
                }
            }
            Uploaded(room, queued) => {
                let Some(chat) = self.chat.as_mut() else {
                    return;
                };
                let Some(draft) = chat.drafts.get_mut(&room) else {
                    return;
                };
                if queued == draft.attachments.len() {
                    chat.drafts.remove(&room);
                } else {
                    draft.sending = false;
                    if queued > 0 {
                        // Only the first file carries the caption. Never resend an accepted prefix.
                        draft.attachments.drain(..queued);
                        draft.editor = Editor::default();
                        draft.mentions.clear();
                    }
                    self.notice = Some(format!(
                        "Could not queue all attachments in {room}. Unsent files were kept."
                    ));
                }
            }
            Sent(room, sent) => {
                if let Some(chat) = &mut self.chat
                    && let Some(draft) = chat.drafts.get_mut(&room)
                {
                    if sent {
                        if !draft.finish_edit() {
                            chat.drafts.remove(&room);
                        }
                    } else {
                        draft.sending = false;
                        self.notice = Some(format!(
                            "Could not queue the message in {room}. Your draft was kept."
                        ));
                    }
                }
            }
            Redacted(origin, result) => {
                if self
                    .chat
                    .as_ref()
                    .and_then(|chat| chat.selected.as_ref())
                    .is_some_and(|s| s.token == origin)
                {
                    self.notice = Some(result.err().unwrap_or("Message deleted.").into());
                }
            }
            QueueFailed(room, recoverable) => {
                self.notice = Some(if recoverable {
                    format!(
                        "Sending in {room} paused. Check your connection or retry the failed message."
                    )
                } else {
                    format!(
                        "A queued event could not be sent in {room}. Check the event and your room permissions."
                    )
                });
            }
            Members(token, members) => {
                if let Some(selected) = self
                    .chat
                    .as_mut()
                    .and_then(|chat| chat.selected.as_mut())
                    .filter(|selected| selected.token == token)
                {
                    selected.members = members;
                    selected.loading_members = false;
                    self.update_completion(false);
                }
            }
            SlashPermissions(token, permissions) => {
                if let Some(selected) = self
                    .chat
                    .as_mut()
                    .and_then(|chat| chat.selected.as_mut())
                    .filter(|selected| selected.token == token)
                {
                    selected.permissions = permissions;
                    self.update_completion(false);
                }
            }
            Slash(origin, result) => self.slash_result(origin, result),
            Receipt(token, event, success) => {
                let selected = self
                    .chat
                    .as_mut()
                    .and_then(|chat| chat.selected.as_mut())
                    .filter(|selected| selected.token == token);
                if success {
                    self.notifications.read_through(
                        &token.room,
                        &event,
                        selected.as_ref().and_then(|s| s.entries.as_ref()),
                    );
                }
                if let Some(selected) = selected {
                    selected.read.complete(event, success);
                }
            }
            History(token, result) => {
                if let Some(s) = self
                    .chat
                    .as_mut()
                    .and_then(|c| c.selected.as_mut())
                    .filter(|s| s.token == token)
                {
                    s.loading_history = false;
                    match result {
                        Ok(start) => s.start_reached = start,
                        Err(error) => s.history_error = Some(error),
                    }
                }
            }
            RetryFailed(token) => {
                if self
                    .chat
                    .as_ref()
                    .and_then(|c| c.selected.as_ref())
                    .is_some_and(|s| s.token == token)
                {
                    self.notice = Some("Could not retry this message.".into());
                }
            }
        }
    }

    fn input(&mut self, field: Field, input: editor::Input<'_>) -> bool {
        if let Some(chat) = &mut self.chat
            && let Some(settings) = &mut chat.settings
        {
            return field == Field::Recovery
                && !chat.security_state.borrow().recovering
                && settings.recovery.input(input);
        }
        if self.viewer().is_some() {
            return false;
        }
        let narrow = self.narrow();
        let changed = match field {
            Field::Homeserver if self.chat.is_none() && !self.busy => {
                self.login.homeserver.input(input, false)
            }
            Field::Username if self.chat.is_none() && !self.busy => {
                self.login.username.input(input, false)
            }
            Field::Password if self.chat.is_none() && !self.busy => {
                self.login.password.input(input)
            }
            Field::Callback
                if let Some(browser) = &mut self.login.browser
                    && browser.url.is_some()
                    && !browser.submitting =>
            {
                browser.callback.input(input)
            }
            Field::RoomPicker => {
                if let (Some(chat), Some(picker), editor::Input::Native(edit)) =
                    (&self.chat, &mut self.room_picker, input)
                {
                    return picker.edit(edit, &chat.rooms);
                }
                false
            }
            Field::GlobalCommand
                if self.slash_dialog.is_none()
                    && let Some(chat) = self.chat.as_mut()
                    && chat.selected.is_none() =>
            {
                !chat.global_command.sending && chat.global_command.editor.input(input, false)
            }
            Field::SlashSecret => self
                .slash_dialog
                .as_mut()
                .and_then(slash_ui::Dialog::secret)
                .is_some_and(|secret| secret.input(input)),
            Field::SlashPath => self
                .slash_dialog
                .as_mut()
                .and_then(slash_ui::Dialog::path)
                .is_some_and(|path| path.input(input, false)),
            Field::Compose(generation)
                if self.room_picker.is_none()
                    && self.slash_dialog.is_none()
                    && let Some(chat) = self.chat.as_mut()
                    && !(narrow && chat.browsing_rooms)
                    && let Some(selected) = chat
                        .selected
                        .as_ref()
                        .filter(|s| s.token.generation == generation) =>
            {
                let draft = chat.drafts.entry(selected.token.room.clone()).or_default();
                let changed = !draft.sending && draft.editor.input(input, true);
                if changed {
                    draft.retain_mentions();
                }
                changed
            }
            _ => false,
        };
        if changed
            && self.focused == Some(field)
            && matches!(field, Field::Compose(_) | Field::GlobalCommand)
        {
            self.update_completion(true);
        }
        changed
    }

    fn security(&mut self, command: verification::Command) {
        if let Some(chat) = self.chat.as_mut() {
            self.notice = chat
                .security
                .try_send(command)
                .err()
                .map(|_| "Security tools are busy. Try again.".into());
        }
    }

    fn open_settings(&mut self, command: verification::Command) {
        let Some(chat) = &mut self.chat else { return };
        chat.settings = Some(Settings::default());
        self.completion = Completion::default();
        self.focus_pending = true;
        self.security(command);
    }

    fn settings_action(&mut self, msg: Msg) {
        use Msg::*;
        let Some(chat) = &mut self.chat else { return };
        let Some(settings) = &mut chat.settings else {
            return;
        };
        match msg {
            CloseSettings => {
                chat.settings = None;
                self.focus_pending = true;
            }
            Focus(Field::Recovery) => {
                settings.editing_key = true;
                self.focus_pending = true;
            }
            ToggleSendKey => self.send_key = self.send_key.toggled(),
            RefreshDevices => self.security(verification::Command::RefreshDevices),
            Verify(id) => self.security(verification::Command::Start(id)),
            Accept(id) => self.security(verification::Command::Accept(id)),
            Confirm(id) => self.security(verification::Command::Confirm(id)),
            Cancel(id) => self.security(verification::Command::Cancel(id)),
            Recover
                if !settings.recovery.is_empty() && !chat.security_state.borrow().recovering =>
            {
                if let Ok(permit) = chat.security.try_reserve() {
                    let room = chat.selected.as_ref().map(|s| s.token.room.clone());
                    permit.send(verification::Command::Recover(
                        settings.recovery.take(),
                        room,
                    ));
                    self.notice = None;
                } else {
                    self.notice = Some("Security tools are busy. Try again.".into());
                }
            }
            _ => (),
        }
    }

    fn action(&mut self, msg: Msg) {
        use Msg::*;
        let narrow = self.narrow();
        if self
            .chat
            .as_ref()
            .is_some_and(|chat| chat.settings.is_some())
        {
            self.settings_action(msg);
            return;
        }
        match msg {
            CloseImage => {
                if let Some(selected) = self.chat.as_mut().and_then(|chat| chat.selected.as_mut()) {
                    selected.viewer = None;
                    self.focus_pending = true;
                }
            }
            _ if self.viewer().is_some() => (),
            SubmitSlashDialog => self.submit_slash_dialog(),
            CloseSlashDialog => self.close_slash_dialog(),
            _ if self.slash_dialog.is_some() => (),
            RemoveAttachment(generation, id) => self.remove_attachment(generation, id),
            OpenImage(generation, key) => self.open_image(generation, key),
            RunGlobalCommand => self.run_global_command(),
            Complete(field, id) => self.choose_completion(field, &id),
            Focus(field) => {
                if self.room_picker.is_none() && self.focused != Some(field) {
                    self.focus(Some(field));
                }
            }
            Edit(_) => (),
            Login
                if self.chat.is_none()
                    && !self.busy
                    && self.login.reauth != Some(AuthMethod::Browser) =>
            {
                if self.login.homeserver.text.trim().is_empty()
                    || self.login.username.text.trim().is_empty()
                    || self.login.password.is_empty()
                {
                    self.notice = Some("Enter the homeserver, username and password.".into());
                    return;
                }
                let Ok(permit) = self.tx.try_reserve() else {
                    return;
                };
                permit.send(Command::Login {
                    homeserver: self.login.homeserver.text.trim().into(),
                    username: self.login.username.text.trim().into(),
                    password: self.login.password.take(),
                });
                self.notice = None;
                self.busy = true;
                self.focus(None);
            }
            Browser
                if self.chat.is_none()
                    && !self.busy
                    && self.login.reauth != Some(AuthMethod::Password) =>
            {
                let homeserver = self.login.homeserver.text.trim();
                let homeserver = if homeserver.is_empty() {
                    "matrix.org"
                } else {
                    homeserver
                };
                if self.queue(Command::BrowserLogin(homeserver.into())) {
                    self.login.browser = Some(BrowserLogin::default());
                    self.login.password = Secret::default();
                    self.busy = true;
                    self.focus(None);
                }
            }
            SubmitCallback => {
                if let Some(browser) = &mut self.login.browser
                    && browser.url.is_some()
                    && !browser.submitting
                    && !browser.callback.is_empty()
                    && let Ok(permit) = self.tx.try_reserve()
                {
                    permit.send(Command::BrowserCallback(browser.callback.take()));
                    browser.submitting = true;
                    self.notice = None;
                }
            }
            CancelBrowser if self.login.browser.is_some() => {
                if self.queue(Command::BrowserCancel) {
                    self.login.browser = None;
                    self.focus(None);
                }
            }
            Restore if !self.busy && self.chat.is_none() => {
                if self.queue(Command::Restore) {
                    self.busy = true;
                    self.focus(None);
                }
            }
            Open(room) => self.open(room),
            OpenRoomPicker => {
                if let Some(chat) = self.chat.as_ref() {
                    let current = chat.selected.as_ref().map(|s| s.token.room.clone());
                    self.room_picker = Some(RoomPicker::new(current));
                    self.focus_pending = true;
                }
            }
            CloseRoomPicker => self.close_room_picker(),
            HighlightRoom(id) => {
                if let (Some(chat), Some(picker)) = (&self.chat, &mut self.room_picker) {
                    picker.select(&id, &chat.rooms);
                }
            }
            PickRoom(id) => {
                if let (Some(chat), Some(picker)) = (&self.chat, &self.room_picker)
                    && let Some(room) = picker.activate(&id, &chat.rooms)
                {
                    self.close_room_picker();
                    self.open(room);
                }
            }
            Message(generation, key, action) => self.message_action(generation, &key, action),
            CancelReply(generation) => {
                self.cancel_reply(generation);
            }
            BrowseRooms => {
                if let Some(chat) = self.chat.as_mut() {
                    chat.browsing_rooms = true;
                    self.focus(None);
                }
            }
            Send(generation) => {
                let Some(chat) = &mut self.chat else { return };
                let Some(selected) = chat
                    .selected
                    .as_mut()
                    .filter(|s| s.token.generation == generation && s.entries.is_some())
                else {
                    return;
                };
                if self.room_picker.is_some() || (narrow && chat.browsing_rooms) {
                    return;
                }
                let Some(draft) = chat.drafts.get_mut(&selected.token.room) else {
                    return;
                };
                if draft.sending
                    || draft.reading_files
                    || (draft.editor.text.trim().is_empty() && draft.attachments.is_empty())
                {
                    return;
                }
                let origin = selected.token.clone();
                let reply = draft.reply.as_ref().map(|target| target.event.clone());
                let input = if draft.editing.is_some() || !draft.attachments.is_empty() {
                    slash::Input::Message(&draft.editor.text)
                } else {
                    slash::parse(&draft.editor.text)
                };
                let command = match input {
                    slash::Input::Unavailable(reason) => {
                        self.notice = Some(reason.into());
                        return;
                    }
                    slash::Input::Unknown => {
                        self.notice = Some(
                            "Unknown command. Use /help, or // to send a literal slash.".into(),
                        );
                        return;
                    }
                    slash::Input::Message(_) if !draft.attachments.is_empty() => {
                        if let Some(reason) =
                            completion::command_denial(Some(selected), "upload", None, None)
                        {
                            self.notice = Some(reason.into());
                            return;
                        }
                        Command::Upload(origin, Box::new(draft.batch(self.markdown_input)))
                    }
                    slash::Input::Message(text) => {
                        if let Some(edit) = &draft.editing {
                            if let Some(reason) = selected
                                .permissions
                                .as_ref()
                                .and_then(|p| p.denial("edit", None, None))
                            {
                                self.notice = Some(reason.into());
                                return;
                            }
                            Command::EditMessage(origin, edit.event.clone(), text.to_owned())
                        } else {
                            Command::Send(
                                origin,
                                text.to_owned(),
                                reply,
                                self.markdown_input
                                    && !draft.editor.text.trim_start().starts_with("//"),
                                draft.outgoing_mentions(text),
                            )
                        }
                    }
                    slash::Input::Command(spec, args) => {
                        let target = reply.clone().or_else(|| {
                            selected.reader.key.as_deref().and_then(|key| {
                                selected
                                    .entries
                                    .as_ref()?
                                    .iter()
                                    .filter_map(|item| matrix::entry(item))
                                    .find(|entry| entry.key == key)?
                                    .event
                                    .event_id()
                                    .map(ToOwned::to_owned)
                            })
                        });
                        let sender = selected.slash_sender(spec.name, args, target.as_deref());
                        if let Some(reason) = completion::command_denial(
                            Some(selected),
                            spec.name,
                            Some(args),
                            sender,
                        ) {
                            self.notice = Some(reason.into());
                            return;
                        }
                        let password_label = match slash::password_prompt(spec.name, args) {
                            Ok(label) => label,
                            Err(error) => {
                                self.notice = Some(error.to_string());
                                return;
                            }
                        };
                        let invocation = slash::Invocation {
                            name: spec.name,
                            args: args.to_owned(),
                            target,
                            reply,
                            password: None,
                        };
                        if spec.needs_confirmation(args) || password_label.is_some() {
                            self.slash_dialog = Some(slash_ui::Dialog::confirm(
                                Some(origin),
                                invocation,
                                password_label,
                            ));
                            self.focus_pending = true;
                            return;
                        }
                        Command::Slash(Some(origin), invocation)
                    }
                };
                let return_to_latest = matches!(command, Command::Send(..) | Command::Upload(..));
                if self.tx.try_send(command).is_ok() {
                    self.notice = None;
                    draft.sending = true;
                    if return_to_latest {
                        selected.scroll = Some(ScrollBy::End);
                    }
                    self.focus(Some(Field::Compose(generation)));
                } else {
                    self.notice = Some("Matrix is busy. Your draft was kept.".into());
                }
            }
            History => {
                let Some(s) = self
                    .chat
                    .as_mut()
                    .filter(|chat| !(narrow && chat.browsing_rooms))
                    .and_then(|chat| chat.selected.as_mut())
                else {
                    return;
                };
                if s.can_load_history() {
                    if self.tx.try_send(Command::History(s.token.clone())).is_ok() {
                        s.loading_history = true;
                        s.history_error = None;
                    } else {
                        s.history_error = Some("Matrix is busy. Try again.");
                    }
                }
            }
            RetrySend(item) => {
                if let Some(s) = self.chat.as_ref().and_then(|c| c.selected.as_ref()) {
                    self.queue(Command::RetrySend(s.token.clone(), item));
                }
            }
            OpenSettings => self.open_settings(verification::Command::RefreshDevices),
            CloseSettings | ToggleSendKey | RefreshDevices | Verify(_) | Accept(_) | Confirm(_)
            | Cancel(_) | Recover | Login | Restore | Browser | CancelBrowser => (),
        }
    }

    fn key(&mut self, key: &tern_sdk::keys::Key) -> bool {
        if let Some(settings) = self.chat.as_ref().and_then(|chat| chat.settings.as_ref()) {
            if key.is("escape") {
                self.action(Msg::CloseSettings);
            } else if key.is("tab") || key.is("shift+tab") {
                self.action(Msg::Focus(Field::Recovery));
            } else if settings.editing_key {
                if key.is("enter") {
                    self.action(Msg::Recover);
                } else {
                    return self.input(Field::Recovery, editor::Input::Key(key));
                }
            }
            return true;
        }
        if self.viewer().is_some() {
            if key.is("escape") {
                self.action(Msg::CloseImage);
            }
            return true;
        }
        if let Some(dialog) = &mut self.slash_dialog {
            if key.is("escape") {
                self.close_slash_dialog();
            } else if key.is("enter") {
                if matches!(
                    dialog,
                    slash_ui::Dialog::Confirm { .. } | slash_ui::Dialog::Delete { .. }
                ) {
                    self.submit_slash_dialog();
                } else {
                    self.close_slash_dialog();
                }
            } else if let Some(secret) = dialog.secret() {
                return secret.input(editor::Input::Key(key));
            } else if let Some(path) = dialog.path() {
                return path.input(editor::Input::Key(key), false);
            }
            return true;
        }
        if let (Some(chat), Some(picker)) = (&self.chat, &mut self.room_picker) {
            if key.is("alt+r") {
                self.close_room_picker();
            } else {
                match picker.key(key, &chat.rooms) {
                    PickerOutcome::Stay => (),
                    PickerOutcome::Close => self.close_room_picker(),
                    PickerOutcome::Open(room) => {
                        self.close_room_picker();
                        self.open(room);
                    }
                }
            }
            return true;
        }
        if self.completion_key(key) {
            return true;
        }
        if key.is("alt+r") && self.chat.is_some() {
            self.action(Msg::OpenRoomPicker);
            return true;
        }
        if key.is("escape") && self.login.browser.is_some() {
            self.action(Msg::CancelBrowser);
            return true;
        }
        if key.is("tab") || key.is("shift+tab") {
            if self.chat.is_none() && !self.busy && self.login.reauth != Some(AuthMethod::Browser) {
                let fields = [Field::Homeserver, Field::Username, Field::Password];
                let index = fields
                    .iter()
                    .position(|&f| Some(f) == self.focused)
                    .unwrap_or(0);
                self.focus(Some(fields[(index + if key.shift { 2 } else { 1 }) % 3]));
                return true;
            }
        }
        if key.is("tab")
            && self
                .chat
                .as_ref()
                .is_some_and(|chat| chat.selected.is_none())
        {
            self.focus(Some(Field::GlobalCommand));
            return true;
        }
        let narrow = self.narrow();
        if let Some(selected) = self
            .chat
            .as_mut()
            .filter(|chat| !(narrow && chat.browsing_rooms))
            .and_then(|chat| chat.selected.as_mut())
            && let Some(entries) = &selected.entries
        {
            let by = if key.is("page_up") {
                Some(ScrollBy::PageUp)
            } else if key.is("page_down") {
                Some(ScrollBy::PageDown)
            } else if key.is("alt+end") {
                Some(ScrollBy::End)
            } else {
                None
            };
            if let Some(by) = by {
                if by == ScrollBy::End && selected.target.is_some() {
                    let room = selected.token.room.clone();
                    self.open_room(room, None, true);
                    return true;
                }
                if by == ScrollBy::End && self.focused.is_none() {
                    selected.reader.key = message_keys(entries).next_back().map(str::to_owned);
                }
                selected.scroll = Some(by);
                if by == ScrollBy::PageUp {
                    // Keep Page Up useful even on terminals without scroll reports.
                    self.action(Msg::History);
                }
                return true;
            }
            if key.is("escape") {
                let generation = selected.token.generation;
                return self.cancel_reply(generation);
            }
            if self.focused.is_none()
                && key.is("enter")
                && let Some(key) = selected.reader.key.clone()
            {
                let generation = selected.token.generation;
                self.message_action(generation, &key, message_action::MessageAction::Reply);
                return true;
            }
            if key.is("tab") || key.is("shift+tab") {
                let generation = selected.token.generation;
                if self.focused.is_none() {
                    self.focus(Some(Field::Compose(generation)));
                } else {
                    selected.reader = TimelineReader::default();
                    if let Some(latest) = message_keys(entries).next_back() {
                        selected.reader.select(latest);
                    }
                    self.focus(None);
                }
                return true;
            }
            if self.focused.is_none() && (key.is("up") || key.is("down")) {
                if selected.reader.step(message_keys(entries), key.is("up")) {
                    self.action(Msg::History);
                }
                return true;
            }
        }
        if let Some(Field::Compose(generation)) = self.focused
            && key.is(self.send_key.chord())
        {
            self.action(Msg::Send(generation));
            return true;
        }
        if key.is("enter") {
            match self.focused {
                Some(Field::Homeserver) if self.login.reauth == Some(AuthMethod::Browser) => {
                    self.action(Msg::Browser)
                }
                Some(Field::Homeserver) => self.focus(Some(Field::Username)),
                Some(Field::Username) => self.focus(Some(Field::Password)),
                Some(Field::Password) => self.action(Msg::Login),
                Some(Field::Callback) => self.action(Msg::SubmitCallback),
                Some(Field::GlobalCommand) => self.action(Msg::RunGlobalCommand),
                Some(
                    Field::Recovery | Field::RoomPicker | Field::SlashSecret | Field::SlashPath,
                ) => return false,
                Some(field @ Field::Compose(_)) => {
                    return self.input(field, editor::Input::Key(key));
                }
                None => {
                    let Some(chat) = self.chat.as_ref().filter(|chat| self.show_room_list(chat))
                    else {
                        return false;
                    };
                    let Some(room) = chat
                        .selected
                        .as_ref()
                        .map(|s| &s.token.room)
                        .or_else(|| chat.rooms.first().map(|r| &r.id))
                    else {
                        return false;
                    };
                    self.open(room.clone());
                }
            }
            return true;
        }
        self.focused
            .is_some_and(|field| self.input(field, editor::Input::Key(key)))
    }
}

fn main() -> Result<()> {
    let mut terminal = Session::<Msg>::connect(
        Options::new()
            .app("maternix")
            .version(env!("CARGO_PKG_VERSION"))
            .record(None)
            .feature(feature::EDIT),
    )?
    .context("Maternix needs a Tern pane. Open it with the Tern command “Open Matrix”.")?;
    let wake = terminal
        .waker()
        .context("Tern terminal wake support is unavailable")?;
    let runtime = tokio::runtime::Runtime::new()?;
    let profile = Arc::new(store::Profile::open()?);
    let (send_key, shortcut_notice) = match profile.send_key() {
        Ok(key) => (key, None),
        Err(_) => (
            SendKey::CtrlEnter,
            Some("Could not read the saved shortcut. Using Ctrl+Enter to send."),
        ),
    };
    let blobs = terminal.caps().has_feature(feature::BLOBS);
    let images = terminal.caps().has_kind("image") && blobs;
    let avatars = terminal.caps().has_kind("avatar");
    let (tx, mut events) = {
        let _enter = runtime.enter();
        matrix::start(profile.clone(), wake, images, avatars && blobs)
    };
    let screen = terminal.open(
        SurfaceOptions::screen()
            .title("Matrix")
            .font(Font::Sans)
            .keep(false),
    )?;
    let styles = terminal.caps().has_feature(feature::STYLES);
    if styles {
        terminal.stylesheet(screen, "chat", Some(view::CHAT_STYLE))?;
    }
    let mut app = App {
        tx,
        chat: None,
        login: Login::default(),
        room_picker: None,
        native_attachments: terminal.caps().has_kind("attachment"),
        completion: Completion::default(),
        slash_dialog: None,
        clipboard: None,
        notifications: notification::Inbox::default(),
        quitting: false,
        busy: true,
        notice: None,
        shortcut_notice,
        focused: None,
        focus_pending: false,
        send_key,
        time_zone: jiff::tz::TimeZone::system(),
        hour12: terminal.caps().hour12,
        pane_visible: false,
        columns: terminal.caps().cols,
        styles,
        native_messages: terminal.caps().has_kind("message"),
        avatars,
        images,
        hide_image_previews: false,
        markdown_input: false,
        show_room_sidebar: true,
        generation: 0,
    };
    let mut dirty = true;
    let mut paste = None;
    while terminal.is_open(screen) {
        while let Ok(event) = events.try_recv() {
            app.event(event, |preview| {
                terminal.blob(preview.data, Some(preview.mime)).ok()
            });
            dirty = true;
        }
        if let Some(slash_ui::Dialog::Raw(raw)) = &mut app.slash_dialog {
            dirty |= raw.update();
        }
        dirty |= app.update_attachment();
        if let Some(viewer) = app
            .chat
            .as_mut()
            .and_then(|chat| chat.selected.as_mut())
            .and_then(|s| s.viewer.as_mut())
        {
            dirty |= viewer.update(|preview| terminal.blob(preview.data, Some(preview.mime)).ok());
        }
        if let Some(chat) = app.chat.as_mut()
            && chat.security_state.has_changed().unwrap_or(false)
        {
            chat.security_state.borrow_and_update();
            dirty = true;
        }
        if app.quitting {
            break;
        }
        if let Some(report) = app.notifications.report() {
            terminal.write_raw(report.as_bytes())?;
        }
        if let Some(text) = app.clipboard.take() {
            let encoded = base64::engine::general_purpose::STANDARD.encode(text);
            terminal.write_raw(format!("\x1b]52;c;{encoded}\x1b\\").as_bytes())?;
        }
        if dirty {
            terminal.render(screen, view::build(&app))?;
            if std::mem::take(&mut app.focus_pending) {
                let field = if let Some(settings) =
                    app.chat.as_ref().and_then(|chat| chat.settings.as_ref())
                {
                    settings.editing_key.then_some(Field::Recovery)
                } else if app.viewer().is_some() {
                    None
                } else if let Some(dialog) = &app.slash_dialog {
                    dialog.field()
                } else if app.room_picker.is_some() {
                    Some(Field::RoomPicker)
                } else {
                    app.focused
                };
                terminal.focus(screen, field.map(Field::id).as_deref())?;
                // OSC 5522 overrides bracketed paste. Limit it to the composer, and
                // discard a pending read when switching rooms or leaving the editor.
                match field {
                    Some(Field::Compose(generation)) => {
                        if paste.is_none() {
                            terminal.write_raw(b"\x1b[?5522h")?;
                        }
                        paste = Some((generation, paste::Paste::default()));
                    }
                    _ if paste.take().is_some() => terminal.write_raw(b"\x1b[?5522l")?,
                    _ => (),
                }
            }
            if let Some((id, by)) = app.take_timeline_scroll() {
                terminal.scroll(screen, &id, by)?;
            }
            if let Some((id, at)) = app.take_timeline_reveal() {
                terminal.reveal(screen, &id, at)?;
            }
        }
        let timeout = app.poll_receipt();
        let input = terminal.next(timeout)?;
        // Older Tern versions may omit an initial resize. User input also
        // establishes that this pane is visible; a background sync never does.
        match &input {
            Some(Input::Event(Event::Visible(v))) => app.pane_visible = v.visible,
            Some(Input::Event(Event::Resize(r))) => {
                if let Some(visible) = r.visible {
                    app.pane_visible = visible;
                }
            }
            Some(Input::Key(_) | Input::Msg(..)) => app.pane_visible = true,
            _ => (),
        }
        dirty = match input {
            Some(Input::Key(key)) if key.is("ctrl+c") || key.is("ctrl+d") => break,
            Some(Input::Key(key)) => app.key(&key),
            Some(Input::Msg(Msg::Edit(field), Event::Edit(edit))) => {
                app.input(field, editor::Input::Native(&edit))
            }
            Some(Input::Msg(msg, _)) => {
                let before = app.send_key;
                app.action(msg);
                if before != app.send_key {
                    app.shortcut_notice = profile
                        .save_send_key(app.send_key)
                        .err()
                        .map(|_| "Could not save the send shortcut.");
                }
                true
            }
            Some(Input::Event(event)) if event.name() == "resize" => {
                app.resize(terminal.caps().cols);
                true
            }
            Some(Input::Event(event)) => app.timeline_scroll(terminal.surface_id(screen), &event),
            Some(Input::Clipboard(packet)) => {
                let Some((generation, decoder)) = &mut paste else {
                    continue;
                };
                match decoder.packet(&packet) {
                    Ok(Some(paste::Output::Request(request))) => {
                        terminal.write_raw(request.as_bytes())?;
                        false
                    }
                    Ok(Some(output)) => {
                        app.paste_output(*generation, output, |preview| {
                            terminal.blob(preview.data, Some(preview.mime)).ok()
                        });
                        true
                    }
                    Ok(None) => false,
                    Err(reason) => {
                        app.notice = Some(reason.into());
                        true
                    }
                }
            }
            None => false,
        };
    }
    app.notifications.clear();
    if let Some(report) = app.notifications.report() {
        terminal.write_raw(report.as_bytes())?;
    }
    if paste.is_some() {
        terminal.write_raw(b"\x1b[?5522l")?;
    }
    terminal.close()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn chat_fixture() -> (App, mpsc::Receiver<Command>, Selection) {
        let (tx, rx) = mpsc::channel(1);
        let (security, _) = mpsc::channel(1);
        let (_, security_state) = watch::channel(verification::Snapshot::default());
        let room: OwnedRoomId = "!room:example.org".try_into().unwrap();
        let token = Selection {
            room,
            generation: 1,
        };
        let app = App {
            tx,
            chat: Some(Chat {
                user: "@me:example.org".into(),
                connection: Connection::Online,
                rooms: Arc::new(vec![Room {
                    id: token.room.clone(),
                    name: "General".into(),
                    direct: false,
                    avatar: None,
                }]),
                room_avatars: HashMap::new(),
                selected: Some(Selected {
                    token: token.clone(),
                    entries: Some(Entries::new()),
                    members: Vec::new(),
                    loading_members: false,
                    permissions: None,
                    previews: HashMap::new(),
                    viewer: None,
                    avatars: HashMap::new(),
                    loading_history: false,
                    history_error: None,
                    scroll: None,
                    start_reached: false,
                    reader: TimelineReader::default(),
                    read: receipts::ReadState::default(),
                    target: None,
                }),
                drafts: HashMap::new(),
                global_command: Draft::default(),
                browsing_rooms: false,
                settings: None,
                security,
                security_state,
            }),
            login: Login::default(),
            room_picker: None,
            native_attachments: true,
            completion: Completion::default(),
            slash_dialog: None,
            clipboard: None,
            notifications: notification::Inbox::default(),
            quitting: false,
            busy: false,
            notice: None,
            shortcut_notice: None,
            focused: Some(Field::Compose(1)),
            focus_pending: false,
            send_key: SendKey::Enter,
            time_zone: jiff::tz::TimeZone::UTC,
            hour12: false,
            pane_visible: true,
            columns: 42,
            styles: true,
            native_messages: true,
            avatars: true,
            images: true,
            hide_image_previews: false,
            markdown_input: false,
            show_room_sidebar: true,
            generation: 1,
        };
        (app, rx, token)
    }

    #[test]
    fn chat_completion_accepts_a_command_without_sending_it() {
        use tern_sdk::keys::Key;
        let (mut app, mut rx, token) = chat_fixture();
        app.key(&Key {
            text: Some("/myroomni".into()),
            ..Key::named("paste")
        });
        assert!(app.key(&Key::named("enter")));
        assert!(rx.try_recv().is_err());
        assert_eq!(
            app.chat.as_ref().unwrap().drafts[&token.room].editor.text,
            "/myroomnick "
        );
        assert_eq!(
            app.focused.map(Field::id).as_deref(),
            Some("dock.composer.editor-1")
        );
    }

    #[test]
    fn chat_slash_completion_can_choose_a_command_beyond_the_first_screen() {
        use tern_sdk::keys::Key;
        let (mut app, mut rx, token) = chat_fixture();
        app.key(&Key {
            text: Some("/".into()),
            ..Key::named("paste")
        });
        app.action(Msg::Complete(
            Field::Compose(token.generation),
            "layer.completion.items.upgraderoom".into(),
        ));
        assert_eq!(
            app.chat.as_ref().unwrap().drafts[&token.room].editor.text,
            "/upgraderoom "
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn chat_tab_completes_an_enum_argument_without_running_the_command() {
        use tern_sdk::keys::Key;
        let (mut app, mut rx, token) = chat_fixture();
        app.key(&Key {
            text: Some("/toggle mar".into()),
            ..Key::named("paste")
        });
        assert!(app.key(&Key::named("tab")));
        assert_eq!(
            app.chat.as_ref().unwrap().drafts[&token.room].editor.text,
            "/toggle markdown "
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn chat_known_room_denial_leaves_the_draft_intact_and_does_not_open_confirmation() {
        use matrix_sdk::ruma::{
            RoomVersionId,
            events::room::power_levels::{RoomPowerLevels, RoomPowerLevelsSource},
            user_id,
        };
        use tern_sdk::keys::Key;
        let (mut app, mut rx, token) = chat_fixture();
        let levels = RoomPowerLevels::new(
            RoomPowerLevelsSource::None,
            &RoomVersionId::V11.rules().unwrap().authorization,
            Vec::<OwnedUserId>::new(),
        );
        let permissions = slash_permissions::RoomPermissions::new(
            levels,
            user_id!("@me:example.org").to_owned(),
            Some(false),
        );
        app.event(
            matrix::Event::SlashPermissions(token.clone(), Some(permissions)),
            |_| unreachable!(),
        );
        let text = "/ban @alice:example.org";
        app.key(&Key {
            text: Some(text.into()),
            ..Key::named("paste")
        });
        app.action(Msg::Send(token.generation));
        assert!(app.slash_dialog.is_none());
        assert!(rx.try_recv().is_err());
        assert_eq!(
            app.chat.as_ref().unwrap().drafts[&token.room].editor.text,
            text
        );
    }

    #[test]
    fn chat_permission_filtered_catalogue_follows_power_changes() {
        use matrix_sdk::ruma::{
            RoomVersionId,
            events::room::power_levels::{RoomPowerLevels, RoomPowerLevelsSource},
            user_id,
        };
        use tern_sdk::keys::Key;
        let (mut app, _, token) = chat_fixture();
        let permissions = |power: i32| {
            let user = user_id!("@me:example.org").to_owned();
            let mut levels = RoomPowerLevels::new(
                RoomPowerLevelsSource::None,
                &RoomVersionId::V11.rules().unwrap().authorization,
                Vec::<OwnedUserId>::new(),
            );
            levels.users.insert(user.clone(), power.into());
            slash_permissions::RoomPermissions::new(levels, user, Some(false))
        };
        app.key(&Key {
            text: Some("/".into()),
            ..Key::named("paste")
        });
        for (power, can_ban) in [(0, false), (75, true), (0, false)] {
            app.event(
                matrix::Event::SlashPermissions(token.clone(), Some(permissions(power))),
                |_| unreachable!(),
            );
            let list = app.completion_view().unwrap().to_json().to_string();
            assert_eq!(list.contains("\"/ban\""), can_ban);
            assert!(list.contains("\"/topic\""), "read-only topic stays visible");
        }
    }

    #[test]
    fn chat_completion_replaces_mid_token_after_unicode_and_sends_only_the_selected_mention() {
        use tern_sdk::keys::Key;
        let (mut app, mut rx, token) = chat_fixture();
        app.key(&Key {
            text: Some("你好👋 @aliZZ, ready".into()),
            ..Key::named("paste")
        });
        let draft = app
            .chat
            .as_mut()
            .unwrap()
            .drafts
            .get_mut(&token.room)
            .unwrap();
        draft.editor.cursor = 9; // UTF-16: `你好👋 @ali`
        app.update_completion(true);
        assert!(matches!(rx.try_recv(), Ok(Command::Members(s)) if s == token));
        let alice = matrix_sdk::ruma::UserId::parse("@alice:example.org").unwrap();
        app.event(
            matrix::Event::Members(
                token.clone(),
                vec![Member::new(alice.clone(), "Alice".into())],
            ),
            |_| unreachable!(),
        );
        assert!(app.key(&Key::named("tab")));
        assert!(rx.try_recv().is_err());
        assert_eq!(
            app.chat.as_ref().unwrap().drafts[&token.room].editor.text,
            "你好👋 @alice:example.org, ready"
        );
        assert!(app.key(&Key::named("enter")));
        assert!(
            matches!(rx.try_recv(), Ok(Command::Send(s, body, None, false, Some(mentions)))
            if s == token && body == "你好👋 @alice:example.org, ready" && mentions.user_ids == [alice].into())
        );
    }

    #[test]
    fn chat_completion_escape_ignores_late_member_updates_and_email_is_literal() {
        use tern_sdk::keys::Key;
        let (mut app, mut rx, token) = chat_fixture();
        app.key(&Key {
            text: Some("me@ali".into()),
            ..Key::named("paste")
        });
        assert!(rx.try_recv().is_err());
        app.key(&Key {
            text: Some(" @ali".into()),
            ..Key::named("paste")
        });
        assert!(matches!(rx.try_recv(), Ok(Command::Members(s)) if s == token));
        assert!(app.key(&Key::named("escape")));
        let id = matrix_sdk::ruma::UserId::parse("@alice:example.org").unwrap();
        app.event(
            matrix::Event::Members(token.clone(), vec![Member::new(id, "Alice".into())]),
            |_| unreachable!(),
        );
        assert!(app.key(&Key::named("enter")));
        assert!(
            matches!(rx.try_recv(), Ok(Command::Send(s, body, None, false, None))
            if s == token && body == "me@ali @ali")
        );
    }

    #[test]
    fn chat_attachments_do_not_cross_rooms_or_send_before_the_file_is_ready() {
        let (mut app, mut rx, token) = chat_fixture();
        app.paste_output(
            1,
            paste::Output::Files(vec!["report.txt".into()]),
            |_| unreachable!(),
        );
        assert!(matches!(rx.try_recv(), Ok(Command::ReadFiles(room, ..)) if room == token.room));
        app.paste_output(
            1,
            paste::Output::Text("keep this".into()),
            |_| unreachable!(),
        );
        app.action(Msg::Send(1));
        assert!(rx.try_recv().is_err());
        let chat = app.chat.as_mut().unwrap();
        chat.selected.as_mut().unwrap().token = Selection {
            generation: 2,
            room: "!other:example.org".try_into().unwrap(),
        };
        app.event(
            matrix::Event::FilesRead(
                token.room.clone(),
                Ok(vec![attachments::Attachment {
                    filename: "report.txt".into(),
                    bytes: b"report".to_vec(),
                    mime: mime::TEXT_PLAIN,
                }]),
            ),
            |_| unreachable!(),
        );
        assert!(
            !view::build(&app).regions()[1]
                .unwrap()
                .to_json()
                .to_string()
                .contains("report.txt")
        );
        let draft = &app.chat.as_ref().unwrap().drafts[&token.room];
        assert_eq!(draft.attachments[0].file.bytes, b"report");
        assert_eq!(draft.editor.text, "keep this");
    }

    #[test]
    fn chat_attachments_stage_remove_and_send_without_text() {
        let (mut app, mut rx, token) = chat_fixture();
        let photo = || paste::Output::Image {
            filename: "screen.png".into(),
            bytes: b"\x89PNG\r\n\x1a\npicture".to_vec(),
        };
        app.paste_output(1, photo(), |_| Some("preview".into()));
        assert!(rx.try_recv().is_err());
        assert!(
            view::build(&app).regions()[1]
                .unwrap()
                .to_json()
                .to_string()
                .contains("preview")
        );
        app.action(Msg::RemoveAttachment(1, 1));
        app.action(Msg::Send(1));
        assert!(rx.try_recv().is_err());
        app.paste_output(1, photo(), |_| None);
        app.action(Msg::RemoveAttachment(1, 1));
        app.key(&tern_sdk::keys::Key::named("enter"));
        let Command::Upload(origin, batch) = rx.try_recv().unwrap() else {
            panic!("expected upload")
        };
        assert_eq!(origin, token);
        assert!(batch.caption.is_none());
        assert_eq!(batch.files[0].bytes, b"\x89PNG\r\n\x1a\npicture");
        app.event(
            matrix::Event::Uploaded(token.room.clone(), 1),
            |_| unreachable!(),
        );
        assert!(!app.chat.as_ref().unwrap().drafts.contains_key(&token.room));
    }

    #[test]
    fn chat_attachments_keep_unsent_files_and_do_not_repeat_a_caption_or_execute_it() {
        let (mut app, mut rx, token) = chat_fixture();
        for name in ["first.png", "second.png"] {
            app.paste_output(
                1,
                paste::Output::Image {
                    filename: name.into(),
                    bytes: b"\x89PNG\r\n\x1a\npicture".to_vec(),
                },
                |_| None,
            );
        }
        app.paste_output(1, paste::Output::Text("/logout".into()), |_| unreachable!());
        for queued in [0, 1] {
            app.action(Msg::Send(1));
            let Command::Upload(_, batch) = rx.try_recv().unwrap() else {
                panic!("expected upload")
            };
            assert_eq!(batch.caption.unwrap().body, "/logout");
            assert_eq!(batch.files.len(), 2);
            app.event(
                matrix::Event::Uploaded(token.room.clone(), queued),
                |_| unreachable!(),
            );
        }
        app.action(Msg::Send(1));
        let Command::Upload(_, batch) = rx.try_recv().unwrap() else {
            panic!("expected retry")
        };
        assert!(batch.caption.is_none());
        assert_eq!(batch.files.len(), 1);
        assert_eq!(batch.files[0].filename, "second.png");
    }

    #[test]
    fn chat_send_button_sits_beside_the_editor_in_a_narrow_pane() {
        let (app, _, _) = chat_fixture();
        let view = view::build(&app);
        let dock = view.regions()[1].unwrap();
        assert!(dock.child_nodes().iter().any(|row| {
            row.kind() == "row"
                && matches!(row.child_nodes(), [editor, send]
                    if editor.kind() == "editor" && send.kind() == "button" && send.props()["text"] == "Send")
        }));
    }

    #[test]
    fn chat_settings_overlay_isolates_recovery_input_and_preserves_the_draft() {
        use tern_sdk::keys::Key;
        let (mut app, mut rx, token) = chat_fixture();
        app.key(&Key {
            text: Some("unfinished".into()),
            ..Key::named("paste")
        });
        app.paste_output(
            1,
            paste::Output::Image {
                filename: "screenshot.png".into(),
                bytes: b"\x89PNG\r\n\x1a\npicture".to_vec(),
            },
            |_| None,
        );
        app.action(Msg::OpenSettings);
        let view = view::build(&app);
        let dock = view.regions()[1].unwrap().to_json().to_string();
        assert!(dock.contains("unfinished") && dock.contains("screenshot.png"));
        let layer = view.regions()[2].unwrap();
        assert_eq!(layer.child_nodes()[0].props()["modal"], true);
        app.key(&Key::named("enter"));
        app.action(Msg::Send(1));
        app.action(Msg::Focus(Field::Recovery));
        app.key(&Key {
            text: Some("private".into()),
            ..Key::named("paste")
        });
        assert!(
            !app.chat
                .as_ref()
                .unwrap()
                .settings
                .as_ref()
                .unwrap()
                .recovery
                .is_empty()
        );
        assert!(rx.try_recv().is_err());
        app.key(&Key::named("escape"));
        assert!(view::build(&app).regions()[2].is_none());
        assert!(app.focused == Some(Field::Compose(token.generation)));
        let draft = &app.chat.as_ref().unwrap().drafts[&token.room];
        assert_eq!(draft.editor.text, "unfinished");
        assert_eq!(draft.attachments[0].file.filename, "screenshot.png");
        app.action(Msg::OpenSettings);
        assert!(
            app.chat
                .as_ref()
                .unwrap()
                .settings
                .as_ref()
                .unwrap()
                .recovery
                .is_empty()
        );
    }

    #[test]
    fn chat_send_shortcut_can_be_changed_without_opening_a_room() {
        let (mut app, _rx, _) = chat_fixture();
        app.chat.as_mut().unwrap().selected = None;
        app.action(Msg::OpenSettings);
        let settings = view::build(&app);
        assert!(
            settings.regions()[2]
                .unwrap()
                .to_json()
                .to_string()
                .contains("Enter sends")
        );
        app.action(Msg::ToggleSendKey);
        let settings = view::build(&app);
        assert!(
            settings.regions()[2]
                .unwrap()
                .to_json()
                .to_string()
                .contains("Ctrl+Enter sends")
        );
    }

    #[test]
    fn chat_resizing_through_the_room_list_restores_composer_focus() {
        let (mut app, _rx, token) = chat_fixture();
        app.action(Msg::BrowseRooms);
        assert!(app.focused.is_none());
        app.resize(120);
        assert!(app.focused == Some(Field::Compose(token.generation)));
        app.resize(42);
        assert!(app.focused.is_none());
        assert!(app.key(&tern_sdk::keys::Key::named("enter")));
        assert!(app.focused == Some(Field::Compose(token.generation)));
        assert!(view::build(&app).regions()[1].is_some());
    }

    #[test]
    fn chat_room_navigation_on_narrow_panes_keeps_the_draft() {
        use tern_sdk::keys::Key;
        let (mut app, _rx, token) = chat_fixture();
        app.key(&Key {
            text: Some("unfinished".into()),
            ..Key::named("paste")
        });
        app.action(Msg::BrowseRooms);
        assert!(view::build(&app).regions()[1].is_none());
        app.action(Msg::Open(token.room.clone()));
        let view = view::build(&app);
        let dock = view.regions()[1].unwrap().to_json();
        assert!(dock.to_string().contains("unfinished"));
    }

    #[test]
    fn chat_closing_an_image_cancels_the_download_and_keeps_the_draft() {
        use tern_sdk::keys::Key;
        let (mut app, _, token) = chat_fixture();
        app.key(&Key {
            text: Some("draft".into()),
            ..Key::named("paste")
        });
        let (tx, rx) = oneshot::channel();
        app.chat.as_mut().unwrap().selected.as_mut().unwrap().viewer = Some(ImageViewer {
            key: "photo".into(),
            uri: "mxc://example.org/original".into(),
            filename: "photo.png".into(),
            state: ImageState::Loading(rx),
        });
        app.key(&Key::named("enter"));
        assert!(!tx.is_closed());
        app.key(&Key::named("escape"));
        assert!(tx.is_closed());
        assert!(view::build(&app).regions()[2].is_none());
        assert_eq!(
            app.chat.as_ref().unwrap().drafts[&token.room].editor.text,
            "draft"
        );
    }

    #[test]
    fn chat_room_avatar_follows_the_uri_in_the_narrow_header_and_shared_room_list() {
        use tern_sdk::reconcile::{Doc, Tree};

        fn room_row(node: &Tree, category: &str, blob: Option<&str>) -> bool {
            let children = node.children();
            (children
                .iter()
                .any(|item| item.kind() == "badge" && item.props()["text"] == category)
                && children.iter().any(|item| {
                    item.kind() == "avatar"
                        && item.props()["text"] == "General"
                        && item.props().get("blob").and_then(|id| id.as_str()) == blob
                }))
                || children.iter().any(|child| room_row(child, category, blob))
        }
        let shows_room = |app: &App, category: &str, blob: Option<&str>| {
            let doc = Doc::from_view(view::build(app)).unwrap();
            room_row(doc.regions()[0].as_ref().unwrap(), category, blob)
        };

        let (mut app, _, token) = chat_fixture();
        let uri: OwnedMxcUri = "mxc://example.org/room".into();
        let rooms = |direct, avatar| {
            matrix::Event::Rooms(Arc::new(vec![Room {
                id: token.room.clone(),
                name: "General".into(),
                direct,
                avatar,
            }]))
        };
        let completion = || {
            matrix::Event::RoomAvatar(
                uri.clone(),
                matrix::Preview {
                    data: Vec::new(),
                    mime: "image/png",
                    original: false,
                },
                Arc::new(tokio::sync::Semaphore::new(1))
                    .try_acquire_owned()
                    .unwrap(),
            )
        };
        app.event(rooms(true, Some(uri.clone())), |_| unreachable!());
        app.event(completion(), |_| Some("room-photo".into()));
        assert!(shows_room(&app, "DM", Some("room-photo")));
        app.action(Msg::BrowseRooms);
        app.event(rooms(false, Some(uri.clone())), |_| unreachable!());
        assert!(shows_room(&app, "Group", Some("room-photo")));

        app.event(rooms(false, None), |_| unreachable!());
        app.event(completion(), |_| panic!("published a removed avatar"));
        assert!(shows_room(&app, "Group", None));
        app.event(rooms(true, Some(uri.clone())), |_| unreachable!());
        assert!(shows_room(&app, "DM", None));
    }

    #[test]
    fn chat_discarded_room_previews_are_not_published_to_tern() {
        let (mut app, _, mut token) = chat_fixture();
        token.generation += 1;
        app.event(
            matrix::Event::Preview(
                token,
                matrix::PreviewKey::Avatar("mxc://example.org/avatar".into()),
                Some(matrix::Preview {
                    data: Vec::new(),
                    mime: "image/png",
                    original: false,
                }),
                Arc::new(tokio::sync::Semaphore::new(1))
                    .try_acquire_owned()
                    .unwrap(),
            ),
            |_| panic!("published a preview for another room"),
        );
    }

    fn reporting_timeline(app: &App) -> String {
        use tern_sdk::reconcile::{Doc, Tree};

        fn find(node: &Tree) -> Option<&str> {
            if node.kind() == "scroll" && node.props().get("report")?.as_bool()? {
                return Some(node.id());
            }
            node.children().iter().find_map(find)
        }

        let doc = Doc::from_view(view::build(app)).unwrap();
        find(doc.regions()[0].as_ref().unwrap()).unwrap().to_owned()
    }

    fn scroll_event(id: &str, top: f64, height: u32) -> Event {
        let body = serde_json::json!({
            "ev": "scroll", "sf": "screen", "id": id,
            "value": {
                "top": top, "left": 0,
                "view": {"w": 480, "h": 320}, "content": {"w": 480, "h": height}
            }
        });
        Event::decode(body.as_object().unwrap().clone())
    }

    #[test]
    fn chat_scroll_requests_history_once_and_leaves_retry_to_the_user() {
        let (mut app, mut rx, token) = chat_fixture();
        let id = reporting_timeline(&app);
        let near = scroll_event(&id, 199.5, 2400);
        assert!(app.timeline_scroll("screen", &near));
        assert!(matches!(rx.try_recv(), Ok(Command::History(s)) if s == token));
        assert!(!app.timeline_scroll("screen", &near));
        assert!(rx.try_recv().is_err());

        app.event(
            matrix::Event::History(token.clone(), Err("Offline")),
            |_| unreachable!(),
        );
        assert!(!app.timeline_scroll("screen", &near));
        assert!(rx.try_recv().is_err());
        app.action(Msg::History);
        assert!(matches!(rx.try_recv(), Ok(Command::History(s)) if s == token));
        app.event(matrix::Event::History(token, Ok(true)), |_| unreachable!());
        assert!(!app.timeline_scroll("screen", &near));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn chat_scroll_ignores_bottom_hidden_stale_and_malformed_reports() {
        let (mut app, mut rx, token) = chat_fixture();
        let id = reporting_timeline(&app);
        let top = scroll_event(&id, 0.0, 2400);
        assert!(!app.timeline_scroll("other", &top));
        for event in [
            scroll_event("main.workspace.content.list", 0.0, 2400),
            scroll_event(&id, 200.0, 2400),
            scroll_event(&id, 80.0, 400),
            scroll_event(&id, 0.0, 320),
            scroll_event(&id, 0.0, 200),
            scroll_event(&id, -1.0, 2400),
        ] {
            assert!(!app.timeline_scroll("screen", &event));
        }
        for field in ["top", "view", "content"] {
            let mut raw = top.raw().clone();
            raw.get_mut("value")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(!app.timeline_scroll("screen", &Event::decode(raw)));
        }
        let mut raw = top.raw().clone();
        raw.insert("ev".into(), "change".into());
        assert!(!app.timeline_scroll("screen", &Event::decode(raw)));
        app.action(Msg::OpenRoomPicker);
        assert!(!app.timeline_scroll("screen", &top));
        app.action(Msg::CloseRoomPicker);
        app.action(Msg::BrowseRooms);
        assert!(!app.timeline_scroll("screen", &top));
        assert!(rx.try_recv().is_err());

        app.open_room(token.room, None, true);
        let Ok(Command::Open(next, _)) = rx.try_recv() else {
            panic!()
        };
        app.event(
            matrix::Event::Timeline(next.clone(), Entries::new()),
            |_| unreachable!(),
        );
        assert!(!app.timeline_scroll("screen", &top));
        assert!(rx.try_recv().is_err());
        let current = reporting_timeline(&app);
        assert_eq!(
            app.take_timeline_scroll(),
            Some((current.clone(), ScrollBy::End))
        );
        assert!(app.timeline_scroll("screen", &scroll_event(&current, 0.0, 2400)));
        assert!(matches!(rx.try_recv(), Ok(Command::History(s)) if s == next));
    }

    #[test]
    fn chat_scroll_anchors_exact_top_with_composer_focus_until_the_user_moves() {
        let (mut app, mut rx, token) = chat_fixture();
        app.key(&tern_sdk::keys::Key {
            text: Some("unsent".into()),
            ..tern_sdk::keys::Key::named("paste")
        });
        let id = reporting_timeline(&app);
        assert!(app.timeline_scroll("screen", &scroll_event(&id, 15.0, 2400)));
        assert!(matches!(rx.try_recv(), Ok(Command::History(s)) if s == token));
        assert!(!app.timeline_scroll("screen", &scroll_event(&id, 0.0, 2400)));
        let reader = &mut app.chat.as_mut().unwrap().selected.as_mut().unwrap().reader;
        reader.key = Some("last".into());
        let original = ["first", "last"];
        let expanded = ["older", "first", "last"];
        reader.update(original.into_iter(), expanded.into_iter(), false);
        assert_eq!(reader.key.as_deref(), Some("last"));
        assert_eq!(
            app.take_timeline_reveal(),
            Some((format!("{id}.1-first"), RevealAt::Start))
        );
        assert!(app.take_timeline_reveal().is_none());
        assert!(app.focused == Some(Field::Compose(token.generation)));
        assert_eq!(
            app.chat.as_ref().unwrap().drafts[&token.room].editor.text,
            "unsent"
        );

        assert!(!app.timeline_scroll("screen", &scroll_event(&id, 0.0, 2400)));
        assert!(!app.timeline_scroll("screen", &scroll_event(&id, 400.0, 2400)));
        let reader = &mut app.chat.as_mut().unwrap().selected.as_mut().unwrap().reader;
        reader.update(
            expanded.into_iter(),
            ["oldest", "older", "first", "last"].into_iter(),
            false,
        );
        assert!(app.take_timeline_reveal().is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn chat_scroll_explicit_end_wins_over_concurrent_history_prepend() {
        let (mut app, _rx, _) = chat_fixture();
        let id = reporting_timeline(&app);
        assert!(app.timeline_scroll("screen", &scroll_event(&id, 0.0, 2400)));
        assert!(app.key(&tern_sdk::keys::Key {
            alt: true,
            ..tern_sdk::keys::Key::named("end")
        }));
        let reader = &mut app.chat.as_mut().unwrap().selected.as_mut().unwrap().reader;
        reader.update(["first"].into_iter(), ["older", "first"].into_iter(), false);
        assert_eq!(app.take_timeline_scroll(), Some((id, ScrollBy::End)));
        assert!(app.take_timeline_reveal().is_none());
    }

    #[test]
    fn chat_reading_uses_message_identity_across_a_prepend() {
        let mut reader = TimelineReader::default();
        let original = ["first", "middle", "last"];
        reader.select("last");
        assert!(!reader.step(original.into_iter(), true));
        assert_eq!(reader.key.as_deref(), Some("middle"));
        assert!(!reader.step(original.into_iter(), true));
        assert!(reader.step(original.into_iter(), true));
        assert_eq!(reader.key.as_deref(), Some("first"));
        let _ = reader.reveal.take();

        let expanded = ["older", "first", "middle", "last"];
        reader.update(original.into_iter(), expanded.into_iter(), true);
        assert!(
            matches!(reader.reveal.take(), Some(TimelineReveal::Anchor(key)) if key == "first")
        );
        assert_eq!(reader.key.as_deref(), Some("first"));
        reader.update(
            expanded.into_iter(),
            ["older", "first", "middle", "last", "new"].into_iter(),
            true,
        );
        assert!(reader.reveal.is_none());
        assert!(!reader.step(expanded.into_iter(), true));
        assert_eq!(reader.key.as_deref(), Some("older"));
        assert!(!reader.step(expanded.into_iter(), false));
        assert_eq!(reader.key.as_deref(), Some("first"));
    }

    #[test]
    fn chat_keyboard_history_coalesces_retries_and_stops_at_eof() {
        use tern_sdk::keys::Key;
        let (mut app, mut rx, token) = chat_fixture();
        let up = Key::named("up");
        assert!(app.key(&Key::named("tab")));
        assert!(app.key(&up));
        assert!(matches!(rx.try_recv(), Ok(Command::History(s)) if s == token));
        assert!(app.key(&up));
        assert!(rx.try_recv().is_err());

        app.event(
            matrix::Event::History(token.clone(), Err("Offline")),
            |_| unreachable!(),
        );
        assert!(app.key(&up));
        assert!(matches!(rx.try_recv(), Ok(Command::History(s)) if s == token));
        app.event(matrix::Event::History(token, Ok(true)), |_| unreachable!());
        assert_eq!(app.take_timeline_scroll(), None);
        assert!(app.key(&up));
        assert!(rx.try_recv().is_err());
        assert!(app.key(&Key::named("tab")));
        assert!(matches!(app.focused, Some(Field::Compose(1))));
    }

    #[test]
    fn chat_page_up_prefetches_history_without_stealing_the_draft() {
        let (mut app, mut rx, token) = chat_fixture();
        let id = reporting_timeline(&app);
        app.key(&tern_sdk::keys::Key {
            name: "paste".into(),
            text: Some("keep this draft".into()),
            ..Default::default()
        });
        assert!(app.key(&tern_sdk::keys::Key::named("page_up")));
        assert_eq!(
            app.take_timeline_scroll(),
            Some((id.clone(), ScrollBy::PageUp))
        );
        assert!(matches!(rx.try_recv(), Ok(Command::History(s)) if s == token));
        assert!(app.key(&tern_sdk::keys::Key::named("page_up")));
        assert_eq!(
            app.take_timeline_scroll(),
            Some((id.clone(), ScrollBy::PageUp))
        );
        assert!(rx.try_recv().is_err());
        assert!(app.key(&tern_sdk::keys::Key::named("page_down")));
        assert_eq!(
            app.take_timeline_scroll(),
            Some((id.clone(), ScrollBy::PageDown))
        );
        assert!(matches!(app.focused, Some(Field::Compose(1))));
        assert_eq!(
            app.chat.as_ref().unwrap().drafts[&token.room].editor.text,
            "keep this draft"
        );
        assert!(rx.try_recv().is_err());
        app.event(matrix::Event::History(token, Ok(true)), |_| unreachable!());
        assert!(app.key(&tern_sdk::keys::Key::named("page_up")));
        assert_eq!(
            app.take_timeline_scroll(),
            Some((id.clone(), ScrollBy::PageUp))
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn chat_unrecognized_commands_are_not_posted_and_double_slash_escapes() {
        let (mut app, mut rx, token) = chat_fixture();
        let field = Field::Compose(token.generation);
        let paste = |text: &str| tern_sdk::keys::Key {
            name: "paste".into(),
            text: Some(text.into()),
            ..Default::default()
        };
        app.input(
            field,
            editor::Input::Key(&paste("  /nosuchcommand private args")),
        );
        app.action(Msg::Send(token.generation));
        assert!(rx.try_recv().is_err());
        let draft = app
            .chat
            .as_mut()
            .unwrap()
            .drafts
            .get_mut(&token.room)
            .unwrap();
        assert_eq!(draft.editor.text, "  /nosuchcommand private args");
        draft.editor = Editor::default();
        app.input(field, editor::Input::Key(&paste("//join is literal")));
        app.action(Msg::Send(token.generation));
        assert!(
            matches!(rx.try_recv(), Ok(Command::Send(s, text, None, false, None)) if s == token && text == "/join is literal")
        );
    }

    #[test]
    fn chat_destructive_command_requires_confirmation_and_escape_keeps_draft() {
        let (mut app, mut rx, token) = chat_fixture();
        let draft = "/ban @spam:example.org";
        app.key(&tern_sdk::keys::Key {
            name: "paste".into(),
            text: Some(draft.into()),
            ..Default::default()
        });
        app.action(Msg::Send(token.generation));
        assert!(rx.try_recv().is_err());
        assert!(app.key(&tern_sdk::keys::Key {
            name: "escape".into(),
            ..Default::default()
        }));
        assert_eq!(
            app.chat.as_ref().unwrap().drafts[&token.room].editor.text,
            draft
        );
        app.action(Msg::Send(token.generation));
        app.action(Msg::SubmitSlashDialog);
        assert!(
            matches!(rx.try_recv(), Ok(Command::Slash(Some(origin), invocation)) if origin == token && invocation.name == "ban")
        );
    }

    #[test]
    fn chat_empty_account_can_open_a_room_through_global_command() {
        let (mut app, mut rx, token) = chat_fixture();
        app.chat.as_mut().unwrap().selected = None;
        app.columns = 120;
        app.focus(Some(Field::GlobalCommand));
        app.key(&tern_sdk::keys::Key {
            name: "paste".into(),
            text: Some(format!("/join {}", token.room)),
            ..Default::default()
        });
        let rooms = app.chat.as_ref().unwrap().rooms.clone();
        app.event(matrix::Event::Rooms(rooms), |_| unreachable!());
        assert!(app.chat.as_ref().unwrap().selected.is_none());
        assert!(rx.try_recv().is_err());
        app.action(Msg::RunGlobalCommand);
        assert!(
            matches!(rx.try_recv(), Ok(Command::Slash(None, invocation)) if invocation.name == "join" && invocation.args == token.room.as_str())
        );
        let rooms = app.chat.as_ref().unwrap().rooms.clone();
        app.event(matrix::Event::Rooms(rooms), |_| unreachable!());
        assert!(rx.try_recv().is_err());
        app.event(
            matrix::Event::Slash(
                None,
                Ok(slash::Effect::Open {
                    room: token.room.clone(),
                    event: None,
                }),
            ),
            |_| unreachable!(),
        );
        assert!(
            matches!(rx.try_recv(), Ok(Command::Open(selection, None)) if selection.room == token.room)
        );
    }

    #[test]
    fn chat_background_room_cannot_hide_a_new_global_confirmation() {
        let (mut app, mut rx, token) = chat_fixture();
        app.key(&tern_sdk::keys::Key {
            name: "paste".into(),
            text: Some("/myroomnick Room Ada".into()),
            ..Default::default()
        });
        app.action(Msg::Send(token.generation));
        assert!(matches!(rx.try_recv(), Ok(Command::Slash(..))));
        app.event(matrix::Event::Rooms(Arc::default()), |_| unreachable!());
        app.focus(Some(Field::GlobalCommand));
        app.key(&tern_sdk::keys::Key {
            name: "paste".into(),
            text: Some("/logout".into()),
            ..Default::default()
        });
        app.action(Msg::RunGlobalCommand);
        app.event(
            matrix::Event::Slash(
                Some(token),
                Ok(slash::Effect::VerifyDevice {
                    user: matrix_sdk::ruma::UserId::parse("@alice:example.org").unwrap(),
                    device: "ALICE".into(),
                }),
            ),
            |_| unreachable!(),
        );
        assert!(app.chat.as_ref().unwrap().settings.is_none());
        assert!(matches!(
            app.slash_dialog,
            Some(slash_ui::Dialog::Confirm { .. })
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn chat_room_nickname_is_not_sent_as_a_message() {
        let (mut app, mut rx, token) = chat_fixture();
        app.key(&tern_sdk::keys::Key {
            name: "paste".into(),
            text: Some("/myroomnick Room Ada".into()),
            ..Default::default()
        });
        app.action(Msg::Send(token.generation));
        assert!(
            matches!(rx.try_recv(), Ok(Command::Slash(Some(s), invocation)) if s == token && invocation.name == "myroomnick" && invocation.args == "Room Ada")
        );
        app.event(
            matrix::Event::Slash(Some(token.clone()), Err("Nickname rejected".into())),
            |_| unreachable!(),
        );
        assert_eq!(
            app.chat.as_ref().unwrap().drafts[&token.room].editor.text,
            "/myroomnick Room Ada"
        );
        app.action(Msg::Send(token.generation));
        assert!(matches!(rx.try_recv(), Ok(Command::Slash(..))));
        app.event(
            matrix::Event::Slash(
                Some(token.clone()),
                Ok(slash::Effect::Done("Room nickname updated.".into())),
            ),
            |_| unreachable!(),
        );
        assert!(
            app.chat.as_ref().unwrap().drafts[&token.room]
                .editor
                .text
                .is_empty()
        );
    }

    #[test]
    fn chat_send_rejoins_live_end_but_remote_updates_do_not_jump() {
        let (mut app, mut rx, token) = chat_fixture();
        app.event(
            matrix::Event::Timeline(token.clone(), Entries::new()),
            |_| unreachable!(),
        );
        assert_eq!(app.take_timeline_scroll(), None);
        let paste = tern_sdk::keys::Key {
            name: "paste".into(),
            text: Some("hello".into()),
            ..Default::default()
        };
        app.key(&paste);
        app.action(Msg::Send(token.generation));
        assert!(
            matches!(rx.try_recv(), Ok(Command::Send(s, body, None, false, None)) if s == token && body == "hello")
        );
        assert_eq!(
            app.take_timeline_scroll(),
            Some((reporting_timeline(&app), ScrollBy::End))
        );
        app.event(
            matrix::Event::Timeline(token, Entries::new()),
            |_| unreachable!(),
        );
        assert_eq!(app.take_timeline_scroll(), None);
    }

    #[test]
    fn chat_shortcut_keeps_newlines_and_only_sends_on_the_selected_chord() {
        use tern_sdk::keys::Key;
        let (mut app, mut rx, token) = chat_fixture();
        let enter = Key::named("enter");
        let ctrl_enter = Key {
            ctrl: true,
            ..enter.clone()
        };
        let shift_enter = Key {
            shift: true,
            ..enter.clone()
        };
        app.action(Msg::OpenSettings);
        app.action(Msg::ToggleSendKey);
        app.action(Msg::CloseSettings);
        app.key(&Key {
            text: Some("first".into()),
            ..Key::named("paste")
        });
        assert!(app.key(&enter));
        assert!(app.key(&shift_enter));
        assert!(rx.try_recv().is_err());
        assert!(app.key(&ctrl_enter));
        assert!(
            matches!(rx.try_recv(), Ok(Command::Send(s, body, None, false, None)) if s == token && body == "first\n\n")
        );
        app.event(
            matrix::Event::Sent(token.room.clone(), true),
            |_| unreachable!(),
        );
        app.action(Msg::OpenSettings);
        app.action(Msg::ToggleSendKey);
        app.action(Msg::CloseSettings);
        app.key(&Key {
            text: Some("second".into()),
            ..Key::named("paste")
        });
        app.key(&ctrl_enter);
        assert!(rx.try_recv().is_err());
        assert!(app.key(&enter));
        assert!(
            matches!(rx.try_recv(), Ok(Command::Send(s, body, None, false, None)) if s == token && body == "second")
        );
    }

    #[test]
    fn chat_full_queue_keeps_the_draft_and_scroll_position() {
        use tern_sdk::keys::Key;
        let (mut app, _rx, token) = chat_fixture();
        app.key(&Key {
            text: Some("draft".into()),
            ..Key::named("paste")
        });
        app.tx
            .try_send(Command::History(token.clone()))
            .ok()
            .unwrap();
        app.action(Msg::Send(token.generation));
        assert_eq!(app.take_timeline_scroll(), None);
        let draft = &app.chat.as_ref().unwrap().drafts[&token.room];
        assert_eq!(draft.editor.text, "draft");
        assert!(!draft.sending);
    }
}
