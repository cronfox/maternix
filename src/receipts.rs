use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

use matrix_sdk_ui::timeline::EventTimelineItem;
use ruma::{EventId, OwnedEventId, UserId, events::receipt::ReceiptThread};
use tern_sdk::ui::{self, Node};
use tokio::sync::mpsc;

use crate::{
    App, Msg, Selected,
    matrix::{self, Command, Connection, Entries, Selection},
    message_action::MessageAction,
    slash_ui::Dialog,
};

// Let Tern deliver its settled scroll report before treating the tail as read.
const DWELL: Duration = Duration::from_millis(400);

#[derive(Default)]
pub(crate) struct ReadState {
    pub at_end: bool,
    waiting: Option<(OwnedEventId, Instant)>,
    sending: bool,
    sent: Option<OwnedEventId>,
}

impl ReadState {
    fn poll(
        &mut self,
        candidate: Option<&EventId>,
        now: Instant,
        selection: &Selection,
        tx: &mpsc::Sender<Command>,
    ) -> Option<Duration> {
        let Some(event) = candidate.filter(|id| !self.sending && self.sent.as_deref() != Some(*id))
        else {
            self.waiting = None;
            return None;
        };
        match &self.waiting {
            Some((id, deadline)) if id == event => {
                if *deadline > now {
                    return Some(*deadline - now);
                }
                let Ok(permit) = tx.try_reserve() else {
                    return Some(DWELL);
                };
                let (id, _) = self.waiting.take().unwrap();
                permit.send(Command::Read(selection.clone(), id));
                self.sending = true;
                None
            }
            _ => {
                self.waiting = Some((event.to_owned(), now + DWELL));
                Some(DWELL)
            }
        }
    }

    pub fn complete(&mut self, event: OwnedEventId, success: bool) {
        self.sending = false;
        if success {
            self.sent = Some(event);
        } else {
            self.waiting = Some((event, Instant::now() + Duration::from_secs(30)));
        }
    }
}

impl App {
    fn reading_live_end(&self) -> bool {
        self.pane_visible
            && !self.timeline_obscured()
            && self.chat.as_ref().is_some_and(|chat| {
                chat.connection == Connection::Online
                    && !self.show_room_list(chat)
                    && chat
                        .selected
                        .as_ref()
                        .is_some_and(|s| s.target.is_none() && s.read.at_end)
            })
    }

    pub fn poll_receipt(&mut self) -> Option<Duration> {
        let reading = self.reading_live_end();
        let selected = self.chat.as_mut()?.selected.as_mut()?;
        let event = selected
            .entries
            .as_ref()
            .filter(|_| reading)
            .and_then(|entries| {
                entries
                    .iter()
                    .rev()
                    .filter_map(|item| matrix::entry(item))
                    .find(|entry| !entry.event.is_own())
            })
            .map(|entry| entry.event)
            .filter(|item| !item.content().is_unable_to_decrypt())
            .and_then(|item| item.event_id());
        selected
            .read
            .poll(event, Instant::now(), &selected.token, &self.tx)
    }
}

struct Readers<'a> {
    own: &'a str,
    sender: &'a UserId,
    thread: Option<OwnedEventId>,
    users: BTreeSet<&'a UserId>,
}

impl<'a> Readers<'a> {
    fn new(own: &'a str, sender: &'a UserId, thread: Option<OwnedEventId>) -> Self {
        Self {
            own,
            sender,
            thread,
            users: BTreeSet::new(),
        }
    }

    fn add(&mut self, user: &'a UserId, thread: &ReceiptThread) {
        let applies = match thread {
            ReceiptThread::Unthreaded => true,
            ReceiptThread::Main => self.thread.is_none(),
            ReceiptThread::Thread(root) => self.thread.as_ref() == Some(root),
            _ => false,
        };
        if applies && user.as_str() != self.own && user != self.sender {
            self.users.insert(user);
        }
    }

    fn collect(entries: &'a Entries, target: &'a EventTimelineItem, own: &'a str) -> Self {
        let mut readers = Self::new(own, target.sender(), target.content().thread_root());
        // A receipt acknowledges its event and everything before it in its scope.
        // Use timeline order, not untrusted sender clocks or lexicographic event IDs.
        for item in entries.iter().rev().filter_map(|item| item.as_event()) {
            for (user, receipt) in item.read_receipts() {
                // The SDK synthesizes a receipt for the author of each new event.
                if user != item.sender() {
                    readers.add(user, &receipt.thread);
                }
            }
            if item.event_id() == target.event_id() {
                break;
            }
        }
        readers
    }

    fn summary(&self) -> Option<String> {
        let mut users = self.users.iter();
        let first = users.next()?;
        Some(match users.len() {
            0 => format!("Read by {first}"),
            1 => format!("Read by {first} and {}", users.next().unwrap()),
            n => format!("Read by {first} and {n} others"),
        })
    }
}

pub(crate) fn indicator(selected: &Selected, own: &str) -> Option<Node<Msg>> {
    let entries = selected.entries.as_ref()?;
    let entry = entries.iter().rev().find_map(|item| matrix::entry(item))?;
    entry.event.event_id()?;
    let text = Readers::collect(entries, entry.event, own).summary()?;
    Some(
        ui::row()
            .key("receipts")
            .justify("end")
            .child(
                ui::button(text)
                    .key("read-by")
                    .size("sm")
                    .variant("quiet")
                    .on_click(Msg::Message(
                        selected.token.generation,
                        entry.key.into(),
                        MessageAction::ReadBy,
                    )),
            )
            .into(),
    )
}

pub(crate) fn details(entries: &Entries, target: &EventTimelineItem, own: &str) -> Dialog {
    let readers = Readers::collect(entries, target, own);
    let text = if readers.users.is_empty() {
        "No read receipts yet.".to_owned()
    } else {
        readers
            .users
            .into_iter()
            .map(UserId::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    };
    Dialog::Info {
        title: "Read by".into(),
        text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::chat_fixture;
    use ruma::{event_id, user_id};

    #[test]
    fn chat_read_receipts_wait_for_viewing_and_skip_intermediate_events() {
        let (app, mut rx, token) = chat_fixture();
        let mut state = ReadState::default();
        let first = event_id!("$first");
        let last = event_id!("$last");
        let start = Instant::now();
        let poll = |state: &mut ReadState, id, now| state.poll(id, now, &token, &app.tx);
        poll(&mut state, Some(first), start);
        poll(&mut state, None, start + DWELL);
        assert!(rx.try_recv().is_err());
        poll(&mut state, Some(first), start + DWELL);
        poll(&mut state, Some(last), start + DWELL * 2);
        assert!(rx.try_recv().is_err());
        poll(&mut state, Some(last), start + DWELL * 3);
        assert!(matches!(rx.try_recv(), Ok(Command::Read(s, id)) if s == token && id == last));
        poll(&mut state, Some(last), start + DWELL * 4);
        state.complete(last.to_owned(), true);
        poll(&mut state, Some(last), start + DWELL * 5);
        poll(&mut state, Some(last), start + DWELL * 6);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn chat_public_read_receipt_requires_a_visible_unobscured_live_end() {
        let (mut app, _, _) = chat_fixture();
        app.pane_visible = true;
        let selected = app.chat.as_mut().unwrap().selected.as_mut().unwrap();
        selected.scroll = Some(tern_sdk::wire::ScrollBy::End);
        app.take_timeline_scroll();
        assert!(app.reading_live_end());
        app.pane_visible = false;
        assert!(!app.reading_live_end());
        app.pane_visible = true;
        app.action(crate::Msg::OpenRoomPicker);
        assert!(!app.reading_live_end());
        app.action(crate::Msg::CloseRoomPicker);
        let selected = app.chat.as_mut().unwrap().selected.as_mut().unwrap();
        selected.target = Some(event_id!("$old").to_owned());
        assert!(!app.reading_live_end());
        app.chat.as_mut().unwrap().selected.as_mut().unwrap().target = None;
        app.key(&tern_sdk::keys::Key::named("page_up"));
        app.take_timeline_scroll();
        assert!(!app.reading_live_end());
    }

    #[test]
    fn chat_read_by_filters_sender_self_and_unrelated_threads() {
        let me = user_id!("@me:test");
        let alice = user_id!("@alice:test");
        let bob = user_id!("@bob:test");
        let root = event_id!("$thread");
        let mut readers = Readers::new(me.as_str(), alice, None);
        readers.add(me, &ReceiptThread::Unthreaded);
        readers.add(alice, &ReceiptThread::Unthreaded);
        readers.add(bob, &ReceiptThread::Thread(root.to_owned()));
        assert!(readers.users.is_empty());
        readers.add(bob, &ReceiptThread::Main);
        readers.add(bob, &ReceiptThread::Unthreaded);
        assert_eq!(readers.summary().as_deref(), Some("Read by @bob:test"));
        let mut thread = Readers::new(me.as_str(), alice, Some(root.to_owned()));
        thread.add(bob, &ReceiptThread::Main);
        assert!(thread.users.is_empty());
        thread.add(bob, &ReceiptThread::Thread(root.to_owned()));
        assert_eq!(thread.users.len(), 1);
    }
}
