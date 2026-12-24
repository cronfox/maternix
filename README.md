# Maternix

A Matrix client in a native [Tern](https://stencil.so/tern) tab. The Luau plugin adds **Open Matrix** to the command palette; the Rust executable uses `tern-sdk` for the interface and `matrix-rust-sdk` for Matrix.

The Matrix logo is a trademark of [The Matrix.org Foundation](https://matrix.org/). Its use does not imply endorsement or affiliation.

## Install

With Tern 1.0.1 or later, install the executable and plugin directly from GitHub:

```sh
cargo install --locked --git https://github.com/cronfox/maternix
tern plugin install github.com/cronfox/maternix/plugin
```

Both installation methods require a Unix desktop (tested on Linux), Rust 1.96 or later, and SQLite development files. For a local checkout with Tern 0.9.38 or later:

```sh
cargo install --locked --path .
"${TERN_EXE:-tern}" plugin link ./plugin
```

The executable must be on the `PATH` of the pane's login shell. `cargo install` normally puts it in `~/.cargo/bin`. If your pane runs on a different machine, install the executable there too. To install a copy of the plugin instead of a live link, use `tern plugin install ./plugin`.

## Use

1. Run **Open Matrix** from Tern's command palette. For `matrix.org` or another homeserver using Matrix Authentication Service (MAS), select **Sign in with browser**. Enter a Matrix server name or HTTPS homeserver URL; blank selects `matrix.org`. For a server offering password login, enter its homeserver URL, username or Matrix ID, and password, then select **Sign in with password**.
2. Press **Alt+R** to search joined rooms by name or room ID. Use **↑/↓** and **Enter** to open a result, or **Esc** to close the picker. On narrow panes, **Rooms** also takes you back to the room list. Drafts survive room switches.
3. **PgUp** pages up and requests older history if available; **PgDn** only pages down. **Alt+End** returns to the latest messages. **Tab** switches between the composer and timeline. When reading, **↑/↓** select messages; **↑** again on the earliest loaded message also requests older history. **Load earlier** works without a keyboard; scrolling with a wheel or trackpad alone does not request history.
4. Right-click a message and choose **Reply**, or select it with **↑/↓** in the timeline and press **Enter**. **Esc** cancels the reply without clearing the draft. Open **Settings → Send shortcut** to choose **Enter** or **Ctrl+Enter**; **Shift+Enter** always starts a new line. **Send** sits beside the composer. If an outgoing message fails, use **Retry**.
5. Type `/help` for the command list or `/help <command>` for syntax. Commands work in the composer, or in the **Matrix command** field when no room is open. For example, `/join #room:example.org`, `/myroomnick <name>`, `/md **bold**`, `/invite @user:example.org`, and `/goto <Matrix link>`. An empty `/myroomnick` restores the account display name in that room. To send a message beginning with `/`, type `//`. Unknown commands stay in the composer and are not sent.
   Type `/` for the scrollable command catalog with usage and descriptions. Commands and targets known to be outside your permissions are hidden; manually entering them still gets checked. **↑/↓** and **PgUp/PgDn** move through the list; **Tab**, **Enter** or a click inserts a command, and **Esc** dismisses it. With the cursor after a command, **Tab** shows or completes its current argument. Structured parameters offer matching values; free text and paths show guidance without inserting placeholders. Enter still runs a fully typed command. Type `@` in a message to choose a joined member and add a Matrix mention; in a command argument it only inserts the user ID.
6. Formatted Matrix messages display native emphasis, links, lists, quotes and code. Image previews and avatars load automatically. Click a thumbnail to load the original image, click the original to zoom, and press **Esc** to close. For images over Tern's 16 MiB display limit, use `/download`. Downloaded avatars are cached locally across room switches and app restarts. If an avatar cannot be loaded, its initials still show.
7. Click the gear or run `/setting` to open **Settings** over the chat. Press **Esc** or **Close** to return to your draft. To verify this session, choose another device on the same account or accept its request, compare the code on both devices, and confirm only if they match.
8. To retrieve backed-up room keys, enter your existing Matrix recovery key under **Restore encryption keys**. Maternix does not create, replace, or reset your server backup. Messages whose keys are unavailable remain marked as unable to decrypt.

Message times use the pane host's local time zone and Tern's 12-/24-hour preference. If you use a remote pane in a different zone, launch Maternix there with your zone set, for example `TZ=Asia/Shanghai maternix`.

### Images and attachments

With the message field focused, use Tern's **Paste** (Ctrl+Shift+V on Linux, ⌘V on macOS) to add a screenshot or files copied from a file manager. This uses Tern's OSC 5522 paste support. Pasted plain text, including a typed path, stays text. On a remote pane, copied file paths must exist on the pane host. You can paste image data directly.

Attachments stay in that room's draft until you press **Send**. Remove a file with **×**, or add more (up to 16 files, 64 MiB total). Images up to Tern's 16 MiB blob limit can show a thumbnail. Draft thumbnails go to Tern's blob cache even if you remove them without sending. Matrix receives one message per file. Text is the first file's caption, not a slash command; replies apply to all files. If queueing fails, only the unsent files remain in the draft. `/upload <path>` still sends a single file directly.

### Slash command compatibility

The command list combines [Element Web/Desktop v1.12.36](https://github.com/element-hq/element-web/tree/v1.12.36/apps/web/src/slash-commands), [Nheko](https://github.com/Nheko-Reborn/nheko/wiki/Commands), and [gomuks TUI](https://docs.mau.fi/gomuks/commands.html) conventions. Element syntax takes precedence where they differ. For `/reply`, `/react`, `/edit`, `/redact`, `/copy`, and `/download`, select the message with **Tab**, then **↑/↓**, and return to the composer with **Tab**. **Alt+End** returns from a permalink's timeline to live chat.

`/toggle` supports `images`, `markdown`, and the wide `rooms` sidebar for the current session. `/open` offers a link for a downloaded PNG, JPEG, GIF, or WebP; it does not launch arbitrary files. `/addwidget` adds room widget metadata but does not embed the widget in Tern. `/rageshake` shows local diagnostics without uploading them. Message effects are sent to compatible clients; Maternix does not animate them. Calls and gomuks Go profiles/traces are not available.

Key archives require a separate masked passphrase. `/cs generate` and `/ssss set-default` never replace an existing identity or default storage key. `/cs fetch` requires `--save-to-disk`; `/unverify` clears local trust, not cross-signatures or blacklisting.

### Browser sign-in from a remote pane

Ctrl-click **Open Matrix authorization** (⌘-click on macOS) and approve in your browser. If the browser cannot load the `127.0.0.1` callback, copy the **entire address** from its address bar, paste it into **Callback address** in the Matrix pane, and select **Complete sign-in**. Paste it only into the pane that started the sign-in. The callback expires after ten minutes; **Cancel** invalidates the local attempt.

For automatic forwarding on macOS, optionally install [Remote Open](https://github.com/LoneExile/tern-remote-open) in **local** Tern (`tern plugin install github.com/LoneExile/tern-remote-open`). If the remote host is attached in Tern and reachable over SSH without prompts, ⌘-click the authorization link in the remote Matrix pane so Remote Open can forward its callback port. Set Tern's link target to **Browser** to use your external browser for OAuth. If forwarding is unavailable, paste the callback instead.

Maternix reopens the same Matrix device on the next launch. One tab can use the profile at a time. The local app data on the pane host contains the access token, Matrix state and encryption keys; treat it as sensitive. It does not persist the password or recovery key, and does not enable Tern Surface Protocol recording. Image previews are sent to Tern, which can cache these blobs even for encrypted rooms. Use Maternix only on a trusted pane host and Tern device.
