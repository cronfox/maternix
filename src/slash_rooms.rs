use std::{fmt::Write as _, fs::OpenOptions, io::Read, os::unix::fs::OpenOptionsExt};

use anyhow::{Context as _, Result, bail, ensure};
use matrix_sdk::{
    Client, HttpError, Room, RoomMemberships, RoomState,
    deserialized_responses::RawSyncOrStrippedState,
    ruma::{
        EventId, Int, MatrixToUri, MatrixUri, MilliSecondsSinceUnixEpoch, MxcUri, OwnedEventId,
        OwnedRoomAliasId, OwnedRoomId, OwnedRoomOrAliasId, OwnedServerName, OwnedUserId,
        RoomAliasId, RoomId, RoomOrAliasId, ServerName, UserId,
        api::client::{
            membership::{get_member_events, invite_user, leave_room},
            room::{create_room::v3 as create, get_event_by_timestamp, upgrade_room},
            state::get_state_event_for_key,
        },
        api::error::ErrorKind,
        events::{
            InitialStateEvent, StateEventType,
            direct::{DirectEventContent, DirectUserIdentifier},
            room::{
                encryption::RoomEncryptionEventContent,
                member::MembershipState,
                message::RoomMessageEventContent,
                power_levels::{
                    RoomPowerLevels, RoomPowerLevelsEventContent, RoomPowerLevelsSource,
                },
                topic::RoomTopicEventContent,
            },
            tag::{TagInfo, TagName},
        },
        matrix_uri::MatrixId,
        profile::ProfileFieldValue,
    },
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;
use unicode_segmentation::UnicodeSegmentation;

use crate::slash::{Context, Effect, Spec};

// Serialize read/modify/write commands of each kind within this client process. Matrix state PUTs
// have no compare-and-swap, so another client or a different write path can still race the GET.
static POWER_LEVEL_WRITES: Mutex<()> = Mutex::const_new(());
static MEMBER_PROFILE_WRITES: Mutex<()> = Mutex::const_new(());

pub(crate) const SPECS: &[Spec] = &[
    Spec {
        name: "join",
        aliases: &["j"],
        usage: "<room address> [via server …]",
        confirm: false,
    },
    Spec {
        name: "goto",
        aliases: &["view"],
        usage: "<room address | event ID | Matrix link>",
        confirm: false,
    },
    Spec {
        name: "part",
        aliases: &["leave"],
        usage: "[room ID or alias]",
        confirm: true,
    },
    Spec {
        name: "invite",
        aliases: &[],
        usage: "<user ID> [reason]",
        confirm: false,
    },
    Spec {
        name: "remove",
        aliases: &["kick"],
        usage: "<user ID> [reason]",
        confirm: true,
    },
    Spec {
        name: "ban",
        aliases: &[],
        usage: "<user ID> [reason]",
        confirm: true,
    },
    Spec {
        name: "unban",
        aliases: &[],
        usage: "<user ID>",
        confirm: false,
    },
    Spec {
        name: "op",
        aliases: &[],
        usage: "<user ID> [power level]",
        confirm: true,
    },
    Spec {
        name: "deop",
        aliases: &[],
        usage: "<user ID>",
        confirm: true,
    },
    Spec {
        name: "powerlevel",
        aliases: &[],
        usage: "[user ID | event type | setting] [level]",
        confirm: true,
    },
    Spec {
        name: "roomname",
        aliases: &[],
        usage: "<name>",
        confirm: false,
    },
    Spec {
        name: "topic",
        aliases: &[],
        usage: "[topic]",
        confirm: false,
    },
    Spec {
        name: "nick",
        aliases: &[],
        usage: "<display name>",
        confirm: false,
    },
    Spec {
        name: "myroomnick",
        aliases: &["roomnick"],
        usage: "[display name; empty restores account name]",
        confirm: false,
    },
    Spec {
        name: "myavatar",
        aliases: &[],
        usage: "[mxc://… | --file <path> | --clear]",
        confirm: true,
    },
    Spec {
        name: "myroomavatar",
        aliases: &[],
        usage: "[mxc://… | --file <path> | --clear]",
        confirm: true,
    },
    Spec {
        name: "roomavatar",
        aliases: &[],
        usage: "[mxc://… | --file <path> | --clear]",
        confirm: true,
    },
    Spec {
        name: "ignore",
        aliases: &[],
        usage: "<user ID>",
        confirm: true,
    },
    Spec {
        name: "unignore",
        aliases: &[],
        usage: "<user ID>",
        confirm: false,
    },
    Spec {
        name: "whois",
        aliases: &[],
        usage: "<user ID>",
        confirm: false,
    },
    Spec {
        name: "status",
        aliases: &[],
        usage: "<emoji> <text>",
        confirm: false,
    },
    Spec {
        name: "query",
        aliases: &[],
        usage: "<user ID>",
        confirm: false,
    },
    Spec {
        name: "pm",
        aliases: &[],
        usage: "<user ID> [user ID …]",
        confirm: false,
    },
    Spec {
        name: "msg",
        aliases: &[],
        usage: "<user ID> [message]",
        confirm: false,
    },
    Spec {
        name: "converttodm",
        aliases: &[],
        usage: "",
        confirm: false,
    },
    Spec {
        name: "converttoroom",
        aliases: &[],
        usage: "",
        confirm: false,
    },
    Spec {
        name: "create",
        aliases: &[],
        usage: "[room name]",
        confirm: false,
    },
    Spec {
        name: "accept",
        aliases: &[],
        usage: "[invited room ID]",
        confirm: false,
    },
    Spec {
        name: "reject",
        aliases: &[],
        usage: "[invited room ID]",
        confirm: true,
    },
    Spec {
        name: "invites",
        aliases: &[],
        usage: "",
        confirm: false,
    },
    Spec {
        name: "alias",
        aliases: &[],
        usage: "<add | remove | resolve> <alias>",
        confirm: true,
    },
    Spec {
        name: "tags",
        aliases: &[],
        usage: "",
        confirm: false,
    },
    Spec {
        name: "tag",
        aliases: &[],
        usage: "<tag> [priority 0–1]",
        confirm: false,
    },
    Spec {
        name: "untag",
        aliases: &[],
        usage: "<tag>",
        confirm: true,
    },
    Spec {
        name: "id",
        aliases: &[],
        usage: "",
        confirm: false,
    },
    Spec {
        name: "upgraderoom",
        aliases: &[],
        usage: "<version> [additional creator user ID …]",
        confirm: true,
    },
    Spec {
        name: "jumptodate",
        aliases: &[],
        usage: "<YYYY-MM-DD>",
        confirm: false,
    },
];

pub(crate) async fn run(cx: &Context<'_>, name: &str, args: &str) -> Result<Effect> {
    if matches!(name, "myavatar" | "myroomavatar" | "roomavatar") {
        return avatar(cx, name, args.trim_start()).await;
    }
    let args = args.trim();
    match name {
        "join" | "goto" => navigate(cx, name, args).await,
        "part" | "accept" | "reject" => membership(cx, name, args).await,
        "invite" | "remove" | "ban" | "unban" => moderate(cx, name, args).await,
        "op" | "deop" | "powerlevel" => power_levels(cx, name, args).await,
        "roomname" => {
            ensure!(!args.is_empty(), "Enter a room name");
            cx.joined_room()?.set_name(args.into()).await?;
            done("Room name updated")
        }
        "topic" => {
            let room = cx.joined_room()?;
            if args.is_empty() {
                show(
                    "Room topic",
                    room.topic().unwrap_or_else(|| "No topic set".into()),
                )
            } else {
                room.send_state_event(RoomTopicEventContent::new(args.into()))
                    .await?;
                done("Room topic updated")
            }
        }
        "nick" => {
            ensure!(!args.is_empty(), "Enter a display name");
            cx.client.account().set_display_name(Some(args)).await?;
            done("Display name updated")
        }
        "myroomnick" => {
            let room = cx.joined_room()?;
            let global = if args.is_empty() {
                cx.client.account().get_display_name().await?
            } else {
                None
            };
            let value = if args.is_empty() {
                global.as_deref()
            } else {
                Some(args)
            };
            set_membership_field(&room, "displayname", value).await?;
            done(if args.is_empty() {
                "Room display name restored to the account name"
            } else {
                "Room display name updated"
            })
        }
        "whois" => whois(cx, user_id(args)?).await,
        "status" => set_status(cx, args).await,
        "ignore" | "unignore" => {
            let target = user_id(args)?;
            if name == "ignore" {
                ensure!(
                    cx.client.user_id() != Some(&*target),
                    "You cannot ignore yourself"
                );
                cx.client.account().ignore_user(&target).await?;
                done(format!("Ignoring {target}"))
            } else {
                cx.client.account().unignore_user(&target).await?;
                done(format!("No longer ignoring {target}"))
            }
        }
        "query" | "pm" | "msg" => direct_chat(cx, name, args).await,
        "converttodm" | "converttoroom" => {
            no_args(args)?;
            let direct = name == "converttodm";
            convert_direct(cx, direct).await?;
            done(if direct {
                "Room marked as a direct chat"
            } else {
                "Room no longer marked as a direct chat"
            })
        }
        "create" => {
            let mut request = create::Request::new();
            request.preset = Some(create::RoomPreset::PrivateChat);
            request.name = (!args.is_empty()).then(|| args.into());
            let room = cx.client.create_room(request).await?;
            open(room.room_id().to_owned(), None)
        }
        "invites" => {
            no_args(args)?;
            invitations(cx.client).await
        }
        "alias" => alias(cx, args).await,
        "tag" | "untag" | "tags" => tags(cx, name, args).await,
        "id" => {
            no_args(args)?;
            show("Room ID", cx.room_id()?.as_str())
        }
        "upgraderoom" => upgrade(cx, args).await,
        "jumptodate" => jump_to_date(cx, args).await,
        _ => unreachable!("room command is selected from SPECS"),
    }
}

fn done(text: impl Into<String>) -> Result<Effect> {
    Ok(Effect::Done(text.into()))
}

fn show(title: impl Into<String>, text: impl Into<String>) -> Result<Effect> {
    Ok(Effect::Show {
        title: title.into(),
        text: text.into(),
    })
}

fn open(room: OwnedRoomId, event: Option<OwnedEventId>) -> Result<Effect> {
    Ok(Effect::Open { room, event })
}

fn split(args: &str) -> (&str, &str) {
    args.split_once(char::is_whitespace)
        .map_or((args, ""), |(first, rest)| (first, rest.trim_start()))
}

fn no_args(args: &str) -> Result<()> {
    ensure!(args.is_empty(), "Unexpected argument: {args}");
    Ok(())
}

fn optional(args: &str) -> Option<&str> {
    (!args.is_empty()).then_some(args)
}

fn user_id(input: &str) -> Result<OwnedUserId> {
    ensure!(
        !input.contains(char::is_whitespace),
        "Expected one Matrix user ID"
    );
    UserId::parse(input).context("Expected a Matrix user ID like @user:example.org")
}

fn own_user(client: &Client) -> Result<&UserId> {
    client.user_id().context("No authenticated user")
}

struct RoomAddress {
    room: OwnedRoomOrAliasId,
    event: Option<OwnedEventId>,
    via: Vec<OwnedServerName>,
}

fn room_address(args: &str, server: &ServerName) -> Result<RoomAddress> {
    let (address, servers) = split(args);
    let (room, event, mut via) = if address.starts_with("matrix:")
        || address.starts_with("https://")
        || address.starts_with("http://")
    {
        let (id, via) = if address.starts_with("matrix:") {
            let link = MatrixUri::parse(address).context("Invalid Matrix URI")?;
            (link.id().clone(), link.via().to_vec())
        } else {
            let link = MatrixToUri::parse(address).context("Invalid matrix.to permalink")?;
            (link.id().clone(), link.via().to_vec())
        };
        let (room, event) = match id {
            MatrixId::Room(room) => (room.into(), None),
            MatrixId::RoomAlias(alias) => (alias.into(), None),
            MatrixId::Event(room, event) => (room, Some(event)),
            _ => bail!("The link must identify a room or event"),
        };
        (room, event, via)
    } else {
        let room = if address.starts_with('#') {
            local_alias(address, server)?.into()
        } else {
            RoomOrAliasId::parse(address).context("Enter a room ID, room alias or Matrix link")?
        };
        (room, None, Vec::new())
    };
    for server in servers.split_whitespace() {
        let server = ServerName::parse(server).context("Invalid via server")?;
        if !via.contains(&server) {
            via.push(server);
        }
    }
    Ok(RoomAddress { room, event, via })
}

fn local_alias(input: &str, server: &ServerName) -> Result<OwnedRoomAliasId> {
    let input = input.strip_prefix('#').unwrap_or(input);
    ensure!(
        !input.is_empty() && !input.starts_with(':') && !input.contains(char::is_whitespace),
        "Enter a room alias"
    );
    let alias = if input.contains(':') {
        format!("#{input}")
    } else {
        format!("#{input}:{server}")
    };
    RoomAliasId::parse(alias).context("Invalid room alias")
}

async fn resolve_room(client: &Client, address: &RoomOrAliasId) -> Result<OwnedRoomId> {
    match <&RoomId>::try_from(address) {
        Ok(room) => Ok(room.to_owned()),
        Err(alias) => {
            if let Some(room) = client.joined_rooms().into_iter().find(|room| {
                room.canonical_alias().as_deref() == Some(alias)
                    || room.alt_aliases().iter().any(|known| &**known == alias)
            }) {
                Ok(room.room_id().to_owned())
            } else {
                Ok(client.resolve_room_alias(alias).await?.room_id)
            }
        }
    }
}

async fn navigate(cx: &Context<'_>, name: &str, args: &str) -> Result<Effect> {
    if name == "goto" && args.starts_with('$') {
        ensure!(!args.contains(char::is_whitespace), "Expected one event ID");
        return open(
            cx.room_id()?.to_owned(),
            Some(EventId::parse(args).context("Invalid event ID")?),
        );
    }
    let address = room_address(args, own_user(cx.client)?.server_name())?;
    let room = if name == "join" {
        cx.client
            .join_room_by_id_or_alias(&address.room, &address.via)
            .await?
            .room_id()
            .to_owned()
    } else {
        resolve_room(cx.client, &address.room).await?
    };
    open(room, address.event)
}

async fn membership(cx: &Context<'_>, name: &str, args: &str) -> Result<Effect> {
    let room_id = if args.is_empty() {
        if name == "part" || cx.room.is_some() {
            cx.room_id()?.to_owned()
        } else {
            let mut invites = cx.client.invited_rooms().into_iter();
            let room = invites
                .next()
                .context("There are no pending room invites")?;
            ensure!(
                invites.next().is_none(),
                "More than one room is inviting you; enter the invited room ID"
            );
            room.room_id().to_owned()
        }
    } else if name == "part" {
        let address = room_address(args, own_user(cx.client)?.server_name())?;
        ensure!(
            address.event.is_none() && address.via.is_empty(),
            "Expected a room rather than an event or via servers"
        );
        resolve_room(cx.client, &address.room).await?
    } else {
        ensure!(
            !args.contains(char::is_whitespace),
            "Expected one invited room ID"
        );
        RoomId::parse(args).context("Expected an invited room ID")?
    };
    let room = cx
        .client
        .get_room(&room_id)
        .context("Room is not known in this session")?;
    if name == "part" {
        ensure!(room.state() == RoomState::Joined, "That room is not joined");
    } else {
        ensure!(
            room.state() == RoomState::Invited,
            "There is no pending invite for {room_id}"
        );
    }

    if name == "accept" {
        room.join().await?;
        return open(room_id, None);
    }
    // Room::leave also leaves predecessor rooms and ignores M_FORBIDDEN.
    // This command leaves only the named room, with sync updating its local membership.
    cx.client
        .send(leave_room::v3::Request::new(room_id.clone()))
        .await?;
    done(if name == "reject" {
        format!("Declined invite to {room_id}")
    } else {
        format!("Left {room_id}")
    })
}

async fn moderate(cx: &Context<'_>, name: &str, args: &str) -> Result<Effect> {
    let (target, reason) = split(args);
    let target = user_id(target)?;
    let room = cx.joined_room()?;
    match name {
        "invite" => {
            if let Some(reason) = optional(reason) {
                use invite_user::v3::{InvitationRecipient, InviteUserId};
                let mut invite = InviteUserId::new(target.clone());
                invite.reason = Some(reason.into());
                cx.client
                    .send(invite_user::v3::Request::new(
                        room.room_id().to_owned(),
                        InvitationRecipient::UserId(invite),
                    ))
                    .await?;
            } else {
                room.invite_user_by_id(&target).await?;
            }
            done(format!("Invited {target}"))
        }
        "remove" => {
            room.kick_user(&target, optional(reason)).await?;
            done(format!("Removed {target} from the room"))
        }
        "ban" => {
            room.ban_user(&target, optional(reason)).await?;
            done(format!("Banned {target}"))
        }
        "unban" => {
            no_args(reason)?;
            room.unban_user(&target, None).await?;
            done(format!("Unbanned {target}"))
        }
        _ => unreachable!(),
    }
}

enum PowerSetting<'a> {
    Scalar(&'a str),
    Entry(&'static str, &'a str),
}

fn power_setting(key: &str) -> Result<PowerSetting<'_>> {
    Ok(match key {
        "users_default" | "events_default" | "state_default" | "invite" | "kick" | "ban"
        | "redact" => PowerSetting::Scalar(key),
        "room" | "notifications.room" => PowerSetting::Entry("notifications", "room"),
        _ => {
            if let Some(user) = key
                .strip_prefix("users.")
                .or_else(|| key.starts_with('@').then_some(key))
            {
                user_id(user)?;
                PowerSetting::Entry("users", user)
            } else {
                let event = key.strip_prefix("events.").unwrap_or(key);
                ensure!(!event.is_empty(), "Enter a power level setting");
                PowerSetting::Entry("events", event)
            }
        }
    })
}

impl PowerSetting<'_> {
    fn set(&self, content: &mut Value, level: Int) -> Result<()> {
        let root = content
            .as_object_mut()
            .context("Power levels are not a JSON object")?;
        let (map, key) = match *self {
            Self::Scalar(key) => (root, key),
            Self::Entry(group, key) => {
                let map = root
                    .entry(group)
                    .or_insert_with(|| Value::Object(Map::new()))
                    .as_object_mut()
                    .with_context(|| format!("Power levels field {group} is not a JSON object"))?;
                (map, key)
            }
        };
        map.insert(key.into(), json!(level));
        Ok(())
    }

    fn level(&self, content: &Value) -> String {
        let (value, default) = match *self {
            Self::Scalar(key) => (
                content.get(key),
                match key {
                    "ban" | "kick" | "redact" | "state_default" => 50,
                    _ => 0,
                },
            ),
            Self::Entry("users", key) => (
                content["users"]
                    .get(key)
                    .or_else(|| content.get("users_default")),
                0,
            ),
            Self::Entry("events", key) => {
                if let Some(level) = content["events"].get(key) {
                    return level.to_string();
                }
                return format!(
                    "{} for messages, {} for state",
                    content["events_default"].as_i64().unwrap_or(0),
                    content["state_default"].as_i64().unwrap_or(50),
                );
            }
            Self::Entry("notifications", key) => (content["notifications"].get(key), 50),
            Self::Entry(..) => unreachable!(),
        };
        value.map_or_else(|| default.to_string(), Value::to_string)
    }
}

fn parse_level(value: &str) -> Result<Int> {
    Int::try_from(
        value
            .parse::<i64>()
            .context("Power level must be an integer")?,
    )
    .context("Power level is outside Matrix's integer range")
}

async fn request_state(
    room: &Room,
    event_type: StateEventType,
    state_key: &str,
) -> Result<get_state_event_for_key::v3::Response, HttpError> {
    room.client()
        .send(get_state_event_for_key::v3::Request::new(
            room.room_id().to_owned(),
            event_type,
            state_key.into(),
        ))
        .await
}

fn demote_user(content: &mut Value, user: &UserId) -> Result<bool> {
    let levels =
        RoomPowerLevelsEventContent::deserialize(&*content).context("Invalid room power levels")?;
    let default = levels.users_default;
    let current = levels.users.get(user).copied().unwrap_or(default);
    ensure!(
        default <= current,
        "The room default would raise {user}'s power level"
    );
    if default == current {
        return Ok(false);
    }
    PowerSetting::Entry("users", user.as_str()).set(content, default)?;
    Ok(true)
}

async fn show_power_level(room: &Room, key: &str) -> Result<Effect> {
    let event = room
        .get_state_event_static::<RoomPowerLevelsEventContent>()
        .await?;
    let Some(RawSyncOrStrippedState::Sync(event)) = event else {
        bail!("Current room power levels are unavailable");
    };
    let content: Value = event
        .get_field("content")?
        .context("Power level event has no content")?;
    if key.is_empty() {
        return show("Power levels", serde_json::to_string_pretty(&content)?);
    }
    let setting = power_setting(key)?;
    if let PowerSetting::Entry("users", user) = setting {
        let user = user_id(user)?;
        if has_implicit_creator_power(room, &user) {
            return show("Power level", format!("{key}: infinite (room creator)"));
        }
    }
    show("Power level", format!("{key}: {}", setting.level(&content)))
}

fn has_implicit_creator_power(room: &Room, user: &UserId) -> bool {
    room.version()
        .and_then(|version| version.rules())
        .is_some_and(|rules| rules.authorization.explicitly_privilege_room_creators)
        && room
            .creators()
            .is_some_and(|creators| creators.iter().any(|creator| &**creator == user))
}

async fn power_levels(cx: &Context<'_>, name: &str, args: &str) -> Result<Effect> {
    let room = cx.joined_room()?;
    let (key, value) = split(args);
    if name == "powerlevel" && value.is_empty() {
        return show_power_level(&room, key).await;
    }

    let target = (name != "powerlevel").then(|| user_id(key)).transpose()?;
    let setting = match target.as_deref() {
        Some(user) => PowerSetting::Entry("users", user.as_str()),
        None => power_setting(key)?,
    };
    let level = match name {
        "deop" => {
            no_args(value)?;
            None
        }
        "op" => Some(
            optional(value)
                .map(parse_level)
                .transpose()?
                .unwrap_or(Int::from(50)),
        ),
        _ => Some(parse_level(value)?),
    };
    if let Some(user) = target.as_deref() {
        let member = room
            .get_member(user)
            .await?
            .context("User is not a member of the room")?;
        ensure!(
            matches!(
                member.membership(),
                MembershipState::Join | MembershipState::Invite
            ),
            "User is not a member of the room"
        );
    }

    let _write = POWER_LEVEL_WRITES.lock().await;
    let mut content = request_state(&room, StateEventType::RoomPowerLevels, "")
        .await
        .context("Could not fetch current room power levels")?
        .into_content()
        .deserialize_as_unchecked()?;
    match (level, target.as_deref()) {
        (Some(level), _) => setting.set(&mut content, level)?,
        (None, Some(user)) => {
            ensure!(
                !has_implicit_creator_power(&room, user),
                "A room creator's power level cannot be lowered"
            );
            if !demote_user(&mut content, user)? {
                return done(format!("{user} already has the room default power level"));
            }
        }
        (None, None) => unreachable!("deop requires a user ID"),
    }
    room.send_state_event_raw("m.room.power_levels", "", content)
        .await?;
    done(format!("Power level updated for {key}"))
}

fn update_membership(
    content: &mut Map<String, Value>,
    field: &str,
    value: Option<&str>,
) -> Result<()> {
    ensure!(
        content.get("membership").and_then(Value::as_str) == Some("join"),
        "Current membership is not joined"
    );
    if let Some(value) = value {
        content.insert(field.into(), value.into());
    } else {
        content.remove(field);
    }
    Ok(())
}

async fn current_membership_content(room: &Room) -> Result<Map<String, Value>> {
    let user = room.own_user_id();
    match request_state(room, StateEventType::RoomMember, user.as_str()).await {
        Ok(response) => return Ok(response.into_content().deserialize_as_unchecked()?),
        Err(error)
            if error.as_client_api_error().is_some_and(|error| {
                error.is_endpoint_not_implemented()
                    || error.error_kind() == Some(&ErrorKind::NotFound)
            }) => {}
        Err(error) => return Err(error).context("Could not fetch current room membership"),
    }

    // Some servers cannot return the individual event. Use the current joined-members list,
    // not sync's member cache, and keep the raw event content.
    let mut request = get_member_events::v3::Request::new(room.room_id().to_owned());
    request.membership = Some(MembershipState::Join);
    for event in room.client().send(request).await?.chunk {
        if event.get_field::<OwnedUserId>("state_key")?.as_deref() == Some(user) {
            return event
                .get_field("content")?
                .context("Room membership has no content");
        }
    }
    bail!("Current joined room membership is unavailable")
}

async fn set_membership_field(room: &Room, field: &str, value: Option<&str>) -> Result<()> {
    let _write = MEMBER_PROFILE_WRITES.lock().await;
    let mut content = current_membership_content(room).await?;
    update_membership(&mut content, field, value)?;
    room.send_state_event_raw(
        "m.room.member",
        room.own_user_id().as_str(),
        Value::Object(content),
    )
    .await?;
    Ok(())
}

async fn ensure_room_avatar_permission(room: &Room) -> Result<()> {
    let membership = current_membership_content(room).await?;
    ensure!(
        membership.get("membership").and_then(Value::as_str) == Some("join"),
        "Current membership is not joined"
    );
    // Room version and creators are immutable, unlike the power level event.
    let rules = room
        .version()
        .and_then(|version| version.rules())
        .context("Room version rules are unavailable")?;
    let creators = room.creators().context("Room creators are unavailable")?;
    let source = match request_state(room, StateEventType::RoomPowerLevels, "").await {
        Ok(response) => {
            RoomPowerLevelsSource::Original(response.into_content().deserialize_as_unchecked()?)
        }
        Err(error) if error.client_api_error_kind() == Some(&ErrorKind::NotFound) => {
            RoomPowerLevelsSource::None
        }
        Err(error) => return Err(error).context("Could not fetch current room power levels"),
    };
    let levels = RoomPowerLevels::new(source, &rules.authorization, creators);
    ensure!(
        levels.user_can_send_state(room.own_user_id(), StateEventType::RoomAvatar),
        "You do not have permission to change the room avatar"
    );
    Ok(())
}

async fn avatar(cx: &Context<'_>, name: &str, args: &str) -> Result<Effect> {
    let room = (name != "myavatar").then(|| cx.joined_room()).transpose()?;
    let _power_write;
    let uri = if let Some(path) = args.strip_prefix("--file ") {
        ensure!(!path.is_empty(), "Enter a local image path after --file");
        // The server still authorizes the state PUT; remote changes can race the upload.
        if let Some(room) = room.as_ref().filter(|_| name == "roomavatar") {
            _power_write = POWER_LEVEL_WRITES.lock().await;
            ensure_room_avatar_permission(room).await?;
        }
        let path = std::path::PathBuf::from(path);
        let (mime, bytes) = tokio::task::spawn_blocking(move || read_avatar(&path)).await??;
        Some(
            cx.client
                .media()
                .upload(&mime, bytes, None)
                .await?
                .content_uri,
        )
    } else if args.trim_end() == "--clear" {
        None
    } else {
        let url = args.trim_end();
        ensure!(
            !url.is_empty(),
            "Enter an mxc:// URI, --file <path>, or --clear"
        );
        ensure!(
            !url.contains(char::is_whitespace),
            "Expected one mxc:// media URI"
        );
        let mxc = <&MxcUri>::from(url);
        mxc.validate().context("Invalid mxc:// media URI")?;
        Some(mxc.to_owned())
    };
    match (name, room) {
        ("myavatar", _) => cx.client.account().set_avatar_url(uri.as_deref()).await?,
        ("myroomavatar", Some(room)) => {
            set_membership_field(&room, "avatar_url", uri.as_ref().map(|uri| uri.as_str())).await?;
        }
        ("roomavatar", Some(room)) => {
            if let Some(uri) = uri.as_deref() {
                room.set_avatar_url(uri, None).await?;
            } else {
                room.remove_avatar().await?;
            }
        }
        _ => unreachable!(),
    }
    done(if uri.is_some() {
        "Avatar updated"
    } else {
        "Avatar cleared"
    })
}

fn read_avatar(path: &std::path::Path) -> Result<(mime::Mime, Vec<u8>)> {
    const LIMIT: u64 = 10 * 1024 * 1024;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("Opening avatar image")?;
    let info = file.metadata().context("Reading avatar image metadata")?;
    ensure!(info.is_file(), "Avatar path must be a regular file");
    ensure!(info.len() <= LIMIT, "Avatar image exceeds 10 MiB");
    let mut bytes = Vec::with_capacity(info.len() as usize);
    file.take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .context("Reading avatar image")?;
    ensure!(bytes.len() as u64 <= LIMIT, "Avatar image exceeds 10 MiB");
    let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        mime::IMAGE_PNG
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        mime::IMAGE_JPEG
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        mime::IMAGE_GIF
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "image/webp".parse()?
    } else {
        bail!("Avatar image must be PNG, JPEG, GIF or WebP");
    };
    Ok((mime, bytes))
}

async fn whois(cx: &Context<'_>, user: OwnedUserId) -> Result<Effect> {
    if let Some(room) = cx.room.and_then(|id| cx.client.get_room(id))
        && let Some(member) = room.get_member_no_sync(&user).await?
    {
        let display = member.display_name().unwrap_or("None");
        let avatar = member.avatar_url().map_or("None", |uri| uri.as_str());
        return show(
            user.as_str(),
            format!(
                "Display name: {display}\nAvatar: {avatar}\nMembership: {}",
                member.membership()
            ),
        );
    }
    let profile = cx.client.account().fetch_user_profile_of(&user).await?;
    let display = profile
        .get("displayname")
        .and_then(Value::as_str)
        .unwrap_or("None");
    let avatar = profile
        .get("avatar_url")
        .and_then(Value::as_str)
        .unwrap_or("None");
    show(
        user.as_str(),
        format!("Display name: {display}\nAvatar: {avatar}"),
    )
}

fn status_content(args: &str) -> Result<Value> {
    let (emoji, text) = split(args);
    let mut graphemes = emoji.graphemes(true);
    ensure!(
        !text.is_empty() && graphemes.next().is_some() && graphemes.next().is_none(),
        "Enter one emoji followed by status text"
    );
    ensure!(text.len() <= 256, "Status text exceeds 256 UTF-8 bytes");
    Ok(json!({ "emoji": emoji, "text": text }))
}

async fn set_status(cx: &Context<'_>, args: &str) -> Result<Effect> {
    let value = ProfileFieldValue::new("org.matrix.msc4426.status", status_content(args)?)?;
    cx.client.account().set_profile_field(value).await?;
    done("Status updated")
}

async fn direct_data(client: &Client) -> Result<DirectEventContent> {
    Ok(client
        .account()
        .fetch_account_data_static::<DirectEventContent>()
        .await?
        .map(|event| event.deserialize())
        .transpose()?
        .unwrap_or_default())
}

async fn convert_direct(cx: &Context<'_>, direct: bool) -> Result<()> {
    let room = cx.joined_room()?;
    let members = if direct {
        let members = room.members(RoomMemberships::ACTIVE).await?;
        ensure!(
            members
                .iter()
                .any(|member| member.user_id() != room.own_user_id()),
            "This room has no other active members to associate with a direct chat"
        );
        members
    } else {
        Vec::new()
    };
    let mut data = direct_data(cx.client).await?;
    let mut changed = false;
    if direct {
        for member in members {
            if member.user_id() == room.own_user_id() {
                continue;
            }
            let ids = data.entry(member.user_id().into()).or_default();
            if !ids.iter().any(|id| &**id == room.room_id()) {
                ids.push(room.room_id().to_owned());
                changed = true;
            }
        }
    } else {
        data.retain(|_, ids| {
            let before = ids.len();
            ids.retain(|id| &**id != room.room_id());
            changed |= before != ids.len();
            before == ids.len() || !ids.is_empty()
        });
    }
    if changed {
        cx.client.account().set_account_data(data).await?;
    }
    Ok(())
}

async fn find_dm(client: &Client, target: &UserId) -> Result<Option<matrix_sdk::Room>> {
    for room in client.get_dm_rooms(target) {
        // m.direct is only a label. A room where other people joined must
        // not receive a private `/msg`.
        let members = room.members(RoomMemberships::ACTIVE).await?;
        if members.iter().any(|member| member.user_id() == target)
            && members.iter().all(|member| {
                let user = member.user_id();
                user == target || user == room.own_user_id()
            })
        {
            return Ok(Some(room));
        }
    }
    Ok(None)
}

async fn direct_chat(cx: &Context<'_>, name: &str, args: &str) -> Result<Effect> {
    let me = own_user(cx.client)?;
    let (targets, message) = if name == "pm" {
        let mut targets = Vec::new();
        for target in args.split_whitespace() {
            let target = user_id(target)?;
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
        ensure!(!targets.is_empty(), "Enter at least one Matrix user ID");
        (targets, "")
    } else if name == "msg" {
        let (target, message) = split(args);
        (vec![user_id(target)?], message)
    } else {
        (vec![user_id(args)?], "")
    };
    ensure!(
        !targets.iter().any(|target| &**target == me),
        "A direct chat invitation cannot target yourself"
    );
    let (room, created) = if let [target] = targets.as_slice()
        && let Some(room) = find_dm(cx.client, target).await?
    {
        (room, false)
    } else {
        let preset = if targets.len() == 1 {
            create::RoomPreset::TrustedPrivateChat
        } else {
            create::RoomPreset::PrivateChat
        };
        let mut request = create::Request::new();
        request.invite.clone_from(&targets);
        request.is_direct = true;
        request.preset = Some(preset);
        request.initial_state.push(
            InitialStateEvent::with_empty_state_key(
                RoomEncryptionEventContent::with_recommended_defaults(),
            )
            .to_raw_any(),
        );
        let room = cx.client.create_room(request).await?;
        // The SDK reports success if room creation succeeded even when m.direct
        // failed. Verify that the created room is marked for each invitee.
        let id = room.room_id();
        let data = direct_data(cx.client).await.with_context(|| {
            format!("Room {id} was created, but its direct-chat mapping could not be checked")
        })?;
        ensure!(
            targets.iter().all(|target| {
                data.get(<&DirectUserIdentifier>::from(&**target))
                    .is_some_and(|ids| ids.iter().any(|room| &**room == id))
            }),
            "Room {id} was created, but not marked as a direct chat for every invitee"
        );
        (room, true)
    };
    if !message.is_empty() {
        if created {
            ensure!(
                room.latest_encryption_state().await?.is_encrypted(),
                "The new direct chat is not encrypted; the message was not sent"
            );
        }
        room.send(RoomMessageEventContent::text_plain(message))
            .await?;
    }
    open(room.room_id().to_owned(), None)
}

async fn alias(cx: &Context<'_>, args: &str) -> Result<Effect> {
    let (action, alias) = split(args);
    let alias = local_alias(alias, own_user(cx.client)?.server_name())?;
    match action {
        "add" => {
            let room = cx.joined_room()?;
            cx.client.create_room_alias(&alias, room.room_id()).await?;
            done(format!("Added alias {alias}"))
        }
        "remove" => {
            cx.client.remove_room_alias(&alias).await?;
            done(format!("Removed alias {alias}"))
        }
        "resolve" => {
            let response = cx.client.resolve_room_alias(&alias).await?;
            show(alias.as_str(), response.room_id.as_str())
        }
        _ => bail!("Usage: /alias <add | remove | resolve> <alias>"),
    }
}

fn tag_order(value: &str) -> Result<f64> {
    let order = value.parse().context("Tag priority must be a number")?;
    ensure!(
        (0.0..=1.0).contains(&order),
        "Tag priority must be between 0 and 1"
    );
    Ok(order)
}

async fn tags(cx: &Context<'_>, name: &str, args: &str) -> Result<Effect> {
    let room = cx.joined_room()?;
    if name == "tags" {
        no_args(args)?;
        let Some(tags) = room.tags().await? else {
            return show("Room tags", "No tags");
        };
        let mut text = String::new();
        for (name, info) in tags {
            if let Some(order) = info.order {
                writeln!(text, "{name}: {order}")?;
            } else {
                writeln!(text, "{name}")?;
            }
        }
        return show(
            "Room tags",
            if text.is_empty() {
                "No tags"
            } else {
                text.trim_end()
            },
        );
    }
    let (key, order) = split(args);
    ensure!(!key.is_empty(), "Enter a room tag");
    let tag = TagName::from(key);
    if name == "tag" {
        let mut info = TagInfo::new();
        info.order = optional(order).map(tag_order).transpose()?;
        room.set_tag(tag, info).await?;
        done(format!("Added tag {key}"))
    } else {
        no_args(order)?;
        room.remove_tag(tag).await?;
        done(format!("Removed tag {key}"))
    }
}

async fn upgrade(cx: &Context<'_>, args: &str) -> Result<Effect> {
    let (version, creators) = split(args);
    let mut request = upgrade_room::v3::Request::new(
        cx.joined_room()?.room_id().to_owned(),
        version
            .parse()
            .context("Enter a valid Matrix room version")?,
    );
    request.additional_creators = creators
        .split_whitespace()
        .map(user_id)
        .collect::<Result<_>>()?;
    let response = cx.client.send(request).await?;
    done(format!(
        "Room upgraded. Join the replacement with /join {}",
        response.replacement_room
    ))
}

fn date_timestamp(args: &str) -> Result<MilliSecondsSinceUnixEpoch> {
    ensure!(
        args.len() == 10
            && args.as_bytes()[4] == b'-'
            && args.as_bytes()[7] == b'-'
            && args
                .bytes()
                .enumerate()
                .all(|(i, byte)| i == 4 || i == 7 || byte.is_ascii_digit()),
        "Enter a date as YYYY-MM-DD"
    );
    let date: jiff::civil::Date = args.parse().context("Invalid calendar date")?;
    let millis = date
        .at(0, 0, 0, 0)
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)?
        .timestamp()
        .as_millisecond();
    Ok(MilliSecondsSinceUnixEpoch(
        millis
            .try_into()
            .context("Date must be on or after 1970-01-01")?,
    ))
}

async fn jump_to_date(cx: &Context<'_>, args: &str) -> Result<Effect> {
    let timestamp = date_timestamp(args)?;
    let room = cx.joined_room()?;
    let request = get_event_by_timestamp::v1::Request::since(room.room_id().to_owned(), timestamp);
    let response = cx.client.send(request).await?;
    open(room.room_id().to_owned(), Some(response.event_id))
}

async fn invitations(client: &Client) -> Result<Effect> {
    let mut invites = client.invited_rooms();
    if invites.is_empty() {
        return show("Room invitations", "No pending invitations");
    }
    invites.sort_unstable_by(|a, b| a.room_id().cmp(b.room_id()));
    let mut text = String::new();
    for room in invites {
        writeln!(text, "{} — {}", room.display_name().await?, room.room_id())?;
    }
    text.push_str("\nUse /accept <room ID> or /reject <room ID>.");
    show("Room invitations", text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn chat_room_link_retains_event_and_via_servers() {
        let server = ServerName::parse("local.test").unwrap();
        let address = room_address(
            "https://matrix.to/#/!room:remote.test/$event?via=remote.test alternate.test",
            &server,
        )
        .unwrap();
        assert_eq!(address.room.as_str(), "!room:remote.test");
        assert_eq!(address.event.unwrap().as_str(), "$event");
        let via: Vec<_> = address.via.iter().map(|server| server.as_str()).collect();
        assert_eq!(via, ["remote.test", "alternate.test"]);
        assert_eq!(
            room_address("#chat", &server).unwrap().room.as_str(),
            "#chat:local.test"
        );
    }

    #[test]
    fn chat_room_nick_reset_keeps_avatar_and_unknown_membership_fields() {
        let mut content = json!({
            "membership": "join",
            "displayname": "Room name",
            "avatar_url": "mxc://example.test/id",
            "org.example.membership_metadata": {"keep": true},
        })
        .as_object()
        .unwrap()
        .clone();
        update_membership(&mut content, "displayname", None).unwrap();
        assert_eq!(
            json!(content),
            json!({
                "membership": "join",
                "avatar_url": "mxc://example.test/id",
                "org.example.membership_metadata": {"keep": true},
            })
        );
        content.insert("membership".into(), json!("leave"));
        assert!(
            update_membership(&mut content, "avatar_url", Some("mxc://example.test/new")).is_err()
        );
    }

    #[test]
    fn chat_deop_sets_the_room_default_and_preserves_other_fields() {
        let mut content = json!({
            "users": {"@a:example.test": "50", "@b:example.test": 100},
            "users_default": -12,
            "events": {"m.room.name": 99},
            "org.example.extension": "unchanged",
        });
        let target = user_id("@a:example.test").unwrap();
        assert!(demote_user(&mut content, &target).unwrap());
        power_setting("m.room.name")
            .unwrap()
            .set(&mut content, Int::from(60))
            .unwrap();
        assert_eq!(
            content,
            json!({
                "users": {"@a:example.test": -12, "@b:example.test": 100},
                "users_default": -12,
                "events": {"m.room.name": 60},
                "org.example.extension": "unchanged",
            })
        );
    }

    #[test]
    fn chat_deop_never_raises_a_users_level() {
        let mut content = json!({
            "users": {"@a:example.test": -5},
            "users_default": 12,
        });
        let target = user_id("@a:example.test").unwrap();
        assert!(demote_user(&mut content, &target).is_err());
        assert_eq!(content["users"]["@a:example.test"], -5);

        let target = user_id("@b:example.test").unwrap();
        assert!(!demote_user(&mut content, &target).unwrap());
        assert!(content["users"].get(target.as_str()).is_none());
    }

    #[test]
    fn chat_room_tag_priority_requires_finite_unit_interval() {
        assert_eq!(tag_order("0.5").unwrap(), 0.5);
        for input in ["NaN", "inf", "-0.1", "1.1"] {
            assert!(tag_order(input).is_err(), "{input}");
        }
    }

    #[test]
    fn chat_avatar_upload_rejects_symlinks_and_non_images() {
        use std::{fs, os::unix::fs::symlink};

        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("image with spaces");
        let bytes = b"\x89PNG\r\n\x1a\n";
        fs::write(&image, bytes).unwrap();
        let (mime, contents) = read_avatar(&image).unwrap();
        assert_eq!(mime, mime::IMAGE_PNG);
        assert_eq!(contents, bytes);

        let link = dir.path().join("linked.png");
        symlink(&image, &link).unwrap();
        assert!(read_avatar(&link).is_err());

        let text = dir.path().join("secret.png");
        fs::write(&text, b"text despite the extension").unwrap();
        assert!(read_avatar(&text).is_err());
    }

    #[test]
    fn chat_status_preserves_combined_emoji_and_limits_utf8_bytes() {
        assert_eq!(
            status_content("👩‍💻 writing Matrix code").unwrap(),
            json!({ "emoji": "👩‍💻", "text": "writing Matrix code" })
        );
        assert!(status_content("😀😀 two emoji").is_err());
        assert!(status_content(&format!("☺ {}", "ü".repeat(129))).is_err());
    }

    #[test]
    fn chat_jump_date_starts_at_utc_midnight_and_rejects_invalid_civil_date() {
        assert_eq!(
            u64::from(date_timestamp("1970-01-02").unwrap().0),
            86_400_000
        );
        assert!(date_timestamp("2025-02-29").is_err());
    }
}
