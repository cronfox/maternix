pub fn description(canonical: &str) -> &'static str {
    match canonical {
        "help" => "List slash commands or see usage for one command",
        "setting" => "Open settings and device verification",
        "quit" => "Close Maternix without signing out",
        "logout" => "End the current Matrix session",
        "clearcache" => "Clear cached room events and exit",
        "clear-timeline" => "Discard and reload this room’s cached timeline",
        "devtools" => "Show room, device, and encryption diagnostics",
        "rageshake" => "Show local diagnostics to copy into a bug report",
        "addwidget" => "Add HTTPS widget metadata for compatible Matrix clients",
        "toggle" => "Switch images, Markdown, or the room list on or off",
        "join" => "Enter a room by ID, alias, or Matrix link",
        "goto" => "Navigate to a room or jump to a specific event",
        "part" => "Leave the current room or a named room",
        "invite" => "Ask a Matrix user to join this room",
        "remove" => "Kick a member without blocking them from rejoining",
        "ban" => "Remove a user and block them from joining this room",
        "unban" => "Allow a banned user to join this room again",
        "op" => "Set a member’s power level (50 by default)",
        "deop" => "Restore a member to the room’s default power level",
        "powerlevel" => "Inspect or change this room’s permissions",
        "roomname" => "Rename this room",
        "topic" => "Show or change this room’s topic",
        "nick" => "Change your account-wide display name",
        "myroomnick" => "Set or reset your display name in this room",
        "myavatar" => "Set or clear your account-wide profile picture",
        "myroomavatar" => "Set or clear your profile picture in this room",
        "roomavatar" => "Set or clear the picture for this room",
        "ignore" => "Hide messages from a Matrix user across rooms",
        "unignore" => "Show messages from an ignored user again",
        "whois" => "Look up a Matrix user’s profile",
        "status" => "Set a profile status with an emoji and text",
        "query" => "Find or start a private chat with one user",
        "pm" => "Open a private chat with one or more users",
        "msg" => "Open a private chat and optionally send a message",
        "converttodm" => "Mark this room as a direct chat for your account",
        "converttoroom" => "Remove this room’s direct-chat designation",
        "create" => "Create and open a new private room",
        "accept" => "Join a room you’ve been invited to",
        "reject" => "Decline a pending room invitation",
        "invites" => "List rooms you’ve been invited to",
        "alias" => "Add, delete, or look up a public room address",
        "tags" => "Show your tags and priorities for this room",
        "tag" => "Organize this room under a personal tag",
        "untag" => "Remove one of your personal tags from this room",
        "id" => "Show this room’s Matrix ID",
        "upgraderoom" => "Replace this room with one using a different Matrix room version",
        "jumptodate" => "Jump to the timeline near the start of a UTC date",
        "me" => "Send an action displayed alongside your name",
        "notice" => "Send a Matrix notice rather than a regular message",
        "plain" => "Send a message without formatting",
        "html" => "Send a message with sanitized HTML formatting",
        "md" => "Send a message rendered from Markdown",
        "spoiler" => "Hide message text until someone reveals it",
        "rainbow" => "Color the characters of a message",
        "rainbowme" => "Send a multicolored action",
        "rainbownotice" => "Send a multicolored notice",
        "shrug" => "Prefix a message with a shrug emoticon",
        "tableflip" | "fliptable" => "Prefix a message with a table-flip emoticon",
        "unflip" => "Send an emoticon putting the table back",
        "unfliptable" => "Send an alternate table-reset emoticon",
        "sovietflip" => "Send an emoticon of a table flipping a person",
        "lenny" => "Prefix a message with a Lenny face",
        "confetti" => "Send a confetti effect with an optional caption",
        "fireworks" => "Send a fireworks effect with an optional caption",
        "rainfall" => "Send a rain effect with an optional caption",
        "snowfall" => "Send a snow effect with an optional caption",
        "spaceinvaders" => "Send a Space Invaders effect with an optional caption",
        "hearts" => "Send a heart effect with an optional caption",
        "rainbowconfetti" => "Send a confetti effect with multicolored text",
        "reply" => "Respond directly to the selected message",
        "react" => "Add or remove your reaction to the selected event",
        "edit" => "Open the selected message of yours for editing",
        "redact" => "Remove the contents of a selected or specified event",
        "send" => "Send a custom JSON event to a specified room",
        "setstate" => "Write custom JSON state in a specified room",
        "msend" => "Send a custom JSON event to this room",
        "msetstate" => "Write custom JSON state in this room",
        "upload" => "Share a local file in this room",
        "download" => "Save the selected attachment to disk",
        "open" => "Open a temporary copy of the selected attachment in a Tern pane",
        "copy" => "Copy the selected message text to the clipboard",
        "fingerprint" => "Show this device’s public verification fingerprint",
        "devices" => "List a user’s encryption devices and their trust status",
        "device" => "Inspect a device’s fingerprint and trust status",
        "verify" => "Verify a device by fingerprint or start interactive verification",
        "unverify" => "Clear local verification without changing cross-signing trust",
        "blacklist" => "Mark a device as untrusted on this client",
        "discardsession" => "Use a new encryption session for future messages in this room",
        "export" => "Save an encrypted archive of your room keys",
        "export-room" => "Save an encrypted key archive for this room only",
        "import" => "Restore room keys from an encrypted archive",
        "cross-signing" => "Inspect or manage the keys used to verify your devices",
        "ssss" => "Inspect or configure Matrix Secret Storage",
        _ => "",
    }
}

pub struct Argument {
    pub label: &'static str,
    pub kind: Kind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    User,
    Room,
    Event,
    RoomOrEvent,
    Command,
    Values(&'static [&'static str]),
}

/// `before` contains completed arguments only, excluding the token at the caret.
pub fn argument(canonical: &str, before: &str) -> Option<Argument> {
    use Kind::*;

    let mut words = before.split_whitespace();
    let first = words.next();
    let position = usize::from(first.is_some()) + words.count();
    let (label, kind) = match (canonical, position) {
        ("help", 0) => ("command", Command),
        ("addwidget", 0) => ("HTTPS URL", Text),
        ("toggle", 0) => ("preference", Values(&["images", "markdown", "rooms"])),
        ("join" | "part", 0) => ("room ID or alias", Room),
        ("goto", 0) => ("room, event ID, or Matrix link", RoomOrEvent),
        ("goto", _) if first.is_some_and(|value| value.starts_with('$')) => return None,
        ("join" | "goto", _) => ("via server", Text),
        ("accept" | "reject", 0) => ("invited room ID", Text),
        (
            "invite" | "remove" | "ban" | "unban" | "op" | "deop" | "ignore" | "unignore" | "whois"
            | "query" | "msg" | "devices" | "device" | "unverify" | "blacklist",
            0,
        )
        | ("pm", _) => ("user ID", User),
        ("invite" | "remove" | "ban" | "redact", _) if position > 0 => ("reason", Text),
        ("powerlevel", 0) => ("user ID, event type, or power setting", User),
        ("op" | "powerlevel", 1) => ("power level", Text),
        ("create" | "roomname", _) => ("room name", Text),
        ("topic", _) => ("topic", Text),
        ("nick" | "myroomnick", _) => ("display name", Text),
        ("myavatar" | "myroomavatar" | "roomavatar", 0) => {
            ("mxc:// URI or option", Values(&["--file", "--clear"]))
        }
        ("myavatar" | "myroomavatar" | "roomavatar", _) if first == Some("--file") => {
            ("local image path", Text)
        }
        ("status", 0) => ("emoji", Text),
        ("status", _) => ("status text", Text),
        ("alias", 0) => ("alias action", Values(&["add", "remove", "resolve"])),
        ("alias", 1) if matches!(first, Some("add" | "remove" | "resolve")) => ("room alias", Text),
        ("tag" | "untag", 0) => ("tag", Values(&["m.favourite", "m.lowpriority"])),
        ("tag", 1) => ("priority (0–1)", Text),
        ("upgraderoom", 0) => ("room version", Values(&["10", "11", "12"])),
        ("upgraderoom", _) => ("additional creator user ID", User),
        ("jumptodate", 0) => ("date (YYYY-MM-DD)", Text),
        (
            "me" | "notice" | "plain" | "spoiler" | "rainbow" | "rainbowme" | "rainbownotice"
            | "shrug" | "tableflip" | "fliptable" | "unflip" | "unfliptable" | "sovietflip"
            | "lenny" | "reply",
            _,
        )
        | ("msg", _) => ("message", Text),
        ("html", _) => ("HTML message", Text),
        ("md", _) => ("Markdown message", Text),
        (
            "confetti" | "fireworks" | "rainfall" | "snowfall" | "spaceinvaders" | "hearts"
            | "rainbowconfetti",
            _,
        ) => ("caption", Text),
        ("react", _) => ("reaction", Text),
        ("redact", 0) => ("event ID or reason", Event),
        ("send" | "setstate", 0) => ("room ID", Room),
        ("send", 1) | ("msend", 0) => ("event type", Values(&["m.room.message", "m.reaction"])),
        ("setstate", 1) | ("msetstate", 0) => (
            "state event type",
            Values(&[
                "m.room.name",
                "m.room.topic",
                "m.room.avatar",
                "m.room.power_levels",
                "m.room.encryption",
            ]),
        ),
        ("setstate", 2) | ("msetstate", 1) => ("state key (- for empty)", Values(&["-"])),
        ("send" | "setstate" | "msend" | "msetstate", _) => ("JSON object", Text),
        ("upload", _) => ("local file path", Text),
        ("download", _) => ("destination path", Text),
        ("copy", 0) => ("clipboard register", Values(&["clipboard"])),
        ("device" | "unverify" | "blacklist", 1) => ("device ID", Text),
        ("verify", 0) => ("user ID or device ID", User),
        ("verify", 1) if first.is_some_and(|value| value.starts_with('@')) => {
            ("device ID or fingerprint", Text)
        }
        ("verify", 1) => ("fingerprint", Text),
        ("verify", 2) if first.is_some_and(|s| s.starts_with('@')) => ("fingerprint", Text),
        ("export" | "export-room" | "import", _) => ("key archive path", Text),
        ("cross-signing", 0) => (
            "cross-signing action",
            Values(&["status", "generate", "self-sign", "fetch", "upload"]),
        ),
        ("cross-signing", 1) if first == Some("fetch") => {
            ("save option", Values(&["--save-to-disk"]))
        }
        ("ssss", 0) => (
            "Secret Storage action",
            Values(&["status", "generate", "set-default"]),
        ),
        ("ssss", 1) if first == Some("generate") => {
            ("default key option", Values(&["--set-default"]))
        }
        ("ssss", 1) if matches!(first, Some("status" | "set-default")) => ("key ID", Text),
        _ => return None,
    };
    Some(Argument { label, kind })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(command: &str, before: &str) -> Option<Kind> {
        argument(command, before).map(|arg| arg.kind)
    }

    #[test]
    fn chat_security_flags_only_follow_the_matching_action() {
        assert_eq!(
            kind("cross-signing", "fetch"),
            Some(Kind::Values(&["--save-to-disk"]))
        );
        assert_eq!(kind("cross-signing", "generate"), None);
        assert_eq!(kind("cross-signing", "fetch --save-to-disk"), None);
        assert_eq!(
            kind("ssss", "generate"),
            Some(Kind::Values(&["--set-default"]))
        );
        assert_eq!(kind("ssss", "set-default"), Some(Kind::Text));
        assert_eq!(kind("ssss", "set-default key-id"), None);
    }

    #[test]
    fn chat_raw_state_layout_accounts_for_an_explicit_room() {
        assert_eq!(kind("setstate", ""), Some(Kind::Room));
        assert_eq!(
            kind("setstate", "!room:example.org m.room.topic"),
            Some(Kind::Values(&["-"]))
        );
        assert_eq!(
            kind("msetstate", "m.room.topic"),
            Some(Kind::Values(&["-"]))
        );
        assert_eq!(
            argument("send", "!room:example.org m.room.message").map(|arg| arg.label),
            Some("JSON object")
        );
        assert_eq!(
            argument("msetstate", "m.room.topic - {\"topic\":").map(|arg| arg.label),
            Some("JSON object")
        );
    }

    #[test]
    fn chat_verify_device_only_form_does_not_offer_a_third_argument() {
        assert_eq!(
            argument("verify", "DEVICE").map(|arg| arg.label),
            Some("fingerprint")
        );
        assert_eq!(kind("verify", "DEVICE fingerprint"), None);
        assert_eq!(
            argument("verify", "@user:example.org DEVICE").map(|arg| arg.label),
            Some("fingerprint")
        );
    }

    #[test]
    fn chat_repeatable_arguments_stay_typed() {
        assert_eq!(
            kind("upgraderoom", "12 @creator:example.org"),
            Some(Kind::User)
        );
        assert_eq!(
            kind("pm", "@first:example.org @second:example.org"),
            Some(Kind::User)
        );
        assert_eq!(
            kind("join", "#room:example.org example.org"),
            Some(Kind::Text)
        );
        assert_eq!(kind("goto", "  $event"), None);
    }
}
