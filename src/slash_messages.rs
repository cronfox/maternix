use std::{
    fmt::Write as _,
    io::Write as _,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, Result, bail, ensure};
use matrix_sdk::{
    Client, RoomState,
    media::{MediaFormat, MediaRequestParameters},
    ruma::{
        EventId, OwnedEventId, OwnedRoomId, RoomId,
        events::room::{
            MediaSource,
            message::{FormattedBody, MessageType, RoomMessageEventContent},
        },
    },
};
use matrix_sdk_ui::timeline::{AttachmentConfig, EventTimelineItem, Timeline};
use ruma_html::{HtmlSanitizerMode, RemoveReplyFallback, sanitize_html};
use serde_json::{Map, value::RawValue};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    attachments,
    preview::{self, DownloadError},
    slash::{Context, Effect, Spec},
};

const ATTACHMENT_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);

const fn spec(name: &'static str, usage: &'static str, confirm: bool) -> Spec {
    Spec {
        name,
        aliases: &[],
        usage,
        confirm,
    }
}

pub(crate) const SPECS: &[Spec] = &[
    spec("me", "/me <message>", false),
    spec("notice", "/notice <message>", false),
    spec("plain", "/plain <message>", false),
    spec("html", "/html <message>", false),
    spec("md", "/md <message>", false),
    spec("spoiler", "/spoiler <message>", false),
    spec("rainbow", "/rainbow <message>", false),
    spec("rainbowme", "/rainbowme <message>", false),
    spec("rainbownotice", "/rainbownotice <message>", false),
    spec("shrug", "/shrug [message]", false),
    spec("tableflip", "/tableflip [message]", false),
    spec("fliptable", "/fliptable [message]", false),
    spec("unflip", "/unflip [message]", false),
    spec("unfliptable", "/unfliptable [message]", false),
    spec("sovietflip", "/sovietflip [message]", false),
    spec("lenny", "/lenny [message]", false),
    spec("confetti", "/confetti [message]", false),
    spec("fireworks", "/fireworks [message]", false),
    spec("rainfall", "/rainfall [message]", false),
    spec("snowfall", "/snowfall [message]", false),
    spec("spaceinvaders", "/spaceinvaders [message]", false),
    spec("hearts", "/hearts [message]", false),
    spec("rainbowconfetti", "/rainbowconfetti [message]", false),
    spec("reply", "/reply [text]", false),
    spec("react", "/react <reaction>", false),
    spec("edit", "/edit", false),
    spec("redact", "/redact [$event-id] [reason]", true),
    spec("send", "/send <room-id> <event-type> <JSON object>", true),
    spec(
        "setstate",
        "/setstate <room-id> <event-type> <state-key|-> <JSON object>",
        true,
    ),
    spec("msend", "/msend <event-type> <JSON object>", true),
    spec(
        "msetstate",
        "/msetstate <event-type> <state-key|-> <JSON object>",
        true,
    ),
    spec("upload", "/upload <path>", false),
    spec("download", "/download [path]", false),
    spec("open", "/open", false),
    spec("copy", "/copy [clipboard]", false),
];

pub(crate) async fn run(cx: &Context<'_>, name: &str, args: &str) -> Result<Effect> {
    match name {
        "reply" => {
            let id = target(cx)?.to_owned();
            if args.trim().is_empty() {
                ensure!(
                    selected_item(cx).await?.can_be_replied_to(),
                    "The selected event cannot be replied to."
                );
                Ok(Effect::Reply(id))
            } else {
                cx.chat()?
                    .send_reply(RoomMessageEventContent::text_plain(args).into(), id)
                    .await?;
                Ok(Effect::Sent)
            }
        }
        "react" => {
            let key = args.trim();
            ensure!(!key.is_empty(), "Specify the reaction to send.");
            let item = selected_item(cx).await?;
            let added = cx.chat()?.toggle_reaction(&item.identifier(), key).await?;
            Ok(Effect::Done(
                if added {
                    "Reaction queued."
                } else {
                    "Reaction removal queued."
                }
                .into(),
            ))
        }
        "edit" => {
            ensure!(args.trim().is_empty(), "Usage: /edit");
            let item = selected_item(cx).await?;
            ensure!(item.is_own(), "Select one of your own messages.");
            let message = item
                .content()
                .as_message()
                .context("The selected event is not a text message.")?;
            ensure!(
                matches!(
                    message.msgtype(),
                    MessageType::Text(_) | MessageType::Notice(_) | MessageType::Emote(_)
                ),
                "Only text, notice and emote messages can be edited here."
            );
            Ok(Effect::Edit(
                target(cx)?.to_owned(),
                message.body().to_owned(),
            ))
        }
        "redact" => {
            let args = args.trim();
            let (id, reason) = if args.starts_with('$') {
                let (id, reason) = word(args);
                (
                    EventId::parse(id).context("Invalid Matrix event ID.")?,
                    reason,
                )
            } else {
                (target(cx)?.to_owned(), args)
            };
            let reason = (!reason.is_empty()).then_some(reason);
            cx.joined_room()?.redact(&id, reason, None).await?;
            Ok(Effect::Done("Message redacted.".into()))
        }
        "send" | "setstate" | "msend" | "msetstate" => send_raw(cx, name, args).await,
        "upload" => upload(cx, args).await,
        "open" => {
            ensure!(
                args.trim().is_empty(),
                "Use /open for a temporary copy or /download [path] to save the file."
            );
            Ok(Effect::File(
                download_for_open(cx.client, cx.chat()?, target(cx)?).await?,
            ))
        }
        "download" => {
            let path = download(cx.client, cx.chat()?, target(cx)?, args).await?;
            Ok(Effect::Done(format!(
                "Saved attachment to {}.",
                path.display()
            )))
        }
        "copy" => {
            ensure!(
                matches!(args.trim(), "" | "clipboard"),
                "Only the clipboard register is supported."
            );
            let item = selected_item(cx).await?;
            let message = item
                .content()
                .as_message()
                .context("The selected event has no message text to copy.")?;
            Ok(Effect::Copy(message.body().to_owned()))
        }
        _ => {
            let content = message(name, args)?;
            let timeline = cx.chat()?;
            if let Some(event) = cx.reply {
                timeline
                    .send_reply(content.into(), event.to_owned())
                    .await?;
            } else {
                timeline.send(content.into()).await?;
            }
            Ok(Effect::Sent)
        }
    }
}

fn target<'a>(cx: &'a Context<'_>) -> Result<&'a EventId> {
    cx.reply
        .filter(|_| cx.event.is_none())
        .map_or_else(|| cx.target(), Ok)
}

async fn selected_item(cx: &Context<'_>) -> Result<EventTimelineItem> {
    cx.chat()?
        .item_by_event_id(target(cx)?)
        .await
        .context("The selected message is no longer in the timeline.")
}

fn message(name: &str, args: &str) -> Result<RoomMessageEventContent> {
    use RoomMessageEventContent as Message;

    if let Some(emoticon) = match name {
        "shrug" => Some(r"¯\_(ツ)_/¯"),
        "tableflip" => Some("(╯°□°）╯︵ ┻━┻"),
        "fliptable" => Some("(╯°□°)╯︵ ┻━┻"),
        "unflip" => Some("┬──┬ ノ( ゜-゜ノ)"),
        "unfliptable" => Some("┯━┯╭( º _ º╭)"),
        "sovietflip" => Some(r"ノ┬─┬ノ ︵ ( \o°o)\"),
        "lenny" => Some("( ͡° ͜ʖ ͡°)"),
        _ => None,
    } {
        return Ok(if args.trim().is_empty() {
            Message::text_plain(emoticon)
        } else {
            Message::text_plain(format!("{emoticon} {args}"))
        });
    }

    if let Some((ty, fallback)) = match name {
        "confetti" | "rainbowconfetti" => Some(("nic.custom.confetti", "sends confetti 🎉")),
        "fireworks" => Some(("nic.custom.fireworks", "sends fireworks 🎆")),
        "rainfall" => Some(("io.element.effect.rainfall", "sends rainfall 🌧️")),
        "snowfall" => Some(("io.element.effect.snowfall", "sends snowfall ❄")),
        "spaceinvaders" => Some((
            "io.element.effects.space_invaders",
            "sends space invaders 👾",
        )),
        "hearts" => Some(("io.element.effect.hearts", "sends hearts 💝")),
        _ => None,
    } {
        if args.trim().is_empty() && name != "rainbowconfetti" {
            // Element uses an emote with the effect's trigger emoji when there is no caption.
            return Ok(Message::emote_plain(fallback));
        }
        let mut data = Map::new();
        let body = if args.trim().is_empty() {
            fallback
        } else {
            args
        };
        if name == "rainbowconfetti" {
            data.insert("format".into(), "org.matrix.custom.html".into());
            data.insert("formatted_body".into(), rainbow(body).into());
        }
        return Ok(Message::new(MessageType::new(ty, body.into(), data)?));
    }

    ensure!(!args.trim().is_empty(), "Specify the message to send.");
    let mut content = match name {
        "me" => Message::emote_markdown(args),
        "notice" => Message::notice_markdown(args),
        "plain" => return Ok(Message::text_plain(args)),
        "html" => Message::text_html(args, args),
        "md" => Message::text_markdown(args),
        "spoiler" => {
            let html = FormattedBody::markdown(args).map_or_else(
                || {
                    let mut escaped = String::with_capacity(args.len());
                    for glyph in args.chars() {
                        push_html(&mut escaped, glyph);
                    }
                    escaped
                },
                |html| sanitise(&html.body),
            );
            return Ok(Message::text_html(
                args,
                format!("<span data-mx-spoiler=\"\">{html}</span>"),
            ));
        }
        "rainbow" => return Ok(Message::text_html(args, rainbow(args))),
        "rainbowme" => return Ok(Message::emote_html(args, rainbow(args))),
        "rainbownotice" => return Ok(Message::notice_html(args, rainbow(args))),
        _ => bail!("Unknown message command."),
    };
    content.sanitize(HtmlSanitizerMode::Strict, RemoveReplyFallback::No);
    Ok(content)
}

fn sanitise(html: &str) -> String {
    sanitize_html(html, HtmlSanitizerMode::Strict, RemoveReplyFallback::No)
}

fn push_html(out: &mut String, glyph: char) {
    match glyph {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        '\n' | '\r' => out.push_str("<br>"),
        _ => out.push(glyph),
    }
}

fn rainbow(body: &str) -> String {
    const COLORS: [&str; 6] = [
        "#ff68ba", "#ff8062", "#aba200", "#4fbf54", "#00aeee", "#b695ff",
    ];
    let count = body.graphemes(true).count();
    let mut html = String::with_capacity(body.len());
    for (i, cluster) in body.graphemes(true).enumerate() {
        if cluster == "\r\n" {
            html.push_str("<br>");
        } else if cluster.chars().all(char::is_whitespace) {
            for glyph in cluster.chars() {
                push_html(&mut html, glyph);
            }
        } else {
            let color = COLORS[i * COLORS.len() / count];
            let _ = write!(html, "<span data-mx-color=\"{color}\">");
            for glyph in cluster.chars() {
                push_html(&mut html, glyph);
            }
            html.push_str("</span>");
        }
    }
    html
}

fn word(args: &str) -> (&str, &str) {
    args.split_once(char::is_whitespace)
        .map_or((args, ""), |(head, rest)| (head, rest.trim_start()))
}

struct RawCommand<'a> {
    room: Option<OwnedRoomId>,
    ty: &'a str,
    state_key: Option<&'a str>,
    content: &'a RawValue,
}

fn raw_args<'a>(name: &str, args: &'a str) -> Result<RawCommand<'a>> {
    let (room, args) = if matches!(name, "send" | "setstate") {
        let (id, args) = word(args);
        (
            Some(RoomId::parse(id).context("Specify a valid Matrix room ID.")?),
            args,
        )
    } else {
        (None, args)
    };
    let (ty, args) = word(args);
    ensure!(!ty.is_empty(), "Specify the Matrix event type.");
    let (state_key, args) = if matches!(name, "setstate" | "msetstate") {
        let (key, json) = word(args);
        ensure!(
            !key.is_empty(),
            "Specify a state key or '-' for the empty key."
        );
        (Some(if key == "-" { "" } else { key }), json)
    } else {
        (None, args)
    };
    ensure!(
        args.starts_with('{'),
        "Event content must be a JSON object."
    );
    let content: &RawValue = serde_json::from_str(args).context("Invalid JSON event content.")?;
    if state_key.is_none() && ty == "m.reaction" {
        validate_plaintext_reaction(content)?;
    }
    Ok(RawCommand {
        room,
        ty,
        state_key,
        content,
    })
}

fn validate_plaintext_reaction(content: &RawValue) -> Result<()> {
    // The SDK sends reactions unencrypted even in encrypted rooms. Reject
    // additional fields (including duplicates) rather than forwarding them.
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Reaction {
        #[serde(rename = "m.relates_to")]
        annotation: Annotation,
    }

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Annotation {
        rel_type: String,
        event_id: OwnedEventId,
        key: String,
    }

    let Reaction { annotation } = serde_json::from_str(content.get()).context(
        "Raw reactions must contain only an m.relates_to annotation with rel_type, event_id and key.",
    )?;
    ensure!(
        annotation.rel_type == "m.annotation"
            && !annotation.event_id.localpart().is_empty()
            && !annotation.key.trim().is_empty(),
        "Raw reactions require rel_type m.annotation, a valid event ID and a nonempty key."
    );
    Ok(())
}

async fn send_raw(cx: &Context<'_>, name: &str, args: &str) -> Result<Effect> {
    let event = raw_args(name, args)?;
    let room = if let Some(id) = &event.room {
        cx.client
            .get_room(id)
            .filter(|room| room.state() == RoomState::Joined)
            .context("You are not joined to the specified room.")?
    } else {
        cx.joined_room()?
    };
    if let Some(state_key) = event.state_key {
        room.send_state_event_raw(event.ty, state_key, event.content)
            .await?;
        Ok(Effect::Done("Room state updated.".into()))
    } else {
        // Unknown event types may have no timeline echo to retry or discard.
        // Send immediately rather than wedging that room's persistent queue.
        room.send_raw(event.ty, event.content).await?;
        Ok(Effect::Done("Event sent.".into()))
    }
}

async fn upload(cx: &Context<'_>, args: &str) -> Result<Effect> {
    ensure!(
        !args.trim().is_empty(),
        "Specify the path of a file to upload."
    );
    let timeline = cx.chat()?;
    let path = local_path(args)?;
    let file = tokio::task::spawn_blocking(move || {
        attachments::Attachment::read(&path, attachments::MAX_BYTES)
    })
    .await??;
    let config = AttachmentConfig {
        in_reply_to: cx.reply.map(ToOwned::to_owned),
        ..Default::default()
    };
    file.send(timeline, config).await?;
    Ok(Effect::Sent)
}

pub(crate) struct Downloaded {
    path: PathBuf,
    _directory: tempfile::TempDir,
}

impl Downloaded {
    fn temporary(name: &str, bytes: &[u8]) -> Result<Self> {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let directory = tempfile::Builder::new()
            .prefix("maternix-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let path = std::path::absolute(directory.path())?.join(safe_filename(name));
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?
            .write_all(bytes)?;
        Ok(Self {
            path,
            _directory: directory,
        })
    }

    pub(crate) async fn open_in_tern(self, executable: &Path) -> Result<()> {
        // Keep the private directory alive until Tern closes this file block.
        // The path is a single absolute argument, never a shell command.
        let output = tokio::process::Command::new(executable)
            .args(["open", "--wait", "--json"])
            .arg(&self.path)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output()
            .await?;
        // Tern also exits nonzero when the user discards edits on close.
        ensure!(
            output.status.success()
                || serde_json::from_slice::<serde_json::Value>(&output.stdout)
                    .is_ok_and(|v| v["discarded"] == true),
            "Tern could not open the attachment."
        );
        Ok(())
    }
}

pub(crate) async fn download_for_open(
    client: &Client,
    timeline: &Timeline,
    event: &EventId,
) -> Result<Downloaded> {
    let (name, bytes) = fetch_attachment(client, timeline, event).await?;
    tokio::task::spawn_blocking(move || Downloaded::temporary(&name, &bytes)).await?
}

async fn fetch_attachment(
    client: &Client,
    timeline: &Timeline,
    event: &EventId,
) -> Result<(String, Vec<u8>)> {
    let item = timeline
        .item_by_event_id(event)
        .await
        .context("The selected message is no longer in the timeline.")?;
    let message = item
        .content()
        .as_message()
        .context("The selected event has no attachment.")?;
    let (source, filename) = media_source(message.msgtype())
        .context("The selected message has no downloadable attachment.")?;
    // A send-queue cache URI must not be forwarded to the homeserver.
    ensure!(
        !preview::uri(source)
            .server_name()
            .is_ok_and(|server| server == "send-queue.localhost"),
        "This attachment is only available in the local send queue. Try again after it is sent."
    );
    let request = MediaRequestParameters {
        source: source.clone(),
        format: MediaFormat::File,
    };
    let bytes = match tokio::time::timeout(
        ATTACHMENT_DOWNLOAD_TIMEOUT,
        preview::download_bounded(client, &request, attachments::MAX_BYTES),
    )
    .await
    {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(DownloadError::TooLarge)) => {
            bail!(
                "The attachment exceeds the {} MiB size limit.",
                attachments::MAX_MIB
            )
        }
        Ok(Err(DownloadError::Unavailable)) => bail!("Could not download the attachment."),
        Ok(Err(DownloadError::InvalidCiphertext)) => {
            bail!("Could not verify the encrypted attachment.")
        }
        Err(_) => bail!("The attachment download timed out."),
    };
    Ok((filename.to_owned(), bytes))
}

async fn download(
    client: &Client,
    timeline: &Timeline,
    event: &EventId,
    args: &str,
) -> Result<PathBuf> {
    let default_dir = args.trim().is_empty();
    let destination = if default_dir {
        dirs::download_dir()
            .or_else(|| dirs::home_dir().map(|home| home.join("Downloads")))
            .context("No download directory found; provide a destination path.")?
    } else {
        local_path(args)?
    };
    let (name, bytes) = fetch_attachment(client, timeline, event).await?;
    let path = std::path::absolute(if default_dir || destination.is_dir() {
        destination.join(safe_filename(&name))
    } else {
        destination
    })?;
    // Dropping this future cancels the request, but spawn_blocking cannot be
    // aborted mid-write. Check the receiver before publishing the temp file.
    let (cancelled, _guard) = tokio::sync::oneshot::channel::<()>();
    tokio::task::spawn_blocking(move || {
        if default_dir && let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "Could not create the download directory {}.",
                    parent.display()
                )
            })?;
        }
        save_new_file(&path, &bytes, || cancelled.is_closed())
    })
    .await?
}

pub(crate) fn attachment_name(item: &EventTimelineItem) -> Option<&str> {
    let (_, name) = media_source(item.content().as_message()?.msgtype())?;
    Some(name)
}

fn media_source(message: &MessageType) -> Option<(&MediaSource, &str)> {
    Some(match message {
        MessageType::Audio(media) => (&media.source, media.filename()),
        MessageType::File(media) => (&media.source, media.filename()),
        MessageType::Image(media) => (&media.source, media.filename()),
        MessageType::Video(media) => (&media.source, media.filename()),
        _ => return None,
    })
}

fn local_path(args: &str) -> Result<PathBuf> {
    let path = args.trim();
    let path = path
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| path.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(path);
    ensure!(!path.is_empty(), "Specify a nonempty file path.");
    Ok(if let Some(relative) = path.strip_prefix("~/") {
        let mut home = dirs::home_dir()
            .context("No home directory found.")?
            .into_os_string();
        home.push(std::path::MAIN_SEPARATOR_STR);
        home.push(relative);
        PathBuf::from(home)
    } else {
        PathBuf::from(path)
    })
}

pub(crate) fn safe_filename(name: &str) -> &str {
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default().trim();
    if name.is_empty()
        || name.len() > 240
        || name.starts_with('.')
        || name.chars().any(|c| {
            c == ':'
                || c.is_control()
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        "attachment"
    } else {
        name
    }
}

fn save_new_file(path: &Path, bytes: &[u8], cancelled: impl Fn() -> bool) -> Result<PathBuf> {
    (|| -> Result<PathBuf> {
        let parent = path.parent().context("Specify a file to save to.")?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        temp.write_all(bytes)?;
        ensure!(!cancelled(), "Download cancelled.");
        temp.persist_noclobber(path)?;
        Ok(path.to_owned())
    })()
    .with_context(|| format!("Could not save attachment to {}.", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn chat_formats_matrix_message_and_notice() {
        let plain = message("plain", "**not markup**").unwrap();
        assert_eq!(
            serde_json::to_value(plain).unwrap(),
            json!({
                "msgtype": "m.text", "body": "**not markup**"
            })
        );
        let md = message("md", "**bold**").unwrap();
        assert_eq!(
            serde_json::to_value(md).unwrap(),
            json!({
                "msgtype": "m.text", "body": "**bold**", "format": "org.matrix.custom.html",
                "formatted_body": "<strong>bold</strong>"
            })
        );
        let notice = serde_json::to_value(message("rainbownotice", "<&\n👩‍💻").unwrap()).unwrap();
        let html = notice["formatted_body"].as_str().unwrap();
        assert_eq!(notice["msgtype"], "m.notice");
        assert_eq!(notice["body"], "<&\n👩‍💻");
        assert!(html.contains("&lt;</span>"));
        assert!(html.contains("&amp;</span><br>"));
        assert!(html.contains("👩‍💻</span>"));
    }

    #[test]
    fn chat_strips_executable_html_but_keeps_spoiler_markdown() {
        let html = serde_json::to_value(message("html", r#"<strong onclick="x()">hi</strong><a href="javascript:alert(1)">bad</a><script>x()</script>"#).unwrap()).unwrap();
        let formatted = html["formatted_body"].as_str().unwrap();
        assert!(formatted.contains("<strong>hi</strong>"));
        assert!(!formatted.contains("onclick"));
        assert!(!formatted.contains("javascript:"));
        assert!(!formatted.contains("<script"));
        let spoiler = serde_json::to_value(message("spoiler", "**hush** & go").unwrap()).unwrap();
        assert_eq!(
            spoiler["formatted_body"],
            "<span data-mx-spoiler=\"\"><strong>hush</strong> &amp; go</span>"
        );
    }

    #[test]
    fn chat_emits_interoperable_effects() {
        let text = serde_json::to_value(message("spaceinvaders", "incoming!").unwrap()).unwrap();
        assert_eq!(
            text,
            json!({"msgtype": "io.element.effects.space_invaders", "body": "incoming!"})
        );
        let default = serde_json::to_value(message("fireworks", "").unwrap()).unwrap();
        assert_eq!(default["msgtype"], "m.emote");
        assert!(default["body"].as_str().unwrap().ends_with("🎆"));
        let confetti =
            serde_json::to_value(message("rainbowconfetti", "cheers!").unwrap()).unwrap();
        assert_eq!(confetti["msgtype"], "nic.custom.confetti");
        assert_eq!(confetti["format"], "org.matrix.custom.html");
        assert!(
            confetti["formatted_body"]
                .as_str()
                .unwrap()
                .contains("data-mx-color")
        );
    }

    #[test]
    fn chat_raw_events_distinguish_state_keys_and_require_json_objects() {
        let event = raw_args(
            "setstate",
            "!other:example.org com.example.state - {\n\"on\":true}",
        )
        .unwrap();
        assert_eq!(
            event.room.as_deref().unwrap().as_str(),
            "!other:example.org"
        );
        assert_eq!(event.ty, "com.example.state");
        assert_eq!(event.state_key, Some(""));
        assert_eq!(event.content.get(), "{\n\"on\":true}");
        assert!(raw_args("msend", "com.example.event []").is_err());
        assert!(raw_args("msetstate", "com.example.state {}").is_err());
    }

    #[test]
    fn chat_raw_reactions_require_only_a_valid_annotation() {
        assert!(
            raw_args(
                "msend",
                r#"m.reaction {"m.relates_to":{"rel_type":"m.annotation","event_id":"$event","key":"👍"}}"#,
            )
            .is_ok()
        );
        for content in [
            r#"{"m.relates_to":{"rel_type":"m.reference","event_id":"$event","key":"👍"}}"#,
            r#"{"m.relates_to":{"rel_type":"m.annotation","event_id":"not-an-event","key":"👍"}}"#,
            r#"{"m.relates_to":{"rel_type":"m.annotation","event_id":"$event","key":""}}"#,
            r#"{"m.relates_to":{"rel_type":"m.annotation","event_id":"$event","key":"👍"},"extra":true}"#,
            r#"{"m.relates_to":{"rel_type":"m.annotation","event_id":"$event","key":"👍","extra":true}}"#,
            r#"{"m.relates_to":{"rel_type":"m.annotation","event_id":"$event","key":"👍","key":"👎"}}"#,
        ] {
            assert!(raw_args("msend", &format!("m.reaction {content}")).is_err());
        }
    }

    #[test]
    fn chat_media_never_overwrites_or_uses_remote_path_components() {
        assert_eq!(safe_filename("../../parent/secret.png"), "secret.png");
        assert_eq!(safe_filename(r"..\parent\secret.png"), "secret.png");
        assert_eq!(safe_filename("C:photo.png"), "attachment");
        assert_eq!(safe_filename(".."), "attachment");
        assert_eq!(safe_filename("escape\n.png"), "attachment");
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("existing.png");
        std::fs::write(&target, b"keep").unwrap();
        assert!(save_new_file(&target, b"replace", || false).is_err());
        assert_eq!(std::fs::read(target).unwrap(), b"keep");
    }

    #[test]
    fn chat_open_uses_unique_private_temporary_directories_and_preserves_names() {
        use std::os::unix::fs::PermissionsExt;
        let name = "My #1; $(date).rs";
        let first = Downloaded::temporary(name, b"one").unwrap();
        let second = Downloaded::temporary(name, b"two").unwrap();
        let path = first.path.clone();
        assert_eq!(path.file_name().unwrap(), name);
        assert_ne!(path, second.path);
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o177, 0);
        assert_eq!(
            path.parent()
                .unwrap()
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
        drop(first);
        assert!(!path.parent().unwrap().exists());
        assert_eq!(std::fs::read(&second.path).unwrap(), b"two");
    }

    #[tokio::test]
    async fn chat_failed_pane_launch_removes_the_temporary_copy() {
        let file = Downloaded::temporary("notes.txt", b"private").unwrap();
        let path = file.path.clone();
        let missing = path.with_file_name("missing-tern");
        assert!(file.open_in_tern(&missing).await.is_err());
        assert!(!path.exists());
    }

    #[test]
    fn chat_open_hands_off_to_tern_without_an_extra_link_or_losing_the_draft() {
        use crate::{Command, slash_ui::Dialog, tests::chat_fixture};
        let (mut app, mut commands, origin) = chat_fixture();
        app.chat
            .as_mut()
            .unwrap()
            .drafts
            .entry(origin.room.clone())
            .or_default()
            .editor
            .text = "draft".into();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.slash_dialog = Some(Dialog::Downloading {
            origin: origin.clone(),
            rx,
        });
        let file = Downloaded::temporary("example.json", b"{}").unwrap();
        let path = file.path.clone();
        assert!(tx.send(Ok(file)).is_ok());
        assert!(app.update_attachment());
        assert!(app.slash_dialog.is_none());
        let Command::ShowAttachment(selection, file) = commands.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(selection, origin);
        assert_eq!(file.path, path);
        assert_eq!(
            app.chat.as_ref().unwrap().drafts[&origin.room].editor.text,
            "draft"
        );
    }

    #[test]
    fn chat_cancelled_download_leaves_no_partial_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(save_new_file(&dir.path().join("notes.txt"), b"secret", || true).is_err());
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
    }

    #[test]
    fn chat_attachment_targets_original_media_not_a_caption_or_thumbnail() {
        for kind in ["m.file", "m.audio", "m.video", "m.image"] {
            let content: RoomMessageEventContent = serde_json::from_value(json!({
                "msgtype": kind, "body": "caption", "filename": "original.pdf",
                "url": "mxc://example.org/full",
                "info": { "thumbnail_url": "mxc://example.org/small" }
            }))
            .unwrap();
            let (source, name) = media_source(&content.msgtype).unwrap();
            assert_eq!(name, "original.pdf");
            assert_eq!(preview::uri(source).as_str(), "mxc://example.org/full");
        }
        assert!(media_source(&RoomMessageEventContent::text_plain("not a file").msgtype).is_none());
    }
}
