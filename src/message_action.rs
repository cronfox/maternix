use matrix_sdk::ruma::{OwnedEventId, events::room::message::MessageType};
use matrix_sdk_ui::timeline::EventTimelineItem;

use crate::{
    App, Draft, Editor, Field, ReplyTarget,
    matrix::{self, Command, Selection},
    raw_event::RawEvent,
    slash_permissions::RoomPermissions,
    slash_ui::Dialog,
};

#[derive(Clone, Copy)]
pub(crate) enum MessageAction {
    Reply,
    OpenAttachment,
    Edit,
    Delete,
    ReadBy,
    Raw,
}

impl MessageAction {
    pub fn allowed(self, item: &EventTimelineItem, permissions: Option<&RoomPermissions>) -> bool {
        if item.event_id().is_none() {
            return false;
        }
        match self {
            Self::Reply => item.can_be_replied_to(),
            Self::OpenAttachment => crate::slash_messages::attachment_name(item).is_some(),
            Self::Raw | Self::ReadBy => true,
            Self::Edit => {
                item.is_editable()
                    && item.content().as_message().is_some_and(|message| {
                        matches!(
                            message.msgtype(),
                            MessageType::Text(_) | MessageType::Emote(_) | MessageType::Notice(_)
                        )
                    })
                    && permissions
                        .is_some_and(|p| p.denial("edit", None, Some(item.sender())).is_none())
            }
            Self::Delete => {
                !item.content().is_redacted()
                    && permissions
                        .is_some_and(|p| p.denial("redact", None, Some(item.sender())).is_none())
            }
        }
    }
}

pub(crate) struct MessageEdit {
    pub event: OwnedEventId,
    previous: Box<Draft>,
}

impl Draft {
    pub fn begin_edit(&mut self, event: OwnedEventId, text: String) {
        let previous = Box::new(std::mem::take(self));
        self.editing = Some(MessageEdit { event, previous });
        self.editor = Editor {
            cursor: text.encode_utf16().count(),
            text,
        };
    }

    pub fn finish_edit(&mut self) -> bool {
        let Some(edit) = self.editing.take() else {
            return false;
        };
        *self = *edit.previous;
        true
    }
}

impl App {
    pub fn message_action(&mut self, generation: u64, key: &str, action: MessageAction) {
        let narrow = self.narrow();
        let Some(chat) = self
            .chat
            .as_mut()
            .filter(|chat| !(narrow && chat.browsing_rooms))
        else {
            return;
        };
        if self.room_picker.is_some() {
            return;
        }
        let Some(selected) = chat
            .selected
            .as_ref()
            .filter(|s| s.token.generation == generation)
        else {
            return;
        };
        let Some(entry) = selected
            .entries
            .as_ref()
            .into_iter()
            .flatten()
            .filter_map(|item| matrix::entry(item))
            .find(|entry| entry.key == key)
            .filter(|entry| action.allowed(entry.event, selected.permissions.as_ref()))
        else {
            return;
        };
        let Some(event) = entry.event.event_id() else {
            return;
        };
        match action {
            MessageAction::Reply | MessageAction::Edit => {
                let draft = chat.drafts.entry(selected.token.room.clone()).or_default();
                if draft.sending || draft.editing.is_some() || draft.reading_files {
                    self.notice = Some("Finish the current edit or upload first.".into());
                    return;
                }
                if matches!(action, MessageAction::Edit) {
                    draft.begin_edit(event.to_owned(), entry.body.to_owned());
                } else {
                    draft.reply = Some(ReplyTarget {
                        event: event.to_owned(),
                        author: entry.name.to_owned(),
                        excerpt: matrix::excerpt(entry.body),
                    });
                }
                self.focus(Some(Field::Compose(generation)));
            }
            MessageAction::OpenAttachment => {
                let origin = selected.token.clone();
                let event = event.to_owned();
                let (reply, rx) = tokio::sync::oneshot::channel();
                if self.queue(Command::OpenAttachment(origin.clone(), event, reply)) {
                    self.slash_dialog = Some(Dialog::Downloading { origin, rx });
                    self.focus_pending = true;
                }
            }
            MessageAction::Delete => {
                self.slash_dialog = Some(Dialog::Delete {
                    origin: selected.token.clone(),
                    event: event.to_owned(),
                    description: format!("{}: {}", entry.name, matrix::excerpt(entry.body)),
                });
                self.focus_pending = true;
            }
            MessageAction::ReadBy => {
                if let Some(entries) = &selected.entries {
                    self.slash_dialog =
                        Some(crate::receipts::details(entries, entry.event, &chat.user));
                    self.focus_pending = true;
                }
            }
            MessageAction::Raw => {
                self.slash_dialog = Some(Dialog::Raw(RawEvent::new(
                    entry.event,
                    &selected.token.room,
                    &self.tx,
                )));
                self.focus_pending = true;
            }
        }
    }

    pub fn confirm_delete(&mut self, origin: Selection, event: OwnedEventId) {
        let allowed = self
            .chat
            .as_ref()
            .and_then(|chat| chat.selected.as_ref())
            .filter(|s| s.token == origin)
            .is_some_and(|s| {
                s.entries
                    .as_ref()
                    .into_iter()
                    .flatten()
                    .filter_map(|item| item.as_event())
                    .find(|item| item.event_id() == Some(&*event))
                    .is_some_and(|item| MessageAction::Delete.allowed(item, s.permissions.as_ref()))
            });
        if allowed {
            self.queue(Command::Redact(origin, event));
        } else {
            self.notice = Some("This message can no longer be deleted.".into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Msg, matrix::Event, tests::chat_fixture};
    use matrix_sdk::ruma::owned_event_id;

    #[test]
    fn chat_attachment_is_cancelled_on_close_or_selection_change_without_touching_drafts() {
        let (mut app, _rx, selection) = chat_fixture();
        let draft = app
            .chat
            .as_mut()
            .unwrap()
            .drafts
            .entry(selection.room.clone())
            .or_default();
        draft.editor.text = "still composing".into();
        draft.editor.cursor = 4;
        for close in [true, false] {
            let (tx, rx) = tokio::sync::oneshot::channel();
            app.slash_dialog = Some(Dialog::Downloading {
                origin: selection.clone(),
                rx,
            });
            if close {
                app.action(Msg::CloseSlashDialog);
            } else {
                app.chat
                    .as_mut()
                    .unwrap()
                    .selected
                    .as_mut()
                    .unwrap()
                    .token
                    .generation += 1;
                assert!(app.update_attachment());
            }
            assert!(tx.is_closed());
            assert!(app.slash_dialog.is_none());
            let draft = &app.chat.as_ref().unwrap().drafts[&selection.room];
            assert_eq!(draft.editor.text, "still composing");
            assert_eq!(draft.editor.cursor, 4);
            assert!(!draft.sending);
        }
    }

    #[test]
    fn chat_attachment_download_reports_interruption_and_never_reopens_after_close() {
        let (mut app, _, origin) = chat_fixture();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.slash_dialog = Some(Dialog::Downloading { origin, rx });
        assert!(!app.update_attachment());
        drop(tx);
        assert!(app.update_attachment());
        assert!(matches!(app.slash_dialog, Some(Dialog::Info { .. })));
        app.action(Msg::CloseSlashDialog);
        assert!(!app.update_attachment());
        assert!(app.slash_dialog.is_none());
    }

    #[test]
    fn chat_menu_edit_preserves_draft_on_cancel_and_success_and_retries_failure() {
        let (mut app, mut rx, token) = chat_fixture();
        let original = owned_event_id!("$original");
        let draft = app
            .chat
            .as_mut()
            .unwrap()
            .drafts
            .entry(token.room.clone())
            .or_default();
        draft.editor.text = "unsent".into();
        draft.editor.cursor = 2;
        draft.reply = Some(ReplyTarget {
            event: owned_event_id!("$reply"),
            author: "Ada".into(),
            excerpt: "one".into(),
        });
        draft.begin_edit(original.clone(), "first".into());
        app.action(Msg::CancelReply(token.generation));
        let draft = app
            .chat
            .as_mut()
            .unwrap()
            .drafts
            .get_mut(&token.room)
            .unwrap();
        assert_eq!(draft.editor.text, "unsent");
        assert_eq!(draft.editor.cursor, 2);
        assert_eq!(draft.reply.as_ref().unwrap().event.as_str(), "$reply");
        draft.begin_edit(original.clone(), "/redact".into());
        app.action(Msg::Send(token.generation));
        assert!(
            matches!(rx.try_recv(), Ok(Command::EditMessage(s, id, text)) if s == token && id == original && text == "/redact")
        );
        app.event(Event::Sent(token.room.clone(), false), |_| unreachable!());
        assert_eq!(
            app.chat.as_ref().unwrap().drafts[&token.room].editor.text,
            "/redact"
        );
        app.action(Msg::Send(token.generation));
        assert!(matches!(rx.try_recv(), Ok(Command::EditMessage(_, id, _)) if id == original));
        app.event(Event::Sent(token.room.clone(), true), |_| unreachable!());
        let draft = &app.chat.as_ref().unwrap().drafts[&token.room];
        assert_eq!(draft.editor.text, "unsent");
        assert_eq!(draft.reply.as_ref().unwrap().event.as_str(), "$reply");
        assert!(draft.editing.is_none());
    }

    #[test]
    fn chat_delete_never_targets_a_missing_message_or_a_new_selection() {
        let (mut app, mut rx, token) = chat_fixture();
        for generation in [token.generation, token.generation + 1] {
            app.slash_dialog = Some(Dialog::Delete {
                origin: Selection {
                    generation,
                    room: token.room.clone(),
                },
                event: owned_event_id!("$gone"),
                description: "Old message".into(),
            });
            app.action(Msg::SubmitSlashDialog);
            assert!(rx.try_recv().is_err());
        }
    }
}
