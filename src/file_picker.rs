use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use tern_sdk::{
    keys::Key,
    spans,
    ui::{self, Node},
};

use crate::{
    Field, Msg,
    editor::{Editor, Input},
    room_picker::contains_folded,
};

const ITEM_PREFIX: &str = "layer.file-picker.results.";
const LIMIT: usize = 64;

pub(crate) struct FilePicker {
    directory: PathBuf,
    entries: Vec<Entry>,
    query: Editor,
    rows: Vec<Row>,
    selected: usize,
    truncated: bool,
    error: Option<String>,
}

struct Entry {
    name: OsString,
    folder: bool,
}

struct Row {
    id: String,
    target: PathBuf,
    icon: &'static str,
}

impl Row {
    fn new(target: PathBuf, icon: &'static str) -> Self {
        // Don't let a delayed click pick an unrelated file at the same index.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed).to_string(),
            target,
            icon,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Stay,
    Close,
    Attach(PathBuf),
}

impl FilePicker {
    pub(crate) fn new() -> Self {
        Self::open(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }

    fn open(directory: PathBuf) -> Self {
        let mut picker = Self {
            directory,
            entries: Vec::new(),
            query: Editor::default(),
            rows: Vec::new(),
            selected: 0,
            truncated: false,
            error: None,
        };
        match list(&picker.directory) {
            Ok(entries) => picker.entries = entries,
            Err(err) => picker.error = Some(format!("Cannot list folder: {err}")),
        }
        picker.filter();
        picker
    }

    pub(crate) fn input(&mut self, input: Input<'_>) -> bool {
        let editing = match &input {
            Input::Native(edit) => edit.from != edit.to || !edit.text.is_empty(),
            Input::Key(key) => {
                key.text.is_some() || matches!(key.name.as_str(), "backspace" | "delete")
            }
        };
        if !self.query.input(input, false) {
            return false;
        }
        if editing {
            self.error = None;
            self.filter();
        }
        true
    }

    fn filter(&mut self) {
        self.rows.clear();
        self.selected = 0;
        self.truncated = false;
        let query = self.query.text.as_str();
        // A path is literal. Never substitute a nearby filename for a typo.
        if query.contains('/') || matches!(query, "~" | "..") {
            match expand_home(query) {
                Ok(path) => self.rows.push(Row::new(path, "corner-down-right")),
                Err(err) => self.error = Some(err.to_string()),
            }
            return;
        }
        if query.is_empty() && self.directory.parent().is_some() {
            self.rows.push(Row::new("..".into(), "arrow-up"));
        }
        let needle = query.to_lowercase();
        let exact = if query.is_empty() {
            None
        } else {
            self.entries.iter().find(|entry| entry.name == query)
        };
        let matches = self.entries.iter().filter(|entry| {
            query.is_empty()
                || (entry.name != query && contains_folded(&entry.name.to_string_lossy(), &needle))
        });
        for entry in exact.into_iter().chain(matches) {
            if self.rows.len() == LIMIT {
                self.truncated = true;
                break;
            }
            self.rows.push(Row::new(
                PathBuf::from(&entry.name),
                if entry.folder { "folder" } else { "file" },
            ));
        }
    }

    pub(crate) fn key(&mut self, key: &Key) -> Outcome {
        if key.is("escape") {
            return Outcome::Close;
        }
        if key.is("enter") {
            return self.activate(self.selected);
        }
        if key.is("up") {
            self.selected = self.selected.saturating_sub(1);
        } else if key.is("down") {
            if self.selected + 1 < self.rows.len() {
                self.selected += 1;
            }
        } else {
            self.input(Input::Key(key));
        }
        Outcome::Stay
    }

    pub(crate) fn pick(&mut self, id: &str) -> Outcome {
        match self.rows.iter().position(|row| row.id == id) {
            Some(index) => self.activate(index),
            None => Outcome::Stay,
        }
    }

    fn activate(&mut self, index: usize) -> Outcome {
        let Some(row) = self.rows.get(index) else {
            return Outcome::Stay;
        };
        let path = self.directory.join(&row.target);
        match fs::metadata(&path) {
            Ok(info) if info.is_file() => return Outcome::Attach(path),
            Ok(info) if info.is_dir() => match path.canonicalize() {
                Ok(folder) => *self = Self::open(folder),
                Err(err) => self.error = Some(format!("Cannot open folder: {err}")),
            },
            Ok(_) => self.error = Some("Choose a regular file or folder.".into()),
            Err(err) => self.error = Some(format!("Cannot open path: {err}")),
        }
        Outcome::Stay
    }

    pub(crate) fn view(&self) -> Node<Msg> {
        let pick =
            |id: &str| Msg::PickFile(id.strip_prefix(ITEM_PREFIX).unwrap_or_default().into());
        let mut list = ui::list()
            .key("results")
            .aria("Files and folders")
            .max_fraction(0.5)
            .empty("No matching files or folders.")
            .on_select(pick)
            .on_activate(pick)
            .children(self.rows.iter().map(|row| {
                ui::item(row.target.to_string_lossy().as_ref())
                    .key(row.id.as_str())
                    .icon(row.icon)
            }));
        if let Some(row) = self.rows.get(self.selected) {
            list = list.selected(format!("{ITEM_PREFIX}{}", row.id));
        }
        let mut picker = ui::overlay()
            .key("file-picker")
            .modal(true)
            .anchor(ui::Anchor::Center)
            .size("md")
            .head("Attach a file")
            .end(
                ui::button("Close")
                    .variant("quiet")
                    .on_click(Msg::CloseFilePicker),
            )
            .child(
                ui::text(spans![
                    ui::span(self.directory.to_string_lossy().as_ref()).style("mono muted")
                ])
                .key("directory")
                .lines(1u32),
            )
            .child(
                ui::input()
                    .key("path")
                    .variant("field")
                    .aria("Filename or path on the pane host")
                    .placeholder("Filter by name or enter a path (~/, /, ./)")
                    .text(self.query.text.as_str())
                    .cursor(self.query.cursor)
                    .on_focus(Msg::Focus(Field::FilePicker))
                    .on_edit(|_| Msg::Edit(Field::FilePicker)),
            )
            .child(list);
        if let Some(error) = &self.error {
            picker = picker.foot(ui::text(spans![ui::span(error.as_str()).style("warning")]));
        } else if self.truncated {
            picker = picker.foot(ui::text("More results available. Type to narrow the list."));
        }
        picker.into()
    }
}

fn expand_home(query: &str) -> io::Result<PathBuf> {
    if query == "~" || query.starts_with("~/") {
        let home = dirs::home_dir().ok_or_else(|| io::Error::other("Home folder unavailable."))?;
        Ok(home.join(query[1..].trim_start_matches('/')))
    } else {
        Ok(query.into())
    }
}

fn list(directory: &Path) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_file() || kind.is_dir() || kind.is_symlink() {
            entries.push(Entry {
                name: entry.file_name(),
                folder: kind.is_dir(),
            });
        }
    }
    entries.sort_unstable_by(|a, b| b.folder.cmp(&a.folder).then_with(|| a.name.cmp(&b.name)));
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn paste(picker: &mut FilePicker, text: &str) {
        picker.key(&Key {
            text: Some(text.into()),
            ..Key::named("paste")
        });
    }

    #[test]
    fn typed_paths_preserve_spaces_and_resolve_against_the_browsed_folder() {
        let root = tempdir().unwrap();
        let folder = root.path().join("my photos");
        fs::create_dir(&folder).unwrap();
        let file = folder.join(" my photo.jpg ");
        fs::write(&file, b"image").unwrap();
        let mut picker = FilePicker::open(root.path().to_owned());
        paste(&mut picker, "my photos/ my photo.jpg ");
        assert_eq!(
            picker.key(&Key::named("enter")),
            Outcome::Attach(file.clone())
        );

        let mut picker = FilePicker::open(folder);
        paste(&mut picker, file.to_str().unwrap());
        assert_eq!(picker.key(&Key::named("enter")), Outcome::Attach(file));
    }

    #[test]
    fn only_a_leading_tilde_component_expands() {
        let home = dirs::home_dir().unwrap();
        assert_eq!(expand_home("~").unwrap(), home);
        assert_eq!(
            expand_home("~//work files").unwrap(),
            home.join("work files")
        );
        assert_eq!(expand_home("~draft").unwrap(), PathBuf::from("~draft"));
    }

    #[test]
    fn filtering_and_navigation_invalidate_old_clicks() {
        let root = tempdir().unwrap();
        let folder = root.path().join("Photos");
        fs::create_dir(&folder).unwrap();
        let file = folder.canonicalize().unwrap().join("Photo.jpg");
        fs::write(&file, b"image").unwrap();
        let mut picker = FilePicker::open(root.path().to_owned());
        paste(&mut picker, "phot");
        let old = picker.rows[0].id.clone();
        assert_eq!(picker.pick(&old), Outcome::Stay);
        paste(&mut picker, "JPG");
        assert_eq!(picker.pick(&old), Outcome::Stay);
        assert_eq!(picker.key(&Key::named("enter")), Outcome::Attach(file));
    }

    #[test]
    fn parent_navigation_works_from_an_empty_folder() {
        let root = tempdir().unwrap();
        let child = root.path().join("empty");
        fs::create_dir(&child).unwrap();
        let file = root.path().canonicalize().unwrap().join("parent.txt");
        fs::write(&file, b"test").unwrap();
        let mut picker = FilePicker::open(child);
        paste(&mut picker, "..");
        assert_eq!(picker.key(&Key::named("enter")), Outcome::Stay);
        paste(&mut picker, "parent");
        assert_eq!(picker.key(&Key::named("enter")), Outcome::Attach(file));
    }

    #[test]
    fn exact_match_wins_beyond_the_list_limit_and_arrows_change_the_target() {
        let root = tempdir().unwrap();
        for i in 0..=LIMIT {
            fs::write(root.path().join(format!("{i:03}-note")), b"draft").unwrap();
        }
        let file = root.path().join("note");
        fs::write(&file, b"final").unwrap();
        let mut picker = FilePicker::open(root.path().to_owned());
        paste(&mut picker, "note");
        assert_eq!(picker.key(&Key::named("enter")), Outcome::Attach(file));
        picker.key(&Key::named("down"));
        assert_eq!(
            picker.key(&Key::named("enter")),
            Outcome::Attach(root.path().join("000-note"))
        );
    }

    #[test]
    fn a_missing_path_reports_an_error_instead_of_attaching_a_partial_match() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("notes.bak"), b"backup").unwrap();
        let mut picker = FilePicker::open(root.path().to_owned());
        paste(&mut picker, "./notes");
        assert_eq!(picker.key(&Key::named("enter")), Outcome::Stay);
        assert!(picker.error.is_some());
        assert_eq!(picker.key(&Key::named("escape")), Outcome::Close);
    }
}
