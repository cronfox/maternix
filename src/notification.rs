use base64::{Engine as _, engine::general_purpose::STANDARD};
use matrix_sdk::{
    deserialized_responses::{TimelineEvent, TimelineEventKind},
    ruma::{EventId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId, push::Action},
    sync::SyncResponse,
};

use crate::matrix::{Entries, Room, excerpt};

#[derive(Default)]
pub(crate) struct Notifications {
    synced: bool,
}

impl Notifications {
    pub fn receive(
        &mut self,
        sync: &SyncResponse,
        own_user: &UserId,
        encrypted: impl Fn(&RoomId) -> Option<bool>,
        mut emit: impl FnMut(&RoomId, Notification),
    ) {
        // The first successful sync can contain old messages, even after a failed login sync.
        if !std::mem::replace(&mut self.synced, true) {
            return;
        }
        for (id, room) in &sync.rooms.joined {
            let encrypted = std::cell::LazyCell::new(|| encrypted(id));
            for event in &room.timeline.events {
                if event
                    .push_actions()
                    .is_some_and(|actions| actions.iter().any(Action::should_notify))
                    && let Some(message) = Notification::message(event, own_user, *encrypted)
                {
                    emit(id, message);
                }
            }
        }
    }
}

pub(crate) struct Notification {
    event: OwnedEventId,
    sender: OwnedUserId,
    preview: Option<String>,
}

impl Notification {
    fn message(event: &TimelineEvent, own_user: &UserId, encrypted: Option<bool>) -> Option<Self> {
        use matrix_sdk::ruma::events::{
            AnySyncMessageLikeEvent, AnySyncTimelineEvent, SyncMessageLikeEvent,
        };

        let AnySyncTimelineEvent::MessageLike(message) = event.raw().deserialize().ok()? else {
            return None;
        };
        let (event, sender, preview) = match message {
            AnySyncMessageLikeEvent::RoomMessage(SyncMessageLikeEvent::Original(message)) => {
                // The SDK exposes decrypted messages as m.room.message too.
                let plaintext = encrypted == Some(false)
                    && matches!(event.kind, TimelineEventKind::PlainText { .. });
                (
                    message.event_id,
                    message.sender,
                    plaintext.then(|| excerpt(message.content.msgtype.body())),
                )
            }
            AnySyncMessageLikeEvent::RoomEncrypted(SyncMessageLikeEvent::Original(message)) => {
                (message.event_id, message.sender, None)
            }
            _ => return None,
        };
        (sender != own_user).then_some(Self {
            event,
            sender,
            preview,
        })
    }
}

// Tern shows one live Needs you card per pane. Ordinary OSC notifications
// only enter the inbox when unfocused and are ignored after an OSC 7501 report.
const CLEAR: &str = "\x1b]7501;state=clear:id=maternix\x1b\\";

#[derive(Default)]
pub(crate) struct Inbox {
    pending: Vec<Pending>,
    changed: bool,
}

struct Pending {
    room: OwnedRoomId,
    event: OwnedEventId,
    text: String,
}

impl Inbox {
    pub fn push(&mut self, room: OwnedRoomId, name: &str, message: Notification) {
        let mut text = excerpt(name);
        text.push_str(": ");
        text.push_str(message.sender.as_str());
        if let Some(body) = message.preview.filter(|body| !body.is_empty()) {
            text.push_str(": ");
            text.push_str(&body);
        }
        text.retain(|c| !c.is_control());
        self.pending.retain(|item| item.room != room);
        self.pending.push(Pending {
            room,
            event: message.event,
            text,
        });
        self.changed = true;
    }

    pub fn read_through(&mut self, room: &RoomId, event: &EventId, entries: Option<&Entries>) {
        let Some(index) = self.pending.iter().position(|item| item.room == room) else {
            return;
        };
        let pending = &self.pending[index].event;
        // A newer notification may have arrived while the receipt was in flight.
        // A later, non-notifying message also acknowledges earlier messages.
        if pending == event
            || entries.is_some_and(|items| {
                items
                    .iter()
                    .rev()
                    .filter_map(|item| item.as_event()?.event_id())
                    .skip_while(|id| *id != event)
                    .any(|id| id == pending)
            })
        {
            self.pending.remove(index);
            self.changed = true;
        }
    }

    pub fn retain_rooms(&mut self, rooms: &[Room]) {
        let before = self.pending.len();
        self.pending
            .retain(|item| rooms.iter().any(|r| r.id == item.room));
        self.changed |= before != self.pending.len();
    }

    pub fn clear(&mut self) {
        self.changed |= !self.pending.is_empty();
        self.pending.clear();
    }

    pub fn report(&mut self) -> Option<String> {
        if !std::mem::take(&mut self.changed) {
            return None;
        }
        let Some(latest) = self.pending.last() else {
            return Some(CLEAR.into());
        };
        let mut wire = String::from("\x1b]7501;state=blocked:id=maternix:app=maternix:msg=");
        let text = &latest.text;
        if self.pending.len() > 1 {
            STANDARD.encode_string(format!("{} rooms · {text}", self.pending.len()), &mut wire);
        } else {
            STANDARD.encode_string(text, &mut wire);
        }
        wire.push_str("\x1b\\");
        Some(wire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use matrix_sdk::{
        deserialized_responses::DecryptedRoomEvent,
        ruma::{push::Action, serde::Raw, user_id},
        sync::JoinedRoomUpdate,
    };
    use serde_json::json;

    fn message(sender: &str, body: &str) -> TimelineEvent {
        let mut event = TimelineEvent::from_plaintext(
            Raw::from_json_string(
                json!({
                    "type": "m.room.message", "sender": sender, "event_id": "$msg",
                    "origin_server_ts": 1, "content": {"msgtype": "m.text", "body": body}
                })
                .to_string(),
            )
            .unwrap(),
        );
        event.set_push_actions(vec![Action::Notify]);
        event
    }

    #[test]
    fn notifications_skip_backlog_muted_and_own_messages() {
        let me = user_id!("@me:test");
        let mut sync = SyncResponse::default();
        let mut room = JoinedRoomUpdate::default();
        let mut muted = message("@other:test", "muted");
        muted.set_push_actions(vec![]);
        room.timeline.events = vec![
            muted,
            message(me.as_str(), "local"),
            message("@other:test", "你好\nsecond line"),
        ];
        sync.rooms
            .joined
            .insert("!room:test".try_into().unwrap(), room);
        let mut notifications = Notifications::default();
        let mut output = Vec::new();
        notifications.receive(&sync, me, |_| Some(false), |_, n| output.push(n));
        assert!(output.is_empty());
        notifications.receive(&sync, me, |_| Some(false), |_, n| output.push(n));
        assert_eq!(output.len(), 1);
        let mut inbox = Inbox::default();
        inbox.push(
            "!room:test".try_into().unwrap(),
            "General",
            output.pop().unwrap(),
        );
        assert_eq!(card(&mut inbox), "General: @other:test: 你好");
        assert!(inbox.report().is_none());
    }

    #[test]
    fn notifications_hide_encrypted_unknown_and_decrypted_bodies() {
        let event = message("@alice:test", "private");
        let decrypted: DecryptedRoomEvent = serde_json::from_value(json!({
            "event": event.raw(),
            "encryption_info": {
                "sender": "@alice:test", "verification_state": "Verified",
                "algorithm_info": {"MegolmV1AesSha2": {
                    "curve25519_key": "key", "sender_claimed_keys": {}
                }}
            }
        }))
        .unwrap();
        let decrypted = TimelineEvent::from_decrypted(decrypted, Some(vec![Action::Notify]));
        for (event, encrypted) in [
            (&event, Some(true)),
            (&event, None),
            (&decrypted, Some(false)),
        ] {
            let n = Notification::message(event, user_id!("@me:test"), encrypted).unwrap();
            let mut inbox = Inbox::default();
            inbox.push("!private:test".try_into().unwrap(), "Private", n);
            assert_eq!(card(&mut inbox), "Private: @alice:test");
        }
    }

    fn card(inbox: &mut Inbox) -> String {
        let wire = inbox.report().unwrap();
        let encoded = wire
            .strip_prefix("\x1b]7501;state=blocked:id=maternix:app=maternix:msg=")
            .unwrap()
            .strip_suffix("\x1b\\")
            .unwrap();
        let decoded = STANDARD.decode(encoded).unwrap();
        assert!(decoded.len() <= 2048);
        String::from_utf8(decoded).unwrap()
    }

    #[test]
    fn notifications_keep_untrusted_fields_in_one_status_record() {
        let event = message("@alice:test", "ok\x07\x1b]52;c;data\u{9c}");
        let n = Notification::message(&event, user_id!("@me:test"), Some(false)).unwrap();
        let mut inbox = Inbox::default();
        inbox.push("!test:test".try_into().unwrap(), "one;two\x1b\\\x07", n);
        let text = card(&mut inbox);
        assert!(!text.contains(char::is_control));
        assert!(text.contains("@alice:test: ok"));
    }

    #[test]
    fn notifications_track_the_latest_unread_per_room_and_ignore_old_receipts() {
        use ruma::{event_id, owned_event_id, owned_room_id};
        let a = owned_room_id!("!a:test");
        let b = owned_room_id!("!b:test");
        let mut inbox = Inbox::default();
        let notice = |id: OwnedEventId, text: &str| Notification {
            event: id,
            sender: user_id!("@ada:test").to_owned(),
            preview: Some(text.into()),
        };
        inbox.push(a.clone(), "A", notice(owned_event_id!("$one"), "first"));
        inbox.push(b.clone(), "B", notice(owned_event_id!("$two"), "second"));
        inbox.push(a.clone(), "A", notice(owned_event_id!("$three"), "newest"));
        assert!(card(&mut inbox).contains("A: @ada:test: newest"));
        inbox.read_through(&a, event_id!("$one"), None);
        assert!(inbox.report().is_none());
        inbox.read_through(&a, event_id!("$three"), None);
        assert_eq!(card(&mut inbox), "B: @ada:test: second");
        inbox.read_through(&b, event_id!("$two"), None);
        assert_eq!(
            inbox.report().as_deref(),
            Some("\x1b]7501;state=clear:id=maternix\x1b\\")
        );
        assert!(inbox.report().is_none());
    }

    #[test]
    fn notifications_clear_on_room_removal_and_sign_out() {
        let mut inbox = Inbox::default();
        let push = |inbox: &mut Inbox| {
            let event = message("@ada:test", "private data");
            let notification =
                Notification::message(&event, user_id!("@me:test"), Some(false)).unwrap();
            inbox.push("!r:test".try_into().unwrap(), "R", notification);
            assert!(card(inbox).contains("private data"));
        };
        push(&mut inbox);
        inbox.retain_rooms(&[]);
        assert_eq!(inbox.report().as_deref(), Some(CLEAR));
        push(&mut inbox);
        inbox.clear();
        assert_eq!(inbox.report().as_deref(), Some(CLEAR));
    }
}
