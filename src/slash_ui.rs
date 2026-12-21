use std::path::PathBuf;

use tern_sdk::ui::{self, Bound, Extent, Node};

use crate::{
    App, Editor, Field, Msg, Secret,
    matrix::{self, Command, Selection},
    slash::{Effect, Invocation},
};

pub(crate) enum Dialog {
    Confirm {
        origin: Option<Selection>,
        invocation: Invocation,
        password_label: Option<&'static str>,
        password: Secret,
        path: Option<Editor>,
    },
    Info {
        title: String,
        text: String,
    },
    File(PathBuf),
}

impl Dialog {
    pub fn confirm(
        origin: Option<Selection>,
        invocation: Invocation,
        password_label: Option<&'static str>,
    ) -> Self {
        let needs_path = invocation.args.is_empty()
            && matches!(invocation.name, "myavatar" | "myroomavatar" | "roomavatar");
        Self::Confirm {
            origin,
            invocation,
            password_label,
            password: Secret::default(),
            path: needs_path.then(Editor::default),
        }
    }

    pub fn path(&mut self) -> Option<&mut Editor> {
        match self {
            Self::Confirm { path, .. } => path.as_mut(),
            _ => None,
        }
    }

    pub fn secret(&mut self) -> Option<&mut Secret> {
        match self {
            Self::Confirm {
                password_label: Some(_),
                password,
                ..
            } => Some(password),
            _ => None,
        }
    }

    pub fn field(&self) -> Option<Field> {
        match self {
            Self::Confirm {
                password_label: Some(_),
                ..
            } => Some(Field::SlashSecret),
            Self::Confirm { path: Some(_), .. } => Some(Field::SlashPath),
            _ => None,
        }
    }

    pub fn view(&self) -> Node<Msg> {
        let mut panel = ui::overlay()
            .key("slash-dialog")
            .anchor(ui::Anchor::Center)
            .size("md")
            .modal(true);
        let close = ui::button("Close").on_click(Msg::CloseSlashDialog);
        match self {
            Self::Confirm {
                origin,
                invocation,
                password_label,
                password,
                path,
            } => {
                let intro = if invocation.args.is_empty() {
                    format!("Run /{}?", invocation.name)
                } else {
                    format!("Run /{} {}?", invocation.name, invocation.args)
                };
                panel = panel
                    .head("Confirm command")
                    .child(ui::text(intro).key("description"));
                let warning = match invocation.name {
                    "setstate" | "msetstate" => Some(
                        "Matrix room state is not end-to-end encrypted, even in encrypted rooms.",
                    ),
                    "send" if invocation.args.split_whitespace().nth(1) == Some("m.reaction") => {
                        Some("Matrix reactions are not end-to-end encrypted.")
                    }
                    "msend" if invocation.args.split_whitespace().next() == Some("m.reaction") => {
                        Some("Matrix reactions are not end-to-end encrypted.")
                    }
                    "myavatar" | "myroomavatar" | "roomavatar"
                        if path.is_some() || invocation.args.starts_with("--file ") =>
                    {
                        Some("Matrix avatar uploads are not end-to-end encrypted.")
                    }
                    _ => None,
                };
                if let Some(warning) = warning {
                    panel = panel.child(ui::text(warning).key("privacy"));
                }
                if let Some(origin) = origin {
                    panel = panel
                        .child(ui::text(format!("Current room: {}", origin.room)).key("origin"));
                }
                if invocation.name == "redact"
                    && !invocation.args.starts_with('$')
                    && let Some(target) = &invocation.target
                {
                    panel =
                        panel.child(ui::text(format!("Selected event: {target}")).key("target"));
                }
                if let Some(label) = password_label {
                    panel = panel.child(
                        crate::view::secret(label, Field::SlashSecret, password).key("secret"),
                    );
                }
                if let Some(path) = path {
                    panel = panel.child(
                        ui::input()
                            .key("path")
                            .variant("field")
                            .aria("Image path")
                            .placeholder("Local image path on the pane host")
                            .text(path.text.as_str())
                            .cursor(path.cursor)
                            .on_edit(|_| Msg::Edit(Field::SlashPath)),
                    );
                }
                let mut run = ui::button("Run command")
                    .variant("primary")
                    .on_click(Msg::SubmitSlashDialog);
                if password_label.is_some() && password.is_empty() {
                    run = run.disabled("Enter the passphrase");
                }
                if path
                    .as_ref()
                    .is_some_and(|path| path.text.trim().is_empty())
                {
                    run = run.disabled("Enter an image path");
                }
                panel
                    .foot(ui::row().gap("sm").justify("end").child(close).child(run))
                    .into()
            }
            Self::Info { title, text } => panel
                .head(title.as_str())
                .end(close)
                .child(
                    ui::scroll()
                        .key("info")
                        .max(Bound::h(Extent::Lines(15.0)))
                        .child(ui::text(text.as_str()).key("details")),
                )
                .into(),
            Self::File(path) => {
                let text = path.to_string_lossy();
                let link = url::Url::from_file_path(path);
                let mut span = ui::span(text.as_ref()).style("mono");
                if let Ok(link) = &link {
                    span = span.href(link.as_str());
                }
                panel
                    .head("Downloaded file")
                    .end(close)
                    .child(ui::text(tern_sdk::spans![span]).key("file"))
                    .into()
            }
        }
    }
}

impl App {
    pub(crate) fn close_slash_dialog(&mut self) {
        if self.slash_dialog.take().is_some() {
            self.focus_pending = true;
        }
    }

    pub(crate) fn run_global_command(&mut self) {
        let Some(chat) = self
            .chat
            .as_mut()
            .filter(|chat| chat.selected.is_none() && chat.settings.is_none())
        else {
            return;
        };
        let draft = &mut chat.global_command;
        if draft.sending {
            return;
        }
        let (spec, args) = match crate::slash::parse(&draft.editor.text) {
            crate::slash::Input::Command(spec, args) => (spec, args),
            crate::slash::Input::Unavailable(reason) => {
                self.notice = Some(reason.into());
                return;
            }
            _ => {
                self.notice = Some("Enter a command beginning with /, or use /help.".into());
                return;
            }
        };
        if let Some(reason) = crate::completion::command_denial(None, spec.name, Some(args), None) {
            self.notice = Some(reason.into());
            return;
        }
        let password_label = match crate::slash::password_prompt(spec.name, args) {
            Ok(label) => label,
            Err(error) => {
                self.notice = Some(error.to_string());
                return;
            }
        };
        let invocation = Invocation {
            name: spec.name,
            args: args.to_owned(),
            target: None,
            reply: None,
            password: None,
        };
        if spec.needs_confirmation(args) || password_label.is_some() {
            self.slash_dialog = Some(Dialog::confirm(None, invocation, password_label));
            self.focus_pending = true;
        } else if self.tx.try_send(Command::Slash(None, invocation)).is_ok() {
            draft.sending = true;
            self.notice = None;
        } else {
            self.notice = Some("Matrix is busy. Your command was kept.".into());
        }
    }

    pub(crate) fn submit_slash_dialog(&mut self) {
        let Some(Dialog::Confirm {
            invocation,
            password_label,
            password,
            path,
            ..
        }) = &mut self.slash_dialog
        else {
            return;
        };
        if password_label.is_some() {
            if password.is_empty() {
                return;
            }
            invocation.password = Some(password.take());
        }
        if let Some(path) = path {
            if path.text.trim().is_empty() {
                return;
            }
            invocation.args = format!("--file {}", path.text);
        }
        let Some(Dialog::Confirm {
            origin, invocation, ..
        }) = self.slash_dialog.take()
        else {
            unreachable!()
        };
        self.focus_pending = true;
        if let Some(chat) = &mut self.chat
            && chat.selected.as_ref().map(|selected| &selected.token) == origin.as_ref()
            && let Some(draft) = origin
                .as_ref()
                .map_or(Some(&mut chat.global_command), |origin| {
                    chat.drafts.get_mut(&origin.room)
                })
            && !draft.sending
        {
            let room = chat.selected.as_ref();
            let sender = room.and_then(|room| {
                room.slash_sender(
                    invocation.name,
                    &invocation.args,
                    invocation.target.as_deref(),
                )
            });
            if let Some(reason) = crate::completion::command_denial(
                room,
                invocation.name,
                Some(&invocation.args),
                sender,
            ) {
                self.notice = Some(reason.into());
                return;
            }
            if self.tx.try_send(Command::Slash(origin, invocation)).is_ok() {
                draft.sending = true;
                self.notice = None;
            } else {
                self.notice = Some("Matrix is busy. Your draft was kept.".into());
            }
        }
    }

    pub(crate) fn slash_result(
        &mut self,
        origin: Option<Selection>,
        result: Result<Effect, String>,
    ) {
        let Some(chat) = &mut self.chat else { return };
        let same_view = chat.selected.as_ref().map(|selected| &selected.token) == origin.as_ref();
        let vacant_view = origin.is_some()
            && chat.selected.is_none()
            && !chat.global_command.sending
            && chat.global_command.editor.text.is_empty()
            && self.focused != Some(Field::GlobalCommand);
        let orphan_navigation =
            vacant_view && matches!(result, Ok(Effect::Open { .. } | Effect::Done(_)));
        let foreground = chat.settings.is_none()
            && self.slash_dialog.is_none()
            && (same_view || orphan_navigation);
        let Some(draft) = origin
            .as_ref()
            .map_or(Some(&mut chat.global_command), |origin| {
                chat.drafts.get_mut(&origin.room)
            })
        else {
            return;
        };
        draft.sending = false;
        let effect = match result {
            Ok(effect) => effect,
            Err(error) => {
                if foreground {
                    self.notice = Some(error);
                }
                return;
            }
        };
        draft.editor = Editor::default();
        draft.mentions.clear();
        if matches!(effect, Effect::Sent) {
            draft.reply = None;
            draft.editing = None;
        }
        if matches!(effect, Effect::Quit) {
            self.quitting = true;
            return;
        }
        if !foreground {
            return;
        }
        self.notice = None;
        match effect {
            Effect::Done(text) => self.notice = Some(text),
            Effect::Show { title, text } => self.slash_dialog = Some(Dialog::Info { title, text }),
            Effect::File(path) => self.slash_dialog = Some(Dialog::File(path)),
            Effect::Copy(text) => {
                self.clipboard = Some(text);
                self.notice = Some("Copy requested (Tern's clipboard permission applies).".into());
            }
            Effect::Open { room, event } => {
                if !chat.rooms.iter().any(|r| r.id == room) {
                    self.notice =
                        Some("Room is not joined. Use /join, or /accept for an invite.".into());
                } else {
                    self.open_room(room, event, false);
                }
            }
            Effect::Sent => {
                if let Some(selected) = chat.selected.as_mut() {
                    selected.scroll = Some(tern_sdk::wire::ScrollBy::End);
                }
            }
            Effect::ReloadTimeline { fetched } => {
                if let Some(origin) = origin {
                    self.open_room(origin.room, None, true);
                    if !fetched {
                        self.notice = Some("Timeline cache cleared, but recent messages could not be fetched. Use Load earlier to retry.".into());
                    }
                }
            }
            Effect::Reply(event) => {
                let Some(origin) = origin else { return };
                let target = chat
                    .selected
                    .as_ref()
                    .and_then(|selected| selected.entries.as_ref())
                    .into_iter()
                    .flatten()
                    .filter_map(|item| matrix::entry(item))
                    .find(|e| e.event.event_id() == Some(&*event));
                draft.reply = Some(crate::ReplyTarget {
                    author: target
                        .as_ref()
                        .map_or_else(|| event.to_string(), |entry| entry.name.to_owned()),
                    excerpt: target.map_or_else(String::new, |entry| matrix::excerpt(entry.body)),
                    event,
                });
                self.focus(Some(Field::Compose(origin.generation)));
            }
            Effect::Edit(event, text) => {
                let Some(origin) = origin else { return };
                draft.reply = None;
                draft.editing = Some(event);
                draft.editor = Editor {
                    cursor: text.encode_utf16().count(),
                    text,
                };
                self.focus(Some(Field::Compose(origin.generation)));
            }
            Effect::Settings => self.action(Msg::OpenSettings),
            Effect::VerifyDevice { user, device } => {
                self.open_settings(crate::verification::Command::StartPeer(user, device));
            }
            Effect::Toggle(preference) => {
                use crate::slash::Preference::*;
                let (flag, label, inverse) = match preference {
                    Images => (&mut self.hide_image_previews, "Image previews", true),
                    Markdown => (&mut self.markdown_input, "Markdown input", false),
                    Rooms => (&mut self.show_room_sidebar, "Wide room sidebar", false),
                };
                *flag = !*flag;
                let enabled = *flag != inverse;
                self.notice = Some(format!("{label}: {}", if enabled { "on" } else { "off" }));
            }
            Effect::Quit | Effect::Logout => (),
        }
        if self.slash_dialog.is_some() {
            self.focus_pending = true;
        }
    }
}
