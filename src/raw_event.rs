use matrix_sdk::Client;
use matrix_sdk_ui::timeline::EventTimelineItem;
use ruma::{EventId, RoomId, api::client::room::get_room_event::v3 as get_room_event};
use serde_json::Value;
use tern_sdk::{
    spans,
    ui::{self, Bound, Extent, Node},
};
use tokio::sync::{mpsc, oneshot};

use crate::{Msg, matrix::Command};

const REDACTED: &str = "This event was redacted. Its original content is unavailable.";

pub(crate) async fn fetch(
    client: &Client,
    room: &RoomId,
    event: &EventId,
) -> Result<String, &'static str> {
    // Room::event can decrypt the response before returning it.
    let request = get_room_event::Request::new(room.to_owned(), event.to_owned());
    let response = client
        .send(request)
        .await
        .map_err(|_| "Could not load the event from the homeserver.")?;
    response_json(response, event)
}

fn response_json(
    response: get_room_event::Response,
    event: &EventId,
) -> Result<String, &'static str> {
    if response.event.get_field::<&str>("event_id").ok().flatten() != Some(event.as_str()) {
        return Err("The homeserver did not return the requested event.");
    }
    Ok(Box::<str>::from(response.event.into_json()).into_string())
}

enum Original {
    Plain(String),
    Encrypted(String),
    Redacted(String),
    Loading(oneshot::Receiver<Result<String, &'static str>>),
    Unavailable(&'static str),
}

impl Original {
    fn parse(raw: &str) -> Self {
        let Ok(value) = serde_json::from_str::<Value>(raw) else {
            return Self::Unavailable("Could not read the event JSON.");
        };
        let json = format!("{value:#}");
        if !value["unsigned"]["redacted_because"].is_null() {
            Self::Redacted(json)
        } else if value["type"] == "m.room.encrypted" {
            Self::Encrypted(json)
        } else {
            Self::Plain(json)
        }
    }
}

pub(crate) struct RawEvent {
    original: Original,
    decrypted: Option<String>,
    edit: Option<String>,
}

impl RawEvent {
    pub fn new(item: &EventTimelineItem, room: &RoomId, tx: &mpsc::Sender<Command>) -> Self {
        if item.content().is_redacted() {
            return Self {
                original: Original::Unavailable(REDACTED),
                decrypted: None,
                edit: None,
            };
        }
        Self::from_json(
            item.original_json().map(|raw| raw.json().get()),
            item.encryption_info().is_some(),
            item.latest_edit_json().map(|raw| raw.json().get()),
            room,
            item.event_id().expect("inspected event has an ID"),
            tx,
        )
    }

    fn from_json(
        original: Option<&str>,
        decrypted: bool,
        edit: Option<&str>,
        room: &RoomId,
        event: &EventId,
        tx: &mpsc::Sender<Command>,
    ) -> Self {
        let request = || {
            let (reply, rx) = oneshot::channel();
            if tx
                .try_send(Command::RawEvent(room.to_owned(), event.to_owned(), reply))
                .is_ok()
            {
                Original::Loading(rx)
            } else {
                Original::Unavailable("Could not request the event. Close and try again.")
            }
        };
        // An undecryptable event already contains the original ciphertext.
        let (original, decrypted) = match original.map(Original::parse) {
            Some(Original::Plain(json)) if decrypted => (request(), Some(json)),
            Some(source) => (source, None),
            None => (request(), None),
        };
        let edit = if matches!(original, Original::Redacted(_)) {
            None
        } else {
            edit.map(|raw| match serde_json::from_str::<Value>(raw) {
                Ok(value) => format!("{value:#}"),
                Err(_) => raw.to_owned(),
            })
        };
        Self {
            original,
            decrypted,
            edit,
        }
    }

    pub fn update(&mut self) -> bool {
        let Original::Loading(rx) = &mut self.original else {
            return false;
        };
        self.original = match rx.try_recv() {
            Err(oneshot::error::TryRecvError::Empty) => return false,
            Err(oneshot::error::TryRecvError::Closed) => {
                Original::Unavailable("The event request was interrupted.")
            }
            Ok(Err(error)) => Original::Unavailable(error),
            Ok(Ok(raw)) => Original::parse(&raw),
        };
        if matches!(self.original, Original::Redacted(_)) {
            self.decrypted = None;
            self.edit = None;
        }
        true
    }

    pub fn view(&self) -> Node<Msg> {
        let mut body = ui::scroll()
            .key("raw-event")
            .gap("md")
            .max(Bound::h(Extent::Lines(24.0)));
        let original = match &self.original {
            Original::Plain(json) => section("original", "Original event", json),
            Original::Encrypted(json) => section("original", "Encrypted event", json),
            Original::Redacted(json) => section("original", REDACTED, json),
            Original::Loading(_) => ui::text("Loading original event from the homeserver…")
                .key("loading")
                .into(),
            Original::Unavailable(reason) => ui::text(spans![ui::span(*reason).style("warning")])
                .key("unavailable")
                .into(),
        };
        body = body.child(original);
        if let Some(json) = &self.decrypted {
            body = body.child(section("decrypted", "Decrypted event (local)", json));
        } else if matches!(self.original, Original::Encrypted(_)) {
            body = body.child(
                ui::text("Decrypted event unavailable. This device could not decrypt the message.")
                    .key("undecryptable"),
            );
        }
        if let Some(json) = &self.edit {
            body = body.child(section("edit", "Latest edit (timeline)", json));
        }
        ui::overlay()
            .key("slash-dialog")
            .anchor(ui::Anchor::Center)
            .size("lg")
            .modal(true)
            .head("Raw Matrix event")
            .end(ui::button("Close").on_click(Msg::CloseSlashDialog))
            .child(body)
            .into()
    }
}

fn section(key: &str, label: &str, json: &str) -> Node<Msg> {
    ui::col()
        .key(key)
        .gap("xs")
        .child(ui::text(spans![ui::span(label).style("strong")]).key("label"))
        .child(
            ui::code(json)
                .key("json")
                .lang("json")
                .wrap(true)
                .numbers(false),
        )
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruma::{event_id, room_id};
    use serde_json::json;

    const CLEAR: &str = r#"{"event_id":"$one","type":"m.room.message","content":{"body":"first","org.example.custom":true}}"#;
    const ENCRYPTED: &str = r#"{"event_id":"$one","type":"m.room.encrypted","content":{"ciphertext":"encoded","algorithm":"m.megolm.v1.aes-sha2"}}"#;
    const EDIT: &str = r#"{"event_id":"$two","type":"m.room.message","content":{"m.new_content":{"body":"second"}}}"#;

    fn open(
        original: &str,
        decrypted: bool,
        edit: Option<&str>,
    ) -> (RawEvent, mpsc::Receiver<Command>) {
        let (tx, rx) = mpsc::channel(1);
        let dialog = RawEvent::from_json(
            Some(original),
            decrypted,
            edit,
            room_id!("!a:example.org"),
            event_id!("$one"),
            &tx,
        );
        (dialog, rx)
    }

    fn response(rx: &mut mpsc::Receiver<Command>) -> oneshot::Sender<Result<String, &'static str>> {
        let Command::RawEvent(room, event, reply) = rx.try_recv().unwrap() else {
            panic!("expected a raw event request");
        };
        assert_eq!(room, room_id!("!a:example.org"));
        assert_eq!(event, event_id!("$one"));
        reply
    }

    fn displayed(dialog: &RawEvent) -> Vec<Value> {
        fn visit(node: &Node<Msg>, events: &mut Vec<Value>) {
            if node.kind() == "code" {
                events.push(serde_json::from_str(node.props()["text"].as_str().unwrap()).unwrap());
            }
            for child in node.child_nodes() {
                visit(child, events);
            }
        }
        let mut events = Vec::new();
        visit(&dialog.view(), &mut events);
        events
    }

    #[test]
    fn plaintext_keeps_original_and_edit_separate_without_fetching() {
        let (dialog, mut rx) = open(CLEAR, false, Some(EDIT));
        assert!(rx.try_recv().is_err());
        let events = displayed(&dialog);
        assert_eq!(
            events[0]["content"],
            json!({"body":"first","org.example.custom":true})
        );
        assert_eq!(events[1]["content"]["m.new_content"]["body"], "second");
    }

    #[test]
    fn decrypted_timeline_json_is_not_substituted_for_wire_ciphertext() {
        let (mut dialog, mut rx) = open(CLEAR, true, None);
        assert!(!dialog.update());
        let raw = get_room_event::Response::new(serde_json::from_str(ENCRYPTED).unwrap());
        response(&mut rx)
            .send(response_json(raw, event_id!("$one")))
            .unwrap();
        assert!(dialog.update());
        assert!(!dialog.update());
        let events = displayed(&dialog);
        assert_eq!(events[0]["content"]["ciphertext"], "encoded");
        assert_eq!(events[1]["content"]["body"], "first");
    }

    #[test]
    fn unable_to_decrypt_keeps_only_cached_ciphertext() {
        let (dialog, mut rx) = open(ENCRYPTED, false, None);
        assert!(rx.try_recv().is_err());
        assert!(matches!(dialog.original, Original::Encrypted(_)));
        assert!(dialog.decrypted.is_none());
        assert_eq!(
            displayed(&dialog),
            [serde_json::from_str::<Value>(ENCRYPTED).unwrap()]
        );
    }

    #[test]
    fn server_redaction_removes_stale_decrypted_content_and_edit() {
        let (mut dialog, mut rx) = open(CLEAR, true, Some(EDIT));
        let redacted = json!({"event_id":"$one","type":"m.room.encrypted","content":{},"unsigned":{"redacted_because":{"type":"m.room.redaction"}}});
        response(&mut rx).send(Ok(redacted.to_string())).unwrap();
        assert!(dialog.update());
        assert_eq!(displayed(&dialog), [redacted]);
    }

    #[test]
    fn wrong_server_event_cannot_be_paired_with_local_plaintext() {
        let raw = get_room_event::Response::new(serde_json::from_str(ENCRYPTED).unwrap());
        assert!(response_json(raw, event_id!("$other")).is_err());
    }

    #[test]
    fn failed_fetch_preserves_local_json_and_close_discards_late_replies() {
        let (mut dialog, mut rx) = open(CLEAR, true, None);
        drop(response(&mut rx));
        assert!(dialog.update());
        assert!(matches!(dialog.original, Original::Unavailable(_)));
        assert_eq!(
            displayed(&dialog),
            [serde_json::from_str::<Value>(CLEAR).unwrap()]
        );
        let (dialog, mut rx) = open(CLEAR, true, None);
        drop(dialog);
        assert!(response(&mut rx).is_closed());
    }
}
