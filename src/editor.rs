use tern_sdk::{keys::Key, wire::Edit};
use zeroize::Zeroizing;

pub(crate) enum Input<'a> {
    Key(&'a Key),
    Native(&'a Edit),
}

// Native edit events handle Tern's selection and visual-line motions.
// Ordinary typing, paste and scalar cursor moves still arrive as raw keys.
fn key_edit<'a>(
    key: &'a Key,
    text: &str,
    cursor: usize,
    width: fn(char) -> usize,
    multiline: bool,
) -> Option<(usize, usize, &'a str)> {
    if let Some(input) = match key.name.as_str() {
        "paste" => key.text.as_deref(),
        "enter" if multiline && !key.ctrl && !key.meta => Some("\n"),
        _ => key.typed(),
    } {
        return Some((cursor, cursor, input));
    }
    let motion = key.name.as_str();
    if !matches!(
        motion,
        "left" | "right" | "backspace" | "delete" | "home" | "end"
    ) {
        return None;
    }
    if motion == "home" {
        return Some((0, 0, ""));
    }
    if motion == "end" {
        let end = text.chars().map(width).sum();
        return Some((end, end, ""));
    }
    let mut before = 0;
    let mut at = 0;
    let mut chars = text.chars();
    while at < cursor {
        before = at;
        at += width(chars.next()?);
    }
    let after = at + chars.next().map_or(0, width);
    Some(match motion {
        "left" => (before, before, ""),
        "right" => (after, after, ""),
        "backspace" => (before, at, ""),
        "delete" => (at, after, ""),
        _ => unreachable!(),
    })
}

pub(crate) fn utf16_byte(text: &str, offset: usize) -> Option<usize> {
    let mut units = 0;
    for (byte, ch) in text.char_indices() {
        if units >= offset {
            return (units == offset).then_some(byte);
        }
        units += ch.len_utf16();
    }
    (units == offset).then_some(text.len())
}

fn replace(text: &mut String, from: usize, to: usize, input: &str) -> bool {
    let (Some(start), Some(end)) = (utf16_byte(text, from), utf16_byte(text, to)) else {
        return false;
    };
    if start > end {
        return false;
    }
    text.replace_range(start..end, input);
    true
}

#[derive(Default)]
pub(crate) struct Editor {
    pub text: String,
    pub cursor: usize,
}

impl Editor {
    pub fn input(&mut self, input: Input<'_>, multiline: bool) -> bool {
        let (from, to, text, cursor) = match input {
            Input::Native(edit) if self.text.encode_utf16().count() == edit.len => {
                (edit.from, edit.to, edit.text.as_str(), edit.cursor)
            }
            Input::Native(_) => return false,
            Input::Key(key) => {
                let Some((from, to, text)) =
                    key_edit(key, &self.text, self.cursor, char::len_utf16, multiline)
                else {
                    return false;
                };
                (from, to, text, from + text.encode_utf16().count())
            }
        };
        if (!multiline && text.contains(['\r', '\n'])) || !replace(&mut self.text, from, to, text) {
            return false;
        }
        if utf16_byte(&self.text, cursor).is_some() {
            self.cursor = cursor;
        }
        true
    }
}

#[derive(Default)]
pub(crate) struct Secret {
    text: Zeroizing<String>,
    pub cursor: usize,
}

impl Secret {
    pub fn mask(&self) -> String {
        "•".repeat(self.text.chars().count())
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn take(&mut self) -> Zeroizing<String> {
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    pub fn input(&mut self, input: Input<'_>) -> bool {
        let (from, to, text, cursor) = match input {
            Input::Native(edit) if self.text.chars().count() == edit.len => {
                (edit.from, edit.to, edit.text.as_str(), Some(edit.cursor))
            }
            Input::Native(_) => return false,
            Input::Key(key) => {
                let Some((from, to, text)) = key_edit(key, &self.text, self.cursor, |_| 1, false)
                else {
                    return false;
                };
                (from, to, text, None)
            }
        };
        if text.contains(['\r', '\n']) || !self.edit(from, to, text) {
            return false;
        }
        if let Some(cursor) = cursor.filter(|&c| c <= self.text.chars().count()) {
            self.cursor = cursor;
        }
        true
    }

    // Tern sees one single-unit bullet per scalar. Translate the edit back
    // to the real UTF-8 range; never serialize the real text in a view.
    pub fn edit(&mut self, from: usize, to: usize, input: &str) -> bool {
        if from > to {
            return false;
        }
        let mut offsets = self
            .text
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(self.text.len()));
        let Some(start) = offsets.nth(from) else {
            return false;
        };
        let end = if to == from {
            start
        } else {
            let Some(end) = offsets.nth(to - from - 1) else {
                return false;
            };
            end
        };
        if start == end && input.is_empty() {
            self.cursor = from;
            return true;
        }
        let mut next = Zeroizing::new(String::with_capacity(
            self.text.len() - (end - start) + input.len(),
        ));
        next.push_str(&self.text[..start]);
        next.push_str(input);
        next.push_str(&self.text[end..]);
        self.text = next;
        self.cursor = from + input.chars().count();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_offsets_are_utf16_and_cannot_split_an_emoji() {
        let mut text = String::from("a😀b");
        assert!(!replace(&mut text, 2, 3, "x"));
        assert_eq!(text, "a😀b");
        assert!(replace(&mut text, 1, 3, "é"));
        assert_eq!(text, "aéb");
    }

    #[test]
    fn masked_fields_edit_by_visible_character_without_exposing_secrets() {
        let mut field = Secret::default();
        assert!(field.edit(0, 0, "pw🦀"));
        assert_eq!(field.mask(), "•••");
        assert!(field.edit(2, 3, "!"));
        assert_eq!(field.take().as_str(), "pw!");
        assert!(field.mask().is_empty());
    }

    #[test]
    fn ordinary_keys_insert_and_delete_using_the_visible_caret() {
        let mut field = Editor::default();
        let typed = Key {
            name: "paste".into(),
            text: Some("a😀b".into()),
            ..Key::default()
        };
        assert!(field.input(Input::Key(&typed), false));
        let left = Key {
            name: "left".into(),
            ..Key::default()
        };
        assert!(field.input(Input::Key(&left), false));
        let delete = Key {
            name: "backspace".into(),
            ..Key::default()
        };
        assert!(field.input(Input::Key(&delete), false));
        assert_eq!((field.text.as_str(), field.cursor), ("ab", 1));
    }
}
