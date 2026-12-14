use std::{
    fmt::Write as _,
    fs,
    io::{ErrorKind, Read, Write as _},
    path::Path,
};

use anyhow::{Context as _, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
use matrix_sdk::{
    Client, EncryptionState,
    encryption::{CrossSigningResetAuthType, identities::Device},
    ruma::{
        DeviceId, KeyDerivationAlgorithm, RoomId, UserId,
        api::client::{
            keys::get_keys,
            uiaa::{AuthType, UserIdentifier},
        },
        events::{
            EventContentFromType, GlobalAccountDataEventType,
            secret::request::SecretName,
            secret_storage::{
                default_key::SecretStorageDefaultKeyEventContent,
                key::{SecretStorageEncryptionAlgorithm, SecretStorageKeyEventContent},
                secret::SecretEventContent,
            },
        },
        serde::Raw,
    },
};
use matrix_sdk_crypto::{
    LocalTrust,
    secret_storage::{AesHmacSha2EncryptedData, SecretStorageKey},
    types::BackupSecrets,
};
use tempfile::{NamedTempFile, TempDir};
use zeroize::Zeroizing;

use crate::slash::{Context, Effect, Spec};

const VERIFY_USAGE: &str =
    "/verify <device-id> <fingerprint> | /verify <user-id> <device-id> [fingerprint]";
const CROSS_SIGNING_USAGE: &str =
    "/cross-signing status | generate | self-sign | fetch --save-to-disk | upload";
const SSSS_USAGE: &str = "/ssss status [key-id] | generate [--set-default] | set-default <key-id>";
const SECRET_STORAGE_PROMPT: &str = "Secret Storage recovery key or passphrase";
const CROSS_SIGNING_SECRETS: [SecretName; 3] = [
    SecretName::CrossSigningMasterKey,
    SecretName::CrossSigningSelfSigningKey,
    SecretName::CrossSigningUserSigningKey,
];
const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_KDF_ITERATIONS: u32 = 1_000_000;
const ARCHIVE_HEADER: &str = "-----BEGIN MEGOLM SESSION DATA-----";
const ARCHIVE_FOOTER: &str = "-----END MEGOLM SESSION DATA-----";
static STORAGE_WRITE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) const SPECS: &[Spec] = &[
    Spec {
        name: "fingerprint",
        aliases: &[],
        usage: "/fingerprint",
        confirm: false,
    },
    Spec {
        name: "devices",
        aliases: &[],
        usage: "/devices <user-id>",
        confirm: false,
    },
    Spec {
        name: "device",
        aliases: &[],
        usage: "/device <user-id> <device-id>",
        confirm: false,
    },
    Spec {
        name: "verify",
        aliases: &[],
        usage: VERIFY_USAGE,
        confirm: true,
    },
    Spec {
        name: "unverify",
        aliases: &[],
        usage: "/unverify <user-id> <device-id>",
        confirm: true,
    },
    Spec {
        name: "blacklist",
        aliases: &[],
        usage: "/blacklist <user-id> <device-id>",
        confirm: true,
    },
    Spec {
        name: "discardsession",
        aliases: &["rotate-megolm-session"],
        usage: "/discardsession",
        confirm: true,
    },
    Spec {
        name: "export",
        aliases: &[],
        usage: "/export <path>",
        confirm: false,
    },
    Spec {
        name: "export-room",
        aliases: &[],
        usage: "/export-room <path>",
        confirm: false,
    },
    Spec {
        name: "import",
        aliases: &[],
        usage: "/import <path>",
        confirm: false,
    },
    Spec {
        name: "cross-signing",
        aliases: &["cs"],
        usage: CROSS_SIGNING_USAGE,
        confirm: true,
    },
    Spec {
        name: "ssss",
        aliases: &[],
        usage: SSSS_USAGE,
        confirm: true,
    },
];

pub(crate) fn password_prompt(name: &str, args: &str) -> Result<Option<&'static str>> {
    Ok(match name {
        "export" | "export-room" | "import" => {
            archive_path(args)?;
            Some("Key archive passphrase")
        }
        "cross-signing" => match cross_action(args)? {
            CrossAction::Generate => {
                Some("Matrix account password for initial cross-signing setup")
            }
            CrossAction::Fetch => {
                Some("Recovery key or passphrase to save signing keys and restore backup access")
            }
            CrossAction::Upload => {
                Some("Recovery key or passphrase to store signing and available backup keys")
            }
            CrossAction::Status | CrossAction::SelfSign => None,
        },
        "ssss" => match storage_action(args)? {
            StorageAction::Status(_) => None,
            StorageAction::Generate(_) => {
                Some("New Secret Storage passphrase — save it somewhere safe")
            }
            StorageAction::SetDefault(_) => Some(SECRET_STORAGE_PROMPT),
        },
        _ => None,
    })
}

pub(crate) async fn run(cx: &Context<'_>, name: &str, args: &str) -> Result<Effect> {
    let encryption = cx.client.encryption();
    Ok(match name {
        "fingerprint" => {
            ensure!(args.is_empty(), "Usage: /fingerprint");
            let device = cx.client.device_id().context("No signed-in device")?;
            let key = encryption
                .ed25519_key()
                .await
                .context("Device fingerprint is unavailable")?;
            show(
                "This device's fingerprint",
                format!("Device: {device}\nFingerprint: {key}"),
            )
        }
        "devices" => {
            let user = parse_user(args)?;
            encryption.request_user_identity(user).await?;
            let devices = encryption.get_user_devices(user).await?;
            let mut devices: Vec<_> = devices.devices().collect();
            devices.sort_unstable_by(|a, b| a.device_id().cmp(b.device_id()));
            let mut text = String::new();
            for device in devices {
                let label = device.display_name().filter(|name| !name.is_empty());
                if let Some(label) = label {
                    writeln!(
                        text,
                        "{} — {label} ({})",
                        device.device_id(),
                        trust(&device)
                    )
                    .unwrap();
                } else {
                    writeln!(text, "{} ({})", device.device_id(), trust(&device)).unwrap();
                }
            }
            if text.is_empty() {
                text.push_str("No encryption devices published.");
            }
            show(format!("Devices for {user}"), text)
        }
        "device" | "unverify" | "blacklist" => {
            let mut words = args.split_whitespace();
            let (Some(user), Some(id), None) = (words.next(), words.next(), words.next()) else {
                bail!("Usage: /{name} <user-id> <device-id>");
            };
            let user = parse_user(user)?;
            let id = parse_device(id)?;
            if name != "device" {
                ensure!(
                    cx.client.user_id() != Some(user) || cx.client.device_id() != Some(id),
                    "Cannot change the trust of the current device"
                );
            }
            let device = refresh_device(cx.client, user, id).await?;
            match name {
                "device" => {
                    let key = device.ed25519_key().map(|key| key.to_base64());
                    show(
                        format!("Device {id}"),
                        format!(
                            "User: {user}\nName: {}\nFingerprint: {}\nTrust: {}",
                            device.display_name().unwrap_or("Not set"),
                            key.as_deref().unwrap_or("Unavailable"),
                            trust(&device),
                        ),
                    )
                }
                "blacklist" => {
                    device.set_local_trust(LocalTrust::BlackListed).await?;
                    done("Device blacklisted locally. Keys already shared cannot be recalled.")
                }
                _ => {
                    if device.is_blacklisted() {
                        bail!("Device is blacklisted; /unverify will not unblock it");
                    }
                    device.set_local_trust(LocalTrust::Unset).await?;
                    if device.is_verified_with_cross_signing() {
                        done("Local verification cleared. Cross-signing trust is unchanged.")
                    } else {
                        done("Local verification cleared.")
                    }
                }
            }
        }
        "verify" => verify(cx.client, parse_verify(args)?).await?,
        "discardsession" => {
            ensure!(args.is_empty(), "Usage: /discardsession");
            let room = cx.joined_room()?;
            let state = match room.encryption_state() {
                EncryptionState::Unknown => room.latest_encryption_state().await?,
                state => state,
            };
            ensure!(state.is_encrypted(), "This room is not encrypted");
            room.discard_room_key().await?;
            done("Discarded the outbound encryption session. The next message will use a new one.")
        }
        "export" | "export-room" => {
            let path = archive_path(args)?;
            let passphrase = require_password(cx.password)?;
            let room = if name == "export-room" {
                Some(cx.room_id()?)
            } else {
                None
            };
            export_archive(cx.client, path, passphrase, room).await?;
            done("Encrypted key archive saved.")
        }
        "import" => {
            let path = archive_path(args)?;
            let passphrase = require_password(cx.password)?;
            let path = path.to_owned();
            let snapshot = tokio::task::spawn_blocking(move || snapshot_archive(&path))
                .await
                .context("Could not prepare the Matrix key archive")??;
            let imported = encryption
                .import_room_keys(snapshot.path().to_owned(), passphrase)
                .await
                .map_err(|_| anyhow::anyhow!(
                    "Could not import this encrypted Matrix key archive; check the file and passphrase"
                ))?;
            done(format!(
                "Imported {} of {} room keys.",
                imported.imported_count, imported.total_count
            ))
        }
        "cross-signing" => cross_signing(cx, cross_action(args)?).await?,
        "ssss" => secret_storage(cx, storage_action(args)?).await?,
        _ => bail!("Unknown encryption command"),
    })
}

fn show(title: impl Into<String>, text: String) -> Effect {
    Effect::Show {
        title: title.into(),
        text,
    }
}

fn done(message: impl Into<String>) -> Effect {
    Effect::Done(message.into())
}

fn parse_user(input: &str) -> Result<&UserId> {
    ensure!(token(input), "Expected a Matrix user ID (@user:server)");
    <&UserId>::try_from(input).context("Expected a Matrix user ID (@user:server)")
}

fn parse_device(input: &str) -> Result<&DeviceId> {
    ensure!(token(input), "Expected a Matrix device ID");
    Ok(input.into())
}

fn token(input: &str) -> bool {
    !input.is_empty()
        && !input
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
}

struct VerifyTarget<'a> {
    user: Option<&'a UserId>,
    device: &'a DeviceId,
    fingerprint: Option<&'a str>,
}

fn parse_verify(args: &str) -> Result<VerifyTarget<'_>> {
    let mut words = args.split_whitespace();
    Ok(
        match (words.next(), words.next(), words.next(), words.next()) {
            // An opaque device ID can itself look like a user ID; Element's
            // two-argument spelling wins if both interpretations are possible.
            (Some(device), Some(fp), None, None) if fingerprint_shape(fp) => VerifyTarget {
                user: None,
                device: parse_device(device)?,
                fingerprint: Some(fp),
            },
            (Some(user), Some(device), fp, None) if user.starts_with('@') => {
                ensure!(
                    fp.is_none_or(fingerprint_shape),
                    "Expected an unpadded Ed25519 fingerprint"
                );
                VerifyTarget {
                    user: Some(parse_user(user)?),
                    device: parse_device(device)?,
                    fingerprint: fp,
                }
            }
            _ => bail!("Usage: {VERIFY_USAGE}"),
        },
    )
}

fn fingerprint_shape(fp: &str) -> bool {
    fp.len() == 43
        && fp
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
        && b"AEIMQUYcgkosw048".contains(&fp.as_bytes()[42])
}

fn require_fingerprint(actual: Option<&str>, supplied: &str) -> Result<()> {
    let actual = actual.context("The device has no Ed25519 fingerprint")?;
    ensure!(
        actual == supplied,
        "The fingerprint does not match; device trust was not changed"
    );
    Ok(())
}

fn trust(device: &Device) -> &'static str {
    if device.is_blacklisted() {
        "Blacklisted"
    } else if device.is_verified_with_cross_signing() {
        "Verified by cross-signing"
    } else if device.is_locally_trusted() {
        "Verified locally"
    } else if device.is_verified() {
        "Verified (current device)"
    } else {
        "Not verified"
    }
}

async fn refresh_device(client: &Client, user: &UserId, id: &DeviceId) -> Result<Device> {
    let encryption = client.encryption();
    encryption.request_user_identity(user).await?;
    encryption
        .get_device(user, id)
        .await?
        .context("No such encryption device")
}

async fn verify(client: &Client, target: VerifyTarget<'_>) -> Result<Effect> {
    let own_user = client.user_id().context("No signed-in user")?;
    let user = target.user.unwrap_or(own_user);
    let device = refresh_device(client, user, target.device).await?;
    ensure!(
        !device.is_blacklisted(),
        "Cannot verify a blacklisted device"
    );
    if let Some(expected) = target.fingerprint {
        let actual = device.ed25519_key().map(|key| key.to_base64());
        require_fingerprint(actual.as_deref(), expected)?;
        if target.user.is_none() {
            ensure!(
                !device.is_verified_with_cross_signing(),
                "This device is already verified by cross-signing"
            );
            device.verify().await?;
            Ok(done("Device verified by cross-signing."))
        } else {
            device.set_local_trust(LocalTrust::Verified).await?;
            Ok(done("Device fingerprint matched; device verified locally."))
        }
    } else {
        ensure!(
            user != own_user || client.device_id() != Some(target.device),
            "Cannot start an interactive verification with the current device"
        );
        Ok(Effect::VerifyDevice {
            user: user.to_owned(),
            device: target.device.to_owned(),
        })
    }
}

fn archive_path(args: &str) -> Result<&Path> {
    let args = args.trim();
    let path = if let Some(quoted) = args.strip_prefix('"') {
        let path = quoted
            .strip_suffix('"')
            .context("Expected a single quoted file path")?;
        ensure!(!path.contains('"'), "Expected a single quoted file path");
        path
    } else {
        args
    };
    ensure!(
        !path.trim().is_empty(),
        "Provide a file path; enter the passphrase only at the hidden prompt"
    );
    let path = Path::new(path);
    ensure!(path.file_name().is_some(), "Expected a file path");
    Ok(path)
}

fn require_password(input: Option<&str>) -> Result<&str> {
    input
        .filter(|value| !value.trim().is_empty())
        .context("Enter the password or passphrase at the hidden prompt; it cannot be empty")
}

fn validate_archive(archive: &str) -> Result<()> {
    let mut lines = archive.lines();
    ensure!(
        lines.next() == Some(ARCHIVE_HEADER) && lines.next_back() == Some(ARCHIVE_FOOTER),
        "Not an encrypted Matrix key archive"
    );

    // Matrix v1: version (1), salt (16), IV (16), PBKDF2 rounds (4),
    // ciphertext, and MAC (32). Decode only the fixed prefix before the SDK
    // processes the bounded snapshot and authenticates the ciphertext.
    let mut prefix = [0; 52];
    let mut prefix_len = 0;
    let mut payload_len = 0;
    for line in lines {
        ensure!(
            !line.starts_with(ARCHIVE_HEADER) && !line.starts_with(ARCHIVE_FOOTER),
            "Unexpected header or footer inside the Matrix key archive"
        );
        let copy = (prefix.len() - prefix_len).min(line.len());
        prefix[prefix_len..prefix_len + copy].copy_from_slice(&line.as_bytes()[..copy]);
        prefix_len += copy;
        payload_len += line.trim_end_matches('=').len();
    }
    ensure!(payload_len >= 92, "The Matrix key archive is incomplete");
    let mut decoded = [0; 39];
    STANDARD_NO_PAD
        .decode_slice(prefix, &mut decoded)
        .context("Invalid Matrix key archive encoding")?;
    ensure!(decoded[0] == 1, "Unsupported Matrix key archive version");
    let rounds = u32::from_be_bytes(decoded[33..37].try_into().unwrap());
    ensure!(
        (1..=MAX_KDF_ITERATIONS).contains(&rounds),
        "Matrix key archive uses an unsupported PBKDF2 iteration count"
    );
    Ok(())
}

fn snapshot_archive(path: &Path) -> Result<StagedArchive> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options
        .open(path)
        .context("Could not open the key archive")?;
    let metadata = file
        .metadata()
        .context("Could not inspect the key archive")?;
    ensure!(metadata.is_file(), "The key archive must be a regular file");
    ensure!(
        metadata.len() <= MAX_ARCHIVE_BYTES,
        "The key archive exceeds 64 MiB"
    );
    let mut archive = String::new();
    file.take(MAX_ARCHIVE_BYTES + 1)
        .read_to_string(&mut archive)
        .context("Could not read the Matrix key archive")?;
    ensure!(
        (archive.len() as u64) <= MAX_ARCHIVE_BYTES,
        "The key archive exceeds 64 MiB"
    );
    let archive = archive.trim();
    validate_archive(archive)?;
    let mut snapshot = StagedArchive::private(None)?;
    snapshot
        .file
        .write_all(archive.as_bytes())
        .context("Could not stage the Matrix key archive")?;
    Ok(snapshot)
}

struct StagedArchive {
    file: NamedTempFile,
    _directory: TempDir,
}

impl StagedArchive {
    fn new(destination: &Path) -> Result<Self> {
        match destination.symlink_metadata() {
            Ok(_) => bail!("The archive destination already exists"),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("Could not check the archive destination"),
        }
        let parent = destination
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        Self::private(Some(parent))
    }

    fn private(parent: Option<&Path>) -> Result<Self> {
        // The SDK opens archives by pathname. Keep the path inside a
        // private directory so it cannot be swapped by another user.
        let mut builder = tempfile::Builder::new();
        builder.prefix(".maternix-keys-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let directory = match parent {
            Some(parent) => builder.tempdir_in(parent),
            None => builder.tempdir(),
        }
        .context("Could not stage the encrypted key archive")?;
        let file = NamedTempFile::new_in(directory.path())
            .context("Could not create the encrypted key archive")?;
        Ok(Self {
            file,
            _directory: directory,
        })
    }

    fn path(&self) -> &Path {
        self.file.path()
    }

    fn publish(self, destination: &Path) -> Result<()> {
        self.file
            .as_file()
            .sync_all()
            .context("Could not save the encrypted key archive")?;
        self.file
            .persist_noclobber(destination)
            .map_err(|error| error.error)
            .context(
                "Could not publish the encrypted key archive without replacing an existing file",
            )?;
        Ok(())
    }
}

async fn export_archive(
    client: &Client,
    path: &Path,
    password: &str,
    room: Option<&RoomId>,
) -> Result<()> {
    let stage = StagedArchive::new(path)?;
    client
        .encryption()
        .export_room_keys(stage.path().to_owned(), password, |session| {
            room.is_none_or(|room| session.room_id() == room)
        })
        .await
        .map_err(|_| anyhow::anyhow!("Could not encrypt or write the Matrix key archive"))?;
    stage.publish(path)
}

enum CrossAction {
    Status,
    Generate,
    SelfSign,
    Fetch,
    Upload,
}

fn cross_action(args: &str) -> Result<CrossAction> {
    let mut words = args.split_whitespace();
    Ok(match (words.next(), words.next(), words.next()) {
        (Some("status"), None, None) => CrossAction::Status,
        (Some("generate"), None, None) => CrossAction::Generate,
        (Some("self-sign"), None, None) => CrossAction::SelfSign,
        (Some("fetch"), Some("--save-to-disk"), None) => CrossAction::Fetch,
        (Some("upload"), None, None) => CrossAction::Upload,
        (Some("generate"), Some("--force"), None) => {
            bail!("Replacing existing cross-signing keys is not supported")
        }
        (Some("fetch"), None, None) => bail!(
            "The SDK only supports restoring keys to its persistent store; use /cs fetch --save-to-disk"
        ),
        _ => bail!("Usage: {CROSS_SIGNING_USAGE}"),
    })
}

async fn cross_signing(cx: &Context<'_>, action: CrossAction) -> Result<Effect> {
    let encryption = cx.client.encryption();
    let user = cx.client.user_id().context("No signed-in user")?;
    match action {
        CrossAction::Status => {
            let remote = encryption.request_user_identity(user).await?.is_some();
            let local = encryption
                .cross_signing_status()
                .await
                .context("Cross-signing is unavailable")?;
            let yes_no = |value| if value { "yes" } else { "no" };
            Ok(show(
                "Cross-signing",
                format!(
                    "Published identity: {}\nLocal master key: {}\nLocal self-signing key: {}\nLocal user-signing key: {}",
                    yes_no(remote),
                    yes_no(local.has_master),
                    yes_no(local.has_self_signing),
                    yes_no(local.has_user_signing)
                ),
            ))
        }
        CrossAction::Generate => {
            let password = require_password(cx.password)?;
            let local = encryption
                .cross_signing_status()
                .await
                .context("Cross-signing is unavailable")?;
            ensure!(
                !(local.has_master || local.has_self_signing || local.has_user_signing),
                "Existing local cross-signing keys will not be replaced"
            );
            ensure!(
                encryption.get_user_identity(user).await?.is_none(),
                "An existing cross-signing identity will not be replaced"
            );
            ensure_cross_signing_absent(cx.client, user).await?;
            // This SDK API uses the same endpoint as initial setup, but unlike
            // bootstrap_cross_signing it doesn't commit local keys before UIAA.
            if let Some(auth) = encryption.reset_cross_signing().await.map_err(|_| {
                anyhow::anyhow!("The homeserver rejected initial cross-signing setup")
            })? {
                let CrossSigningResetAuthType::Uiaa(uiaa) = auth.auth_type() else {
                    bail!("Initial cross-signing requires an unsupported authentication flow");
                };
                let info = uiaa.auth_info();
                ensure!(
                    info.flows.iter().any(|flow| {
                        flow.stages
                            .iter()
                            .filter(|stage| !info.completed.contains(stage))
                            .eq(std::iter::once(&AuthType::Password))
                    }),
                    "Initial cross-signing requires an unsupported authentication flow"
                );
                ensure_cross_signing_absent(cx.client, user).await?;
                let data = uiaa.as_password_auth_data(
                    UserIdentifier::from(user.to_owned()),
                    password.to_owned(),
                );
                auth.auth(data).await.map_err(|_| {
                    anyhow::anyhow!(
                        "Cross-signing setup could not be completed after password authentication"
                    )
                })?;
            }
            Ok(done("Initial cross-signing keys created and uploaded."))
        }
        CrossAction::SelfSign => {
            let device = encryption
                .get_own_device()
                .await?
                .context("No signed-in device")?;
            device.verify().await?;
            Ok(done("Uploaded a cross-signature for this device."))
        }
        CrossAction::Fetch => Ok(done(
            recover_storage(cx.client, require_password(cx.password)?, true).await?,
        )),
        CrossAction::Upload => upload_storage(cx, user).await,
    }
}

async fn ensure_cross_signing_absent(client: &Client, user: &UserId) -> Result<()> {
    let mut query = get_keys::v3::Request::new();
    query.device_keys.insert(user.to_owned(), Vec::new());
    let response = client
        .send(query)
        .await
        .map_err(|_| anyhow::anyhow!("Could not check for existing cross-signing keys"))?;
    ensure!(
        response.failures.is_empty(),
        "Could not check for existing cross-signing keys"
    );
    ensure!(
        !response.master_keys.contains_key(user)
            && !response.self_signing_keys.contains_key(user)
            && !response.user_signing_keys.contains_key(user),
        "This account already has cross-signing keys; they will not be replaced"
    );
    Ok(())
}

enum StorageAction<'a> {
    Status(Option<&'a str>),
    Generate(bool),
    SetDefault(&'a str),
}

fn storage_action(args: &str) -> Result<StorageAction<'_>> {
    let mut words = args.split_whitespace();
    Ok(match (words.next(), words.next(), words.next()) {
        (Some("status"), None, None) => StorageAction::Status(None),
        (Some("status"), Some(id), None) if token(id) => StorageAction::Status(Some(id)),
        (Some("generate"), None, None) => StorageAction::Generate(false),
        (Some("generate"), Some("--set-default"), None) => StorageAction::Generate(true),
        (Some("set-default"), Some(id), None) if token(id) => StorageAction::SetDefault(id),
        _ => bail!("Usage: {SSSS_USAGE}"),
    })
}

async fn default_key_id(client: &Client) -> Result<Option<String>> {
    let value = client
        .encryption()
        .secret_storage()
        .fetch_default_key_id()
        .await?;
    value
        .map(|value| {
            let content = value
                .deserialize()
                .context("Secret Storage has malformed default key metadata")?;
            ensure!(
                token(&content.key_id),
                "Secret Storage has an invalid default key ID"
            );
            Ok(content.key_id)
        })
        .transpose()
}

async fn storage_key_info(
    client: &Client,
    id: &str,
) -> Result<Option<SecretStorageKeyEventContent>> {
    let event_type = GlobalAccountDataEventType::SecretStorageKey(id.to_owned());
    client
        .account()
        .fetch_account_data(event_type.clone())
        .await?
        .map(|raw| SecretStorageKeyEventContent::from_parts(&event_type.to_string(), raw.json()))
        .transpose()
        .context("Secret Storage key metadata is invalid")
}

fn validate_storage_kdf(metadata: &SecretStorageKeyEventContent) -> Result<()> {
    if let Some(passphrase) = &metadata.passphrase {
        ensure!(
            passphrase.algorithm == KeyDerivationAlgorithm::Pbkfd2
                && u64::from(passphrase.bits) == 256
                && passphrase.salt.len() <= 1024
                && (1..=u64::from(MAX_KDF_ITERATIONS)).contains(&u64::from(passphrase.iterations)),
            "Secret Storage uses unsupported PBKDF2 parameters"
        );
    }
    Ok(())
}

fn require_verifiable_storage_key(metadata: &SecretStorageKeyEventContent) -> Result<()> {
    ensure!(
        matches!(
            &metadata.algorithm,
            SecretStorageEncryptionAlgorithm::V1AesHmacSha2(key)
                if key.iv.as_ref().is_some_and(|iv| iv.as_bytes().len() == 16)
                    && key.mac.as_ref().is_some_and(|mac| mac.as_bytes().len() == 32)
        ),
        "This key's metadata cannot verify your passphrase or recovery key"
    );
    validate_storage_kdf(metadata)
}

async fn open_storage_key(
    metadata: SecretStorageKeyEventContent,
    password: &str,
) -> Result<SecretStorageKey> {
    validate_storage_kdf(&metadata)?;
    let password = Zeroizing::new(password.to_owned());
    tokio::task::spawn_blocking(move || {
        SecretStorageKey::from_account_data(&password, metadata).map_err(|_| {
            anyhow::anyhow!("Could not open Secret Storage with that recovery key or passphrase")
        })
    })
    .await
    .context("Could not validate the Secret Storage key")?
}

async fn default_storage_key(
    client: &Client,
    password: &str,
    for_write: bool,
) -> Result<SecretStorageKey> {
    let id = default_key_id(client)
        .await?
        .context("Secret Storage has no default key")?;
    let metadata = storage_key_info(client, &id)
        .await?
        .context("Secret Storage has no metadata for its default key")?;
    if for_write {
        require_verifiable_storage_key(&metadata)?;
    }
    open_storage_key(metadata, password).await
}

async fn check_storage_metadata(client: &Client, key: &SecretStorageKey) -> Result<()> {
    let current = storage_key_info(client, key.key_id())
        .await?
        .context("The Secret Storage key metadata was removed")?;
    ensure!(
        serde_json::to_value(current)? == serde_json::to_value(key.event_content())?,
        "The Secret Storage key metadata changed; try again"
    );
    Ok(())
}

async fn check_default_storage_key(client: &Client, key: &SecretStorageKey) -> Result<()> {
    ensure!(
        default_key_id(client).await?.as_deref() == Some(key.key_id()),
        "The Secret Storage default key changed; try again"
    );
    check_storage_metadata(client, key).await
}

async fn fetch_storage_entry(client: &Client, name: &SecretName) -> Result<SecretEventContent> {
    let event = client
        .account()
        .fetch_account_data(name.clone().into())
        .await
        .map_err(|_| anyhow::anyhow!("Could not fetch Secret Storage entry {name}"))?;
    match event {
        Some(raw) => raw
            .deserialize_as_unchecked()
            .map_err(|_| anyhow::anyhow!("Secret Storage entry {name} is malformed")),
        None => Ok(SecretEventContent::new(Default::default())),
    }
}

fn authenticated_entry(
    key: &SecretStorageKey,
    name: &SecretName,
    event: &SecretEventContent,
) -> Result<Option<Zeroizing<Vec<u8>>>> {
    let Some(encrypted) = event.encrypted.get(key.key_id()) else {
        return Ok(None);
    };
    let data: AesHmacSha2EncryptedData = encrypted
        .deserialize_as()
        .map_err(|_| anyhow::anyhow!("Secret Storage entry {name} cannot be decoded"))?;
    let secret = key
        .decrypt(&data, name)
        .map_err(|_| anyhow::anyhow!("Secret Storage entry {name} failed authentication"))?;
    Ok(Some(Zeroizing::new(secret)))
}

fn existing_secret_matches(
    key: &SecretStorageKey,
    name: &SecretName,
    event: &SecretEventContent,
    expected: &str,
) -> Result<bool> {
    let Some(existing) = authenticated_entry(key, name, event)? else {
        return Ok(false);
    };
    ensure!(
        existing.as_slice() == expected.as_bytes(),
        "Secret Storage entry {name} conflicts with this device's secret; refusing to replace it"
    );
    Ok(true)
}

async fn upload_storage(cx: &Context<'_>, user: &UserId) -> Result<Effect> {
    let client = cx.client;
    let password = require_password(cx.password)?;
    let _guard = STORAGE_WRITE_LOCK.lock().await;
    let key = default_storage_key(client, password, true).await?;
    ensure!(
        client
            .encryption()
            .request_user_identity(user)
            .await?
            .is_some(),
        "No cross-signing identity is published for this account"
    );
    let bundle = cx.profile.export_device_secrets(client).await?;
    let backup = bundle.backup.as_ref().map(|backup| match backup {
        BackupSecrets::MegolmBackupV1Curve25519AesSha2(backup) => {
            Zeroizing::new(backup.key.to_base64())
        }
    });
    let secrets = [
        (
            SecretName::CrossSigningMasterKey,
            bundle.cross_signing.master_key.as_str(),
        ),
        (
            SecretName::CrossSigningSelfSigningKey,
            bundle.cross_signing.self_signing_key.as_str(),
        ),
        (
            SecretName::CrossSigningUserSigningKey,
            bundle.cross_signing.user_signing_key.as_str(),
        ),
    ]
    .into_iter()
    .chain(
        backup
            .as_ref()
            .map(|secret| (SecretName::RecoveryKey, secret.as_str())),
    );

    // Detect already visible conflicts before writing anything. Read again
    // before each PUT to merge the latest event and catch changes since then.
    for (name, secret) in secrets.clone() {
        let event = fetch_storage_entry(client, &name).await?;
        existing_secret_matches(&key, &name, &event, secret)?;
    }
    let mut uploaded = 0;
    let mut unchanged = 0;
    for (name, secret) in secrets {
        let update = async {
            check_default_storage_key(client, &key).await?;
            let mut event = fetch_storage_entry(client, &name).await?;
            if existing_secret_matches(&key, &name, &event, secret)? {
                return Ok(false);
            }
            let encrypted = key.encrypt(secret.as_bytes().to_vec(), &name);
            event
                .encrypted
                .insert(key.key_id().to_owned(), Raw::new(&encrypted)?.cast());
            client
                .account()
                .set_account_data_raw(name.clone().into(), Raw::new(&event)?.cast_unchecked())
                .await
                .map_err(|_| anyhow::anyhow!("The server did not confirm the write for {name}"))?;
            Ok::<_, anyhow::Error>(true)
        }
        .await;
        match update {
            Ok(true) => uploaded += 1,
            Ok(false) => unchanged += 1,
            Err(error) => bail!(
                "Secret Storage upload stopped at {name}: {error}. {uploaded} writes confirmed; \
                 {unchanged} identical entries kept. Retrying checks existing entries again."
            ),
        }
    }
    Ok(done(format!(
        "Secret Storage: {uploaded} secrets uploaded; {unchanged} identical entries kept. \
         Matrix cannot prevent concurrent changes from another client."
    )))
}

pub(crate) async fn recover_storage(
    client: &Client,
    password: &str,
    require_cross_signing: bool,
) -> Result<String> {
    let key = default_storage_key(client, password, false).await?;
    let mut entries = Vec::new();
    let mut authenticated = Vec::new();
    let mut missing = Vec::new();
    for name in CROSS_SIGNING_SECRETS
        .into_iter()
        .chain([SecretName::RecoveryKey])
    {
        let event = fetch_storage_entry(client, &name).await?;
        let value = authenticated_entry(&key, &name, &event)?;
        if value.is_some() {
            authenticated.push(name.clone());
        } else {
            missing.push(name.clone());
        }
        entries.push((name, value));
    }
    ensure!(
        !authenticated.is_empty(),
        "No signing or backup secrets are encrypted for this Secret Storage key"
    );
    let verified = secret_names(&authenticated);
    let absent = secret_names(&missing);
    let signing_entries = &entries[..CROSS_SIGNING_SECRETS.len()];
    let has_all_signing_keys = signing_entries.iter().all(|(_, value)| value.is_some());
    ensure!(
        !require_cross_signing || has_all_signing_keys,
        "Secret Storage has an incomplete set of signing keys. Authenticated: {verified}. \
         Missing: {absent}. No keys were imported."
    );
    let encryption = client.encryption();
    if signing_entries.iter().any(|(_, value)| value.is_some()) {
        let user = client.user_id().context("No signed-in user")?;
        ensure!(
            encryption.request_user_identity(user).await?.is_some(),
            "No cross-signing identity is published for this account"
        );
    }
    check_default_storage_key(client, &key).await?;

    // SDK 0.20 cannot import into the live device from a supplied key record.
    // Its compatible recovery path refetches metadata when opening and
    // refetches entries when importing. Check both snapshots and the actual
    // opened key, but neither these checks nor the SDK bound a changed
    // server-supplied KDF or make recovery an atomic read.
    let expected_key = Zeroizing::new(key.to_base58());
    let storage = encryption.secret_storage();
    let password = Zeroizing::new(password.to_owned());
    let runtime = tokio::runtime::Handle::current();
    let store = tokio::task::spawn_blocking(move || {
        runtime
            .block_on(storage.open_secret_store(&password))
            .map_err(|_| anyhow::anyhow!("Could not reopen the authenticated Secret Storage key"))
    })
    .await
    .context("Could not run Secret Storage recovery")??;
    let opened_key = Zeroizing::new(store.secret_storage_key());
    ensure!(
        *opened_key == *expected_key,
        "The Secret Storage key changed; try again"
    );
    check_default_storage_key(client, &key).await?;
    for (name, expected) in &entries {
        let opened = store
            .get_secret(name.clone())
            .await
            .map_err(|_| {
                anyhow::anyhow!("Could not authenticate the opened Secret Storage entry {name}")
            })?
            .map(Zeroizing::new);
        ensure!(
            opened.as_ref().map(|secret| secret.as_bytes())
                == expected.as_deref().map(Vec::as_slice),
            "Secret Storage entry {name} changed; try again"
        );
    }
    if store.import_secrets().await.is_err() {
        bail!(
            "Authenticated Secret Storage entries: {verified}. Recovery did not finish; \
             some keys may already have been saved."
        );
    }
    let status = encryption
        .cross_signing_status()
        .await
        .context("Could not check local signing keys after recovery")?;
    ensure!(
        !require_cross_signing || status.is_complete(),
        "Authenticated Secret Storage entries: {verified}, but a complete set of signing keys \
         is not available locally."
    );
    let signing = if status.is_complete() {
        "All three signing keys are available locally."
    } else {
        "This device still does not have a complete set of signing keys."
    };
    let backup = if encryption.backups().are_enabled().await {
        "Room-key backup is available."
    } else {
        "Room-key backup is not available."
    };
    let absent = if missing.is_empty() {
        String::new()
    } else {
        format!(" Missing from this store: {absent}.")
    };
    Ok(format!(
        "Authenticated Secret Storage entries: {verified}.{absent} {signing} {backup}"
    ))
}

fn secret_names(secrets: &[SecretName]) -> String {
    let mut names = String::new();
    for secret in secrets {
        if !names.is_empty() {
            names.push_str(", ");
        }
        names.push_str(secret.as_str());
    }
    names
}

async fn set_initial_default(client: &Client, key_id: &str) -> Result<()> {
    match default_key_id(client).await? {
        Some(current) if current == key_id => return Ok(()),
        Some(_) => bail!("An existing Secret Storage default key will not be replaced"),
        None => {}
    }
    // Account data has no conditional update; this only checks the last
    // observed default, not a simultaneous write from another client.
    client
        .account()
        .set_account_data(SecretStorageDefaultKeyEventContent::new(key_id.to_owned()))
        .await?;
    Ok(())
}

async fn secret_storage(cx: &Context<'_>, action: StorageAction<'_>) -> Result<Effect> {
    let client = cx.client;
    match action {
        StorageAction::Status(id) => {
            let default = default_key_id(client).await?;
            let Some(id) = id.or(default.as_deref()) else {
                return Ok(show(
                    "Secret Storage",
                    "No default key is configured.".into(),
                ));
            };
            let info = storage_key_info(client, id)
                .await?
                .context("No Secret Storage key has that ID")?;
            let is_default = default.as_deref() == Some(id);
            let password = if info.passphrase.is_some() {
                "yes"
            } else {
                "no"
            };
            Ok(show(
                "Secret Storage",
                format!(
                    "Key ID: {id}\nDefault: {}\nAlgorithm: {}\nPassphrase-based: {password}",
                    if is_default { "yes" } else { "no" },
                    info.algorithm.algorithm()
                ),
            ))
        }
        StorageAction::Generate(make_default) => {
            let password = Zeroizing::new(require_password(cx.password)?.to_owned());
            let _guard = STORAGE_WRITE_LOCK.lock().await;
            if make_default {
                ensure!(
                    default_key_id(client).await?.is_none(),
                    "An existing Secret Storage default key will not be replaced"
                );
            }
            let metadata = tokio::task::spawn_blocking(move || {
                SecretStorageKey::new_from_passphrase(&password)
                    .event_content()
                    .to_owned()
            })
            .await
            .context("Could not derive the new Secret Storage key")?;
            let id = metadata.key_id.clone();
            ensure!(
                storage_key_info(client, &id).await?.is_none(),
                "The generated Secret Storage key ID already exists"
            );
            client.account().set_account_data(metadata).await?;
            if make_default {
                set_initial_default(client, &id).await.with_context(|| {
                    format!("Created Secret Storage key {id}, but setting it as default failed")
                })?;
            }
            Ok(done(format!(
                "Created Secret Storage key {id}. Keep the passphrase somewhere safe.{}",
                if make_default {
                    " Matrix cannot prevent another client from changing the default concurrently."
                } else {
                    ""
                },
            )))
        }
        StorageAction::SetDefault(id) => {
            let password = require_password(cx.password)?;
            let _guard = STORAGE_WRITE_LOCK.lock().await;
            let current = default_key_id(client).await?;
            ensure!(
                current.as_deref().is_none_or(|current| current == id),
                "An existing Secret Storage default key will not be replaced"
            );
            let metadata = storage_key_info(client, id)
                .await?
                .context("No Secret Storage key has that ID")?;
            require_verifiable_storage_key(&metadata)?;
            let key = open_storage_key(metadata, password).await?;
            check_storage_metadata(client, &key).await?;
            set_initial_default(client, id).await?;
            Ok(done(format!(
                "Default Secret Storage key: {id}. \
                 Matrix cannot prevent another client from changing the default concurrently."
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_verify_preserves_element_precedence_for_ambiguous_arguments() {
        const FINGERPRINT: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let args = format!("@alice:example.org {FINGERPRINT}");
        let target = parse_verify(&args).unwrap();
        assert!(target.user.is_none());
        assert_eq!(target.device.as_str(), "@alice:example.org");
        assert_eq!(target.fingerprint, Some(FINGERPRINT));

        let target = parse_verify("@alice:example.org LAPTOP").unwrap();
        assert_eq!(target.user.unwrap().as_str(), "@alice:example.org");
        assert_eq!(target.device.as_str(), "LAPTOP");
        assert!(target.fingerprint.is_none());
        assert!(parse_verify("@alice:example.org LAPTOP typo").is_err());
    }

    #[test]
    fn chat_manual_verification_requires_the_exact_fingerprint() {
        const UPPER: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        const LOWER: &str = "aAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        assert!(require_fingerprint(Some(UPPER), UPPER).is_ok());
        assert!(require_fingerprint(Some(UPPER), LOWER).is_err());
        assert!(require_fingerprint(None, UPPER).is_err());
    }

    #[test]
    fn chat_archive_requires_a_hidden_nonempty_passphrase() {
        assert!(password_prompt("export", "\"\"").is_err());
        assert!(password_prompt("export", "\"backup.txt\" leaked").is_err());
        assert!(
            password_prompt("export", "backup with spaces.txt")
                .unwrap()
                .is_some()
        );
        assert!(require_password(None).is_err());
        assert!(require_password(Some("")).is_err());
        assert!(require_password(Some(" \t")).is_err());
        assert_eq!(require_password(Some(" secret ")).unwrap(), " secret ");
    }

    #[test]
    fn chat_import_checks_a_wrapped_matrix_archive() {
        use matrix_sdk_crypto::encrypt_room_key_export;

        let archive = encrypt_room_key_export(&[], "test passphrase", 1).unwrap();
        let mut lines = archive.lines();
        let header = lines.next().unwrap();
        let (first, second) = lines.next().unwrap().split_at(40);
        let footer = lines.next().unwrap();
        assert!(validate_archive(&format!("{header}\r\n{first}\r\n{second}\r\n{footer}")).is_ok());
        assert!(validate_archive(&format!("{header}\n{first}\n{footer}")).is_err());
    }

    #[test]
    fn chat_encrypted_export_never_replaces_a_destination() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("room-keys.txt");
        let staged = StagedArchive::new(&path).unwrap();
        std::fs::write(staged.path(), b"staged output").unwrap();
        std::fs::write(&path, b"created meanwhile").unwrap();
        assert!(staged.publish(&path).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"created meanwhile");
    }

    #[cfg(unix)]
    #[test]
    fn chat_encrypted_export_is_published_with_private_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("room-keys.txt");
        let staged = StagedArchive::new(&path).unwrap();
        std::fs::write(staged.path(), b"staged output").unwrap();
        staged.publish(&path).unwrap();
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn chat_encrypted_export_does_not_follow_a_dangling_destination_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("archive.txt");
        let target = dir.path().join("not-created.txt");
        std::os::unix::fs::symlink(&target, &destination).unwrap();
        assert!(StagedArchive::new(&destination).is_err());
        assert!(!target.exists());
    }

    #[test]
    fn chat_secret_storage_requires_key_authentication_metadata_before_writes() {
        use matrix_sdk::ruma::{
            events::secret_storage::key::SecretStorageV1AesHmacSha2Properties, serde::Base64,
        };
        let missing_mac = SecretStorageKeyEventContent::new(
            "key-id".into(),
            SecretStorageEncryptionAlgorithm::V1AesHmacSha2(
                SecretStorageV1AesHmacSha2Properties::new(Some(Base64::new(vec![0; 16])), None),
            ),
        );
        assert!(require_verifiable_storage_key(&missing_mac).is_err());
    }

    #[test]
    fn chat_secret_storage_refuses_unsupported_derivation_parameters() {
        use matrix_sdk::ruma::events::secret_storage::key::PassPhrase;

        let mut metadata = SecretStorageKey::new().event_content().clone();
        metadata.passphrase = Some(PassPhrase::new("salt".into(), 5_000_000u32.into()));
        assert!(require_verifiable_storage_key(&metadata).is_err());
        metadata.passphrase = Some(PassPhrase::new("salt".into(), 500_000u32.into()));
        assert!(require_verifiable_storage_key(&metadata).is_ok());
    }

    #[test]
    fn chat_secret_storage_distinguishes_matching_and_conflicting_entries() {
        let key = SecretStorageKey::new();
        let name = SecretName::CrossSigningMasterKey;
        let mut event = SecretEventContent::new(Default::default());
        assert!(!existing_secret_matches(&key, &name, &event, "device secret").unwrap());

        let encrypted = key.encrypt(b"device secret".to_vec(), &name);
        event.encrypted.insert(
            key.key_id().to_owned(),
            Raw::new(&encrypted).unwrap().cast(),
        );
        assert!(existing_secret_matches(&key, &name, &event, "device secret").unwrap());
        assert!(existing_secret_matches(&key, &name, &event, "different secret").is_err());
    }

    #[test]
    fn chat_security_subcommands_reject_destructive_force_and_inline_secrets() {
        assert!(password_prompt("cross-signing", "generate --force").is_err());
        assert!(password_prompt("cross-signing", "fetch --save-to-disk inline").is_err());
        assert!(password_prompt("ssss", "generate inline-secret").is_err());
        assert!(password_prompt("ssss", "set-default key-id inline-secret").is_err());
        assert!(
            password_prompt("cross-signing", "status")
                .unwrap()
                .is_none()
        );
        assert!(password_prompt("ssss", "status key-id").unwrap().is_none());
    }
}
