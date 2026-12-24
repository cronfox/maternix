use std::fmt::Write as _;

use anyhow::{Context as _, Result, ensure};
use matrix_sdk::{
    Client, Room, RoomState,
    ruma::{DeviceId, EventId, OwnedDeviceId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId},
};
use matrix_sdk_ui::timeline::{RoomExt, Timeline};
use zeroize::Zeroizing;

use crate::{slash_messages, slash_rooms, slash_security};

#[derive(Clone, Copy)]
pub(crate) struct Spec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub usage: &'static str,
    pub confirm: bool,
}

impl Spec {
    pub fn needs_confirmation(&self, args: &str) -> bool {
        match self.name {
            "alias" => args.split_whitespace().next() == Some("remove"),
            "powerlevel" => args.split_whitespace().nth(1).is_some(),
            "cross-signing" => args.trim() != "status" && !args.trim().is_empty(),
            "ssss" => !matches!(args.split_whitespace().next(), None | Some("status")),
            _ => self.confirm,
        }
    }
}

pub(crate) struct Context<'a> {
    pub client: &'a Client,
    pub profile: &'a crate::store::Profile,
    pub room: Option<&'a RoomId>,
    pub timeline: Option<&'a Timeline>,
    pub event: Option<&'a EventId>,
    pub reply: Option<&'a EventId>,
    pub password: Option<&'a str>,
}

impl Context<'_> {
    pub fn room_id(&self) -> Result<&RoomId> {
        self.room.context("Select a room first")
    }
    pub fn joined_room(&self) -> Result<Room> {
        self.client
            .get_room(self.room_id()?)
            .filter(|room| room.state() == RoomState::Joined)
            .context("The command requires a joined room")
    }

    pub fn target(&self) -> Result<&EventId> {
        self.event
            .context("Select a message first (Tab, then Up or Down)")
    }

    pub fn chat(&self) -> Result<&Timeline> {
        self.timeline.context("The room timeline is no longer open")
    }
}

pub(crate) enum Effect {
    Done(String),
    Show {
        title: String,
        text: String,
    },
    Open {
        room: OwnedRoomId,
        event: Option<OwnedEventId>,
    },
    Sent,
    Reply(OwnedEventId),
    Edit(OwnedEventId, String),
    ReloadTimeline {
        fetched: bool,
    },
    Quit,
    Logout,
    Copy(String),
    File(slash_messages::Downloaded),
    VerifyDevice {
        user: OwnedUserId,
        device: OwnedDeviceId,
    },
    Settings,
    Toggle(Preference),
}

pub(crate) enum Preference {
    Images,
    Markdown,
    Rooms,
}

#[derive(Clone, Copy)]
enum Domain {
    Local,
    Message,
    Room,
    Security,
}

const LOCAL: &[Spec] = &[
    Spec {
        name: "setting",
        aliases: &["settings"],
        usage: "/setting",
        confirm: false,
    },
    Spec {
        name: "help",
        aliases: &[],
        usage: "/help [command]",
        confirm: false,
    },
    Spec {
        name: "quit",
        aliases: &[],
        usage: "/quit",
        confirm: false,
    },
    Spec {
        name: "logout",
        aliases: &[],
        usage: "/logout",
        confirm: true,
    },
    Spec {
        name: "clearcache",
        aliases: &[],
        usage: "/clearcache",
        confirm: true,
    },
    Spec {
        name: "clear-timeline",
        aliases: &[],
        usage: "/clear-timeline",
        confirm: false,
    },
    Spec {
        name: "devtools",
        aliases: &[],
        usage: "/devtools",
        confirm: false,
    },
    Spec {
        name: "rageshake",
        aliases: &["bugreport"],
        usage: "/rageshake",
        confirm: false,
    },
    Spec {
        name: "addwidget",
        aliases: &[],
        usage: "/addwidget <https-url>",
        confirm: true,
    },
    Spec {
        name: "toggle",
        aliases: &[],
        usage: "/toggle <images | markdown | rooms>",
        confirm: false,
    },
];

const UNAVAILABLE: &[(&str, &str)] = &[
    ("holdcall", "Maternix does not implement Matrix calls."),
    ("unholdcall", "Maternix does not implement Matrix calls."),
    ("hprof", "Maternix does not emit gomuks Go heap profiles."),
    ("cprof", "Maternix does not emit gomuks Go CPU profiles."),
    ("trace", "Maternix does not emit gomuks Go runtime traces."),
];

fn unavailable(name: &str) -> Option<&'static str> {
    UNAVAILABLE
        .iter()
        .find_map(|(command, reason)| command.eq_ignore_ascii_case(name).then_some(*reason))
}

fn specs() -> impl Iterator<Item = (Domain, &'static Spec)> {
    [
        (Domain::Local, LOCAL),
        (Domain::Message, slash_messages::SPECS),
        (Domain::Room, slash_rooms::SPECS),
        (Domain::Security, slash_security::SPECS),
    ]
    .into_iter()
    .flat_map(|(domain, specs)| specs.iter().map(move |spec| (domain, spec)))
}

fn lookup(name: &str) -> Option<(Domain, &'static Spec)> {
    specs().find(|(_, spec)| {
        spec.name.eq_ignore_ascii_case(name)
            || spec.aliases.iter().any(|a| a.eq_ignore_ascii_case(name))
    })
}

#[derive(Clone, Copy)]
pub(crate) struct CatalogueEntry {
    pub name: &'static str,
    pub spec: Option<&'static Spec>,
    pub unavailable: Option<&'static str>,
}

pub(crate) fn command_spec(name: &str) -> Option<&'static Spec> {
    lookup(name).map(|(_, spec)| spec)
}

pub(crate) fn complete(prefix: &str) -> impl Iterator<Item = CatalogueEntry> + '_ {
    static CATALOGUE: std::sync::LazyLock<Vec<CatalogueEntry>> = std::sync::LazyLock::new(|| {
        let mut entries: Vec<_> = specs()
            .flat_map(|(_, spec)| {
                std::iter::once(spec.name)
                    .chain(spec.aliases.iter().copied())
                    .map(move |name| CatalogueEntry {
                        name,
                        spec: Some(spec),
                        unavailable: None,
                    })
            })
            .chain(UNAVAILABLE.iter().map(|&(name, reason)| CatalogueEntry {
                name,
                spec: None,
                unavailable: Some(reason),
            }))
            .collect();
        entries.sort_unstable_by_key(|entry| {
            (
                entry.spec.is_none_or(|spec| spec.name != entry.name),
                entry.name,
            )
        });
        entries
    });
    CATALOGUE.iter().copied().filter(move |entry| {
        entry
            .name
            .get(..prefix.len())
            .is_some_and(|part| part.eq_ignore_ascii_case(prefix))
    })
}

pub(crate) fn arguments(spec: &Spec) -> &str {
    if spec.usage.starts_with('/') {
        spec.usage.split_once(' ').map_or("", |(_, args)| args)
    } else {
        spec.usage
    }
}

pub(crate) enum Input<'a> {
    Message(&'a str),
    Command(&'static Spec, &'a str),
    Unknown,
    Unavailable(&'static str),
}

pub(crate) fn parse(text: &str) -> Input<'_> {
    let Some(command) = text.trim_start().strip_prefix('/') else {
        return Input::Message(text);
    };
    if command.starts_with('/') {
        return Input::Message(command);
    }
    let end = command.find(char::is_whitespace).unwrap_or(command.len());
    if end == 0 {
        return if command.is_empty() {
            Input::Unknown
        } else {
            Input::Message(text)
        };
    }
    if let Some(reason) = unavailable(&command[..end]) {
        return Input::Unavailable(reason);
    }
    lookup(&command[..end]).map_or(Input::Unknown, |(_, spec)| {
        Input::Command(spec, command[end..].trim_start())
    })
}

pub(crate) struct Invocation {
    pub name: &'static str,
    pub args: String,
    pub target: Option<OwnedEventId>,
    pub reply: Option<OwnedEventId>,
    pub password: Option<Zeroizing<String>>,
}

pub(crate) fn password_prompt(name: &str, args: &str) -> Result<Option<&'static str>> {
    slash_security::password_prompt(name, args)
}

fn help(query: &str) -> Result<Effect> {
    if !query.trim().is_empty() {
        let name = query.trim().trim_start_matches('/');
        if let Some(reason) = unavailable(name) {
            return Ok(Effect::Show {
                title: format!("/{name} — unavailable"),
                text: reason.into(),
            });
        }
        let (_, spec) =
            lookup(name).context("Unknown command; use /help for the available commands")?;
        let mut text = usage(spec);
        if !spec.aliases.is_empty() {
            write!(text, "\nAliases: /{}", spec.aliases.join(", /")).unwrap();
        }
        return Ok(Effect::Show {
            title: "Command help".into(),
            text,
        });
    }
    let mut entries: Vec<_> = specs().map(|(_, spec)| spec).collect();
    entries.sort_unstable_by_key(|spec| spec.name);
    let mut text =
        String::from("Use // to send a literal slash. Unknown commands are not sent.\n\n");
    for spec in entries {
        text.push_str(&usage(spec));
        if !spec.aliases.is_empty() {
            write!(text, "  (/{})", spec.aliases.join(", /")).unwrap();
        }
        text.push('\n');
    }
    text.push_str("\nUnavailable:\n");
    for (name, reason) in UNAVAILABLE {
        writeln!(text, "/{name}: {reason}").unwrap();
    }
    Ok(Effect::Show {
        title: "Matrix commands".into(),
        text,
    })
}

pub(crate) fn usage(spec: &Spec) -> String {
    if spec.usage.starts_with('/') {
        spec.usage.to_owned()
    } else {
        format!("/{} {}", spec.name, spec.usage)
    }
}

pub(crate) async fn execute(cx: &Context<'_>, invocation: &Invocation) -> Result<Effect> {
    let name = invocation.name;
    let args = invocation.args.as_str();
    let (domain, _) = lookup(name).context("Unknown command; use /help")?;
    match domain {
        Domain::Message => slash_messages::run(cx, name, args).await,
        Domain::Room => slash_rooms::run(cx, name, args).await,
        Domain::Security => slash_security::run(cx, name, args).await,
        Domain::Local => local(cx, name, args).await,
    }
}

async fn local(cx: &Context<'_>, name: &str, args: &str) -> Result<Effect> {
    match name {
        "help" => help(args),
        "addwidget" => add_widget(cx, args.trim()).await,
        "toggle" => Ok(Effect::Toggle(match args.trim() {
            "images" => Preference::Images,
            "markdown" => Preference::Markdown,
            "rooms" => Preference::Rooms,
            _ => anyhow::bail!("Usage: /toggle <images | markdown | rooms>"),
        })),
        name => {
            ensure!(args.trim().is_empty(), "Usage: /{name}");
            Ok(match name {
                "setting" => Effect::Settings,
                "quit" => Effect::Quit,
                "logout" => Effect::Logout,
                "clearcache" => {
                    cx.client
                        .event_cache()
                        .context("Event cache is not enabled")?
                        .clear_all_rooms()
                        .await?;
                    Effect::Quit
                }
                "clear-timeline" => {
                    let room = cx.joined_room()?;
                    cx.client
                        .event_cache()
                        .context("Event cache is not enabled")?
                        .forget_room(room.room_id())
                        .await?;
                    let fetched = tokio::time::timeout(std::time::Duration::from_secs(20), async {
                        let timeline = room.timeline_builder().build().await?;
                        timeline.paginate_backwards(30).await?;
                        anyhow::Ok(())
                    })
                    .await
                    .is_ok_and(|result| result.is_ok());
                    Effect::ReloadTimeline { fetched }
                }
                "devtools" => {
                    let room = cx.joined_room()?;
                    Effect::Show {
                        title: "Room and session diagnostics".into(),
                        text: format!(
                            "Room: {}\nLocal device: {}\nEncrypted: {}\n\nUse /help send and /help setstate for event commands.",
                            room.room_id(),
                            cx.client
                                .device_id()
                                .map(DeviceId::as_str)
                                .unwrap_or("unknown"),
                            room.encryption_state().is_encrypted()
                        ),
                    }
                }
                "rageshake" => Effect::Show {
                    title: "Local bug report".into(),
                    text: format!(
                        "Maternix {}\nMatrix SDK 0.20\nOS: {} ({})\n\nCopy this diagnostic and add steps to reproduce the problem. No logs or room data have been sent.",
                        env!("CARGO_PKG_VERSION"),
                        std::env::consts::OS,
                        std::env::consts::ARCH
                    ),
                },
                _ => unreachable!("local registry and dispatcher disagree"),
            })
        }
    }
}

async fn add_widget(cx: &Context<'_>, input: &str) -> Result<Effect> {
    let url = url::Url::parse(input).context("Usage: /addwidget <https-url>")?;
    ensure!(
        url.scheme() == "https"
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none(),
        "The widget needs an HTTPS URL without embedded credentials"
    );
    let room = cx.joined_room()?;
    let user = cx.client.user_id().context("No authenticated user")?;
    let id = matrix_sdk::ruma::TransactionId::new();
    let label = url.host_str().unwrap();
    room.send_state_event_raw("im.vector.modular.widgets", id.as_str(), serde_json::json!({
        "id": id.as_str(), "creatorUserId": user.as_str(), "type": "customwidget", "name": label, "url": url.as_str(), "data": {}
    })).await?;
    Ok(Effect::Done(format!("Added room widget: {label}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn chat_command_registry_has_no_ambiguous_spellings() {
        let mut seen = HashSet::new();
        for (_, spec) in specs() {
            for name in std::iter::once(spec.name).chain(spec.aliases.iter().copied()) {
                assert!(
                    seen.insert(name.to_ascii_lowercase()),
                    "duplicate slash command: {name}"
                );
            }
        }
    }
}
