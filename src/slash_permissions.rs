use matrix_sdk::{
    Room, RoomState,
    ruma::{
        EventId, Int, OwnedUserId, RoomId, UserId,
        events::{
            MessageLikeEventType, StateEventType,
            room::power_levels::{PowerLevelAction, PowerLevelUserAction, RoomPowerLevels},
        },
    },
};

use crate::slash::Context;

#[derive(Debug)]
pub(crate) struct RoomPermissions {
    levels: RoomPowerLevels,
    own_user: OwnedUserId,
    encrypted: Option<bool>,
    legacy_aliases: bool,
}

impl RoomPermissions {
    pub fn new(levels: RoomPowerLevels, own_user: OwnedUserId, encrypted: Option<bool>) -> Self {
        Self {
            levels,
            own_user,
            encrypted,
            legacy_aliases: false,
        }
    }

    pub async fn from_room(room: &Room) -> Option<Self> {
        if room.state() != RoomState::Joined {
            return None;
        }
        // The SDK's default levels also stand in for missing state. They are not evidence of a
        // denial. Do not assume default room version rules for an unknown version either.
        let rules = room.version()?.rules()?;
        let levels = room.power_levels().await.ok()?;
        let mut permissions = Self::new(
            levels,
            room.own_user_id().to_owned(),
            Self::cached_encryption(room),
        );
        permissions.legacy_aliases = rules.authorization.special_case_room_aliases;
        Some(permissions)
    }

    pub fn cached_encryption(room: &Room) -> Option<bool> {
        let state = room.encryption_state();
        (!state.is_unknown()).then(|| state.is_encrypted())
    }

    /// `None` arguments describe the command as a whole. Only deny it if no invocation
    /// of that command could work based on the room state we have.
    pub fn denial(
        &self,
        name: &str,
        args: Option<&str>,
        target_sender: Option<&UserId>,
    ) -> Option<&'static str> {
        self.deny_rule(Rule::for_command(name, args)?, target_sender)
    }

    fn deny_rule(&self, rule: Rule<'_>, target_sender: Option<&UserId>) -> Option<&'static str> {
        let me = &self.own_user;
        match rule {
            Rule::Message(ty) => {
                let can_send = |ty| self.levels.user_can_send_message(me, ty);
                let can_send = if ty == MessageLikeEventType::Reaction
                    || ty == MessageLikeEventType::RoomEncrypted
                {
                    can_send(ty)
                } else {
                    match self.encrypted {
                        Some(true) => can_send(MessageLikeEventType::RoomEncrypted),
                        Some(false) => can_send(ty),
                        None => can_send(ty) || can_send(MessageLikeEventType::RoomEncrypted),
                    }
                };
                (!can_send).then_some("Your room power level is too low to send this event.")
            }
            Rule::State(ty) => {
                // Membership is authorized by its transition, not the generic state threshold.
                if ty == StateEventType::RoomMember
                    || (self.legacy_aliases && ty == StateEventType::from("m.room.aliases"))
                {
                    return None;
                }
                let can_send = if ty == StateEventType::RoomThirdPartyInvite {
                    self.levels.user_can_invite(me)
                } else {
                    self.levels.user_can_send_state(me, ty)
                };
                (!can_send).then_some("Your room power level is too low to change this room state.")
            }
            Rule::Moderate { action, target } => {
                let (room_action, user_action, reason) = match action {
                    "invite" => (
                        PowerLevelAction::Invite,
                        PowerLevelUserAction::Invite,
                        "Your room power level is too low to invite users.",
                    ),
                    "ban" => (
                        PowerLevelAction::Ban,
                        PowerLevelUserAction::Ban,
                        "Your room power level is too low to ban users.",
                    ),
                    "unban" => (
                        PowerLevelAction::Unban,
                        PowerLevelUserAction::Unban,
                        "Your room power level is too low to unban users.",
                    ),
                    _ => (
                        PowerLevelAction::Kick,
                        PowerLevelUserAction::Kick,
                        "Your room power level is too low to remove users.",
                    ),
                };
                if !self.levels.user_can_do(me, room_action) {
                    Some(reason)
                } else if target.is_some_and(|user| {
                    // A self-leave is not subject to the target hierarchy.
                    !(user == &**me && matches!(action, "remove" | "kick"))
                        && !self.levels.user_can_do_to_user(me, user, user_action)
                }) {
                    Some("You cannot moderate a user with equal or higher room power.")
                } else {
                    None
                }
            }
            Rule::PowerLevel { target, change } => {
                if let (Some(user), Some(LevelChange::Remove)) = (target, change)
                    && !self.levels.users.contains_key(user)
                    && self
                        .levels
                        .rules
                        .privileged_creators
                        .as_ref()
                        .is_none_or(|creators| !creators.contains(user))
                {
                    // /deop without an explicit user power level does not send a state event.
                    return None;
                }
                if !self
                    .levels
                    .user_can_send_state(me, StateEventType::RoomPowerLevels)
                {
                    return Some("Your room power level is too low to change room power levels.");
                }
                if let Some(user) = target {
                    let can_change = self.levels.user_can_change_user_power_level(me, user);
                    if let Some(LevelChange::Set(level)) = change {
                        // Keeping an existing explicit level unchanged needs no authorization
                        // beyond permission to send the power-level state event itself.
                        if self.levels.users.get(user) == Some(&level) {
                            return None;
                        }
                        if self.levels.for_user(me) < level {
                            return Some("You cannot assign a level above your own room power.");
                        }
                    }
                    if !can_change {
                        return Some("You cannot change this user's room power level.");
                    }
                }
                None
            }
            Rule::Redact => {
                if !self.levels.user_can_redact_own_event(me) {
                    Some("Your room power level is too low to send redactions.")
                } else if target_sender.is_some_and(|sender| sender != &**me)
                    && !self.levels.user_can_redact_event_of_other(me)
                {
                    Some("Your room power level is too low to redact other users' events.")
                } else {
                    None
                }
            }
            Rule::Edit => {
                if target_sender.is_some_and(|sender| sender != &**me) {
                    Some("Only your own messages can be edited.")
                } else {
                    self.deny_rule(Rule::Message(MessageLikeEventType::RoomMessage), None)
                }
            }
            Rule::DiscardSession => {
                (self.encrypted == Some(false)).then_some("This room is not encrypted.")
            }
        }
    }
}

#[derive(Clone, Copy)]
enum LevelChange {
    Set(Int),
    Remove,
}

enum Rule<'a> {
    Message(MessageLikeEventType),
    State(StateEventType),
    Moderate {
        action: &'a str,
        target: Option<&'a UserId>,
    },
    PowerLevel {
        target: Option<&'a UserId>,
        change: Option<LevelChange>,
    },
    Redact,
    Edit,
    DiscardSession,
}

impl<'a> Rule<'a> {
    fn for_command(name: &'a str, args: Option<&'a str>) -> Option<Self> {
        use MessageLikeEventType::RoomMessage;
        use StateEventType::{RoomAvatar, RoomName, RoomTombstone, RoomTopic};

        let args = args.map(str::trim);
        Some(match name {
            "invite" | "ban" | "unban" | "remove" | "kick" => Self::Moderate {
                action: name,
                target: args
                    .map(|args| <&UserId>::try_from(word(args).0))
                    .transpose()
                    .ok()?,
            },
            "op" | "deop" | "powerlevel" => {
                let (target, change) = if let Some(args) = args {
                    let (key, value) = word(args);
                    if name == "powerlevel" && value.is_empty() {
                        return None; // A read, even when a user or setting is supplied.
                    }
                    let user = if name != "powerlevel" || key.starts_with('@') {
                        Some(key)
                    } else {
                        key.strip_prefix("users.")
                    };
                    let target = user.map(<&UserId>::try_from).transpose().ok()?;
                    let change = match (name, value) {
                        ("deop", "") => LevelChange::Remove,
                        ("deop", _) => return None,
                        ("op", "") => LevelChange::Set(50.into()),
                        _ => LevelChange::Set(Int::try_from(value.parse::<i64>().ok()?).ok()?),
                    };
                    (target, Some(change))
                } else if name == "powerlevel" {
                    return None;
                } else {
                    (None, None)
                };
                Self::PowerLevel { target, change }
            }
            "roomname" => Self::State(RoomName),
            "topic" if args.is_some_and(|args| !args.is_empty()) => Self::State(RoomTopic),
            "roomavatar" => Self::State(RoomAvatar),
            "upgraderoom" => Self::State(RoomTombstone),
            "addwidget" => Self::State("im.vector.modular.widgets".into()),
            "reply" if args.is_some_and(|args| !args.is_empty()) => Self::Message(RoomMessage),
            "msend" | "msetstate" => {
                let (ty, rest) = word(args?);
                if ty.is_empty() {
                    return None;
                }
                if name == "msend" && rest.starts_with('{') {
                    Self::Message(ty.into())
                } else if name == "msetstate" {
                    let (key, json) = word(rest);
                    if key.is_empty() || !json.starts_with('{') {
                        return None;
                    }
                    Self::State(ty.into())
                } else {
                    return None;
                }
            }
            "redact" => Self::Redact,
            "edit" => Self::Edit,
            "discardsession" | "rotate-megolm-session" => Self::DiscardSession,
            name if sends_message(name) => Self::Message(RoomMessage),
            // /react toggles an existing reaction or sends a new one. The permission for one
            // branch says nothing about the other. Explicit-room commands need their own room.
            _ => return None,
        })
    }
}

fn word(args: &str) -> (&str, &str) {
    args.split_once(char::is_whitespace)
        .map_or((args, ""), |(head, tail)| (head, tail.trim_start()))
}

fn sends_message(name: &str) -> bool {
    matches!(
        name,
        "me" | "notice"
            | "plain"
            | "html"
            | "md"
            | "spoiler"
            | "rainbow"
            | "rainbowme"
            | "rainbownotice"
            | "shrug"
            | "tableflip"
            | "fliptable"
            | "unflip"
            | "unfliptable"
            | "sovietflip"
            | "lenny"
            | "confetti"
            | "fireworks"
            | "rainfall"
            | "snowfall"
            | "spaceinvaders"
            | "hearts"
            | "rainbowconfetti"
            | "upload"
    )
}

/// Whether this form specifically requires the selected room, not merely a room somewhere.
pub fn needs_room(name: &str, args: Option<&str>) -> bool {
    match name {
        "part" | "leave" => args.is_some_and(|args| args.trim().is_empty()),
        "goto" | "view" => args.is_some_and(|args| args.trim_start().starts_with('$')),
        "alias" => args.is_some_and(|args| word(args.trim_start()).0 == "add"),
        "invite"
        | "remove"
        | "kick"
        | "ban"
        | "unban"
        | "op"
        | "deop"
        | "powerlevel"
        | "roomname"
        | "topic"
        | "myroomnick"
        | "roomnick"
        | "myroomavatar"
        | "roomavatar"
        | "converttodm"
        | "converttoroom"
        | "tags"
        | "tag"
        | "untag"
        | "id"
        | "upgraderoom"
        | "jumptodate"
        | "reply"
        | "react"
        | "edit"
        | "redact"
        | "msend"
        | "msetstate"
        | "download"
        | "open"
        | "copy"
        | "clear-timeline"
        | "devtools"
        | "addwidget"
        | "discardsession"
        | "rotate-megolm-session"
        | "export-room" => true,
        _ => sends_message(name),
    }
}

/// Re-check against the latest synced store at execution, including the explicitly named room.
/// Missing state or an unloaded redaction target is not a reason to reject the request.
pub async fn preflight(cx: &Context<'_>, name: &str, args: &str) -> Option<&'static str> {
    let (name, args, room) = match name {
        "send" | "setstate" => {
            let (id, args) = word(args.trim_start());
            let local = if name == "send" { "msend" } else { "msetstate" };
            (local, args, <&RoomId>::try_from(id).ok()?)
        }
        _ => (name, args, cx.room?),
    };
    let rule = Rule::for_command(name, Some(args))?;
    let room = cx.client.get_room(room)?;
    let permissions = RoomPermissions::from_room(&room).await?;
    let item = if matches!(rule, Rule::Redact | Rule::Edit) {
        let target = if name == "redact" && args.trim_start().starts_with('$') {
            Some(<&EventId>::try_from(word(args.trim_start()).0).ok()?)
        } else {
            cx.event.or(cx.reply)
        };
        match (cx.timeline, target) {
            (Some(timeline), Some(target)) => timeline.item_by_event_id(target).await,
            _ => None,
        }
    } else {
        None
    };
    permissions.deny_rule(rule, item.as_ref().map(|item| item.sender()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use matrix_sdk::ruma::{
        RoomVersionId, events::room::power_levels::RoomPowerLevelsSource, user_id,
    };

    fn levels() -> RoomPowerLevels {
        let rules = RoomVersionId::V11.rules().unwrap();
        RoomPowerLevels::new(
            RoomPowerLevelsSource::None,
            &rules.authorization,
            [user_id!("@admin:example.org").to_owned()],
        )
    }

    #[test]
    fn chat_moderation_checks_room_threshold_and_target_hierarchy() {
        let mut levels = levels();
        let me = user_id!("@me:example.org");
        let peer = user_id!("@peer:example.org");
        levels.users.insert(me.to_owned(), 50.into());
        levels.users.insert(peer.to_owned(), 50.into());
        levels.kick = 60.into();
        let ordinary = RoomPermissions::new(
            levels.clone(),
            user_id!("@member:example.org").to_owned(),
            Some(false),
        );
        assert!(ordinary.denial("ban", None, None).is_some());
        assert_eq!(ordinary.denial("invite", None, None), None);
        let moderator = RoomPermissions::new(levels, me.to_owned(), Some(false));
        assert_eq!(
            moderator.denial("ban", Some("@member:example.org spam"), None),
            None
        );
        assert!(moderator.denial("ban", Some(peer.as_str()), None).is_some());
        assert!(
            moderator
                .denial("remove", Some("@member:example.org"), None)
                .is_some()
        );
        assert!(
            moderator
                .denial("unban", Some("@member:example.org"), None)
                .is_some()
        );
    }

    #[test]
    fn chat_conditional_reads_and_own_membership_remain_available() {
        let mut levels = levels();
        levels.events_default = 50.into();
        let permissions =
            RoomPermissions::new(levels, user_id!("@me:example.org").to_owned(), Some(false));
        assert_eq!(permissions.denial("topic", None, None), None);
        assert_eq!(permissions.denial("topic", Some(""), None), None);
        assert!(
            permissions
                .denial("topic", Some("New topic"), None)
                .is_some()
        );
        assert_eq!(
            permissions.denial("powerlevel", Some("@me:example.org"), None),
            None
        );
        assert!(
            permissions
                .denial("powerlevel", Some("@me:example.org 50"), None)
                .is_some()
        );
        assert_eq!(permissions.denial("reply", Some(""), None), None);
        assert!(permissions.denial("reply", Some("Hello"), None).is_some());
        assert_eq!(
            permissions.denial("myroomnick", Some("New name"), None),
            None
        );
        assert_eq!(
            permissions.denial("myroomavatar", Some("--clear"), None),
            None
        );
        assert_eq!(
            permissions.denial(
                "msetstate",
                Some(r#"m.room.member @me:example.org {"membership":"join"}"#),
                None
            ),
            None
        );
    }

    #[test]
    fn chat_edits_require_ownership_and_permission_to_send_the_wire_event() {
        let me = user_id!("@me:example.org");
        let other = user_id!("@other:example.org");
        let mut levels = levels();
        levels.events.insert("m.room.encrypted".into(), 50.into());
        let plain = RoomPermissions::new(levels.clone(), me.to_owned(), Some(false));
        assert_eq!(plain.denial("edit", None, Some(me)), None);
        assert!(plain.denial("edit", None, Some(other)).is_some());
        let encrypted = RoomPermissions::new(levels.clone(), me.to_owned(), Some(true));
        assert!(encrypted.denial("edit", None, Some(me)).is_some());
        levels.users.insert(me.to_owned(), 50.into());
        let moderator = RoomPermissions::new(levels, me.to_owned(), Some(true));
        assert_eq!(moderator.denial("edit", None, Some(me)), None);
        assert_eq!(moderator.denial("redact", None, Some(other)), None);
        assert!(moderator.denial("edit", None, Some(other)).is_some());
    }

    #[test]
    fn chat_redaction_distinguishes_known_other_senders_from_own_or_unknown() {
        let me = user_id!("@me:example.org");
        let other = user_id!("@other:example.org");
        let mut levels = levels();
        let permissions = RoomPermissions::new(levels.clone(), me.to_owned(), Some(false));
        assert_eq!(permissions.denial("redact", Some(""), Some(me)), None);
        assert!(
            permissions
                .denial("redact", Some(""), Some(other))
                .is_some()
        );
        assert_eq!(permissions.denial("redact", Some("$unseen"), None), None);
        levels.events.insert("m.room.redaction".into(), 50.into());
        let silenced = RoomPermissions::new(levels, me.to_owned(), Some(false));
        assert!(silenced.denial("redact", Some(""), Some(me)).is_some());
    }

    #[test]
    fn chat_message_denial_uses_the_effective_encrypted_wire_type() {
        let me = user_id!("@me:example.org");
        let mut levels = levels();
        levels.events.insert("m.room.encrypted".into(), 50.into());
        let plaintext = RoomPermissions::new(levels.clone(), me.to_owned(), Some(false));
        let encrypted = RoomPermissions::new(levels.clone(), me.to_owned(), Some(true));
        let unknown = RoomPermissions::new(levels, me.to_owned(), None);
        assert_eq!(plaintext.denial("me", None, None), None);
        assert!(encrypted.denial("me", None, None).is_some());
        assert_eq!(unknown.denial("me", None, None), None);
        assert_eq!(encrypted.denial("msend", Some("m.reaction {}"), None), None);
        assert_eq!(
            encrypted.denial("send", Some("!other:example.org m.room.message {}"), None),
            None
        );
    }

    #[test]
    fn chat_only_room_dependent_forms_require_selection() {
        assert!(needs_room("msend", None));
        assert!(!needs_room("send", None));
        assert!(!needs_room("setstate", None));
        assert!(needs_room("part", Some(" ")));
        assert!(!needs_room("part", Some("!rooms:example.org")));
        assert!(needs_room("alias", Some("add #alias:example.org")));
        assert!(!needs_room("alias", Some("remove #alias:example.org")));
        assert!(!needs_room("alias", Some("resolve #alias:example.org")));
        assert!(needs_room("goto", Some("$event-id")));
        assert!(!needs_room("goto", Some("!rooms:example.org")));
        assert!(!needs_room("accept", Some("")));
    }
}
