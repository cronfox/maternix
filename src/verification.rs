use std::{
    future::{Future, pending, ready},
    pin::{Pin, pin},
    sync::Arc,
    time::Duration,
};

use futures_util::{Stream, StreamExt, stream};
use matrix_sdk::{
    Client,
    encryption::verification::{
        CancelInfo, SasState, SasVerification, VerificationRequest, VerificationRequestState,
        format_emojis,
    },
    ruma::{
        DeviceId, OwnedDeviceId, OwnedRoomId, OwnedUserId,
        events::key::verification::{
            VerificationMethod, cancel::CancelCode, request::ToDeviceKeyVerificationRequestEvent,
        },
    },
};
use tern_sdk::term::Waker;
use tokio::{
    sync::{Mutex, mpsc, watch},
    time::{Instant, sleep_until, timeout, timeout_at},
};
use zeroize::Zeroizing;

// Bounds the UI lifetime even if sync is disconnected and SDK expiry isn't delivered.
const REQUEST_LIFETIME: Duration = Duration::from_secs(10 * 60);
const SAS_LIFETIME: Duration = Duration::from_secs(5 * 60);
const START_TIMEOUT: Duration = Duration::from_secs(20);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) enum Command {
    RefreshDevices,
    Start(OwnedDeviceId),
    StartPeer(OwnedUserId, OwnedDeviceId),
    Accept(u64),
    Confirm(u64),
    Cancel(u64),
    Recover(Zeroizing<String>, Option<OwnedRoomId>),
}

#[derive(Default)]
pub(crate) struct Snapshot {
    pub devices: Vec<Device>,
    pub flow: Option<Flow>,
    pub notice: Option<String>,
    pub recovering: bool,
}

pub(crate) struct Device {
    pub id: OwnedDeviceId,
    pub name: String,
    pub verified: bool,
    pub blacklisted: bool,
}

pub(crate) struct Flow {
    pub id: u64,
    pub peer: String,
    pub step: Step,
}

pub(crate) enum Step {
    Incoming,
    Waiting,
    Compare(String),
    Confirmed,
}

#[derive(Clone, Copy)]
enum Action {
    Accept,
    Confirm,
    Cancel,
}

fn allows_action(flow: &Flow, id: u64, action: Action) -> bool {
    flow.id == id
        && match action {
            Action::Accept => matches!(flow.step, Step::Incoming),
            Action::Confirm => matches!(flow.step, Step::Compare(_)),
            Action::Cancel => true,
        }
}

fn incoming_sas_peer(
    own_user: &str,
    sender: &str,
    own_device: &str,
    from_device: &str,
    supports_sas: bool,
) -> bool {
    sender == own_user && from_device != own_device && supports_sas
}

pub(crate) fn spawn(
    client: Client,
    wake: Waker,
    trust_gate: Arc<Mutex<()>>,
) -> (mpsc::Sender<Command>, watch::Receiver<Snapshot>) {
    let (commands, input) = mpsc::channel(16);
    let (incoming, requests) = mpsc::channel(8);
    let (snapshots, view) = watch::channel(Snapshot::default());
    let publisher = Publisher { snapshots, wake };
    let handler = client.add_event_handler(
        move |event: ToDeviceKeyVerificationRequestEvent, client: Client| {
            if let (Some(user), Some(device)) = (client.user_id(), client.device_id())
                && incoming_sas_peer(
                    user.as_str(),
                    event.sender.as_str(),
                    device.as_str(),
                    event.content.from_device.as_str(),
                    event.content.methods.contains(&VerificationMethod::SasV1),
                )
            {
                // Never stall Matrix sync for a request the UI may not have room to show.
                let _ = incoming.try_send(event);
            }
            ready(())
        },
    );
    let handler = client.event_handler_drop_guard(handler);
    tokio::spawn(async move {
        let _handler = handler;
        run(&client, &publisher, input, requests, &trust_gate).await;
    });
    (commands, view)
}

struct Publisher {
    snapshots: watch::Sender<Snapshot>,
    wake: Waker,
}

impl Publisher {
    fn update(&self, update: impl FnOnce(&mut Snapshot)) {
        self.snapshots.send_modify(update);
        self.wake.wake();
    }

    fn step(&self, step: Step) {
        self.update(|snapshot| {
            if let Some(flow) = &mut snapshot.flow {
                flow.step = step;
            }
        });
    }

    fn allows(&self, id: u64, action: Action) -> bool {
        self.snapshots
            .borrow()
            .flow
            .as_ref()
            .is_some_and(|flow| allows_action(flow, id, action))
    }
}

enum Origin {
    Inbound(ToDeviceKeyVerificationRequestEvent),
    Outbound(OwnedUserId, OwnedDeviceId),
}

async fn run(
    client: &Client,
    publisher: &Publisher,
    mut commands: mpsc::Receiver<Command>,
    mut incoming: mpsc::Receiver<ToDeviceKeyVerificationRequestEvent>,
    trust_gate: &Mutex<()>,
) {
    let mut next_id = 0_u64;
    let mut actions = None::<mpsc::Sender<Action>>;
    // Keep the network futures inside this task so dropping the commands channel stops
    // all work and removes the event handler, even during a recovery download.
    let mut active = pin!(None);
    let mut recovery = pin!(None);
    let mut devices = pin!(Some(load_devices(client, true)));

    loop {
        let origin = tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { return };
                if commands.is_closed() {
                    return;
                }
                match command {
                    Command::RefreshDevices => {
                        devices.set(Some(load_devices(client, true)));
                        continue;
                    }
                    Command::Recover(key, room) => {
                        if recovery.as_ref().get_ref().is_none() {
                            publisher.update(|snapshot| {
                                snapshot.recovering = true;
                                snapshot.notice = None;
                            });
                            recovery.set(Some(recover(client, key, room)));
                        }
                        continue;
                    }
                    Command::Start(device) => {
                        let Some(user) = client.user_id() else { return };
                        Origin::Outbound(user.to_owned(), device)
                    }
                    Command::StartPeer(user, device) => Origin::Outbound(user, device),
                    Command::Accept(id) | Command::Confirm(id) | Command::Cancel(id) => {
                        let action = match command {
                            Command::Accept(_) => Action::Accept,
                            Command::Confirm(_) => Action::Confirm,
                            _ => Action::Cancel,
                        };
                        if let Some(actions) = &actions
                            && publisher.allows(id, action)
                        {
                            let _ = actions.try_send(action);
                        }
                        continue;
                    }
                }
            }
            Some(event) = incoming.recv() => Origin::Inbound(event),
            end = enabled(active.as_mut().as_pin_mut()) => {
                let end: Option<End> = end;
                active.set(None);
                actions = None;
                publisher.update(|snapshot| {
                    snapshot.flow = None;
                    if let Some(end) = end {
                        snapshot.notice = Some(end.notice().into());
                    }
                });
                if matches!(end, Some(End::Verified)) && devices.as_ref().get_ref().is_none() {
                    devices.set(Some(load_devices(client, false)));
                }
                continue;
            }
            outcome = enabled(recovery.as_mut().as_pin_mut()) => {
                let outcome: RecoveryOutcome = outcome;
                recovery.set(None);
                publisher.update(|snapshot| {
                    snapshot.recovering = false;
                    snapshot.notice = Some(match &outcome {
                        RecoveryOutcome::Checked(details) => format!("{details} Messages without backed-up keys may remain unreadable."),
                        RecoveryOutcome::RoomDownloadFailed(details) => format!("{details} This room's keys could not be downloaded. You can try again."),
                        RecoveryOutcome::Failed => "Could not recover using that key.".into(),
                    });
                });
                if !matches!(outcome, RecoveryOutcome::Failed) && devices.as_ref().get_ref().is_none() {
                    devices.set(Some(load_devices(client, false)));
                }
                continue;
            }
            loaded = enabled(devices.as_mut().as_pin_mut()) => {
                devices.set(None);
                publisher.update(|snapshot| match loaded {
                    Ok(loaded) => snapshot.devices = loaded,
                    Err(_) => {
                        snapshot.notice.get_or_insert_with(|| "Could not refresh devices.".into());
                    }
                });
                continue;
            }
        };

        if actions.is_some() {
            if matches!(origin, Origin::Outbound(..)) {
                publisher.update(|snapshot| {
                    snapshot.notice = Some("Another verification is already in progress.".into());
                });
            }
            continue;
        }
        next_id = next_id
            .checked_add(1)
            .expect("verification flow IDs exhausted");
        let (sender, receiver) = mpsc::channel(8);
        actions = Some(sender);
        active.set(Some(run_flow(
            client, publisher, next_id, origin, receiver, trust_gate,
        )));
    }
}

async fn enabled<T>(future: Option<impl Future<Output = T>>) -> T {
    match future {
        Some(future) => future.await,
        None => pending().await,
    }
}

async fn next_change<T>(stream: Option<Pin<&mut impl Stream<Item = T>>>) -> Option<T> {
    match stream {
        Some(mut stream) => stream.next().await,
        None => pending().await,
    }
}

async fn load_devices(client: &Client, query: bool) -> matrix_sdk::Result<Vec<Device>> {
    let (Some(user_id), Some(own_device)) = (client.user_id(), client.device_id()) else {
        return Ok(Vec::new());
    };
    let encryption = client.encryption();
    if query {
        // This also requests updated device keys; get_user_devices only reads the crypto store.
        encryption.request_user_identity(user_id).await?;
    }
    let stored = encryption.get_user_devices(user_id).await?;
    let mut devices = stored
        .devices()
        .filter(|device| device.device_id() != own_device)
        .map(|device| Device {
            id: device.device_id().to_owned(),
            name: device_name(device.display_name(), device.device_id()).into(),
            verified: device.is_verified(),
            blacklisted: device.is_blacklisted(),
        })
        .collect::<Vec<_>>();
    devices.sort_unstable_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    Ok(devices)
}

enum RecoveryOutcome {
    Checked(String),
    RoomDownloadFailed(String),
    Failed,
}

async fn recover(
    client: &Client,
    key: Zeroizing<String>,
    room: Option<OwnedRoomId>,
) -> RecoveryOutcome {
    // recover_and_fix_backup can delete and replace a backup.
    let checked = crate::slash_security::recover_storage(client, key.as_str(), false).await;
    drop(key);
    let Ok(details) = checked else {
        return RecoveryOutcome::Failed;
    };
    let encryption = client.encryption();
    // Fetch the displayed room explicitly: its cached undecryptable events
    // may predate backup availability. Making this operation repeatable
    // also allows a transient download failure to be retried.
    if let Some(room) = room
        && encryption
            .backups()
            .download_room_keys_for_room(&room)
            .await
            .is_err()
    {
        return RecoveryOutcome::RoomDownloadFailed(details);
    }
    RecoveryOutcome::Checked(details)
}

fn with_current<T>(changes: impl Stream<Item = T>, current: T) -> impl Stream<Item = T> {
    stream::iter([current]).chain(changes)
}

async fn cancel(request: &VerificationRequest) {
    let _ = timeout(CANCEL_TIMEOUT, request.cancel()).await;
}

fn device_name<'a>(display_name: Option<&'a str>, id: &'a DeviceId) -> &'a str {
    display_name
        .filter(|name| !name.is_empty())
        .unwrap_or(id.as_str())
}

fn peer_name(display_name: Option<&str>, id: &DeviceId) -> String {
    let name = device_name(display_name, id);
    if name == id.as_str() {
        name.into()
    } else {
        format!("{name} ({id})")
    }
}

#[derive(Clone, Copy)]
enum End {
    Verified,
    Rejected,
    Cancelled,
    Expired,
    Unsupported,
    Unavailable,
    Blacklisted,
    Interrupted,
    Failed,
}

impl End {
    fn notice(self) -> &'static str {
        match self {
            Self::Verified => "Device verified.",
            Self::Rejected => "Verification request rejected.",
            Self::Cancelled => "Verification cancelled.",
            Self::Expired => "Verification expired.",
            Self::Unsupported => "The other device does not support SAS verification.",
            Self::Unavailable => "That device is not available for verification.",
            Self::Blacklisted => "A blacklisted device cannot be verified.",
            Self::Interrupted => "Verification changed. Start a new verification to try again.",
            Self::Failed => "Could not complete device verification.",
        }
    }

    fn from_cancel(info: CancelInfo) -> Self {
        if info.cancel_code() == &CancelCode::Timeout {
            Self::Expired
        } else {
            Self::Cancelled
        }
    }
}

async fn run_flow(
    client: &Client,
    publisher: &Publisher,
    id: u64,
    origin: Origin,
    mut actions: mpsc::Receiver<Action>,
    trust_gate: &Mutex<()>,
) -> Option<End> {
    let user_id = client.user_id()?;
    let own_device = client.device_id()?;
    // Exclude local trust mutations until SAS and its Matrix trust write have finished.
    let _trust = match trust_gate.try_lock() {
        Ok(guard) => guard,
        Err(_) => return Some(End::Interrupted),
    };
    let deadline = Instant::now() + REQUEST_LIFETIME;
    let (request, peer, peer_id, step) = match origin {
        Origin::Inbound(event) => {
            let request = client
                .encryption()
                .get_verification_request(&event.sender, event.content.transaction_id.as_str())
                .await?;
            if request.room_id().is_some()
                || request.we_started()
                || request.other_user_id() != user_id
            {
                return None;
            }
            let VerificationRequestState::Requested {
                other_device_data, ..
            } = request.state()
            else {
                return None;
            };
            if other_device_data.device_id() != &*event.content.from_device {
                return None;
            }
            let device = match timeout(
                START_TIMEOUT,
                client
                    .encryption()
                    .get_device(&event.sender, &event.content.from_device),
            )
            .await
            {
                Ok(Ok(Some(device))) => device,
                _ => {
                    cancel(&request).await;
                    return Some(End::Unavailable);
                }
            };
            if device.is_blacklisted() {
                cancel(&request).await;
                return Some(End::Blacklisted);
            }
            let peer = peer_name(
                other_device_data.display_name(),
                other_device_data.device_id(),
            );
            (request, peer, event.content.from_device, Step::Incoming)
        }
        Origin::Outbound(user, device_id) => {
            if user == user_id && &*device_id == own_device {
                return Some(End::Unavailable);
            }
            let device = match timeout(
                START_TIMEOUT,
                client.encryption().get_device(&user, &device_id),
            )
            .await
            {
                Ok(Ok(Some(device))) => device,
                Ok(Ok(None)) => return Some(End::Unavailable),
                _ => return Some(End::Failed),
            };
            if device.is_blacklisted() {
                return Some(End::Blacklisted);
            }
            let mut peer = peer_name(device.display_name(), device.device_id());
            if user != user_id {
                peer = format!("{user} · {peer}");
            }
            let Ok(Ok(request)) = timeout(
                START_TIMEOUT,
                device.request_verification_with_methods(vec![VerificationMethod::SasV1]),
            )
            .await
            else {
                return Some(End::Failed);
            };
            if request.other_user_id() != user {
                return Some(End::Interrupted);
            }
            (request, peer, device_id, Step::Waiting)
        }
    };
    let accepted = !matches!(step, Step::Incoming);
    publisher.update(|snapshot| {
        snapshot.notice = None;
        snapshot.flow = Some(Flow { id, peer, step });
    });
    let drive = drive_flow(&request, publisher, id, &peer_id, accepted, &mut actions);
    Some(match timeout_at(deadline, drive).await {
        Ok(Ok(end)) => end,
        Ok(Err(_)) => {
            cancel(&request).await;
            End::Failed
        }
        Err(_) => {
            cancel(&request).await;
            End::Expired
        }
    })
}

async fn drive_flow(
    request: &VerificationRequest,
    publisher: &Publisher,
    id: u64,
    peer: &DeviceId,
    mut accepted: bool,
    actions: &mut mpsc::Receiver<Action>,
) -> matrix_sdk::Result<End> {
    let mut request_changes = pin!(with_current(request.changes(), request.state()));
    let mut sas_changes = pin!(None);
    let mut sas: Option<SasVerification> = None;
    let mut sas_deadline = None;
    let mut compared = false;
    let mut confirmed = false;

    loop {
        tokio::select! {
            biased;
            () = enabled(sas_deadline.map(sleep_until)) => {
                cancel(request).await;
                return Ok(End::Expired);
            }
            update = request_changes.next() => match update {
                Some(VerificationRequestState::Created { .. } | VerificationRequestState::Requested { .. }) => {}
                Some(VerificationRequestState::Ready { their_methods, other_device_data, .. }) => {
                    if !accepted || other_device_data.device_id() != peer {
                        cancel(request).await;
                        return Ok(End::Interrupted);
                    }
                    if !their_methods.contains(&VerificationMethod::SasV1) {
                        cancel(request).await;
                        return Ok(End::Unsupported);
                    }
                    if request.is_ready() {
                        request.start_sas().await?;
                    }
                }
                Some(VerificationRequestState::Transitioned { verification }) => {
                    let Some(next) = verification.sas().filter(|sas| {
                        accepted && sas.room_id().is_none()
                            && sas.other_user_id() == request.other_user_id()
                            && sas.other_device().device_id() == peer
                    }) else {
                        cancel(request).await;
                        return Ok(End::Unsupported);
                    };
                    if compared || confirmed {
                        // A simultaneous start can replace the SDK SAS instance. Never
                        // let a click for already-shown codes approve a replacement.
                        cancel(request).await;
                        return Ok(End::Interrupted);
                    }
                    sas_deadline.get_or_insert_with(|| Instant::now() + SAS_LIFETIME);
                    sas_changes.set(Some(with_current(next.changes(), next.state())));
                    sas = Some(next);
                }
                // The peer's Done can update the request before the SDK has checked
                // the MAC. Only the SAS Done state can establish success.
                Some(VerificationRequestState::Done) => {}
                Some(VerificationRequestState::Cancelled(info)) => return Ok(End::from_cancel(info)),
                None => return Ok(End::Interrupted),
            },
            update = next_change(sas_changes.as_mut().as_pin_mut()) => match update {
                Some(SasState::Started { .. }) => {
                    if let Some(sas) = &sas {
                        // Accept the SAS wire protocol only after explicit request approval;
                        // this does not confirm the comparison.
                        sas.accept().await?;
                    }
                }
                Some(SasState::KeysExchanged { emojis, decimals: (a, b, c) }) if !confirmed => {
                    compared = true;
                    let comparison = emojis.map_or_else(
                        || format!("{a:04} {b:04} {c:04}"),
                        |emojis| format_emojis(emojis.emojis),
                    );
                    publisher.step(Step::Compare(comparison));
                }
                Some(SasState::Done { verified_devices, .. }) => {
                    let verified = confirmed && verified_devices.iter().any(|d| {
                        d.device_id() == peer && d.user_id() == request.other_user_id()
                    });
                    return Ok(if verified { End::Verified } else { End::Failed });
                }
                Some(SasState::Cancelled(info)) => return Ok(End::from_cancel(info)),
                Some(_) => {}
                None => return Ok(End::Interrupted),
            },
            action = actions.recv() => match action {
                Some(Action::Accept) if publisher.allows(id, Action::Accept) => {
                    accepted = true;
                    publisher.step(Step::Waiting);
                    request.accept_with_methods(vec![VerificationMethod::SasV1]).await?;
                }
                Some(Action::Confirm) if publisher.allows(id, Action::Confirm) => {
                    if let Some(sas) = &sas && sas.can_be_presented() {
                        confirmed = true;
                        publisher.step(Step::Confirmed);
                        sas.confirm().await?;
                    }
                }
                Some(Action::Cancel) => {
                    if compared && !confirmed {
                        if let Some(sas) = &sas {
                            let _ = timeout(CANCEL_TIMEOUT, sas.mismatch()).await;
                        }
                    } else {
                        cancel(request).await;
                    }
                    return Ok(if accepted { End::Cancelled } else { End::Rejected });
                }
                Some(_) => {}
                None => return Ok(End::Cancelled),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_confirmation_cannot_confirm_a_replacement_flow() {
        let replacement = Flow {
            id: 2,
            peer: "Second device".into(),
            step: Step::Compare("1234 2345 3456".into()),
        };
        assert!(!allows_action(&replacement, 1, Action::Confirm));
        assert!(allows_action(&replacement, 2, Action::Confirm));
    }

    #[test]
    fn confirmation_requires_a_visible_comparison() {
        for step in [Step::Incoming, Step::Waiting, Step::Confirmed] {
            let flow = Flow {
                id: 1,
                peer: "Other device".into(),
                step,
            };
            assert!(!allows_action(&flow, 1, Action::Confirm));
        }
    }

    #[test]
    fn only_another_device_on_the_same_account_can_request_sas() {
        let own = "@me:example.org";
        assert!(!incoming_sas_peer(
            own,
            "@other:example.org",
            "LOCAL",
            "REMOTE",
            true
        ));
        assert!(!incoming_sas_peer(own, own, "LOCAL", "LOCAL", true));
        assert!(!incoming_sas_peer(own, own, "LOCAL", "REMOTE", false));
        assert!(incoming_sas_peer(own, own, "LOCAL", "REMOTE", true));
    }

    #[tokio::test]
    async fn a_peer_started_before_subscription_does_not_need_another_event() {
        let mut states = pin!(with_current(stream::pending(), "Started"));
        assert_eq!(states.next().now_or_never(), Some(Some("Started")));
        assert_eq!(states.next().now_or_never(), None);
    }
    use futures_util::FutureExt as _;
}
