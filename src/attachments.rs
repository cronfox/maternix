use std::{
    fs::File,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use matrix_sdk::{
    attachment::{AttachmentInfo, BaseAudioInfo, BaseFileInfo, BaseImageInfo, BaseVideoInfo},
    ruma::{
        OwnedEventId, UInt,
        events::{Mentions, room::message::TextMessageEventContent},
    },
};
use matrix_sdk_ui::timeline::{AttachmentConfig, AttachmentSource, Timeline};

use crate::{App, Command, Draft, Field, file_picker, matrix, paste};

pub(crate) const MAX_MIB: usize = 64;
pub(crate) const MAX_BYTES: usize = MAX_MIB * 1024 * 1024;
const MAX_FILES: usize = 16;
const TOO_LARGE: &str = "Attachments exceed the 64 MiB limit. Remove a file or send separately.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_upload_bounds_the_bytes_read_after_the_metadata_check() {
        assert_eq!(read_capped(&b"data"[..], 4).unwrap().unwrap(), b"data");
        assert!(read_capped(&b"data and more"[..], 4).unwrap().is_none());
    }

    #[test]
    fn chat_upload_recognizes_raster_media_from_data_not_filename() {
        assert_eq!(
            Attachment::new("photo".into(), b"\x89PNG\r\n\x1a\nmore".to_vec()).mime,
            mime::IMAGE_PNG
        );
        assert_eq!(
            Attachment::new("photo.jpg".into(), b"not an image".to_vec()).mime,
            mime::APPLICATION_OCTET_STREAM
        );
    }

    #[tokio::test]
    async fn chat_upload_stages_the_selected_bytes_and_enforces_the_batch_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("two words.txt");
        std::fs::write(&path, b"original").unwrap();
        assert!(
            read_files(vec![path.clone(), path.clone()], 15)
                .await
                .is_err()
        );
        let files = read_files(vec![path.clone()], 8).await.unwrap();
        std::fs::write(&path, b"changed").unwrap();
        assert_eq!(files[0].bytes, b"original");
        assert_eq!(files[0].filename, "two words.txt");
        assert!(
            read_files(vec![dir.path().into()], MAX_BYTES)
                .await
                .is_err()
        );
    }
}

#[derive(Clone)]
pub(crate) struct Attachment {
    pub filename: String,
    pub bytes: Vec<u8>,
    pub mime: mime::Mime,
}

pub(crate) struct Pending {
    pub id: u64,
    pub file: Arc<Attachment>,
    pub blob: Option<String>,
}

pub(crate) struct Batch {
    pub files: Vec<Arc<Attachment>>,
    pub caption: Option<TextMessageEventContent>,
    pub mentions: Option<Mentions>,
    pub reply: Option<OwnedEventId>,
}

impl Attachment {
    fn new(filename: String, bytes: Vec<u8>) -> Self {
        let mime = attachment_mime(&filename, &bytes);
        Self {
            filename,
            bytes,
            mime,
        }
    }

    pub(crate) fn read(path: &Path, remaining: usize) -> Result<Self> {
        let filename = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.chars().any(char::is_control))
            .context("Invalid attachment filename.")?;
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(path)
            .context("Could not open the upload file on the pane host.")?;
        let metadata = file
            .metadata()
            .context("Could not inspect the upload file.")?;
        ensure!(
            metadata.is_file(),
            "The upload path must name a regular file."
        );
        ensure!(metadata.len() <= remaining as u64, TOO_LARGE);
        let bytes = read_capped(file, remaining)
            .context("Could not read the upload file.")?
            .context(TOO_LARGE)?;
        Ok(Self::new(filename.to_owned(), bytes))
    }

    pub(crate) async fn send(
        self,
        timeline: &Timeline,
        mut config: AttachmentConfig,
    ) -> Result<()> {
        let size = UInt::try_from(self.bytes.len()).ok();
        config.info = Some(match self.mime.type_() {
            mime::IMAGE => AttachmentInfo::Image(BaseImageInfo {
                size,
                ..Default::default()
            }),
            mime::AUDIO => AttachmentInfo::Audio(BaseAudioInfo {
                size,
                ..Default::default()
            }),
            mime::VIDEO => AttachmentInfo::Video(BaseVideoInfo {
                size,
                ..Default::default()
            }),
            _ => AttachmentInfo::File(BaseFileInfo { size }),
        });
        timeline
            .send_attachment(
                AttachmentSource::Data {
                    bytes: self.bytes,
                    filename: self.filename,
                },
                self.mime,
                config,
            )
            .use_send_queue()
            .await?;
        Ok(())
    }
}

impl Batch {
    pub async fn enqueue(mut self, timeline: &Timeline) -> usize {
        let total = self.files.len();
        for (index, file) in self.files.into_iter().enumerate() {
            let config = AttachmentConfig {
                caption: self.caption.take(),
                mentions: self.mentions.take(),
                in_reply_to: self.reply.clone(),
                ..Default::default()
            };
            // The SDK consumes the buffer even on failure; retain the draft until accepted.
            if Arc::unwrap_or_clone(file)
                .send(timeline, config)
                .await
                .is_err()
            {
                return index;
            }
        }
        total
    }
}

pub(crate) async fn read_files(
    paths: Vec<PathBuf>,
    mut remaining: usize,
) -> Result<Vec<Attachment>> {
    tokio::task::spawn_blocking(move || {
        paths
            .into_iter()
            .map(|path| {
                let file = Attachment::read(&path, remaining)?;
                remaining -= file.bytes.len();
                Ok(file)
            })
            .collect()
    })
    .await?
}

fn read_capped(reader: impl Read, limit: usize) -> io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() <= limit).then_some(bytes))
}

fn attachment_mime(filename: &str, bytes: &[u8]) -> mime::Mime {
    if let Some(mime) = matrix::raster_mime(bytes) {
        return mime.parse().expect("known raster type");
    }
    let extension = Path::new(filename)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    match extension.to_ascii_lowercase().as_str() {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "oga" | "ogg" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "zip" => "application/zip",
        "json" => "application/json",
        "csv" => "text/csv",
        _ => return mime::APPLICATION_OCTET_STREAM,
    }
    .parse()
    .expect("known MIME type")
}

impl Draft {
    fn remaining_bytes(&self) -> usize {
        MAX_BYTES
            - self
                .attachments
                .iter()
                .map(|p| p.file.bytes.len())
                .sum::<usize>()
    }

    pub(crate) fn batch(&self, markdown: bool) -> Batch {
        let text = &self.editor.text;
        let caption = (!text.trim().is_empty()).then(|| {
            if markdown {
                TextMessageEventContent::markdown(text.as_str())
            } else {
                TextMessageEventContent::plain(text.as_str())
            }
        });
        Batch {
            files: self.attachments.iter().map(|p| p.file.clone()).collect(),
            caption,
            mentions: self.outgoing_mentions(text),
            reply: self.reply.as_ref().map(|r| r.event.clone()),
        }
    }

    pub(crate) fn stage(
        &mut self,
        files: Vec<Attachment>,
        mut publish: impl FnMut(matrix::Preview) -> Option<String>,
    ) {
        for file in files {
            let blob = matrix::raster_mime(&file.bytes)
                .filter(|_| file.bytes.len() <= tern_sdk::wire::MAX_BLOB)
                .and_then(|mime| {
                    publish(matrix::Preview {
                        data: file.bytes.clone(),
                        mime,
                        original: true,
                    })
                });
            self.next_attachment += 1;
            self.attachments.push(Pending {
                id: self.next_attachment,
                file: Arc::new(file),
                blob,
            });
        }
    }
}

impl App {
    fn attachment_target(&mut self, generation: u64) -> Option<(&matrix::Selection, &mut Draft)> {
        let narrow = self.narrow();
        let chat = self.chat.as_mut()?;
        let selected = chat.selected.as_ref()?;
        if selected.token.generation != generation
            || selected.entries.is_none()
            || chat.security_page
            || (narrow && chat.browsing_rooms)
            || self.room_picker.is_some()
            || self.slash_dialog.is_some()
            || selected.viewer.is_some()
        {
            return None;
        }
        let draft = chat.drafts.entry(selected.token.room.clone()).or_default();
        if draft.sending || draft.reading_files || draft.editing.is_some() {
            self.notice = Some("Finish the current edit or upload before attaching files.".into());
            return None;
        }
        Some((&selected.token, draft))
    }

    pub(crate) fn open_file_picker(&mut self, generation: u64) {
        if self.attachment_target(generation).is_some() {
            self.focus(Some(Field::Compose(generation)));
            self.file_picker = Some(file_picker::FilePicker::new());
        }
    }

    pub(crate) fn picker_outcome(&mut self, outcome: file_picker::Outcome) {
        if matches!(outcome, file_picker::Outcome::Stay) {
            return;
        }
        self.file_picker = None;
        self.focus_pending = true;
        if let file_picker::Outcome::Attach(path) = outcome
            && let Some(Field::Compose(generation)) = self.focused
        {
            self.attach_paths(generation, vec![path]);
        }
    }

    fn attach_paths(&mut self, generation: u64, paths: Vec<PathBuf>) {
        let Some((token, draft)) = self.attachment_target(generation) else {
            return;
        };
        if draft.attachments.len() + paths.len() > MAX_FILES {
            self.notice = Some("Attach up to 16 files per message.".into());
            return;
        }
        let room = token.room.clone();
        let remaining = draft.remaining_bytes();
        if self.queue(Command::ReadFiles(room.clone(), paths, remaining)) {
            self.chat
                .as_mut()
                .unwrap()
                .drafts
                .get_mut(&room)
                .unwrap()
                .reading_files = true;
            self.completion = Default::default();
        }
    }

    pub(crate) fn remove_attachment(&mut self, generation: u64, id: u64) {
        if let Some((_, draft)) = self.attachment_target(generation) {
            draft.attachments.retain(|pending| pending.id != id);
            self.notice = None;
            self.focus(Some(Field::Compose(generation)));
        }
    }

    pub(crate) fn paste_output(
        &mut self,
        generation: u64,
        output: paste::Output,
        publish: impl FnMut(matrix::Preview) -> Option<String>,
    ) {
        match output {
            paste::Output::Text(text) => {
                let key = tern_sdk::keys::Key {
                    text: Some(text),
                    ..tern_sdk::keys::Key::named("paste")
                };
                self.input(Field::Compose(generation), crate::editor::Input::Key(&key));
            }
            paste::Output::Files(paths) => self.attach_paths(generation, paths),
            paste::Output::Image { bytes, filename } => {
                let Some((_, draft)) = self.attachment_target(generation) else {
                    return;
                };
                if matrix::raster_mime(&bytes).is_none() {
                    self.notice = Some("Invalid clipboard image.".into());
                } else if draft.attachments.len() >= MAX_FILES
                    || bytes.len() > draft.remaining_bytes()
                {
                    self.notice = Some("Attach up to 16 files and 64 MiB per message.".into());
                } else {
                    draft.stage(vec![Attachment::new(filename, bytes)], publish);
                    self.notice = None;
                    self.completion = Default::default();
                }
            }
            paste::Output::Request(_) => unreachable!("handled by the terminal"),
        }
    }
}
