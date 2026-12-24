use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    future::IntoFuture,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use anyhow::Context;
use futures_util::StreamExt;
use imbl::Vector;
use matrix_sdk::room::edit::EditedContent;
use matrix_sdk::sync::State as SyncState;
use matrix_sdk::{
    Client, RoomMemberships, RoomState, SessionChange,
    config::SyncSettings,
    deserialized_responses::TimelineEvent,
    media::{
        MediaFormat, MediaRequestParameters, MediaRetentionPolicy, MediaThumbnailSettings,
        store::IgnoreMediaRetentionPolicy,
    },
    ruma::{
        MilliSecondsSinceUnixEpoch, MxcUri, OwnedEventId, OwnedMxcUri, OwnedRoomId, RoomId, UserId,
        api::{client::filter::FilterDefinition, error::ErrorKind},
        events::Mentions,
        events::room::{
            MediaSource,
            message::{
                FormattedBody, ImageMessageEventContent, MessageType, RoomMessageEventContent,
                RoomMessageEventContentWithoutRelation,
            },
        },
        serde::Raw,
    },
};
use matrix_sdk_ui::timeline::{
    EventSendState, EventTimelineItem, Profile as SenderProfile, RoomExt, SendTarget, Timeline,
    TimelineDetails, TimelineEventFocusThreadMode, TimelineEventItemId, TimelineFocus,
    TimelineItem,
};
use tern_sdk::term::Waker;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::{sleep, timeout},
};
use zeroize::Zeroizing;

use crate::{
    attachments::{self, Attachment, Batch},
    oauth, preview,
    slash::{self, Effect, Invocation},
    slash_permissions::{self, RoomPermissions},
    store::{AuthMethod, Profile},
    verification,
};

const PREVIEW_CONCURRENCY: usize = 3;
const MEDIA_CACHE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    pub room: OwnedRoomId,
    pub generation: u64,
}

#[derive(PartialEq, Eq)]
pub(crate) struct Room {
    pub id: OwnedRoomId,
    pub name: String,
    pub direct: bool,
    pub avatar: Option<OwnedMxcUri>,
}

impl Room {
    pub(crate) fn category(&self) -> &'static str {
        if self.direct { "DM" } else { "Group" }
    }
}

pub(crate) type Entries = Vector<Arc<TimelineItem>>;

pub(crate) struct Entry<'a> {
    pub event: &'a EventTimelineItem,
    pub key: &'a str,
    pub sender: &'a str,
    pub name: &'a str,
    pub avatar: Option<&'a MxcUri>,
    pub timestamp: u64,
    pub body: &'a str,
    pub formatted: Option<&'a FormattedBody>,
    pub image: Option<&'a ImageMessageEventContent>,
    pub state: &'static str,
    pub failed: Option<TimelineEventItemId>,
}

pub(crate) struct Preview {
    pub data: Vec<u8>,
    pub mime: &'static str,
    pub original: bool,
}

pub(crate) enum PreviewKey {
    Image(String, OwnedMxcUri),
    Avatar(OwnedMxcUri),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Connection {
    Syncing,
    Online,
    Offline,
}

pub(crate) enum Command {
    Login {
        homeserver: String,
        username: String,
        password: Zeroizing<String>,
    },
    BrowserLogin(String),
    BrowserCallback(Zeroizing<String>),
    BrowserCancel,
    Restore,
    Open(Selection, Option<OwnedEventId>),
    ReadFiles(OwnedRoomId, Vec<PathBuf>, usize),
    Upload(Selection, Box<Batch>),
    Original(
        MediaRequestParameters,
        oneshot::Sender<Result<Preview, &'static str>>,
    ),
    OpenAttachment(
        Selection,
        OwnedEventId,
        oneshot::Sender<Result<crate::slash_messages::Downloaded, String>>,
    ),
    ShowAttachment(Selection, crate::slash_messages::Downloaded),
    Send(
        Selection,
        String,
        Option<OwnedEventId>,
        bool,
        Option<Mentions>,
    ),
    EditMessage(Selection, OwnedEventId, String),
    Redact(Selection, OwnedEventId),
    RawEvent(
        OwnedRoomId,
        OwnedEventId,
        oneshot::Sender<Result<String, &'static str>>,
    ),
    Slash(Option<Selection>, Invocation),
    Read(Selection, OwnedEventId),
    History(Selection),
    RetrySend(Selection, TimelineEventItemId),
    Members(Selection),
}

pub(crate) enum Event {
    Login {
        error: Option<String>,
        retry_restore: bool,
        prefill: Option<(String, String)>,
        reauth: Option<AuthMethod>,
    },
    BrowserLink(url::Url),
    BrowserRejected(String),
    BrowserFinishing,
    Ready {
        user: String,
        security: mpsc::Sender<verification::Command>,
        security_state: watch::Receiver<verification::Snapshot>,
    },
    Connection(Connection),
    Rooms(Arc<Vec<Room>>),
    RoomAvatar(OwnedMxcUri, Preview, OwnedSemaphorePermit),
    Notification(OwnedRoomId, crate::notification::Notification),
    Timeline(Selection, Entries),
    Members(Selection, Vec<crate::completion::Member>),
    SlashPermissions(Selection, Option<RoomPermissions>),
    Preview(Selection, PreviewKey, Option<Preview>, OwnedSemaphorePermit),
    OpenFailed(Selection),
    AttachmentOpenFailed(Selection),
    QueueFailed(OwnedRoomId, bool),
    Sent(OwnedRoomId, bool),
    Redacted(Selection, Result<(), &'static str>),
    FilesRead(OwnedRoomId, Result<Vec<Attachment>, String>),
    Uploaded(OwnedRoomId, usize),
    Slash(Option<Selection>, Result<Effect, String>),
    Receipt(Selection, OwnedEventId, bool),
    History(Selection, Result<bool, &'static str>),
    RetryFailed(Selection),
}

#[derive(Clone)]
struct Updates {
    tx: mpsc::UnboundedSender<Event>,
    wake: Waker,
    images: bool,
    avatars: bool,
    media_budget: Arc<MediaBudget>,
}

impl Updates {
    fn post(&self, event: Event) {
        if self.tx.send(event).is_ok() {
            self.wake.wake();
        }
    }
}

pub(crate) fn start(
    profile: Arc<Profile>,
    wake: Waker,
    images: bool,
    avatars: bool,
) -> (mpsc::Sender<Command>, mpsc::UnboundedReceiver<Event>) {
    let (commands, rx) = mpsc::channel(32);
    let (tx, events) = mpsc::unbounded_channel();
    tokio::spawn(run(
        profile,
        rx,
        Updates {
            tx,
            wake,
            images,
            avatars,
            media_budget: Arc::new(MediaBudget {
                permits: Arc::new(Semaphore::new(PREVIEW_CONCURRENCY)),
                avatars: Default::default(),
            }),
        },
    ));
    (commands, events)
}

async fn run(profile: Arc<Profile>, mut commands: mpsc::Receiver<Command>, updates: Updates) {
    let mut restore = true;
    let mut reauth = None;
    loop {
        let first = if restore {
            restore = false;
            profile.restore().await
        } else {
            match commands.recv().await {
                Some(Command::Restore) => profile.restore().await,
                Some(Command::BrowserLogin(homeserver)) if reauth != Some(AuthMethod::Password) => {
                    browser_login(
                        &profile,
                        &homeserver,
                        reauth.is_some(),
                        &mut commands,
                        &updates,
                    )
                    .await
                }
                Some(Command::Login {
                    homeserver,
                    username,
                    password,
                }) if reauth != Some(AuthMethod::Browser) => profile
                    .login(&homeserver, &username, &password, reauth.is_some())
                    .await
                    .map(Some),
                Some(_) => continue,
                None => break,
            }
        };
        let client = match first {
            Ok(Some(client)) => client,
            Ok(None) => {
                updates.post(Event::Login {
                    error: None,
                    retry_restore: false,
                    prefill: None,
                    reauth,
                });
                continue;
            }
            Err(error) => {
                updates.post(Event::Login {
                    error: Some(error.to_string()),
                    retry_restore: reauth.is_none(),
                    prefill: None,
                    reauth,
                });
                continue;
            }
        };
        let prefill = (
            client.homeserver().to_string(),
            client.user_id().expect("authenticated").to_string(),
        );
        let method = if client.oauth().full_session().is_some() {
            AuthMethod::Browser
        } else {
            AuthMethod::Password
        };
        match connected(client, &profile, &mut commands, &updates).await {
            Disconnect::Closed => break,
            Disconnect::SignedOut => {
                reauth = None;
                updates.post(Event::Login {
                    error: profile
                        .discard_revoked_device()
                        .err()
                        .map(|error| error.to_string()),
                    retry_restore: false,
                    prefill: Some(prefill),
                    reauth,
                });
            }
            Disconnect::Expired { soft } => {
                reauth = soft.then_some(method);
                let error = if soft {
                    "Sign in again to keep using this Matrix device.".into()
                } else {
                    match profile.discard_revoked_device() {
                        Ok(()) => "This Matrix session was revoked. Sign in again.".into(),
                        Err(e) => e.to_string(),
                    }
                };
                updates.post(Event::Login {
                    error: Some(error),
                    retry_restore: false,
                    prefill: Some(prefill),
                    reauth,
                });
            }
        }
    }
}

async fn wait_browser_cancel(commands: &mut mpsc::Receiver<Command>) {
    loop {
        match commands.recv().await {
            None | Some(Command::BrowserCancel) => return,
            _ => (),
        }
    }
}

async fn browser_login(
    profile: &Arc<Profile>,
    homeserver: &str,
    reuse: bool,
    commands: &mut mpsc::Receiver<Command>,
    updates: &Updates,
) -> anyhow::Result<Option<Client>> {
    let setup = async {
        let device = profile.browser_device(homeserver, reuse).await?;
        let attempt = oauth::start(&device).await?;
        anyhow::Ok((device, attempt))
    };
    let (
        device,
        oauth::Attempt {
            authorization,
            redirect,
            listener,
        },
    ) = tokio::select! {
        _ = wait_browser_cancel(commands) => return Ok(None),
        result = timeout(Duration::from_secs(40), setup) => {
            result.map_err(|_| anyhow::anyhow!("preparing browser sign-in timed out"))??
        }
    };
    updates.post(Event::BrowserLink(authorization.url));
    let state = authorization.state.secret();
    let mut listener = listener.into_future();
    let mut listening = true;
    let expiry = sleep(Duration::from_secs(600));
    tokio::pin!(expiry);
    let query = loop {
        tokio::select! {
            _ = &mut expiry => {
                device.client.oauth().abort_login(&authorization.state).await;
                anyhow::bail!("browser sign-in expired; start again");
            }
            command = commands.recv() => match command {
                Some(Command::BrowserCallback(callback)) => match oauth::callback_query(&callback, &redirect, state) {
                    Ok(query) => break query,
                    Err(error) => updates.post(Event::BrowserRejected(error.to_string())),
                },
                None | Some(Command::BrowserCancel) => {
                    device.client.oauth().abort_login(&authorization.state).await;
                    return Ok(None);
                }
                _ => (),
            },
            query = listener.as_mut(), if listening => {
                listening = false;
                if let Some(query) = query {
                    let query = Zeroizing::new(query.0);
                    if oauth::matches_attempt(&query, state) {
                        break query;
                    }
                }
            }
        }
    };
    drop(listener);
    updates.post(Event::BrowserFinishing);
    timeout(Duration::from_secs(45), oauth::finish(&device, query))
        .await
        .map_err(|_| anyhow::anyhow!("finishing browser sign-in timed out"))??;
    device.save(profile).map(Some)
}

struct Active {
    selection: Selection,
    timeline: Arc<Timeline>,
    watcher: JoinHandle<()>,
    permissions_encryption: Option<bool>,
}

impl Drop for Active {
    fn drop(&mut self) {
        self.watcher.abort();
    }
}

enum Disconnect {
    Closed,
    SignedOut,
    Expired { soft: bool },
}

async fn connected(
    client: Client,
    profile: &Arc<Profile>,
    commands: &mut mpsc::Receiver<Command>,
    updates: &Updates,
) -> Disconnect {
    let own_user = client
        .user_id()
        .expect("authenticated Matrix client")
        .to_owned();
    let mut session_changes = client.subscribe_to_session_changes();
    let mut send_failures = client.send_queue().subscribe_errors();
    let trust_gate = Arc::new(tokio::sync::Mutex::new(()));
    let (security, security_state) =
        verification::spawn(client.clone(), updates.wake.clone(), trust_gate.clone());
    updates.post(Event::Ready {
        user: own_user.to_string(),
        security,
        security_state,
    });
    if updates.avatars {
        let policy = MediaRetentionPolicy::default()
            .with_max_cache_size(Some(MEDIA_CACHE_BYTES))
            .with_max_file_size(Some(preview::MAX_BYTES as u64));
        let _ = client.media().set_media_retention_policy(policy).await;
    }
    let mut connection = Connection::Syncing;
    let mut notifications = crate::notification::Notifications::default();
    let mut room_list = RoomList::default();
    update_rooms(&client, &mut room_list, updates).await;

    let filter = FilterDefinition::with_lazy_loading();
    let stream = client
        .sync_stream(SyncSettings::default().filter(filter.into()))
        .await;
    tokio::pin!(stream);
    let mut active: Option<Active> = None;
    let mut work = JoinSet::new();
    let mut slash_work = JoinSet::new();
    loop {
        tokio::select! {
            change = session_changes.recv() => {
                if let Ok(SessionChange::UnknownToken(data)) = change {
                    return Disconnect::Expired { soft: data.soft_logout };
                }
            }
            preview = room_list.avatars.next(&client, updates), if !room_list.avatars.pending.is_empty() => {
                if let Some(event) = preview {
                    updates.post(event);
                }
            }
            failure = send_failures.recv() => {
                if let Ok(failure) = failure {
                    updates.post(Event::QueueFailed(failure.room_id, failure.is_recoverable));
                }
            }
            Some(result) = stream.next() => {
                let next = match result {
                    Ok(sync) => {
                        if let Some(active) = &mut active {
                            let id = &active.selection.room;
                            if sync.rooms.left.contains_key(id)
                                || sync.rooms.invited.contains_key(id)
                                || sync.rooms.knocked.contains_key(id)
                            {
                                active.permissions_encryption = None;
                                updates.post(Event::SlashPermissions(active.selection.clone(), None));
                            } else if let Some(room_update) = sync.rooms.joined.get(id)
                                && let Some(room) = client.get_room(id)
                            {
                                let encryption = RoomPermissions::cached_encryption(&room);
                                if active.permissions_encryption != encryption
                                    || room_update.timeline.limited
                                    || affects_slash_permissions(&room_update.state, &room_update.timeline, &own_user)
                                {
                                    active.permissions_encryption = encryption;
                                    updates.post(Event::SlashPermissions(
                                        active.selection.clone(),
                                        RoomPermissions::from_room(&room).await,
                                    ));
                                }
                            }
                        }
                        if room_list.changed(&sync) || connection != Connection::Online {
                            update_rooms(&client, &mut room_list, updates).await;
                        }
                        notifications.receive(
                            &sync,
                            &own_user,
                            |id| client.get_room(id).and_then(|room| RoomPermissions::cached_encryption(&room)),
                            |id, message| updates.post(Event::Notification(id.to_owned(), message)),
                        );
                        Connection::Online
                    }
                    Err(error) => match error.client_api_error_kind() {
                        Some(ErrorKind::UnknownToken(data)) => return Disconnect::Expired { soft: data.soft_logout },
                        _ => Connection::Offline,
                    },
                };
                if next != connection {
                    connection = next;
                    updates.post(Event::Connection(next));
                }
            }
            command = commands.recv() => match command {
                Some(Command::Open(selection, target)) => {
                    active = None;
                    let Some(room) = client.get_room(&selection.room).filter(|r| r.state() == RoomState::Joined) else {
                        updates.post(Event::OpenFailed(selection));
                        continue;
                    };
                    let mut builder = room.timeline_builder().track_read_marker_and_receipts(
                        matrix_sdk_ui::timeline::TimelineReadReceiptTracking::MessageLikeEvents,
                    );
                    if let Some(target) = target {
                        builder = builder.with_focus(TimelineFocus::Event {
                            target,
                            num_context_events: 20,
                            thread_mode: TimelineEventFocusThreadMode::Automatic { hide_threaded_events: false },
                        });
                    }
                    let Ok(timeline) = builder.build().await else {
                        updates.post(Event::OpenFailed(selection));
                        continue;
                    };
                    let timeline = Arc::new(timeline);
                    let watcher = tokio::spawn(watch_timeline(
                        timeline.clone(), selection.clone(), updates.clone(), client.clone(),
                    ));
                    updates.post(Event::SlashPermissions(selection.clone(), RoomPermissions::from_room(&room).await));
                    let permissions_encryption = RoomPermissions::cached_encryption(&room);
                    active = Some(Active { selection, timeline, watcher, permissions_encryption });
                }
                Some(Command::RawEvent(room, event, mut reply)) => {
                    let client = client.clone();
                    let wake = updates.wake.clone();
                    work.spawn(async move {
                        tokio::select! {
                            _ = reply.closed() => (),
                            result = crate::raw_event::fetch(&client, &room, &event) => {
                                if reply.send(result).is_ok() {
                                    wake.wake();
                                }
                            }
                        }
                    });
                }
                Some(Command::OpenAttachment(selection, event, mut reply)) => {
                    let timeline = active.as_ref().filter(|a| a.selection == selection).map(|a| a.timeline.clone());
                    let client = client.clone();
                    let wake = updates.wake.clone();
                    work.spawn(async move {
                        let result = match timeline {
                            Some(timeline) if timeline.room().state() == RoomState::Joined => {
                                tokio::select! {
                                    biased;
                                    _ = reply.closed() => return,
                                    result = crate::slash_messages::download_for_open(&client, &timeline, &event) =>
                                        result.map_err(|error| error.to_string()),
                                }
                            }
                            _ => Err("The room timeline is no longer open.".into()),
                        };
                        if reply.send(result).is_ok() {
                            wake.wake();
                        }
                    });
                }
                Some(Command::ShowAttachment(selection, file)) => {
                    if active.as_ref().is_some_and(|a| a.selection == selection) {
                        let updates = updates.clone();
                        work.spawn(async move {
                            let tern = std::env::var_os("TERN_EXE").filter(|path| !path.is_empty())
                                .unwrap_or_else(|| "tern".into());
                            if file.open_in_tern(std::path::Path::new(&tern)).await.is_err() {
                                updates.post(Event::AttachmentOpenFailed(selection));
                            }
                        });
                    }
                }
                Some(Command::Original(request, mut reply)) => {
                    let client = client.clone();
                    let wake = updates.wake.clone();
                    work.spawn(async move {
                        tokio::select! {
                            _ = reply.closed() => (),
                            result = fetch_original(&client, request) => {
                                if reply.send(result).is_ok() {
                                    wake.wake();
                                }
                            }
                        }
                    });
                }
                Some(Command::Members(selection)) => {
                    let room = client.get_room(&selection.room).filter(|room| room.state() == RoomState::Joined);
                    let updates = updates.clone();
                    work.spawn(async move {
                        let mut members = Vec::new();
                        if let Some(room) = room {
                            let joined = match timeout(Duration::from_secs(10), room.members(RoomMemberships::JOIN)).await {
                                Ok(Ok(joined)) => joined,
                                _ => room.members_no_sync(RoomMemberships::JOIN).await.unwrap_or_default(),
                            };
                            members = joined.iter().map(|member| crate::completion::Member::new(
                                member.user_id().to_owned(), member.name().to_owned(),
                            )).collect();
                            members.sort_unstable_by(|a, b| a.sort_key().cmp(&b.sort_key()));
                        }
                        updates.post(Event::Members(selection, members));
                    });
                }
                Some(Command::ReadFiles(room, paths, remaining)) => {
                    let updates = updates.clone();
                    work.spawn(async move {
                        let files = attachments::read_files(paths, remaining).await.map_err(|e| e.to_string());
                        updates.post(Event::FilesRead(room, files));
                    });
                }
                Some(Command::Upload(selection, batch)) => {
                    let timeline = active.as_ref().filter(|a| a.selection == selection).map(|a| a.timeline.clone());
                    let updates = updates.clone();
                    work.spawn(async move {
                        let queued = match timeline {
                            Some(timeline) if timeline.room().state() == RoomState::Joined => {
                                let permissions = RoomPermissions::from_room(timeline.room()).await;
                                if permissions.is_some_and(|p| p.denial("upload", None, None).is_some()) {
                                    0
                                } else {
                                    batch.enqueue(&timeline).await
                                }
                            }
                            _ => 0,
                        };
                        updates.post(Event::Uploaded(selection.room, queued));
                    });
                }
                Some(Command::Send(selection, body, reply, markdown, mentions)) => {
                    let timeline = active.as_ref().filter(|a| a.selection == selection).map(|a| a.timeline.clone());
                    let updates = updates.clone();
                    work.spawn(async move {
                        let mut content = if markdown {
                            RoomMessageEventContent::text_markdown(body)
                        } else {
                            RoomMessageEventContent::text_plain(body)
                        };
                        if let Some(mentions) = mentions {
                            content = content.add_mentions(mentions);
                        }
                        let ok = match (timeline, reply) {
                            (Some(timeline), Some(event)) => timeline
                                .send_reply(content.into(), event)
                                .await.is_ok(),
                            (Some(timeline), None) => timeline
                                .send(content.into())
                                .await.is_ok(),
                            (None, _) => false,
                        };
                        updates.post(Event::Sent(selection.room, ok));
                    });
                }
                Some(Command::Redact(selection, event)) => {
                    let Some(active) = active.as_ref().filter(|a| a.selection == selection) else {
                        continue;
                    };
                    let timeline = active.timeline.clone();
                    let updates = updates.clone();
                    work.spawn(async move {
                        let result = redact_message(&timeline, &event).await;
                        updates.post(Event::Redacted(selection, result));
                    });
                }
                Some(Command::EditMessage(selection, event, body)) => {
                    let timeline = active.as_ref().filter(|a| a.selection == selection).map(|a| a.timeline.clone());
                    let updates = updates.clone();
                    work.spawn(async move {
                        let ok = if let Some(timeline) = timeline {
                            edit_message(&timeline, event, body).await.is_ok()
                        } else { false };
                        updates.post(Event::Sent(selection.room, ok));
                    });
                }
                Some(Command::Slash(selection, invocation)) if invocation.name == "logout" && invocation.args.trim().is_empty() => {
                    let client = client.clone();
                    slash_work.spawn(async move {
                        let result = client.logout().await.map(|()| Effect::Logout)
                            .map_err(|_| "Could not sign out. Your session was kept.".to_owned());
                        (selection, result)
                    });
                }
                Some(Command::Slash(selection, invocation)) => {
                    let timeline = active.as_ref().filter(|a| Some(&a.selection) == selection.as_ref()).map(|a| a.timeline.clone());
                    let client = client.clone();
                    let trust_gate = trust_gate.clone();
                    let profile = profile.clone();
                    slash_work.spawn(async move {
                        let _trust = match invocation.name {
                            "verify" | "unverify" | "blacklist" => match trust_gate.try_lock() {
                                Ok(guard) => Some(guard),
                                Err(_) => return (selection, Err("Finish or cancel the active verification first.".into())),
                            },
                            _ => None,
                        };
                        let cx = slash::Context {
                            client: &client, room: selection.as_ref().map(|selection| &*selection.room), timeline: timeline.as_deref(),
                            profile: &profile,
                            event: invocation.target.as_deref(), reply: invocation.reply.as_deref(),
                            password: invocation.password.as_deref().map(String::as_str),
                        };
                        if let Some(reason) = slash_permissions::preflight(&cx, invocation.name, &invocation.args).await {
                            return (selection, Err(reason.into()));
                        }
                        let result = slash::execute(&cx, &invocation).await.map_err(|e| e.to_string());
                        (selection, result)
                    });
                }
                Some(Command::Read(selection, event)) => {
                    if let Some(active) = active.as_ref().filter(|a| a.selection == selection) {
                        let timeline = active.timeline.clone();
                        let updates = updates.clone();
                        work.spawn(async move {
                            use ruma::api::client::receipt::create_receipt::v3::ReceiptType;
                            // Pin the receipt to what was rendered, not a newer sync arriving in flight.
                            let success = timeline.send_single_receipt(ReceiptType::Read, event.clone()).await.is_ok();
                            updates.post(Event::Receipt(selection, event, success));
                        });
                    }
                }
                Some(Command::History(selection)) => {
                    if let Some(active) = active.as_ref().filter(|a| a.selection == selection) {
                        let timeline = active.timeline.clone();
                        let updates = updates.clone();
                        work.spawn(async move {
                            let result = timeline.paginate_backwards(30).await.map_err(|_| "Could not load earlier messages.");
                            updates.post(Event::History(selection, result));
                        });
                    }
                }
                Some(Command::RetrySend(selection, item)) => {
                    if let Some(active) = active.as_ref().filter(|a| a.selection == selection) {
                        let timeline = active.timeline.clone();
                        let updates = updates.clone();
                        work.spawn(async move {
                            if !matches!(timeline.retry_send(&item, SendTarget::Event).await, Ok(true)) {
                                updates.post(Event::RetryFailed(selection));
                            }
                        });
                    }
                }
                Some(Command::Login { .. } | Command::Restore | Command::BrowserLogin(_) | Command::BrowserCallback(_) | Command::BrowserCancel) => (),
                None => return Disconnect::Closed,
            },
            Some(Ok((selection, result))) = slash_work.join_next(), if !slash_work.is_empty() => {
                if matches!(result, Ok(Effect::Logout)) {
                    return Disconnect::SignedOut;
                }
                if matches!(result, Ok(Effect::Open { .. })) {
                    update_rooms(&client, &mut room_list, updates).await;
                }
                updates.post(Event::Slash(selection, result));
            }
            _ = work.join_next(), if !work.is_empty() => (),
        }
    }
}

fn affects_slash_permissions(
    state: &SyncState,
    timeline: &matrix_sdk::sync::Timeline,
    own_user: &UserId,
) -> bool {
    #[derive(serde::Deserialize)]
    struct EventFields<'a> {
        #[serde(rename = "type", borrow)]
        kind: Cow<'a, str>,
        #[serde(borrow)]
        state_key: Option<Cow<'a, str>>,
    }

    fn relevant<T>(event: &Raw<T>, own_user: &UserId) -> bool {
        let Ok(fields) = serde_json::from_str::<EventFields<'_>>(event.json().get()) else {
            return false;
        };
        let key = fields.state_key.as_deref();
        match fields.kind.as_ref() {
            "m.room.create" | "m.room.power_levels" | "m.room.encryption" => key == Some(""),
            "m.room.member" => key == Some(own_user.as_str()),
            // Redacting the current power event can change the effective invite level.
            "m.room.redaction" => true,
            _ => false,
        }
    }

    let (SyncState::Before(events) | SyncState::After(events)) = state;
    events.iter().any(|event| relevant(event, own_user))
        || timeline
            .events
            .iter()
            .any(|event| relevant(event.raw(), own_user))
}

async fn redact_message(timeline: &Timeline, event: &ruma::EventId) -> Result<(), &'static str> {
    let room = timeline.room();
    let permissions = RoomPermissions::from_room(room).await;
    let item = timeline
        .item_by_event_id(event)
        .await
        .ok_or("The message is no longer available.")?;
    if !crate::message_action::MessageAction::Delete.allowed(&item, permissions.as_ref()) {
        return Err("This message can no longer be deleted.");
    }
    room.redact(event, None, None)
        .await
        .map(|_| ())
        .map_err(|_| "Could not delete the message.")
}

async fn edit_message(
    timeline: &Timeline,
    event: OwnedEventId,
    body: String,
) -> anyhow::Result<()> {
    let permissions = RoomPermissions::from_room(timeline.room()).await;
    let item = timeline
        .item_by_event_id(&event)
        .await
        .filter(|item| {
            crate::message_action::MessageAction::Edit.allowed(item, permissions.as_ref())
        })
        .context("The message is no longer editable")?;
    let message = item
        .content()
        .as_message()
        .context("Only room messages can be edited here")?;
    let content = match message.msgtype() {
        MessageType::Text(_) => RoomMessageEventContentWithoutRelation::text_plain(body),
        MessageType::Emote(_) => RoomMessageEventContentWithoutRelation::emote_plain(body),
        MessageType::Notice(_) => RoomMessageEventContentWithoutRelation::notice_plain(body),
        _ => anyhow::bail!("This message type cannot be edited here"),
    };
    let content = EditedContent::RoomMessage(content);
    timeline.edit(&item.identifier(), content).await?;
    Ok(())
}

fn message_timestamp(event: &TimelineEvent) -> Option<MilliSecondsSinceUnixEpoch> {
    // Read routing fields only: the body and ciphertext can be large.
    #[derive(serde::Deserialize)]
    struct Envelope<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
        #[serde(borrow)]
        content: Content<'a>,
    }
    #[derive(serde::Deserialize)]
    struct Content<'a> {
        msgtype: Option<&'a str>,
        #[serde(rename = "m.relates_to", borrow)]
        relation: Option<Relation<'a>>,
    }
    #[derive(serde::Deserialize)]
    struct Relation<'a> {
        rel_type: Option<&'a str>,
    }

    let Envelope { kind, content } = serde_json::from_str(event.raw().json().get()).ok()?;
    if !matches!(kind, "m.room.message" | "m.room.encrypted" | "m.sticker")
        || (kind == "m.room.message"
            && matches!(content.msgtype, None | Some("m.key.verification.request")))
        || matches!(
            content.relation.and_then(|rel| rel.rel_type),
            Some("m.replace" | "m.annotation")
        )
    {
        return None;
    }
    event.timestamp()
}

#[derive(Default)]
struct RoomList {
    previous: Option<Arc<Vec<Room>>>,
    latest: HashMap<OwnedRoomId, MilliSecondsSinceUnixEpoch>,
    direct_avatars: HashMap<OwnedRoomId, Option<OwnedMxcUri>>,
    avatars: RoomAvatars,
}

impl RoomList {
    fn record(&mut self, id: &RoomId, events: &[TimelineEvent]) {
        if let Some(time) = events.iter().filter_map(message_timestamp).max() {
            if let Some(previous) = self.latest.get_mut(id) {
                *previous = (*previous).max(time);
            } else {
                self.latest.insert(id.to_owned(), time);
            }
        }
    }

    fn sort(&self, rooms: &mut [Room]) {
        rooms.sort_unstable_by(|a, b| {
            self.latest
                .get(&b.id)
                .cmp(&self.latest.get(&a.id))
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.id.cmp(&b.id))
        });
    }

    fn changed(&mut self, sync: &matrix_sdk::sync::SyncResponse) -> bool {
        let direct_changed = sync
            .account_data
            .iter()
            .any(|event| matches!(event.get_field::<&str>("type"), Ok(Some("m.direct"))));
        if direct_changed {
            self.direct_avatars.clear();
        }

        // Avoid an SDK member-store query per DM on every message or receipt.
        for id in sync
            .rooms
            .left
            .keys()
            .chain(sync.rooms.invited.keys())
            .chain(sync.rooms.knocked.keys())
        {
            self.direct_avatars.remove(id);
            self.latest.remove(id);
        }
        for (id, update) in &sync.rooms.joined {
            self.record(id, &update.timeline.events);
            if !self.direct_avatars.contains_key(id) {
                continue;
            }
            let (SyncState::Before(state) | SyncState::After(state)) = &update.state;
            if !state.is_empty()
                || update.timeline.limited
                || update
                    .avatar_changes
                    .as_ref()
                    .is_some_and(|changes| !changes.is_empty())
                || update.timeline.events.iter().any(|event| {
                    matches!(
                        event.raw().get_field::<&str>("type"),
                        Ok(Some("m.room.member" | "m.room.redaction"))
                    )
                })
            {
                self.direct_avatars.remove(id);
            }
        }
        direct_changed || !sync.rooms.is_empty()
    }

    async fn partner_avatar(&mut self, room: &matrix_sdk::Room) -> Option<OwnedMxcUri> {
        if let Some(avatar) = self.direct_avatars.get(room.room_id()) {
            return avatar.clone();
        }
        let partner = room.direct_targets().into_iter().next()?.into_user_id()?;
        let avatar = room
            .get_member_no_sync(&partner)
            .await
            .ok()?
            .filter(|member| {
                !member.is_account_user() && RoomMemberships::ACTIVE.matches(member.membership())
            })
            .and_then(|member| member.avatar_url().map(ToOwned::to_owned));
        self.direct_avatars
            .insert(room.room_id().to_owned(), avatar.clone());
        avatar
    }
}

async fn update_rooms(client: &Client, list: &mut RoomList, updates: &Updates) {
    let mut rooms = Vec::new();
    for room in client.joined_rooms().into_iter().filter(|r| !r.is_space()) {
        // Restored sessions resume /sync from a token. Quiet rooms may not
        // appear in the next batch, so seed their order from the local cache.
        if list.previous.is_none()
            && let Some(cache) = client.event_cache()
            && let Ok((cached, _)) = cache.room(room.room_id()).await
            && let Ok(events) = cached.events().await
        {
            list.record(room.room_id(), &events);
        }
        let name = match room.cached_display_name() {
            Some(name) => Some(name),
            None => room.display_name().await.ok(),
        };
        let targets = room.direct_targets_length();
        let mut avatar = room.avatar_url();
        if updates.avatars && avatar.is_none() && targets == 1 {
            avatar = list.partner_avatar(&room).await;
        }
        rooms.push(Room {
            id: room.room_id().to_owned(),
            name: name.map_or_else(|| room.room_id().to_string(), |name| name.to_string()),
            direct: targets > 0,
            avatar,
        });
    }
    list.sort(&mut rooms);
    if list.previous.as_deref() != Some(&rooms) {
        if updates.avatars {
            list.avatars
                .update(rooms.iter().filter_map(|room| room.avatar.as_ref()));
        }
        let rooms = Arc::new(rooms);
        list.previous = Some(rooms.clone());
        updates.post(Event::Rooms(rooms));
    }
}

type PreviewResult = (PreviewKey, Option<Preview>, OwnedSemaphorePermit);

#[derive(Default)]
struct RoomAvatars {
    known: HashSet<OwnedMxcUri>,
    pending: VecDeque<OwnedMxcUri>,
    download: Option<futures_util::future::BoxFuture<'static, PreviewResult>>,
}

impl RoomAvatars {
    fn update<'a>(&mut self, avatars: impl IntoIterator<Item = &'a OwnedMxcUri>) {
        let mut known = HashSet::new();
        for uri in avatars {
            if known.insert(uri.clone()) && !self.known.contains(uri) {
                self.pending.push_back(uri.clone());
            }
        }
        // The active future belongs to the front URI. Dropping it cancels a
        // removed avatar immediately, including a wait on the media budget.
        if self.pending.front().is_some_and(|uri| !known.contains(uri)) {
            self.download = None;
        }
        self.pending.retain(|uri| known.contains(uri));
        self.known = known;
    }

    // One background transfer leaves budget for the active timeline. Keep
    // the future across select! iterations, but never across a logout.
    async fn next(&mut self, client: &Client, updates: &Updates) -> Option<Event> {
        let uri = self.pending.front()?;
        let download = self.download.get_or_insert_with(|| {
            Box::pin(limited_preview(
                client.clone(),
                updates.media_budget.clone(),
                PreviewKey::Avatar(uri.clone()),
                avatar_requests(uri),
            ))
        });
        let (_, preview, permit) = download.await;
        self.download = None;
        let uri = self.pending.pop_front()?;
        Some(Event::RoomAvatar(uri, preview?, permit))
    }
}

struct MediaBudget {
    permits: Arc<Semaphore>,
    avatars: std::sync::Mutex<HashMap<OwnedMxcUri, Arc<tokio::sync::Mutex<()>>>>,
}

impl MediaBudget {
    // A DM partner's photo can also be requested by the timeline. Let
    // concurrent readers of the same URI see the first one's cache write.
    fn avatar_lock(&self, uri: &MxcUri) -> Arc<tokio::sync::Mutex<()>> {
        let mut active = self.avatars.lock().expect("avatar locks poisoned");
        active.retain(|_, lock| Arc::strong_count(lock) > 1);
        active.entry(uri.to_owned()).or_default().clone()
    }
}

async fn limited_preview(
    client: Client,
    budget: Arc<MediaBudget>,
    key: PreviewKey,
    requests: [Option<MediaRequestParameters>; 2],
) -> PreviewResult {
    let _avatar = match &key {
        PreviewKey::Avatar(uri) => Some(budget.avatar_lock(uri).lock_owned().await),
        PreviewKey::Image(..) => None,
    };
    // Keep the permit in the event until Tern consumes or discards it.
    let permit = budget
        .permits
        .clone()
        .acquire_owned()
        .await
        .expect("media budget is never closed");
    let preview = timeout(
        Duration::from_secs(20),
        fetch_preview(&client, requests, &key),
    )
    .await
    .ok()
    .flatten();
    (key, preview, permit)
}

fn avatar_requests(uri: &MxcUri) -> [Option<MediaRequestParameters>; 2] {
    [
        Some(thumbnail(uri.to_owned(), 96)),
        Some(MediaRequestParameters {
            source: MediaSource::Plain(uri.to_owned()),
            format: MediaFormat::File,
        }),
    ]
}

async fn watch_timeline(
    timeline: Arc<Timeline>,
    selection: Selection,
    updates: Updates,
    client: Client,
) {
    let (mut items, stream) = timeline.subscribe().await;
    tokio::pin!(stream);
    let mut images = HashMap::new();
    let mut avatars = HashSet::new();
    let mut pending = VecDeque::new();
    let mut work = JoinSet::new();
    let mut members = JoinSet::new();
    let mut fetched_members = false;
    let mut changed = true;
    loop {
        if changed {
            updates.post(Event::Timeline(selection.clone(), items.clone()));
            if updates.images || updates.avatars {
                for item in items.iter().rev() {
                    let Some(entry) = entry(item) else { continue };
                    if updates.images
                        && let Some(image) = entry.image
                    {
                        let uri = preview::uri(&image.source);
                        if !images
                            .get(entry.key)
                            .is_some_and(|previous: &OwnedMxcUri| previous.as_str() == uri.as_str())
                        {
                            images.insert(entry.key.to_owned(), uri.to_owned());
                            pending.push_back((
                                PreviewKey::Image(entry.key.to_owned(), uri.to_owned()),
                                image_requests(image),
                            ));
                        }
                    }
                    if updates.avatars {
                        if let Some(uri) = entry.avatar {
                            if !avatars.contains(uri) {
                                avatars.insert(uri.to_owned());
                                pending.push_back((
                                    PreviewKey::Avatar(uri.to_owned()),
                                    avatar_requests(uri),
                                ));
                            }
                        } else if !fetched_members
                            && item.as_event().is_some_and(|item| {
                                matches!(item.sender_profile(), TimelineDetails::Unavailable)
                            })
                        {
                            fetched_members = true;
                            let timeline = timeline.clone();
                            members.spawn(async move { timeline.fetch_members().await });
                        }
                    }
                }
            }
            changed = false;
        }
        while work.len() < PREVIEW_CONCURRENCY {
            let Some((key, requests)) = pending.pop_front() else {
                break;
            };
            work.spawn(limited_preview(
                client.clone(),
                updates.media_budget.clone(),
                key,
                requests,
            ));
        }
        tokio::select! {
            diffs = stream.next() => {
                let Some(diffs) = diffs else { break };
                for diff in diffs {
                    diff.apply(&mut items);
                }
                changed = true;
            }
            result = work.join_next(), if !work.is_empty() => {
                if let Some(Ok((key, preview, permit))) = result {
                    updates.post(Event::Preview(selection.clone(), key, preview, permit));
                }
            }
            _ = members.join_next(), if !members.is_empty() => (),
        }
    }
}

fn thumbnail(uri: OwnedMxcUri, side: u32) -> MediaRequestParameters {
    MediaRequestParameters {
        source: MediaSource::Plain(uri),
        format: MediaFormat::Thumbnail(MediaThumbnailSettings::new(side.into(), side.into())),
    }
}

fn image_requests(image: &ImageMessageEventContent) -> [Option<MediaRequestParameters>; 2] {
    let info = image.info.as_deref();
    let thumb = match (
        info.and_then(|i| i.thumbnail_source.as_ref()),
        &image.source,
    ) {
        (Some(source), _) => Some(MediaRequestParameters {
            source: source.clone(),
            format: MediaFormat::File,
        }),
        (None, MediaSource::Plain(uri)) => Some(thumbnail(uri.clone(), 640)),
        _ => None,
    };
    let original = (!info
        .and_then(|i| i.size)
        .is_some_and(|size| u64::from(size) > preview::MAX_BYTES as u64))
    .then(|| original_request(image));
    [thumb, original]
}

pub(crate) fn original_request(image: &ImageMessageEventContent) -> MediaRequestParameters {
    MediaRequestParameters {
        source: image.source.clone(),
        format: MediaFormat::File,
    }
}

async fn fetch_original(
    client: &Client,
    request: MediaRequestParameters,
) -> Result<Preview, &'static str> {
    use preview::DownloadError;

    if preview::uri(&request.source)
        .server_name()
        .is_ok_and(|server| server == "send-queue.localhost")
    {
        return Err("Try again after this image has been sent.");
    }
    let data = timeout(
        Duration::from_secs(60),
        preview::download_bounded(client, &request, tern_sdk::wire::MAX_BLOB),
    )
    .await
    .map_err(|_| "The original image download timed out.")?
    .map_err(|error| match error {
        DownloadError::TooLarge => "Image exceeds Tern’s 16 MiB limit. Use /download to save it.",
        DownloadError::Unavailable => "Could not download the original image.",
        DownloadError::InvalidCiphertext => "Could not verify the encrypted image.",
    })?;
    let mime = raster_mime(&data).ok_or("Unsupported image format. Use /download to save it.")?;
    Ok(Preview {
        data,
        mime,
        original: true,
    })
}

async fn fetch_preview(
    client: &Client,
    requests: [Option<MediaRequestParameters>; 2],
    key: &PreviewKey,
) -> Option<Preview> {
    // Local echoes use private send-queue URIs; never request them from the homeserver.
    let local = matches!(key, PreviewKey::Image(_, uri)
        if uri.server_name().is_ok_and(|name| name == "send-queue.localhost"));
    let store = (local || matches!(key, PreviewKey::Avatar(_))).then(|| client.media_store());
    if let Some(store) = store
        && let Ok(cache) = store.lock().await
    {
        // A cached original also satisfies the avatar: don't retry a missing thumbnail.
        for request in requests.iter().flatten() {
            if let Ok(Some(data)) = cache.get_media_content(request).await
                && data.len() <= preview::MAX_BYTES
                && let Some(mime) = raster_mime(&data)
            {
                return Some(Preview {
                    data,
                    mime,
                    original: local && matches!(request.format, MediaFormat::File),
                });
            }
        }
    }
    if local {
        return None;
    }
    for request in requests.into_iter().flatten() {
        if let Some(data) = preview::download(client, &request).await
            && let Some(mime) = raster_mime(&data)
        {
            if let Some(store) = store
                && let Ok(cache) = store.lock().await
            {
                let _ = cache
                    .add_media_content(&request, data.clone(), IgnoreMediaRetentionPolicy::No)
                    .await;
            }
            // A sender-provided thumbnail is itself a File, but has a different MXC URI.
            let original = matches!(key, PreviewKey::Image(_, uri)
                if matches!(request.format, MediaFormat::File) && preview::uri(&request.source) == &**uri);
            return Some(Preview {
                data,
                mime,
                original,
            });
        }
    }
    None
}

pub(crate) fn raster_mime(data: &[u8]) -> Option<&'static str> {
    match data {
        [137, b'P', b'N', b'G', 13, 10, 26, 10, ..] => Some("image/png"),
        [255, 216, 255, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some("image/gif"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some("image/webp"),
        _ => None,
    }
}

fn sender_profile(item: &EventTimelineItem) -> Option<&SenderProfile> {
    match item.sender_profile() {
        TimelineDetails::Ready(profile) => Some(profile),
        _ => None,
    }
}

pub(crate) fn image(item: &TimelineItem) -> Option<&ImageMessageEventContent> {
    match item.as_event()?.content().as_message()?.msgtype() {
        MessageType::Image(image) => Some(image),
        _ => None,
    }
}

pub(crate) fn excerpt(body: &str) -> String {
    let line = body
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim();
    if let Some((end, _)) = line.char_indices().nth(120) {
        format!("{}…", &line[..end])
    } else {
        line.to_owned()
    }
}

pub(crate) fn entry(item: &TimelineItem) -> Option<Entry<'_>> {
    let event = item.as_event()?;
    let content = event.content();
    let formatted = match content.as_message().map(|message| message.msgtype()) {
        Some(MessageType::Text(message)) => message.formatted.as_ref(),
        Some(MessageType::Notice(message)) => message.formatted.as_ref(),
        Some(MessageType::Emote(message)) => message.formatted.as_ref(),
        Some(MessageType::Image(message)) => message.formatted_caption(),
        Some(MessageType::File(message)) => message.formatted_caption(),
        Some(MessageType::Audio(message)) => message.formatted_caption(),
        Some(MessageType::Video(message)) => message.formatted_caption(),
        _ => None,
    };
    let body = if let Some(message) = content.as_message() {
        match message.msgtype() {
            MessageType::Text(_)
            | MessageType::Notice(_)
            | MessageType::Emote(_)
            | MessageType::Image(_)
            | MessageType::File(_)
            | MessageType::Audio(_)
            | MessageType::Video(_) => message.body(),
            MessageType::VerificationRequest(_) => return None,
            _ => "[Non-text message]",
        }
    } else if content.is_unable_to_decrypt() {
        "[Unable to decrypt — room key unavailable]"
    } else if content.is_redacted() {
        "[Message removed]"
    } else {
        return None;
    };
    let (state, failed) = match event.send_state() {
        Some(EventSendState::NotSentYet { .. }) => ("Queued", None),
        Some(EventSendState::SendingFailed { .. }) => ("Send failed", Some(event.identifier())),
        _ => ("", None),
    };
    let sender = event.sender().as_str();
    let profile = sender_profile(event);
    Some(Entry {
        event,
        key: &item.unique_id().0,
        sender,
        name: profile
            .filter(|profile| !profile.display_name_ambiguous)
            .and_then(|profile| profile.display_name.as_deref())
            .filter(|name| !name.is_empty())
            .unwrap_or(sender),
        avatar: profile.and_then(|profile| profile.avatar_url.as_deref()),
        timestamp: event.timestamp().0.into(),
        body,
        formatted,
        image: image(item),
        state,
        failed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_room_order_tracks_message_times_across_incremental_syncs() {
        use matrix_sdk::{deserialized_responses::TimelineEvent, ruma::owned_room_id};
        use serde_json::json;

        let room = |id: OwnedRoomId, name: &str| Room {
            id,
            name: name.into(),
            direct: false,
            avatar: None,
        };
        let a = owned_room_id!("!a:test");
        let z = owned_room_id!("!z:test");
        let empty = owned_room_id!("!empty:test");
        let mut rooms = [
            room(a.clone(), "Alpha"),
            room(empty, "A room without messages"),
            room(z.clone(), "Zulu"),
        ];
        let event = |kind: &str, ts: u64, content: serde_json::Value| {
            TimelineEvent::from_plaintext(
                Raw::from_json_string(
                    json!({
                        "type":kind, "event_id":format!("${ts}"), "origin_server_ts":ts,
                        "sender":"@me:test", "content":content,
                    })
                    .to_string(),
                )
                .unwrap(),
            )
        };
        let message = |ts| {
            event(
                "m.room.message",
                ts,
                json!({"msgtype":"m.text","body":"hi"}),
            )
        };
        let mut list = RoomList::default();
        let mut sync = matrix_sdk::sync::SyncResponse::default();
        sync.rooms
            .joined
            .entry(a.clone())
            .or_default()
            .timeline
            .events = vec![message(20)];
        sync.rooms
            .joined
            .entry(z.clone())
            .or_default()
            .timeline
            .events = vec![message(30), message(10)];
        sync.account_data
            .push(Raw::from_json_string(r#"{"type":"m.direct","content":{}}"#.into()).unwrap());
        list.changed(&sync);
        list.sort(&mut rooms);
        assert_eq!(rooms[0].id, z);
        assert_eq!(rooms[1].id, a);

        let mut sync = matrix_sdk::sync::SyncResponse::default();
        sync.rooms
            .joined
            .entry(a.clone())
            .or_default()
            .timeline
            .events = vec![
            event("m.room.name", 40, json!({"name":"Renamed"})),
            event("m.reaction", 50, json!({})),
            event(
                "m.room.message",
                60,
                json!({"msgtype":"m.text","body":"* edit","m.relates_to":{"rel_type":"m.replace","event_id":"$20"}}),
            ),
        ];
        list.changed(&sync);
        list.sort(&mut rooms);
        assert_eq!(rooms[0].id, z);

        sync.rooms.joined.get_mut(&a).unwrap().timeline.events = vec![event(
            "m.room.encrypted",
            70,
            json!({"algorithm":"m.megolm.v1.aes-sha2","ciphertext":"cipher","session_id":"session","sender_key":"key","device_id":"device"}),
        )];
        list.changed(&sync);
        list.sort(&mut rooms);
        assert_eq!(rooms[0].id, a);
        sync.rooms.joined.get_mut(&a).unwrap().timeline.events = vec![message(15)];
        sync.rooms
            .joined
            .entry(z.clone())
            .or_default()
            .timeline
            .events = vec![message(70)];
        list.changed(&sync);
        list.sort(&mut rooms);
        assert_eq!(rooms[0].id, a);
        sync.rooms.joined.get_mut(&z).unwrap().timeline.events = vec![message(80)];
        list.changed(&sync);
        list.sort(&mut rooms);
        assert_eq!(rooms[0].id, z);
    }

    #[test]
    fn chat_room_refresh_tracks_direct_account_data_even_without_room_events() {
        let mut sync = matrix_sdk::sync::SyncResponse::default();
        sync.account_data
            .push(Raw::from_json_string(r#"{"type":"m.push_rules","content":{}}"#.into()).unwrap());
        let mut rooms = RoomList::default();
        assert!(!rooms.changed(&sync));
        sync.account_data
            .push(Raw::from_json_string(r#"{"type":"m.direct","content":{}}"#.into()).unwrap());
        assert!(rooms.changed(&sync));
    }

    #[test]
    fn chat_dm_profile_changes_invalidate_only_the_affected_cached_partner() {
        use matrix_sdk::{deserialized_responses::TimelineEvent, ruma::room_id};

        let first = room_id!("!first:example.org");
        let second = room_id!("!second:example.org");
        let mut rooms = RoomList::default();
        rooms
            .direct_avatars
            .insert(first.to_owned(), Some("mxc://example.org/first".into()));
        rooms
            .direct_avatars
            .insert(second.to_owned(), Some("mxc://example.org/second".into()));
        let mut sync = matrix_sdk::sync::SyncResponse::default();
        let update = sync.rooms.joined.entry(first.to_owned()).or_default();
        update.timeline.events.push(TimelineEvent::from_plaintext(
            Raw::from_json_string(r#"{"type":"m.room.member","state_key":"@partner:example.org","content":{"membership":"leave"}}"#.into()).unwrap(),
        ));
        rooms.changed(&sync);
        assert!(!rooms.direct_avatars.contains_key(first));
        assert!(rooms.direct_avatars.contains_key(second));

        // A direct target can change even with no membership events.
        sync.rooms.joined.clear();
        sync.account_data.push(
            Raw::from_json_string(
                r#"{"type":"m.direct","content":{"@new:example.org":["!second:example.org"]}}"#
                    .into(),
            )
            .unwrap(),
        );
        rooms.changed(&sync);
        assert!(!rooms.direct_avatars.contains_key(second));
    }

    #[test]
    fn chat_room_avatars_deduplicate_and_drop_obsolete_requests_on_resync() {
        let shared: OwnedMxcUri = "mxc://example.org/shared".into();
        let old: OwnedMxcUri = "mxc://example.org/old".into();
        let new: OwnedMxcUri = "mxc://example.org/new".into();
        let mut downloads = RoomAvatars::default();
        downloads.update([&shared, &old, &shared]);
        assert_eq!(downloads.pending.pop_front(), Some(shared.clone()));
        downloads.update([&new, &shared, &new]);
        assert_eq!(downloads.pending.pop_front(), Some(new.clone()));
        assert!(downloads.pending.is_empty());

        // If an avatar disappears from every room, the UI drops its blob.
        // Using that URI again must re-publish it from the media cache.
        downloads.update([&new]);
        downloads.update([&shared, &new]);
        assert_eq!(downloads.pending.pop_front(), Some(shared));
        assert!(downloads.pending.is_empty());
    }

    #[test]
    fn chat_permission_refresh_tracks_state_and_timeline_power_changes() {
        use matrix_sdk::{deserialized_responses::TimelineEvent, ruma::user_id};

        let me = user_id!("@me:example.org");
        let state = |event: &str| Raw::from_json_string(event.to_owned()).unwrap();
        let unrelated = SyncState::Before(vec![state(
            r#"{"type":"m.room.member","state_key":"@other:example.org"}"#,
        )]);
        let encrypted = SyncState::After(vec![state(
            r#"{"type":"m.room.encryption","state_key":""}"#,
        )]);
        let ordinary = matrix_sdk::sync::Timeline::default();
        assert!(!affects_slash_permissions(&unrelated, &ordinary, me));
        assert!(affects_slash_permissions(&encrypted, &ordinary, me));

        let power =
            Raw::from_json_string(r#"{"type":"m.room.power_levels","state_key":""}"#.to_owned())
                .unwrap();
        let mut changed = ordinary;
        changed.events.push(TimelineEvent::from_plaintext(power));
        assert!(affects_slash_permissions(&unrelated, &changed, me));
    }

    #[test]
    fn chat_images_only_forward_raster_blobs() {
        assert_eq!(raster_mime(b"\x89PNG\r\n\x1a\n"), Some("image/png"));
        assert_eq!(raster_mime(b"RIFF\x00\x00\x00\x00WEBP"), Some("image/webp"));
        assert_eq!(raster_mime(b"GIF89a"), Some("image/gif"));
        assert_eq!(raster_mime(b"\xff\xd8\xff"), Some("image/jpeg"));
        assert_eq!(raster_mime(b"<svg width='40' height='40'/>"), None);
    }

    #[test]
    fn chat_open_image_uses_the_original_even_above_the_auto_preview_limit() {
        let image: ImageMessageEventContent = serde_json::from_value(serde_json::json!({
            "msgtype": "m.image",
            "body": "photo.png",
            "url": "mxc://example.org/photo",
            "info": {
                "thumbnail_url": "mxc://example.org/thumb",
                "size": 9_000_000
            }
        }))
        .unwrap();
        let [thumbnail, fallback] = image_requests(&image);
        assert_eq!(
            preview::uri(&thumbnail.unwrap().source).as_str(),
            "mxc://example.org/thumb"
        );
        assert!(fallback.is_none());
        let opened = original_request(&image);
        assert_eq!(
            preview::uri(&opened.source).as_str(),
            "mxc://example.org/photo"
        );
        assert!(matches!(opened.format, MediaFormat::File));
    }

    #[test]
    fn chat_images_request_server_thumbnails_and_allow_missing_size() {
        let image =
            ImageMessageEventContent::plain("photo.png".into(), "mxc://example.org/photo".into());
        let [thumbnail, original] = image_requests(&image);
        assert!(matches!(
            thumbnail.unwrap().format,
            MediaFormat::Thumbnail(_)
        ));
        assert!(matches!(original.unwrap().format, MediaFormat::File));
    }
}
