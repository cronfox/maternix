use std::{borrow::Cow, ops::Range};

use matrix_sdk::ruma::{OwnedUserId, UserId, events::Mentions};
use tern_sdk::{
    keys::Key,
    ui::{self, Anchor, Node},
};

use crate::{
    App, Chat, Command, Draft, Field, Msg, Room, Selected,
    editor::{Editor, utf16_byte},
    matrix, slash,
    slash_hints::{self, Kind as ArgumentKind},
    slash_permissions,
};

const ITEM_PREFIX: &str = "layer.completion.items.";
const MENTION_LIMIT: usize = 7;
const ARGUMENT_LIMIT: usize = 50;

pub(crate) struct Member {
    id: OwnedUserId,
    label: String,
    sort_name: String,
    folded_id: String,
}

impl Member {
    pub(crate) fn new(id: OwnedUserId, label: String) -> Self {
        let sort_name = label.to_lowercase();
        let folded_id = id.as_str().to_lowercase();
        Self {
            id,
            label,
            sort_name,
            folded_id,
        }
    }

    pub(crate) fn sort_key(&self) -> (&str, &str) {
        (&self.sort_name, self.id.as_str())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Slash,
    Mention,
    Argument,
}

struct Token<'a> {
    kind: Kind,
    span: Range<usize>,
    query: &'a str,
    argument: Option<Argument<'a>>,
}

struct Argument<'a> {
    command: &'a str,
    args: &'a str,
    spec: &'static slash::Spec,
    hint: slash_hints::Argument,
}

fn slash_word(text: &str) -> Option<(Range<usize>, &str)> {
    let trimmed = text.trim_start();
    let start = text.len() - trimmed.len();
    let command = trimmed.strip_prefix('/')?;
    let name = &command[..command.find(char::is_whitespace).unwrap_or(command.len())];
    name.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        .then_some((start..start + 1 + name.len(), name))
}

fn mention_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '@' | '.' | '_' | '=' | '-' | '+' | ':' | '/' | '[' | ']')
}

fn token(editor: &Editor, global: bool, editing: bool) -> Option<Token<'_>> {
    let text = editor.text.as_str();
    let caret = utf16_byte(text, editor.cursor)?;
    if !editing && let Some((word, name)) = slash_word(text) {
        let spec = slash::command_spec(name);
        if caret > word.start && caret <= word.end {
            if caret == word.end && spec.is_some() {
                return None;
            }
            return Some(Token {
                kind: Kind::Slash,
                query: &text[word.start + 1..caret],
                span: word,
                argument: None,
            });
        }
        if caret > word.end
            && let Some(spec) = spec
        {
            let prefix = &text[word.end..caret];
            let query = prefix.rsplit(char::is_whitespace).next().unwrap_or("");
            let start = caret - query.len();
            if let Some(hint) = slash_hints::argument(spec.name, &text[word.end..start])
                && (!matches!(hint.kind, ArgumentKind::Text)
                    || global
                    || mention_token(text, caret).is_none())
            {
                let end = caret
                    + text[caret..]
                        .find(char::is_whitespace)
                        .unwrap_or(text.len() - caret);
                return Some(Token {
                    kind: Kind::Argument,
                    span: start..end,
                    query,
                    argument: Some(Argument {
                        command: name,
                        args: &text[word.end..],
                        spec,
                        hint,
                    }),
                });
            }
        }
    }
    if global {
        return None;
    }
    mention_token(text, caret)
}

fn full_user_id(query: &str) -> bool {
    query.contains(':') && <&UserId>::try_from(query).is_ok()
}

fn mention_token(text: &str, caret: usize) -> Option<Token<'_>> {
    let before = &text[..caret];
    let start = before.rfind('@')?;
    if before[..start].ends_with(|c| c != '[' && mention_char(c)) {
        return None;
    }
    let query = &before[start + 1..];
    if !query.chars().all(|c| mention_char(c) && c != '@') || full_user_id(&before[start..]) {
        return None;
    }
    let tail = &text[caret..];
    let end = tail
        .find(|c| !mention_char(c) || c == '@')
        .unwrap_or(tail.len());
    let suffix = &tail[..end];
    let end = caret
        + if query.contains(":[") {
            suffix.len()
        } else {
            suffix.trim_end_matches(['.', ']']).len()
        };
    Some(Token {
        kind: Kind::Mention,
        span: start..end,
        query,
        argument: None,
    })
}

enum Choice {
    Slash(slash::CatalogueEntry, Option<&'static str>),
    Member(OwnedUserId, String),
    Value(Cow<'static, str>, Option<String>),
}

impl Choice {
    fn key(&self) -> &str {
        match self {
            Self::Slash(entry, _) => entry.name,
            Self::Member(id, _) => id.as_str(),
            Self::Value(value, _) => value,
        }
    }

    fn denial(&self) -> Option<&'static str> {
        match self {
            Self::Slash(_, reason) => *reason,
            Self::Member(..) | Self::Value(..) => None,
        }
    }

    fn node(&self) -> Node<Msg> {
        let mut item = match self {
            Self::Slash(entry, _) => {
                let (args, description) = entry
                    .spec
                    .map_or(("", entry.unavailable.unwrap_or_default()), |spec| {
                        (slash::arguments(spec), slash_hints::description(spec.name))
                    });
                let mut label = vec![ui::span(format!("/{}", entry.name))];
                if !args.is_empty() {
                    label.push(ui::span(format!(" {args}")).style("muted"));
                }
                ui::item(label).detail(description)
            }
            Self::Member(id, label) => ui::item(label.as_str()).detail(id.as_str()),
            Self::Value(value, label) => match label {
                Some(label) => ui::item(label.as_str()).detail(value.as_ref()),
                None => ui::item(value.as_ref()),
            },
        }
        .key(self.key());
        if let Some(reason) = self.denial() {
            item = item.disabled(true).detail(reason).value("Unavailable");
        }
        item.into()
    }
}

#[derive(Default)]
pub(crate) struct Completion {
    field: Option<Field>,
    token: Option<(Kind, Range<usize>)>,
    dismissed: bool,
    choices: Vec<Choice>,
    heading: Option<String>,
    wants_members: bool,
    selected: usize,
}

impl Completion {
    fn refresh(&mut self, field: Field, source: Source<'_>, edited: bool) -> bool {
        let draft = source.draft;
        let next = token(
            &draft.editor,
            field == Field::GlobalCommand,
            draft.editing.is_some() || !draft.attachments.is_empty(),
        );
        let wants_members = next.as_ref().is_some_and(|next| {
            next.kind == Kind::Mention
                || next.argument.as_ref().is_some_and(|argument| {
                    matches!(argument.hint.kind, ArgumentKind::User)
                        && !full_user_id(next.query)
                        && command_denial(
                            source.selected,
                            argument.spec.name,
                            Some(argument.args),
                            None,
                        )
                        .is_none()
                })
        });
        let opened_members = wants_members && (!self.wants_members || self.field != Some(field));
        let previous = if edited {
            None
        } else {
            self.choices
                .get(self.selected)
                .map(|choice| choice.key().to_owned())
        };
        if edited {
            self.dismissed = false;
        }
        self.field = Some(field);
        self.choices.clear();
        self.heading = None;
        self.wants_members = wants_members;
        self.selected = 0;
        self.token = next.as_ref().map(|token| (token.kind, token.span.clone()));
        if let Some(token) = next.filter(|_| !self.dismissed) {
            match token.kind {
                Kind::Slash => self.choices.extend(
                    slash::complete(token.query)
                        .filter(|entry| {
                            entry.spec.is_none_or(|spec| {
                                command_denial(source.selected, spec.name, None, None).is_none()
                            })
                        })
                        .map(|entry| Choice::Slash(entry, entry.unavailable)),
                ),
                Kind::Mention => self.choices.extend(
                    matching_members(source.members(), token.query)
                        .take(MENTION_LIMIT)
                        .map(|member| Choice::Member(member.id.clone(), member.label.clone())),
                ),
                Kind::Argument => {
                    let argument = token.argument.unwrap();
                    let reason = command_denial(
                        source.selected,
                        argument.spec.name,
                        Some(argument.args),
                        None,
                    );
                    self.heading = Some(format!(
                        "/{} · {}",
                        argument.command,
                        reason.unwrap_or(argument.hint.label)
                    ));
                    if reason.is_none() {
                        self.argument_choices(source, argument, token.query);
                    }
                }
            }
        }
        self.selected = previous
            .and_then(|key| self.choices.iter().position(|choice| choice.key() == key))
            .or_else(|| {
                self.choices
                    .iter()
                    .position(|choice| choice.denial().is_none())
            })
            .unwrap_or(0);
        opened_members
    }

    fn argument_choices(&mut self, source: Source<'_>, argument: Argument<'_>, query: &str) {
        let filter = query.to_lowercase();
        match argument.hint.kind {
            ArgumentKind::Command => self.choices.extend(
                slash::complete(query.trim_start_matches('/'))
                    .map(|entry| Choice::Slash(entry, None)),
            ),
            ArgumentKind::Values(values) => self.choices.extend(
                values
                    .iter()
                    .filter(|value| value.starts_with(&filter))
                    .map(|value| Choice::Value(Cow::Borrowed(value), None)),
            ),
            ArgumentKind::User if !full_user_id(query) => self.choices.extend(
                matching_members(source.members(), query.trim_start_matches('@'))
                    .filter(|member| {
                        !matches!(
                            argument.spec.name,
                            "remove" | "ban" | "unban" | "op" | "deop"
                        ) || command_denial(
                            source.selected,
                            argument.spec.name,
                            Some(member.id.as_str()),
                            None,
                        )
                        .is_none()
                    })
                    .take(ARGUMENT_LIMIT)
                    .map(|member| Choice::Member(member.id.clone(), member.label.clone())),
            ),
            ArgumentKind::Room | ArgumentKind::RoomOrEvent | ArgumentKind::Event => {
                if !matches!(argument.hint.kind, ArgumentKind::Event) {
                    self.choices.extend(
                        source
                            .rooms
                            .iter()
                            .filter(|room| {
                                room.id.as_str().contains(query)
                                    || crate::room_picker::contains_folded(&room.name, &filter)
                            })
                            .take(ARGUMENT_LIMIT)
                            .map(|room| {
                                Choice::Value(
                                    Cow::Owned(room.id.to_string()),
                                    Some(room.name.clone()),
                                )
                            }),
                    );
                }
                if !matches!(argument.hint.kind, ArgumentKind::Room) {
                    let events = source
                        .selected
                        .and_then(|selected| selected.entries.as_ref())
                        .into_iter()
                        .flat_map(|entries| entries.iter().rev())
                        .filter_map(|item| {
                            let entry = matrix::entry(item)?;
                            let id = entry.event.event_id()?;
                            let body = entry.body;
                            (id.as_str().contains(query)
                                || crate::room_picker::contains_folded(body, &filter))
                            .then_some((id, body))
                        });
                    self.choices
                        .extend(events.take(ARGUMENT_LIMIT).map(|(id, body)| {
                            Choice::Value(Cow::Owned(id.to_string()), Some(matrix::excerpt(body)))
                        }));
                }
            }
            ArgumentKind::Text | ArgumentKind::User => (),
        }
    }

    fn visible(&self) -> bool {
        !self.dismissed && (!self.choices.is_empty() || self.heading.is_some())
    }
}

fn matching_members<'a>(members: &'a [Member], query: &str) -> impl Iterator<Item = &'a Member> {
    let query = query.to_lowercase();
    members.iter().filter(move |member| {
        member.sort_name.contains(&query) || member.folded_id[1..].contains(&query)
    })
}

#[derive(Clone, Copy)]
struct Source<'a> {
    draft: &'a Draft,
    selected: Option<&'a Selected>,
    rooms: &'a [Room],
}

impl Source<'_> {
    fn members(&self) -> &[Member] {
        self.selected.map_or(&[], |room| room.members.as_slice())
    }
}

pub(crate) fn command_denial(
    selected: Option<&Selected>,
    name: &str,
    args: Option<&str>,
    sender: Option<&UserId>,
) -> Option<&'static str> {
    match selected {
        None if slash_permissions::needs_room(name, args) => Some("Open a joined room first."),
        Some(room) => room.permissions.as_ref()?.denial(name, args, sender),
        None => None,
    }
}

fn source(chat: &Chat, field: Field, narrow: bool) -> Option<Source<'_>> {
    if chat.security_page {
        return None;
    }
    let (draft, selected) = match field {
        Field::GlobalCommand if chat.selected.is_none() => (&chat.global_command, None),
        Field::Compose(generation) if !(narrow && chat.browsing_rooms) => {
            let selected = chat
                .selected
                .as_ref()
                .filter(|s| s.token.generation == generation && s.entries.is_some())?;
            (chat.drafts.get(&selected.token.room)?, Some(selected))
        }
        _ => return None,
    };
    (!draft.sending).then_some(Source {
        draft,
        selected,
        rooms: &chat.rooms,
    })
}

impl App {
    fn completion_field(&self) -> Option<Field> {
        if self.room_picker.is_some() || self.slash_dialog.is_some() || self.file_picker.is_some() {
            return None;
        }
        let field = self.focused?;
        source(self.chat.as_ref()?, field, self.narrow())?;
        Some(field)
    }

    pub(crate) fn update_completion(&mut self, edited: bool) {
        let Some(field) = self.completion_field() else {
            return;
        };
        let input = source(self.chat.as_ref().unwrap(), field, self.narrow()).unwrap();
        if self.completion.refresh(field, input, edited)
            && let Some(selected) = self.chat.as_mut().and_then(|chat| chat.selected.as_mut())
            && !selected.loading_members
            && self
                .tx
                .try_send(Command::Members(selected.token.clone()))
                .is_ok()
        {
            selected.loading_members = true;
        }
    }

    pub(crate) fn completion_view(&self) -> Option<Node<Msg>> {
        let field = self.completion_field()?;
        let completion = &self.completion;
        if completion.field != Some(field) || !completion.visible() {
            return None;
        }
        let mut list = ui::list()
            .key("items")
            .aria("Completions")
            .max_fraction(0.42)
            .on_select(move |id| Msg::Complete(field, id.to_owned()))
            .on_activate(move |id| Msg::Complete(field, id.to_owned()))
            .children(completion.choices.iter().map(Choice::node));
        if let Some(choice) = completion.choices.get(completion.selected) {
            list = list.selected(format!("{ITEM_PREFIX}{}", choice.key()));
        }
        if completion.heading.is_some()
            && completion.wants_members
            && completion.choices.is_empty()
            && self
                .chat
                .as_ref()
                .and_then(|chat| chat.selected.as_ref())
                .is_some_and(|s| s.loading_members)
        {
            list = list.empty("Loading joined room members…");
        }
        let mut panel = ui::overlay()
            .key("completion")
            .anchor(Anchor::Caret(field.id().into_owned()))
            .size(if self.narrow() { "md" } else { "lg" })
            .aria("Composer completions");
        if let Some(heading) = &completion.heading {
            panel = panel
                .head(heading.as_str())
                .meta(if completion.choices.is_empty() {
                    "Type the value"
                } else {
                    "Tab to complete"
                });
        }
        if matches!(completion.token, Some((Kind::Slash, _))) {
            panel = panel.head("Commands");
        }
        Some(panel.child(list).into())
    }

    pub(crate) fn completion_key(&mut self, key: &Key) -> bool {
        let Some(field) = self.completion_field() else {
            return false;
        };
        if key.is("tab") && self.start_arguments(field) {
            return true;
        }
        if key.is("tab") && self.completion.dismissed {
            self.update_completion(true);
        }
        let completion = &mut self.completion;
        if completion.field != Some(field) || completion.dismissed || completion.token.is_none() {
            return false;
        }
        if key.is("escape") {
            if !completion.visible() && !matches!(completion.token, Some((Kind::Mention, _))) {
                return false;
            }
            completion.dismissed = true;
            return true;
        }
        let count = completion.choices.len();
        if count == 0 {
            return completion.heading.is_some() && key.is("tab");
        }
        if key.is("down") || key.is("up") {
            let delta = if key.is("down") { 1 } else { count - 1 };
            completion.selected = (completion.selected + delta) % count;
        } else if key.is("page_up") {
            completion.selected = completion.selected.saturating_sub(7);
        } else if key.is("page_down") {
            completion.selected = (completion.selected + 7).min(count - 1);
        } else if key.is("tab") || (key.is("enter") && completion.heading.is_none()) {
            self.accept_completion(field, None);
        } else {
            return false;
        }
        true
    }

    fn start_arguments(&mut self, field: Field) -> bool {
        let Source {
            draft, selected, ..
        } = source(self.chat.as_ref().unwrap(), field, self.narrow()).unwrap();
        let editor = &draft.editor;
        if draft.editing.is_some() || !draft.attachments.is_empty() {
            return false;
        }
        let Some((word, name)) = slash_word(&editor.text) else {
            return false;
        };
        let Some(spec) = slash::command_spec(name) else {
            return false;
        };
        if utf16_byte(&editor.text, editor.cursor) != Some(word.end)
            || slash_hints::argument(spec.name, "").is_none()
        {
            return false;
        }
        if let Some(reason) = command_denial(selected, spec.name, None, None) {
            self.notice = Some(reason.into());
            return true;
        }
        let editor = &mut self.completion_draft(field).editor;
        if let Some(separator) = editor.text[word.end..].chars().next() {
            editor.cursor += separator.len_utf16();
        } else {
            editor.text.push(' ');
            editor.cursor += 1;
        }
        self.update_completion(true);
        true
    }

    fn completion_draft(&mut self, field: Field) -> &mut Draft {
        let chat = self.chat.as_mut().unwrap();
        match field {
            Field::Compose(_) => chat
                .drafts
                .get_mut(&chat.selected.as_ref().unwrap().token.room)
                .unwrap(),
            Field::GlobalCommand => &mut chat.global_command,
            _ => unreachable!(),
        }
    }

    pub(crate) fn choose_completion(&mut self, field: Field, id: &str) {
        if let Some(id) = id.strip_prefix(ITEM_PREFIX) {
            self.accept_completion(field, Some(id));
        }
    }

    fn accept_completion(&mut self, field: Field, clicked: Option<&str>) {
        if self.completion_field() != Some(field)
            || self.completion.field != Some(field)
            || !self.completion.visible()
        {
            return;
        }
        let Some((kind, span)) = self.completion.token.clone() else {
            return;
        };
        let choice = match clicked {
            Some(key) => self
                .completion
                .choices
                .iter()
                .find(|choice| choice.key() == key),
            None => self.completion.choices.get(self.completion.selected),
        };
        let Some(choice) = choice else { return };
        if let Some(reason) = choice.denial() {
            self.notice = Some(reason.into());
            return;
        }
        let (mut replacement, mention) = match choice {
            Choice::Slash(entry, _) if kind == Kind::Slash => (format!("/{}", entry.name), None),
            Choice::Slash(entry, _) => (entry.name.to_owned(), None),
            Choice::Member(id, ..) => (id.to_string(), (kind == Kind::Mention).then(|| id.clone())),
            Choice::Value(value, _) => (value.to_string(), None),
        };
        let draft = self.completion_draft(field);
        if let Some(id) = mention
            && draft.editing.is_none()
            && (!draft.attachments.is_empty()
                || matches!(slash::parse(&draft.editor.text), slash::Input::Message(_)))
        {
            draft.mentions.insert(id);
        }
        let next = draft.editor.text[span.end..].chars().next();
        if next.is_none() {
            replacement.push(' ');
        }
        let mut cursor = draft.editor.text[..span.start].encode_utf16().count()
            + replacement.encode_utf16().count();
        if next == Some(' ') {
            cursor += 1;
        }
        draft.editor.text.replace_range(span, &replacement);
        draft.editor.cursor = cursor;
        self.completion = Completion::default();
        self.focus_pending = true;
        self.update_completion(true);
    }
}

fn contains_mention(text: &str, id: &str) -> bool {
    text.match_indices(id).any(|(start, _)| {
        let end = start + id.len();
        let mut after = text[end..].chars();
        let right_boundary = match after.next() {
            Some('.') => after.next().is_none_or(|c| !mention_char(c)),
            Some(c) => !mention_char(c),
            None => true,
        };
        right_boundary && (start == 0 || text[..start].ends_with(|c| c == '[' || !mention_char(c)))
    })
}

impl Draft {
    pub(crate) fn retain_mentions(&mut self) {
        self.mentions
            .retain(|id| contains_mention(&self.editor.text, id.as_str()));
    }

    pub(crate) fn outgoing_mentions(&self, body: &str) -> Option<Mentions> {
        let mentions = Mentions::with_user_ids(
            self.mentions
                .iter()
                .filter(|id| contains_mention(body, id.as_str()))
                .cloned(),
        );
        (!mentions.user_ids.is_empty()).then_some(mentions)
    }
}
