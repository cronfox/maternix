use matrix_sdk::ruma::OwnedRoomId;
use tern_sdk::{
    keys::Key,
    ui::{self, Node},
    wire::Edit,
};

use crate::{
    Field, Msg,
    editor::{Editor, Input},
    matrix::Room,
};

const ITEM_PREFIX: &str = "layer.room-picker.results.";

pub(crate) struct RoomPicker {
    query: Editor,
    needle: String,
    selected: Option<OwnedRoomId>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Stay,
    Close,
    Open(OwnedRoomId),
}

impl RoomPicker {
    pub(crate) fn new(current: Option<OwnedRoomId>) -> Self {
        Self {
            query: Editor::default(),
            needle: String::new(),
            selected: current,
        }
    }

    pub(crate) fn key(&mut self, key: &Key, rooms: &[Room]) -> Outcome {
        if key.is("escape") {
            return Outcome::Close;
        }
        if key.is("enter") {
            return self
                .selected_index(rooms)
                .map_or(Outcome::Stay, |i| Outcome::Open(rooms[i].id.clone()));
        }
        if key.is("up") || key.is("down") {
            if let Some(index) = self.selected_index(rooms) {
                let next = if key.is("up") {
                    rooms[..index].iter().rev().find(|room| self.matches(room))
                } else {
                    rooms[index + 1..].iter().find(|room| self.matches(room))
                };
                self.set_selected(Some(next.unwrap_or(&rooms[index])));
            } else {
                self.selected = None;
            }
        } else {
            self.input(Input::Key(key), rooms);
        }
        Outcome::Stay
    }

    pub(crate) fn edit(&mut self, edit: &Edit, rooms: &[Room]) -> bool {
        self.input(Input::Native(edit), rooms)
    }

    pub(crate) fn update_rooms(&mut self, rooms: &[Room]) {
        let selected = self.selected_index(rooms).map(|i| &rooms[i]);
        self.set_selected(selected);
    }

    pub(crate) fn select(&mut self, id: &str, rooms: &[Room]) {
        if let Some(room) = self.find_visible(id, rooms) {
            self.set_selected(Some(room));
        }
    }

    pub(crate) fn activate(&self, id: &str, rooms: &[Room]) -> Option<OwnedRoomId> {
        self.find_visible(id, rooms).map(|room| room.id.clone())
    }

    pub(crate) fn view(&self, rooms: &[Room]) -> Node<Msg> {
        let selected = self.selected_index(rooms).map(|i| &rooms[i].id);
        let mut results = ui::list()
            .key("results")
            .aria("Matching rooms")
            .max_fraction(0.5)
            .empty(if rooms.is_empty() {
                "No joined rooms."
            } else {
                "No matching rooms."
            })
            .on_select(|item| Msg::HighlightRoom(item_room_id(item)))
            .on_activate(|item| Msg::PickRoom(item_room_id(item)))
            .children(rooms.iter().filter(|room| self.matches(room)).map(|room| {
                let id = room.id.as_str();
                let row = ui::item(room.name.as_str()).key(id).value(room.category());
                if room.name == id { row } else { row.detail(id) }
            }));
        if let Some(id) = selected {
            results = results.selected(format!("{ITEM_PREFIX}{id}"));
        }

        let mut picker = ui::overlay()
            .key("room-picker")
            .modal(true)
            .anchor(ui::Anchor::Center)
            .size("md")
            .head("Switch room")
            .end(
                ui::button("Close")
                    .variant("quiet")
                    .on_click(Msg::CloseRoomPicker),
            )
            .child(
                ui::input()
                    .key("query")
                    .variant("field")
                    .aria("Search rooms")
                    .placeholder("Search by room name or ID")
                    .text(self.query.text.as_str())
                    .cursor(self.query.cursor)
                    .on_focus(Msg::Focus(Field::RoomPicker))
                    .on_edit(|_| Msg::Edit(Field::RoomPicker)),
            )
            .child(results);
        if let Some(id) = selected {
            picker = picker.foot(
                ui::row().justify("end").child(
                    ui::button("Open room")
                        .variant("primary")
                        .on_click(Msg::PickRoom(id.to_string())),
                ),
            );
        }
        picker.into()
    }

    fn input(&mut self, input: Input<'_>, rooms: &[Room]) -> bool {
        if !self.query.input(input, false) {
            return false;
        }
        self.needle.clear();
        fold_into(self.query.text.trim(), &mut self.needle);
        self.update_rooms(rooms);
        true
    }

    fn selected_index(&self, rooms: &[Room]) -> Option<usize> {
        self.selected
            .as_ref()
            .and_then(|id| rooms.iter().position(|room| &room.id == id))
            .filter(|&i| self.matches(&rooms[i]))
            .or_else(|| rooms.iter().position(|room| self.matches(room)))
    }

    fn set_selected(&mut self, room: Option<&Room>) {
        let id = room.map(|room| &room.id);
        if self.selected.as_ref() != id {
            self.selected = id.cloned();
        }
    }

    fn find_visible<'a>(&self, id: &str, rooms: &'a [Room]) -> Option<&'a Room> {
        rooms
            .iter()
            .find(|room| room.id.as_str() == id && self.matches(room))
    }

    fn matches(&self, room: &Room) -> bool {
        self.needle.is_empty()
            || contains_folded(&room.name, &self.needle)
            || contains_folded(room.id.as_str(), &self.needle)
    }
}

fn item_room_id(item: &str) -> String {
    item.strip_prefix(ITEM_PREFIX).unwrap_or_default().into()
}

pub(crate) fn contains_folded(text: &str, needle: &str) -> bool {
    if text.contains(needle) {
        return true;
    }
    if text.is_ascii() {
        return text
            .as_bytes()
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle.as_bytes()));
    }
    let mut folded = String::with_capacity(text.len());
    fold_into(text, &mut folded);
    folded.contains(needle)
}

fn fold_into(text: &str, folded: &mut String) {
    for c in text.chars() {
        match c {
            c if c.is_ascii() => folded.push(c.to_ascii_lowercase()),
            // Default case folding keeps dotless i and folds Cherokee to uppercase.
            '\u{131}' => folded.push(c),
            '\u{13a0}'..='\u{13f5}' | '\u{13f8}'..='\u{13fd}' | '\u{ab70}'..='\u{abbf}' => {
                folded.extend(c.to_uppercase());
            }
            // Round-trip case conversion includes expansions such as ß → ss.
            c => folded.extend(
                c.to_lowercase()
                    .flat_map(char::to_uppercase)
                    .flat_map(char::to_lowercase),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use matrix_sdk::ruma::RoomId;

    fn room(id: &str, name: &str) -> Room {
        Room {
            id: RoomId::parse(id).unwrap(),
            name: name.into(),
            direct: false,
            avatar: None,
        }
    }

    fn paste(picker: &mut RoomPicker, rooms: &[Room], text: &str) {
        picker.key(
            &Key {
                text: Some(text.into()),
                ..Key::named("paste")
            },
            rooms,
        );
    }

    fn enter(picker: &mut RoomPicker, rooms: &[Room]) -> Outcome {
        picker.key(&Key::named("enter"), rooms)
    }

    #[test]
    fn chat_picker_matches_unicode_names_and_case_insensitive_ids() {
        let rooms = [
            room("!general:example.org", "General"),
            room("!work:example.org", "Straße"),
        ];
        let mut picker = RoomPicker::new(None);
        paste(&mut picker, &rooms, "STRASSE");
        assert_eq!(
            enter(&mut picker, &rooms),
            Outcome::Open(rooms[1].id.clone())
        );

        let mut picker = RoomPicker::new(None);
        paste(&mut picker, &rooms, "!WORK:EXAMPLE");
        assert_eq!(
            enter(&mut picker, &rooms),
            Outcome::Open(rooms[1].id.clone())
        );
    }

    #[test]
    fn chat_picker_moves_from_the_current_room_and_recovers_after_removal() {
        let rooms = [
            room("!general:example.org", "General"),
            room("!help:example.org", "Help"),
            room("!work:example.org", "Work"),
        ];
        let mut picker = RoomPicker::new(Some(rooms[1].id.clone()));
        assert_eq!(
            enter(&mut picker, &rooms),
            Outcome::Open(rooms[1].id.clone())
        );
        picker.key(&Key::named("up"), &rooms);
        assert_eq!(
            enter(&mut picker, &rooms),
            Outcome::Open(rooms[0].id.clone())
        );
        picker.key(&Key::named("down"), &rooms);
        assert_eq!(
            enter(&mut picker, &rooms),
            Outcome::Open(rooms[1].id.clone())
        );
        assert_eq!(
            enter(&mut picker, &rooms[2..]),
            Outcome::Open(rooms[2].id.clone())
        );
        picker.update_rooms(&rooms[2..]);
        picker.update_rooms(&rooms);
        assert_eq!(
            enter(&mut picker, &rooms),
            Outcome::Open(rooms[2].id.clone())
        );
    }

    #[test]
    fn chat_picker_rejects_hidden_and_departed_pointer_targets() {
        let rooms = [
            room("!general:example.org", "General"),
            room("!work:example.org", "Work"),
            room("!work-other:example.org", "Other work"),
        ];
        let mut picker = RoomPicker::new(Some(rooms[0].id.clone()));
        paste(&mut picker, &rooms, "work");
        assert_eq!(picker.activate(rooms[0].id.as_str(), &rooms), None);
        assert_eq!(picker.activate(rooms[2].id.as_str(), &rooms[..2]), None);
        picker.select(rooms[2].id.as_str(), &rooms);
        picker.select(rooms[0].id.as_str(), &rooms);
        assert_eq!(
            enter(&mut picker, &rooms),
            Outcome::Open(rooms[2].id.clone())
        );
        assert_eq!(
            picker.activate(rooms[1].id.as_str(), &rooms),
            Some(rooms[1].id.clone())
        );
    }

    #[test]
    fn chat_picker_edits_utf16_query_and_does_not_open_without_matches() {
        let rooms = [room("!general:example.org", "General")];
        let mut picker = RoomPicker::new(None);
        paste(&mut picker, &rooms, "Gen😀eral");
        assert_eq!(enter(&mut picker, &rooms), Outcome::Stay);
        assert!(picker.edit(
            &Edit {
                from: 3,
                to: 5,
                cursor: 3,
                len: 9,
                ..Edit::default()
            },
            &rooms,
        ));
        assert_eq!(
            enter(&mut picker, &rooms),
            Outcome::Open(rooms[0].id.clone())
        );
        assert_eq!(picker.key(&Key::named("escape"), &rooms), Outcome::Close);
    }
}
