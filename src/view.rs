use jiff::{Timestamp, tz::TimeZone};
use matrix_sdk_ui::timeline::TimelineDetails;
use tern_sdk::{
    spans,
    ui::{self, Bound, Extent, Node, View},
};

use crate::{
    App, Chat, Field, ImageState, ImageViewer, Msg, Selected,
    editor::{Editor, Secret},
    matrix::{Connection, Entry, entry, excerpt},
    rich_text,
    store::{AuthMethod, SendKey},
    verification::Step,
};

fn timeline_key(generation: u64) -> String {
    format!("timeline-{generation}")
}

pub(crate) fn timeline_id(generation: u64) -> String {
    format!("main.workspace.content.detail.{}", timeline_key(generation))
}

// Tern's screen main has 6px of padding on each vertical edge. Fit its
// content box, not its padding box, or main gains its own scroll range.
pub(crate) const CHAT_STYLE: &str = r#"
    [data-role="maternix.workspace"] {
        position: absolute;
        inset: 6px 0;
        overflow: clip;
    }
    [data-role="maternix.workspace"] .sf-scroll-view {
        overscroll-behavior-y: contain;
    }
    [data-role="maternix.message"] {
        content-visibility: auto;
        contain-intrinsic-height: auto 64px;
    }
    [data-role="maternix.message"][data-mark="pick"] {
        box-shadow: inset 2px 0 var(--accent);
    }
    [data-role="maternix.original"],
    [data-role="maternix.original"] .sf-img-frame {
        width: 100%;
        height: 100%;
        min-height: 0;
        object-fit: contain;
    }
"#;

pub(crate) fn build(app: &App) -> View<Msg> {
    let head = ui::row()
        .key("head")
        .justify("between")
        .align("center")
        .child(ui::text(spans![ui::span("Matrix").style("title")]).key("title"));
    let notice = app.notice.as_ref().map(|text| {
        ui::text(spans![ui::span(text.as_str()).style("warning")])
            .key("notice")
            .into()
    });
    let Some(chat) = &app.chat else {
        let mut main = vec![head.into()];
        main.extend(notice);
        main.push(signin(app));
        return View::new().main(main);
    };
    let security_state = chat.security_state.borrow();
    let incoming = security_state
        .flow
        .as_ref()
        .is_some_and(|f| matches!(f.step, Step::Incoming));
    let (status, tone) = match chat.connection {
        Connection::Syncing => ("Syncing", "pending"),
        Connection::Online => ("Connected", "success"),
        Connection::Offline => ("Reconnecting", "warning"),
    };
    let mut actions = ui::row().key("actions").gap("sm").align("center");
    if !app.narrow() {
        actions = actions.child(
            ui::text(spans![ui::span(chat.user.as_str()).style("mono muted")])
                .key("user")
                .lines(1u32),
        );
    }
    actions = actions.child(ui::badge(status).key("status").tone(tone));
    if incoming {
        actions = actions.child(
            ui::button(if app.narrow() {
                "Verify"
            } else {
                "Verification request"
            })
            .key("verify-request")
            .variant("primary")
            .on_click(Msg::OpenSettings),
        );
    }
    actions = actions.child(
        ui::button("")
            .key("choose-room")
            .icon("search")
            .title("Switch rooms (Alt+R)")
            .variant("quiet")
            .on_click(Msg::OpenRoomPicker),
    );
    actions = actions.child(
        ui::button("")
            .key("settings")
            .icon("gear")
            .title("Settings")
            .variant("quiet")
            .on_click(Msg::OpenSettings),
    );
    let head = head.child(actions);
    let mut main = vec![head.into()];
    let (shortcut, hint) = match app.send_key {
        SendKey::Enter => ("Enter sends", "Enter to send · Shift+Enter for a new line"),
        SendKey::CtrlEnter => (
            "Ctrl+Enter sends",
            "Ctrl+Enter to send · Enter or Shift+Enter for a new line",
        ),
    };
    let mut notices = notice.into_iter().chain(app.shortcut_notice.map(|warning| {
        ui::text(spans![ui::span(warning).style("warning")])
            .key("shortcut-notice")
            .into()
    }));
    if chat.settings.is_none() {
        main.extend(notices.by_ref());
    }
    let workspace = ui::col()
        .key("workspace")
        .role("maternix.workspace")
        .gap("sm")
        .children(main)
        .child(room_view(app, chat));
    let mut view = View::new().main(tern_sdk::nodes![workspace]);
    if let Some(settings) = &chat.settings {
        let panel = ui::overlay()
            .key("settings")
            .head("Settings")
            .size("lg")
            .modal(true)
            .end(
                ui::button("Close")
                    .key("close")
                    .title("Close settings (Esc)")
                    .variant("quiet")
                    .on_click(Msg::CloseSettings),
            )
            .children(notices)
            .child(
                ui::card()
                    .key("keyboard")
                    .head("Send shortcut")
                    .child(
                        ui::button(shortcut)
                            .key("send-key")
                            .title("Change send shortcut")
                            .on_click(Msg::ToggleSendKey),
                    )
                    .child(ui::text(spans![ui::span(hint).style("muted")]).key("hint")),
            )
            .children(security(&settings.recovery, &security_state));
        view = view.layer(tern_sdk::nodes![panel]);
    } else if let Some(viewer) = app.viewer() {
        view = view.layer(tern_sdk::nodes![original_image(viewer)]);
    } else if let Some(dialog) = &app.slash_dialog {
        view = view.layer(tern_sdk::nodes![dialog.view()]);
    } else if let Some(picker) = &app.room_picker {
        view = view.layer(tern_sdk::nodes![picker.view(&chat.rooms)]);
    } else if let Some(completion) = app.completion_view() {
        view = view.layer(tern_sdk::nodes![completion]);
    }
    if !app.show_room_list(chat)
        && let Some(selected) = chat.selected.as_ref().filter(|s| s.entries.is_some())
    {
        let generation = selected.token.generation;
        let draft = chat.drafts.get(&selected.token.room);
        let text = draft.map_or("", |d| d.editor.text.as_str());
        let sending = draft.is_some_and(|d| d.sending);
        let editing = draft.is_some_and(|d| d.editing.is_some());
        let reading = draft.is_some_and(|d| d.reading_files);
        let files = draft.map_or(&[][..], |d| d.attachments.as_slice());
        let mut send = ui::button(if editing { "Save" } else { "Send" })
            .key("send")
            .title(hint)
            .variant("primary")
            .busy(sending || reading)
            .on_click(Msg::Send(generation));
        if reading {
            send = send.disabled("Reading attachments…");
        } else if text.trim().is_empty() && files.is_empty() {
            send = send.disabled("Write a message or paste an attachment first");
        }
        let composer = ui::row()
            .key("composer")
            .gap("sm")
            .align("end")
            .child(
                ui::editor()
                    .key(format!("editor-{generation}"))
                    .variant("field")
                    .grow(1.0)
                    .max_lines(5u32)
                    .placeholder(if files.is_empty() {
                        "Write a message…"
                    } else {
                        "Add a caption…"
                    })
                    .text(text)
                    .cursor(draft.map_or(0, |d| d.editor.cursor))
                    .readonly(sending)
                    .on_focus(Msg::Focus(Field::Compose(generation)))
                    .on_edit(move |_| Msg::Edit(Field::Compose(generation))),
            )
            .child(send);
        let mut dock: Vec<Node<Msg>> = Vec::new();
        if editing || draft.is_some_and(|draft| draft.reply.is_some()) {
            let (label, cancel) = if let Some(reply) = draft.and_then(|draft| draft.reply.as_ref())
            {
                (
                    spans![
                        ui::span("Replying to ").style("muted"),
                        ui::span(reply.author.as_str()).style("strong"),
                        ui::span(" · ").style("muted"),
                        ui::span(reply.excerpt.as_str()).style("muted"),
                    ],
                    "Cancel reply (Esc)",
                )
            } else {
                (
                    spans![ui::span("Editing message").style("muted")],
                    "Cancel edit (Esc)",
                )
            };
            let quote = ui::row()
                .key("reply-preview")
                .gap("xs")
                .child(ui::text(label).key("quote").lines(1u32).grow(1.0))
                .child(
                    ui::button("")
                        .key("cancel")
                        .icon("x")
                        .title(cancel)
                        .size("sm")
                        .variant("quiet")
                        .on_click(Msg::CancelReply(generation)),
                );
            dock.push(quote.into());
        }
        if !files.is_empty() {
            let mut tray = ui::scroll()
                .key("attachments")
                .gap("xs")
                .max(Bound::h(Extent::Lines(7.0)));
            for pending in files {
                let file = &pending.file;
                let remove = Msg::RemoveAttachment(generation, pending.id);
                let key = format!("file-{}", pending.id);
                if app.native_attachments {
                    let mut chip = ui::attachment(file.filename.as_str())
                        .key(key)
                        .mime(file.mime.as_ref())
                        .size(file.bytes.len() as u64)
                        .removable(!sending && !reading)
                        .on_action("remove", remove);
                    if let Some(blob) = &pending.blob {
                        chip = chip.blob(blob.as_str());
                    }
                    if sending {
                        chip = chip.state("uploading");
                    }
                    tray = tray.child(chip);
                } else {
                    let mut row = ui::row().key(key).align("center").gap("sm");
                    if let Some(blob) = &pending.blob {
                        row = row.child(
                            ui::image()
                                .blob(blob.as_str())
                                .alt(file.filename.as_str())
                                .max(Bound::h(Extent::Lines(3.0))),
                        );
                    }
                    row = row.child(ui::text(file.filename.as_str()).lines(1u32).grow(1.0));
                    if !sending && !reading {
                        row = row.child(ui::button("Remove").size("sm").on_click(remove));
                    }
                    tray = tray.child(row);
                }
            }
            dock.push(tray.into());
        }
        dock.extend(crate::receipts::indicator(selected, &chat.user));
        dock.push(composer.into());
        view = view.dock(dock);
    } else if chat.selected.is_none() {
        let draft = &chat.global_command;
        let command = ui::input()
            .key("entry")
            .variant("field")
            .grow(1.0)
            .aria("Matrix command")
            .placeholder("Matrix command (try /help)")
            .text(draft.editor.text.as_str())
            .cursor(draft.editor.cursor)
            .readonly(draft.sending)
            .on_focus(Msg::Focus(Field::GlobalCommand))
            .on_edit(|_| Msg::Edit(Field::GlobalCommand));
        let mut run = ui::button("Run")
            .key("run")
            .variant("primary")
            .busy(draft.sending)
            .on_click(Msg::RunGlobalCommand);
        if draft.editor.text.trim().is_empty() {
            run = run.disabled("Write a command first");
        }
        view = view.dock(tern_sdk::nodes![
            ui::row()
                .key("global-command")
                .gap("sm")
                .child(command)
                .child(run)
        ]);
    }
    view
}

fn original_image(viewer: &ImageViewer) -> Node<Msg> {
    let panel = ui::overlay()
        .key("original")
        .size("full")
        .modal(true)
        .head(viewer.filename.as_str())
        .end(
            ui::button("Close")
                .variant("quiet")
                .title("Close image (Esc)")
                .on_click(Msg::CloseImage),
        );
    match &viewer.state {
        ImageState::Loading(_) => panel.child(ui::text("Loading original image…")),
        ImageState::Failed(reason) => panel.child(ui::text(*reason)),
        ImageState::Ready(blob) => panel.child(
            ui::image()
                .key("image")
                .role("maternix.original")
                .blob(blob.as_str())
                .alt(viewer.filename.as_str()),
        ),
    }
    .into()
}

fn signin(app: &App) -> Node<Msg> {
    if let Some(browser) = &app.login.browser {
        let cancel = ui::button("Cancel")
            .key("cancel")
            .on_click(Msg::CancelBrowser);
        let card = ui::card()
            .key("browser")
            .head("Browser sign-in")
            .max(Bound::w(Extent::Ch(72.0)));
        let Some(url) = &browser.url else {
            return card
                .child(ui::text("Preparing browser sign-in…").key("preparing"))
                .child(cancel)
                .into();
        };
        let mut submit = ui::button("Complete sign-in")
            .key("submit")
            .variant("primary")
            .busy(browser.submitting)
            .on_click(Msg::SubmitCallback);
        if browser.callback.is_empty() {
            submit = submit.disabled("Paste the callback address first");
        }
        return card
            .child(ui::text(spans![ui::span("Open Matrix authorization").href(url.as_str())]).key("authorize"))
            .child(ui::text("After approving, this tab signs in automatically if it receives the callback. If the browser cannot load the 127.0.0.1 page, copy the full address from its address bar and paste it below.").key("instructions"))
            .child(secret("Callback address", Field::Callback, &browser.callback).key("callback").readonly(browser.submitting))
            .child(ui::row().key("actions").gap("sm").child(submit).child(cancel))
            .into();
    }
    if app.busy {
        return ui::text("Connecting to Matrix…").key("loading").into();
    }
    let login = &app.login;
    let mut buttons = ui::row().key("actions").gap("sm");
    if login.reauth != Some(AuthMethod::Password) {
        buttons = buttons.child(
            ui::button("Sign in with browser")
                .key("oauth")
                .variant("primary")
                .on_click(Msg::Browser),
        );
    }
    if login.reauth != Some(AuthMethod::Browser) {
        buttons = buttons.child(
            ui::button("Sign in with password")
                .key("login")
                .variant(if login.reauth == Some(AuthMethod::Password) {
                    "primary"
                } else {
                    "default"
                })
                .on_click(Msg::Login),
        );
    }
    if login.retry_restore {
        buttons = buttons.child(
            ui::button("Retry saved session")
                .key("restore")
                .on_click(Msg::Restore),
        );
    }
    let card = ui::card()
        .key("signin")
        .head("Sign in to Matrix")
        .max(Bound::w(Extent::Ch(58.0)))
        .child(ui::text("Homeserver").key("homeserver-label"))
        .child(
            input(
                "Homeserver",
                "matrix.org (browser) or https://…",
                Field::Homeserver,
                &login.homeserver,
            )
            .key("homeserver"),
        );
    if login.reauth == Some(AuthMethod::Browser) {
        return card.child(buttons).into();
    }
    card.child(ui::text("Username or Matrix ID").key("username-label"))
        .child(
            input(
                "Username or Matrix ID",
                "@name:example.org",
                Field::Username,
                &login.username,
            )
            .key("username"),
        )
        .child(ui::text("Password").key("password-label"))
        .child(secret("Password", Field::Password, &login.password).key("password"))
        .child(buttons)
        .into()
}

fn input(label: &str, placeholder: &str, field: Field, editor: &Editor) -> ui::Input<Msg> {
    ui::input()
        .variant("field")
        .aria(label)
        .placeholder(placeholder)
        .text(editor.text.as_str())
        .cursor(editor.cursor)
        .on_focus(Msg::Focus(field))
        .on_edit(move |_| Msg::Edit(field))
}

pub(crate) fn secret(label: &str, field: Field, editor: &Secret) -> ui::Input<Msg> {
    ui::input()
        .variant("field")
        .aria(label)
        .placeholder(label)
        .text(editor.mask())
        .cursor(editor.cursor)
        .secret(true)
        .on_focus(Msg::Focus(field))
        .on_edit(move |_| Msg::Edit(field))
}

fn room_view(app: &App, chat: &Chat) -> Node<Msg> {
    let mut content = ui::row()
        .key("content")
        .gap("lg")
        .align("stretch")
        .grow(1.0)
        .shrink(1.0)
        .min(Bound::h(Extent::Lines(0.0)))
        .basis(0.0);
    if (!app.narrow() && app.show_room_sidebar) || app.show_room_list(chat) {
        content = content.child(room_list(app, chat));
    }
    if !app.narrow() || !app.show_room_list(chat) {
        content = content.child(room_detail(app, chat));
    }
    content.into()
}

fn room_avatar(chat: &Chat, room: &crate::matrix::Room) -> Node<Msg> {
    let mut avatar = ui::avatar(room.name.as_str())
        .key("avatar")
        .seed(room.id.as_str())
        .size("sm");
    if let Some(Some(blob)) = room
        .avatar
        .as_ref()
        .and_then(|uri| chat.room_avatars.get(uri))
    {
        avatar = avatar.blob(blob.as_str());
    }
    avatar.into()
}

fn room_list(app: &App, chat: &Chat) -> Node<Msg> {
    let mut rooms = ui::scroll()
        .key("list")
        .gap("xs")
        .grow(1.0)
        .min(Bound::h(Extent::Lines(0.0)))
        .basis(0.0);
    if !app.styles {
        rooms = rooms.max(Bound::h(Extent::Lines(16.0)));
    }
    if chat.rooms.is_empty() {
        rooms = rooms.child(
            ui::text(if chat.connection == Connection::Syncing {
                "Loading rooms…"
            } else {
                "No joined rooms."
            })
            .key("empty"),
        );
    } else {
        rooms = rooms.children(chat.rooms.iter().map(|r| {
            let selected = chat.selected.as_ref().is_some_and(|s| s.token.room == r.id);
            let mut row = ui::row().key(r.id.as_str()).gap("xs").align("center");
            if app.avatars {
                row = row.child(room_avatar(chat, r));
            }
            row.child(
                ui::button(r.name.as_str())
                    .key("open")
                    .title(r.id.as_str())
                    .variant("quiet")
                    .grow(1.0)
                    .min(Bound::w(Extent::Ch(0.0)))
                    .on(selected)
                    .on_click(Msg::Open(r.id.clone())),
            )
            .child(ui::badge(r.category()).key("category"))
        }));
    }
    let sidebar = ui::col()
        .key("rooms")
        .gap("sm")
        .min(Bound::h(Extent::Lines(0.0)))
        .child(ui::text(spans![ui::span("Rooms").style("strong")]).key("label"))
        .child(rooms);
    if app.narrow() {
        sidebar.grow(1.0).into()
    } else {
        sidebar
            .min(Bound::w(Extent::Ch(22.0)))
            .max(Bound::w(Extent::Ch(29.0)))
            .into()
    }
}

fn room_detail(app: &App, chat: &Chat) -> Node<Msg> {
    let detail = ui::col()
        .key("detail")
        .gap("sm")
        .grow(1.0)
        .min(Bound::h(Extent::Lines(0.0)))
        .basis(0.0);
    let Some(selected) = &chat.selected else {
        return detail
            .child(ui::text("Select a room to read messages.").key("empty"))
            .into();
    };
    let room = chat.rooms.iter().find(|r| r.id == selected.token.room);
    let name = room.map_or(selected.token.room.as_str(), |r| r.name.as_str());
    let mut head = ui::row()
        .key("room")
        .gap(if app.narrow() { "xs" } else { "sm" })
        .align("center");
    if app.narrow() {
        head = head.child(
            ui::button("Rooms")
                .key("back")
                .variant("quiet")
                .size("sm")
                .on_click(Msg::BrowseRooms),
        );
    }
    if app.avatars
        && let Some(room) = room
    {
        head = head.child(room_avatar(chat, room));
    }
    head = head.child(
        ui::text(spans![ui::span(name).style("strong")])
            .key("label")
            .title(selected.token.room.as_str())
            .grow(1.0)
            .min(Bound::w(Extent::Ch(0.0)))
            .lines(1u32),
    );
    if let Some(room) = room {
        head = head.child(ui::badge(room.category()).key("category"));
    }
    let Some(entries) = &selected.entries else {
        return detail
            .child(head)
            .child(ui::text("Waiting for room messages…").key("loading"))
            .into();
    };
    head = if selected.start_reached {
        head.child(
            ui::button("Start of history")
                .key("history")
                .variant("quiet")
                .size("sm")
                .disabled("No earlier messages"),
        )
    } else {
        head.child(
            ui::button(match (selected.history_error.is_some(), app.narrow()) {
                (true, true) => "Retry",
                (true, false) => "Retry earlier",
                (false, true) => "Earlier",
                (false, false) => "Load earlier",
            })
            .key("history")
            .variant("quiet")
            .size("sm")
            .title(
                selected
                    .history_error
                    .unwrap_or("Load earlier messages · PgUp also loads history"),
            )
            .busy(selected.loading_history)
            .on_click(Msg::History),
        )
    };
    let mut timeline = ui::scroll()
        .key(timeline_key(selected.token.generation))
        .prop("report", true)
        .stick("end")
        .noun("message")
        .gap(if app.native_messages { "none" } else { "md" })
        .grow(1.0)
        .min(Bound::h(Extent::Lines(0.0)))
        .basis(0.0);
    if !app.styles {
        timeline = timeline.max(Bound::h(Extent::Lines(16.0)));
    }
    let mut messages = entries.iter().filter_map(|item| entry(item)).peekable();
    if messages.peek().is_none() {
        timeline = timeline.child(ui::text("No messages yet.").key("empty"));
    } else {
        timeline = timeline.children(messages.map(|e| message(app, chat, selected, e)));
    }
    detail.child(head).child(timeline).into()
}

fn local_message_time(millis: u64, zone: &TimeZone, hour12: bool) -> String {
    let Some(timestamp) = i64::try_from(millis)
        .ok()
        .and_then(|millis| Timestamp::from_millisecond(millis).ok())
    else {
        return String::new();
    };
    let time = zone.to_datetime(timestamp);
    let hour = time.hour();
    let minute = time.minute();
    if hour12 {
        let suffix = if hour < 12 { "AM" } else { "PM" };
        let hour = (hour + 11) % 12 + 1;
        format!("{hour}:{minute:02} {suffix}")
    } else {
        format!("{hour:02}:{minute:02}")
    }
}

pub(crate) fn message_key(generation: u64, entry_key: &str) -> String {
    format!("{generation}-{entry_key}")
}

fn message(app: &App, chat: &Chat, selected: &Selected, entry: Entry<'_>) -> Node<Msg> {
    let key = message_key(selected.token.generation, entry.key);
    let current = app.focused.is_none() && selected.reader.key.as_deref() == Some(entry.key);
    let own = entry.sender == chat.user;
    let time = local_message_time(entry.timestamp, &app.time_zone, app.hour12);
    let avatar = || {
        let initials = if entry.name == entry.sender {
            entry.name.trim_start_matches('@')
        } else {
            entry.name
        };
        let mut avatar = ui::avatar(initials)
            .key("avatar")
            .seed(entry.sender)
            .size("sm");
        if let Some(blob) = entry.avatar.and_then(|uri| selected.avatars.get(uri)) {
            avatar = avatar.blob(blob.as_str());
        }
        avatar
    };
    let mut body = ui::col().key("body").gap("xs");
    let action_key: Option<std::sync::Arc<str>> = entry.event.event_id().map(|_| entry.key.into());
    if let Some(reply) = entry.event.content().in_reply_to() {
        let label = if let TimelineDetails::Ready(target) = &reply.event {
            let author = match &target.sender_profile {
                TimelineDetails::Ready(profile) => profile
                    .display_name
                    .as_deref()
                    .filter(|name| !name.is_empty() && !profile.display_name_ambiguous)
                    .unwrap_or(target.sender.as_str()),
                _ => target.sender.as_str(),
            };
            target.content.as_message().map_or_else(
                || format!("↩ {author}"),
                |message| format!("↩ {author} · {}", excerpt(message.body())),
            )
        } else {
            "↩ Reply to an earlier message".into()
        };
        body = body.child(
            ui::text(spans![ui::span(label).style("muted")])
                .key("in-reply-to")
                .title(reply.event_id.as_str())
                .lines(1u32),
        );
    }
    if let Some(image) = entry.image {
        let preview = selected
            .previews
            .get(entry.key)
            .and_then(|(uri, blob)| (&**uri == crate::preview::uri(&image.source)).then_some(blob));
        let (state, blob) = match (app.images && !app.hide_image_previews, preview) {
            (_, _) if app.hide_image_previews => ("Image previews are off", None),
            (false, _) | (true, Some(None)) => ("Image preview unavailable", None),
            (true, None) => ("Loading image…", None),
            (true, Some(Some(blob))) => ("", Some(blob)),
        };
        if let Some(blob) = blob {
            let mut picture = ui::image()
                .key("image")
                .blob(blob.id.as_str())
                .alt(image.filename())
                .max(Bound::h(Extent::Lines(14.0)));
            // Tern's default zoom opens the displayed blob, not the Matrix source.
            if !blob.original {
                picture = picture.on_click(Msg::OpenImage(
                    selected.token.generation,
                    entry.key.to_owned(),
                ));
            }
            body = body.child(picture);
            if let Some(caption) = image.caption().filter(|caption| !caption.is_empty()) {
                body = body.child(rich_text::render("caption", caption, entry.formatted));
            }
        } else {
            body =
                body.child(ui::text(spans![ui::span(state).style("muted")]).key("preview-state"));
            if !entry.body.is_empty() {
                body = body.child(rich_text::render("caption", entry.body, entry.formatted));
            }
        }
    } else if let Some(key) = &action_key
        && let Some(filename) = crate::slash_messages::attachment_name(entry.event)
    {
        let name = crate::slash_messages::safe_filename(filename);
        body = body.child(
            ui::button(format!("Open attachment · {name}"))
                .key("open-attachment")
                .title(name)
                .size("sm")
                .on_click(Msg::Message(
                    selected.token.generation,
                    key.clone(),
                    MessageAction::OpenAttachment,
                )),
        );
        if !entry.body.is_empty() && entry.body != filename {
            body = body.child(rich_text::render("caption", entry.body, entry.formatted));
        }
    } else {
        body = body.child(rich_text::render("text", entry.body, entry.formatted));
    }
    if let Some(id) = entry.failed {
        body = body.child(
            ui::button("Retry")
                .key("retry")
                .size("sm")
                .on_click(Msg::RetrySend(id)),
        );
    }
    // `message.actions` is its hover toolbar, not the shared context menu.
    let mut row = ui::col().key(key).role("maternix.message").gap("xs");
    if current {
        row = row.mark("pick");
    }
    use crate::message_action::MessageAction;
    if let Some(key) = action_key {
        for (name, action) in [
            ("reply", MessageAction::Reply),
            ("open-attachment", MessageAction::OpenAttachment),
            ("edit", MessageAction::Edit),
            ("delete", MessageAction::Delete),
            ("view-raw-event", MessageAction::Raw),
        ] {
            if action.allowed(entry.event, selected.permissions.as_ref()) {
                row = row.on_menu(
                    name,
                    Msg::Message(selected.token.generation, key.clone(), action),
                );
            }
        }
    }
    if app.native_messages {
        let mut message = ui::message()
            .key("message")
            .title(entry.sender)
            .variant(if app.narrow() { "bubble" } else { "flat" })
            .side(if own { "end" } else { "start" })
            .author(entry.name)
            .time(time)
            .child(body);
        if app.avatars {
            message = message.avatar(avatar());
        }
        if !entry.state.is_empty() {
            message = message.status(entry.state).pending(entry.state == "Queued");
        }
        row.child(message).into()
    } else {
        let mut head = ui::row().key("meta").align("center").gap("sm");
        if app.avatars {
            head = head.child(avatar());
        }
        head = head
            .child(
                ui::text(spans![ui::span(entry.name).style("strong")])
                    .key("sender")
                    .title(entry.sender),
            )
            .child(ui::text(spans![ui::span(time).style("muted")]).key("time"));
        if !entry.state.is_empty() {
            head = head.child(ui::badge(entry.state).key("state").tone(
                if entry.state == "Send failed" {
                    "error"
                } else {
                    "muted"
                },
            ));
        }
        row.child(head).child(body).into()
    }
}

fn security(recovery: &Secret, state: &crate::verification::Snapshot) -> Vec<Node<Msg>> {
    let mut devices = ui::col().key("devices").gap("sm").child(
        ui::row()
            .key("head")
            .justify("between")
            .align("center")
            .child(
                ui::text(spans![
                    ui::span("Your other Matrix sessions").style("strong")
                ])
                .key("label"),
            )
            .child(
                ui::button("Refresh devices")
                    .key("refresh")
                    .on_click(Msg::RefreshDevices),
            ),
    );
    if state.devices.is_empty() {
        devices = devices.child(ui::text("No other devices listed.").key("empty"));
    }
    devices = devices.children(state.devices.iter().map(|d| {
        let mut row = ui::row()
            .key(d.id.as_str())
            .justify("between")
            .align("center")
            .gap("sm")
            .child(
                ui::text(spans![
                    ui::span(d.name.as_str()),
                    ui::span(format!("  {}", d.id)).style("mono muted")
                ])
                .key("device"),
            );
        if d.blacklisted {
            row = row.child(ui::badge("Blacklisted").key("status").tone("error"));
        } else if d.verified {
            row = row.child(ui::badge("Verified").key("status").tone("success"));
        } else if state.flow.is_none() {
            row = row.child(
                ui::button("Verify")
                    .key("verify")
                    .size("sm")
                    .on_click(Msg::Verify(d.id.clone())),
            );
        }
        row
    }));
    let mut views = Vec::new();
    if let Some(text) = &state.notice {
        views.push(ui::text(text.as_str()).key("security-notice").into());
    }
    if let Some(flow) = &state.flow {
        let mut actions = ui::row().key("actions").gap("sm");
        let prompt = match &flow.step {
            Step::Incoming => {
                actions = actions.child(
                    ui::button("Accept")
                        .key("accept")
                        .variant("primary")
                        .on_click(Msg::Accept(flow.id)),
                );
                "Accept only if you requested verification on your other session."
            }
            Step::Waiting => "Waiting for the other session…",
            Step::Compare(code) => {
                actions = actions.child(
                    ui::button("They match")
                        .key("confirm")
                        .variant("primary")
                        .on_click(Msg::Confirm(flow.id)),
                );
                code.as_str()
            }
            Step::Confirmed => "Confirmed here. Waiting for the other session…",
        };
        actions = actions.child(
            ui::button(if matches!(flow.step, Step::Compare(_)) {
                "They don't match"
            } else {
                "Cancel"
            })
            .key("cancel")
            .on_click(Msg::Cancel(flow.id)),
        );
        let mut card = ui::card()
            .key("verification")
            .head("Verify this session")
            .meta(flow.peer.as_str());
        if matches!(flow.step, Step::Compare(_)) {
            card = card.child(
                ui::text("Compare this code with the other session before confirming.")
                    .key("instructions"),
            );
        }
        views.push(
            card.child(ui::text(prompt).key("prompt"))
                .child(actions)
                .into(),
        );
    }
    views.push(ui::card().key("recovery").head("Restore encryption keys").max(Bound::w(Extent::Ch(64.0)))
        .child(ui::text("Use the recovery key you already saved for this Matrix account. This does not create or reset a backup.").key("info"))
        .child(secret("Recovery key", Field::Recovery, recovery).key("key").readonly(state.recovering))
        .child(ui::button("Recover keys").key("submit").variant("primary").busy(state.recovering).on_click(Msg::Recover)).into());
    views.push(devices.into());
    views
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_timestamps_use_the_events_local_offset_and_clock_format() {
        let eastern = TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").unwrap();
        assert_eq!(
            local_message_time(1_704_110_400_000, &eastern, false),
            "07:00"
        );
        assert_eq!(
            local_message_time(1_719_835_200_000, &eastern, false),
            "08:00"
        );
        assert_eq!(
            local_message_time(1_719_835_200_000, &eastern, true),
            "8:00 AM"
        );
        assert_eq!(
            local_message_time(1_719_835_200_000, &TimeZone::UTC, true),
            "12:00 PM"
        );
    }
}
