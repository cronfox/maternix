use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use url::Url;

use crate::attachments::MAX_BYTES;

const INVALID: &str = "Invalid clipboard response";
const TOO_LARGE: &str = "Clipboard content is too large";

pub(crate) enum Output {
    Request(String),
    Text(String),
    Image { bytes: Vec<u8>, filename: String },
    Files(Vec<PathBuf>),
}

#[derive(Default)]
pub(crate) struct Paste(Option<Transfer>);

struct Transfer {
    id: Option<String>,
    mime: String,
    kind: Kind,
    // None until the terminal acknowledges our request with OK.
    bytes: Option<Vec<u8>>,
}

#[derive(Clone)]
enum Kind {
    Listing { primary: bool, pw: Option<String> },
    Image(&'static str),
    Uris,
    Text,
}

// A clipboard owner can advertise arbitrary MIME types. Request just one
// recognized representation, preserving the spelling used in its offer.
const FORMATS: &[(&str, Kind)] = &[
    ("image/png", Kind::Image("png")),
    ("image/jpeg", Kind::Image("jpg")),
    ("image/webp", Kind::Image("webp")),
    ("image/gif", Kind::Image("gif")),
    ("text/uri-list", Kind::Uris),
    ("text/plain;charset=utf-8", Kind::Text),
    ("text/plain", Kind::Text),
    ("UTF8_STRING", Kind::Text),
];

impl Paste {
    pub(crate) fn packet(&mut self, packet: &[u8]) -> Result<Option<Output>, &'static str> {
        let result = self.read(packet);
        if result.is_err() {
            self.0 = None;
        }
        result
    }

    fn read(&mut self, packet: &[u8]) -> Result<Option<Output>, &'static str> {
        let packet = std::str::from_utf8(packet).map_err(|_| INVALID)?;
        let (meta, payload) = packet.split_once(';').unwrap_or((packet, ""));
        if meta.len() > 4096 {
            return Err(INVALID);
        }
        let (mut ty, mut status, mut id, mut mime, mut pw, mut loc) =
            (None, None, None, None, None, None);
        for field in meta.split(':') {
            let (key, value) = field.split_once('=').ok_or(INVALID)?;
            let slot = match key {
                "type" => &mut ty,
                "status" => &mut status,
                "id" => &mut id,
                "mime" => &mut mime,
                "pw" => &mut pw,
                "loc" => &mut loc,
                _ => continue,
            };
            if slot.replace(value).is_some() {
                return Err(INVALID);
            }
        }
        if ty != Some("read") {
            return Ok(None);
        }

        // Only an unsolicited OK starts a paste; supersede any previous read.
        if status == Some("OK") && id.is_none() {
            if !matches!(loc, None | Some("primary")) || !payload.is_empty() {
                return Err(INVALID);
            }
            if let Some(password) = pw {
                STANDARD.decode(password).map_err(|_| INVALID)?;
            }
            self.0 = Some(Transfer {
                id: None,
                mime: "Lg==".into(),
                kind: Kind::Listing {
                    primary: loc.is_some(),
                    pw: pw.map(str::to_owned),
                },
                bytes: Some(Vec::new()),
            });
            return Ok(None);
        }
        let Some(read) = self.0.as_mut().filter(|r| r.id.as_deref() == id) else {
            return Ok(None); // stale response, e.g. from another room
        };
        if let Kind::Listing { pw: token, .. } = &read.kind
            && pw.is_some()
            && pw != token.as_deref()
        {
            return Err(INVALID);
        }
        match status {
            Some("OK") if read.bytes.is_none() && payload.is_empty() => {
                read.bytes = Some(Vec::new())
            }
            Some("DATA") if mime == Some(read.mime.as_str()) => {
                let limit = if read.id.is_none() {
                    64 * 1024
                } else {
                    MAX_BYTES
                };
                append(read.bytes.as_mut().ok_or(INVALID)?, payload, limit)?;
            }
            Some("DONE") if payload.is_empty() => {
                let bytes = read.bytes.take().filter(|b| !b.is_empty()).ok_or(INVALID)?;
                let kind = self.0.take().unwrap().kind;
                let output = match kind {
                    Kind::Listing { primary, pw } => self.request(&bytes, primary, pw)?,
                    Kind::Image(ext) => Output::Image {
                        bytes,
                        filename: format!("pasted.{ext}"),
                    },
                    Kind::Uris => uri_list(String::from_utf8(bytes).map_err(|_| INVALID)?)?,
                    Kind::Text => Output::Text(String::from_utf8(bytes).map_err(|_| INVALID)?),
                };
                return Ok(Some(output));
            }
            Some("EPERM") => return Err("Clipboard access denied"),
            Some("EBUSY" | "ENOSYS") => return Err("Clipboard unavailable"),
            _ => return Err(INVALID),
        }
        Ok(None)
    }

    fn request(
        &mut self,
        bytes: &[u8],
        primary: bool,
        pw: Option<String>,
    ) -> Result<Output, &'static str> {
        // Survive dropping/recreating Paste when focus moves.
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let listing = std::str::from_utf8(bytes).map_err(|_| INVALID)?;
        let (mime, kind) = FORMATS
            .iter()
            .find_map(|(format, kind)| {
                listing
                    .split_ascii_whitespace()
                    .find(|s| s.eq_ignore_ascii_case(format))
                    .map(|s| (STANDARD.encode(s), kind.clone()))
            })
            .ok_or("Unsupported clipboard format")?;
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed).to_string();
        let mut request = format!("\x1b]5522;type=read:id={id}");
        if primary {
            request.push_str(":loc=primary");
        }
        if let Some(pw) = pw {
            request.push_str(":pw=");
            request.push_str(&pw);
            request.push_str(":name=UGFzdGUgZXZlbnQ="); // Paste event
        }
        request.push(';');
        request.push_str(&mime);
        request.push_str("\x1b\\");
        self.0 = Some(Transfer {
            id: Some(id),
            mime,
            kind,
            bytes: None,
        });
        Ok(Output::Request(request))
    }
}

fn append(bytes: &mut Vec<u8>, payload: &str, limit: usize) -> Result<(), &'static str> {
    let start = bytes.len();
    // Kitty encodes each 4096-byte chunk separately. The estimate includes
    // up to two padding bytes, so cap the destination, not the estimate.
    let available = (limit - start).min(4096);
    bytes.resize(
        start + base64::decoded_len_estimate(payload.len()).min(available),
        0,
    );
    let n = STANDARD
        .decode_slice(payload, &mut bytes[start..])
        .map_err(|err| match err {
            base64::DecodeSliceError::OutputSliceTooSmall => TOO_LARGE,
            _ => INVALID,
        })?;
    bytes.truncate(start + n);
    Ok(())
}

fn uri_list(text: String) -> Result<Output, &'static str> {
    let entries = text
        .lines()
        .filter(|s| !s.is_empty() && !s.starts_with('#'));
    let mut files = Vec::new();
    for entry in entries.clone() {
        let Some(path) = local_path(entry) else {
            // Mixed lists stay text rather than silently attaching a subset.
            let mut links = String::with_capacity(text.len());
            for link in entries {
                if !links.is_empty() {
                    links.push('\n');
                }
                links.push_str(link);
            }
            return Ok(Output::Text(links));
        };
        if files.len() == 1024 {
            return Err("Too many clipboard files");
        }
        files.push(path);
    }
    if files.is_empty() {
        return Err(INVALID);
    }
    Ok(Output::Files(files))
}

fn local_path(entry: &str) -> Option<PathBuf> {
    // URL parsing alone would also normalize file:relative into an absolute path.
    if !entry.get(..6)?.eq_ignore_ascii_case("file:/")
        || entry.contains(['\\', '?', '#'])
        || entry.bytes().any(|b| b.is_ascii_control())
        || entry.split('%').skip(1).any(|s| {
            !s.get(..2)
                .is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
        })
    {
        return None;
    }
    let url = Url::parse(entry).ok()?;
    if url.host().is_some() || url.path().starts_with("//") {
        return None;
    }
    let path = url.to_file_path().ok()?;
    (!path.as_os_str().as_encoded_bytes().contains(&0)).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Act like the terminal: reflect the request id and MIME on every DATA packet.
    fn request(paste: &mut Paste, offer: &str, params: &str) -> (String, String) {
        let start = format!("type=read:status=OK{params}");
        paste.packet(start.as_bytes()).unwrap();
        let token = if params.is_empty() {
            ""
        } else {
            ":pw=c2VjcmV0"
        };
        let data = format!(
            "type=read:status=DATA:mime=Lg=={token};{}",
            STANDARD.encode(offer)
        );
        paste.packet(data.as_bytes()).unwrap();
        let done = format!("type=read:status=DONE{token}");
        let Some(Output::Request(request)) = paste.packet(done.as_bytes()).unwrap() else {
            panic!("missing clipboard request")
        };
        let (meta, mime) = request
            .strip_prefix("\x1b]5522;type=read:")
            .unwrap()
            .strip_suffix("\x1b\\")
            .unwrap()
            .split_once(';')
            .unwrap();
        if !params.is_empty() {
            assert!(meta.contains("loc=primary"));
            assert!(meta.contains("pw=c2VjcmV0:name=UGFzdGUgZXZlbnQ="));
        }
        let id = meta.split(':').find(|f| f.starts_with("id=")).unwrap();
        (format!("type=read:{id}:status="), mime.to_owned())
    }

    fn response(
        paste: &mut Paste,
        (prefix, mime): (String, String),
        chunks: &[&[u8]],
    ) -> Option<Output> {
        paste.packet(format!("{prefix}OK").as_bytes()).unwrap();
        for chunk in chunks {
            let data = format!("{prefix}DATA:mime={mime};{}", STANDARD.encode(chunk));
            assert!(paste.packet(data.as_bytes()).unwrap().is_none());
        }
        paste.packet(format!("{prefix}DONE").as_bytes()).unwrap()
    }

    #[test]
    fn primary_image_wins_over_text_and_reassembles_individually_padded_chunks() {
        let mut paste = Paste::default();
        let read = request(
            &mut paste,
            "text/plain\timage/png\n",
            ":loc=primary:pw=c2VjcmV0",
        );
        assert_eq!(read.1, "aW1hZ2UvcG5n");
        let result = response(&mut paste, read, &[b"\x89PNG", b"\r\n\x1a\n"]);
        assert!(matches!(result, Some(Output::Image { bytes, filename })
            if bytes == b"\x89PNG\r\n\x1a\n" && filename.ends_with(".png")));
    }

    #[test]
    fn only_local_uris_from_uri_lists_become_files() {
        let mut paste = Paste::default();
        let offer = "text/plain text/uri-list\n";
        let read = request(&mut paste, offer, "");
        let result = response(
            &mut paste,
            read,
            &[b"# comment\r\nfile:///tmp/a%20b\r\nfile://localhost/tmp/%23x\r\n"],
        );
        assert!(matches!(result, Some(Output::Files(files))
            if files == [PathBuf::from("/tmp/a b"), PathBuf::from("/tmp/#x")]));
        for value in [
            "file://other/tmp/a",
            "file:relative",
            "file:///tmp/bad%2",
            "file:///tmp/a\nhttps://example.org/b",
            "https://example.org/a%20b\nhttps://example.org/b",
            "/tmp/plain",
        ] {
            let read = request(&mut paste, offer, "");
            assert!(matches!(response(&mut paste, read, &[value.as_bytes()]),
                Some(Output::Text(text)) if text == value));
        }
    }

    #[test]
    fn stale_reply_after_blur_cannot_replace_text_or_turn_it_into_a_file() {
        let old = request(&mut Paste::default(), "text/plain", "");
        let mut paste = Paste::default();
        let current = request(&mut paste, "text/plain", "");
        assert!(response(&mut paste, old, &[b"old"]).is_none());
        assert!(
            matches!(response(&mut paste, current, &[b"file:///tmp/\xc3", b"\xa9"]),
            Some(Output::Text(text)) if text == "file:///tmp/é")
        );
    }

    #[test]
    fn padded_data_may_fill_but_not_exceed_remaining_capacity() {
        let mut bytes = vec![1, 2];
        append(&mut bytes, "Aw==", 3).unwrap();
        assert_eq!(bytes, [1, 2, 3]);
        assert!(append(&mut bytes, "BA==", 3).is_err());
    }

    #[test]
    fn malformed_paste_never_replays_secrets_or_returns_partial_content() {
        let mut paste = Paste::default();
        assert!(paste.packet(b"type=read:status=OK:pw=YmFk\x1b\\").is_err());
        paste.packet(b"type=read:status=OK:pw=YWJj").unwrap();
        assert!(
            paste
                .packet(b"type=read:status=DATA:mime=Lg==:pw=YQ==;dGV4dC9wbGFpbg==")
                .is_err()
        );
        for invalid in ["mime=Lg==;eA==", "mime=dGV4dC9wbGFpbg==;%%%!"] {
            let (prefix, mime) = request(&mut paste, "text/plain", "");
            paste.packet(format!("{prefix}OK").as_bytes()).unwrap();
            paste
                .packet(format!("{prefix}DATA:mime={mime};YQ==").as_bytes())
                .unwrap();
            assert!(
                paste
                    .packet(format!("{prefix}DATA:{invalid}").as_bytes())
                    .is_err()
            );
            assert!(
                paste
                    .packet(format!("{prefix}DONE").as_bytes())
                    .unwrap()
                    .is_none()
            );
        }
    }
}
