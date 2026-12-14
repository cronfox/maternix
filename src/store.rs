use std::{
    env,
    fs::{self, DirBuilder, File, OpenOptions, TryLockError},
    io::{BufReader, ErrorKind},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

use anyhow::{Context, Result, anyhow, bail, ensure};
use matrix_sdk::{
    Client, ClientBuilder, SessionMeta, SessionTokens, SqliteCryptoStore,
    authentication::{
        AuthSession,
        matrix::MatrixSession,
        oauth::{ClientId, OAuthSession, UserSession},
    },
    config::RequestConfig,
    encryption::{BackupDownloadStrategy, EncryptionSettings},
    reqwest,
    ruma::api::client::{
        session::login::v3 as matrix_login,
        uiaa::{MatrixUserIdentifier, UserIdentifier},
    },
};
use matrix_sdk_crypto::store::CryptoStore;
use serde::{Deserialize, Serialize};
use url::{Host, Url};

const SESSION_FILE: &str = "session.json";
const SEND_KEY_FILE: &str = "send-key.json";
const DEVICE_PREFIX: &str = "device-";
// SDK 0.20 keeps this name private. Check it before restoring so a missing
// crypto store cannot silently generate a different identity for this device.
const CRYPTO_DB: &str = "matrix-sdk-crypto.sqlite3";

pub(crate) struct Profile {
    path: PathBuf,
    _lock: File,
    session_lock: Mutex<()>,
}

#[derive(Deserialize, Serialize)]
struct SavedSession {
    homeserver: String,
    device_store: String,
    session: MatrixSession,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_id: Option<ClientId>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthMethod {
    Password,
    Browser,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum SendKey {
    #[default]
    Enter,
    CtrlEnter,
}

impl SendKey {
    pub(crate) fn chord(self) -> &'static str {
        match self {
            Self::Enter => "enter",
            Self::CtrlEnter => "ctrl+enter",
        }
    }

    pub(crate) fn toggled(self) -> Self {
        match self {
            Self::Enter => Self::CtrlEnter,
            Self::CtrlEnter => Self::Enter,
        }
    }
}

impl SavedSession {
    fn into_auth(self) -> AuthSession {
        match self.client_id {
            Some(client_id) => OAuthSession {
                client_id,
                user: UserSession {
                    meta: self.session.meta,
                    tokens: self.session.tokens,
                },
            }
            .into(),
            None => self.session.into(),
        }
    }

    fn from_client(client: &Client, device_store: String) -> Result<Self> {
        let (session, client_id) =
            match client.session().context("missing Matrix sign-in session")? {
                AuthSession::Matrix(session) => (session, None),
                AuthSession::OAuth(session) => (
                    MatrixSession {
                        meta: session.user.meta,
                        tokens: session.user.tokens,
                    },
                    Some(session.client_id),
                ),
                _ => bail!("unsupported Matrix sign-in session"),
            };
        Ok(Self {
            homeserver: client.homeserver().to_string(),
            device_store,
            session,
            client_id,
        })
    }
}

pub(crate) struct BrowserDevice {
    pub client: Client,
    pub previous: Option<SessionMeta>,
    device_store: String,
    fresh: Option<tempfile::TempDir>,
}

impl BrowserDevice {
    pub fn save(self, profile: &Profile) -> Result<Client> {
        let _lock = profile.session_lock.lock().unwrap();
        let saved = SavedSession::from_client(&self.client, self.device_store)?;
        if let Some(previous) = &self.previous {
            ensure!(
                saved.session.meta == *previous,
                "the authorization did not return the original Matrix device"
            );
        }
        if let Some(fresh) = self.fresh {
            sync_directory(&fresh.keep()).context("could not sync the Matrix device directory")?;
        }
        profile.write_session(&saved)?;
        Ok(self.client)
    }
}

impl Profile {
    pub(crate) fn open() -> Result<Self> {
        let path = if let Some(path) = env::var_os("MATERNIX_DATA_DIR") {
            ensure!(!path.is_empty(), "MATERNIX_DATA_DIR is empty");
            PathBuf::from(path)
        } else {
            dirs::data_local_dir()
                .context("could not find the user-local data directory")?
                .join("maternix")
        };
        Self::open_at(path)
    }

    pub(crate) fn send_key(&self) -> Result<SendKey> {
        let path = self.path.join(SEND_KEY_FILE);
        if credential_metadata(&path)?.is_none() {
            return Ok(SendKey::default());
        }
        Ok(serde_json::from_reader(BufReader::new(File::open(path)?))?)
    }

    pub(crate) fn save_send_key(&self, key: SendKey) -> Result<()> {
        self.write_json(SEND_KEY_FILE, &key)
    }

    fn open_at(path: PathBuf) -> Result<Self> {
        let path = std::path::absolute(path).context("could not resolve the profile path")?;
        let mut builder = DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        builder.mode(0o700);
        builder
            .create(&path)
            .context("could not create the profile directory")?;
        require_private_directory(&path).context("could not open the profile directory")?;

        // Keep the lockfile in place even on exit: deleting it would let two
        // processes lock different files at the same path.
        let lock_path = path.join("profile.lock");
        credential_metadata(&lock_path).context("invalid profile lock file")?;
        let lock = private_open_options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)
            .context("could not open the profile lock file")?;
        match lock.try_lock() {
            Ok(()) => Ok(Self {
                path,
                _lock: lock,
                session_lock: Mutex::new(()),
            }),
            Err(TryLockError::WouldBlock) => Err(anyhow!("this Maternix profile is already open")),
            Err(TryLockError::Error(error)) => Err(error).context("could not lock the profile"),
        }
    }

    fn saved(&self) -> Result<Option<SavedSession>> {
        let path = self.path.join(SESSION_FILE);
        if credential_metadata(&path)
            .context("invalid saved Matrix session file")?
            .is_none()
        {
            return Ok(None);
        }
        let file = File::open(path).context("could not open the saved Matrix session")?;
        let saved: SavedSession = serde_json::from_reader(BufReader::new(file))
            .map_err(|_| anyhow!("the saved Matrix session is invalid"))?;
        Ok(Some(saved))
    }

    pub(crate) async fn export_device_secrets(
        &self,
        client: &Client,
    ) -> Result<matrix_sdk_crypto::types::SecretsBundle> {
        let saved = self.saved()?.context("No saved Matrix device")?;
        let meta = client.session_meta().context("Not signed in")?;
        ensure!(
            &saved.session.meta == meta,
            "The saved Matrix device has changed"
        );
        let store = self.device_store_path(&saved.device_store)?;
        verify_device_store(&store, meta).await?;
        let (user, secrets) =
            matrix_sdk::encryption::export_secrets_bundle_from_store(&store, None)
                .await
                .context("Could not read cross-signing secrets from the saved device")?
                .context("The saved device has no cross-signing secrets")?;
        ensure!(
            user == meta.user_id,
            "The crypto store belongs to a different account"
        );
        Ok(secrets)
    }

    pub(crate) async fn restore(self: &Arc<Self>) -> Result<Option<Client>> {
        let Some(saved) = self.saved()? else {
            return Ok(None);
        };
        let homeserver = homeserver_url(&saved.homeserver).context("invalid saved homeserver")?;
        let store = self.device_store_path(&saved.device_store)?;
        verify_device_store(&store, &saved.session.meta).await?;
        let client = device_client(&homeserver, &store, saved.client_id.is_some()).await?;
        if saved.client_id.is_some() {
            self.save_refreshes(&client, saved.device_store.clone())?;
        }
        client
            .restore_session(saved.into_auth())
            .await
            .map_err(|_| anyhow!("could not open the Matrix device session"))?;
        Ok(Some(client))
    }

    pub(crate) fn discard_revoked_device(&self) -> Result<()> {
        let _lock = self.session_lock.lock().unwrap();
        let Some(saved) = self.saved()? else {
            return Ok(());
        };
        let store = self.device_store_path(&saved.device_store)?;
        fs::remove_file(self.path.join(SESSION_FILE))
            .context("could not remove the revoked Matrix session")?;
        sync_directory(&self.path).context("could not sync the profile directory")?;
        match fs::remove_dir_all(store) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                Err(e).context("could not remove the revoked device store")
            }
            _ => Ok(()),
        }
    }

    pub(crate) async fn login(
        &self,
        homeserver: &str,
        username: &str,
        password: &str,
        reuse_device: bool,
    ) -> Result<Client> {
        let homeserver = homeserver_url(homeserver)?;
        let previous = if reuse_device {
            let saved = self
                .saved()?
                .context("the previous Matrix session is missing")?;
            ensure!(
                saved.client_id.is_none(),
                "this Matrix device requires browser sign-in"
            );
            let user = &saved.session.meta.user_id;
            ensure!(
                homeserver_url(&saved.homeserver)? == homeserver
                    && (username == user.as_str() || username == user.localpart()),
                "reauthentication requires the same homeserver and Matrix user"
            );
            let store = self.device_store_path(&saved.device_store)?;
            verify_device_store(&store, &saved.session.meta).await?;
            Some((saved, store))
        } else {
            None
        };
        // Send just the login request first. SDK LoginBuilder activates the
        // session (and starts authenticated background tasks) immediately,
        // before we could validate the endpoint in a login well-known.
        let login_client = client_builder(&homeserver)?
            .build()
            .await
            .map_err(|_| anyhow!("could not initialize Matrix sign-in"))?;
        let identifier = UserIdentifier::Matrix(MatrixUserIdentifier::new(username.to_owned()));
        let mut request = matrix_login::Request::new(matrix_login::LoginInfo::Password(
            matrix_login::Password::new(identifier, password.to_owned()),
        ));
        request.initial_device_display_name = Some("Maternix".to_owned());
        if let Some((saved, _)) = &previous {
            request.device_id = Some(saved.session.meta.device_id.clone());
        }
        let response = login_client
            .send(request)
            .with_request_config(RequestConfig::new().disable_retry())
            .await
            .map_err(|_| anyhow!("Matrix sign-in failed; check the homeserver and credentials"))?;
        drop(login_client);

        let effective = effective_homeserver(
            homeserver,
            response
                .well_known
                .as_ref()
                .map(|info| info.homeserver.base_url.as_str()),
        )?;
        let session = MatrixSession {
            meta: SessionMeta {
                user_id: response.user_id,
                device_id: response.device_id,
            },
            tokens: SessionTokens {
                access_token: response.access_token,
                refresh_token: response.refresh_token,
            },
        };
        if let Some((saved, store)) = previous {
            ensure!(
                session.meta.user_id == saved.session.meta.user_id
                    && session.meta.device_id == saved.session.meta.device_id
                    && effective == homeserver_url(&saved.homeserver)?,
                "the homeserver did not return the original Matrix device"
            );
            let client = open_device(&effective, &store, session).await?;
            self.save_session(&SavedSession::from_client(&client, saved.device_store)?)?;
            return Ok(client);
        }

        let store = self.create_device_store()?;
        let device_store = store
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .context("invalid Matrix device store name")?
            .to_owned();
        let client = open_device(&effective, store.path(), session).await?;
        let store = store.keep();
        sync_directory(&store).context("could not sync the Matrix device directory")?;

        self.save_session(&SavedSession::from_client(&client, device_store)?)?;
        Ok(client)
    }

    pub(crate) async fn browser_device(
        self: &Arc<Self>,
        input: &str,
        reuse: bool,
    ) -> Result<BrowserDevice> {
        let homeserver = oauth_homeserver(input).await?;
        let (store, device_store, fresh, previous, client_id) = if reuse {
            let saved = self
                .saved()?
                .context("the previous Matrix session is missing")?;
            let client_id = saved
                .client_id
                .context("this Matrix device requires password sign-in")?;
            ensure!(
                homeserver_url(&saved.homeserver)? == homeserver,
                "reauthentication requires the original homeserver"
            );
            let store = self.device_store_path(&saved.device_store)?;
            verify_device_store(&store, &saved.session.meta).await?;
            (
                store,
                saved.device_store,
                None,
                Some(saved.session.meta),
                Some(client_id),
            )
        } else {
            let fresh = self.create_device_store()?;
            let path = fresh.path().to_owned();
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .context("invalid Matrix device store name")?
                .to_owned();
            (path, name, Some(fresh), None, None)
        };
        let client = device_client(&homeserver, &store, true).await?;
        if let Some(client_id) = client_id {
            client.oauth().restore_registered_client(client_id);
        }
        self.save_refreshes(&client, device_store.clone())?;
        Ok(BrowserDevice {
            client,
            device_store,
            fresh,
            previous,
        })
    }

    fn save_refreshes(self: &Arc<Self>, client: &Client, device_store: String) -> Result<()> {
        let profile = Arc::downgrade(self);
        client.set_session_callbacks(
            Box::new(|client| {
                client
                    .session_tokens()
                    .context("missing Matrix session tokens")
                    .map_err(Into::into)
            }),
            Box::new(move |client| {
                let Some(profile) = profile.upgrade() else {
                    return Ok(());
                };
                let _lock = profile.session_lock.lock().unwrap();
                // A refresh that finishes after logout or replacement must not
                // resurrect the old session file.
                if profile
                    .saved()?
                    .is_some_and(|saved| saved.device_store == device_store)
                {
                    let saved = SavedSession::from_client(&client, device_store.clone())?;
                    profile.write_session(&saved)?;
                }
                Ok(())
            }),
        )?;
        Ok(())
    }

    fn create_device_store(&self) -> Result<tempfile::TempDir> {
        let mut builder = tempfile::Builder::new();
        builder.prefix(DEVICE_PREFIX);
        #[cfg(unix)]
        builder.permissions(fs::Permissions::from_mode(0o700));
        let store = builder
            .tempdir_in(&self.path)
            .context("could not create a Matrix device store")?;
        // SQLite will initialize this empty file in place, with private
        // permissions on the file as well as its containing directory.
        private_open_options()
            .write(true)
            .create_new(true)
            .open(store.path().join(CRYPTO_DB))
            .context("could not create a private Matrix crypto database")?;
        Ok(store)
    }

    fn device_store_path(&self, name: &str) -> Result<PathBuf> {
        ensure!(
            name.strip_prefix(DEVICE_PREFIX).is_some_and(
                |id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
            ),
            "invalid saved Matrix device store name"
        );
        Ok(self.path.join(name))
    }

    fn save_session(&self, saved: &SavedSession) -> Result<()> {
        let _lock = self.session_lock.lock().unwrap();
        self.write_session(saved)
    }

    fn write_session(&self, saved: &SavedSession) -> Result<()> {
        self.write_json(SESSION_FILE, saved)
            .context("could not save the Matrix session")
    }

    fn write_json(&self, name: &str, value: &impl Serialize) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(&self.path)?;
        serde_json::to_writer(file.as_file_mut(), value)?;
        file.as_file().sync_all()?;
        file.persist(self.path.join(name))
            .map_err(|error| error.error)?;
        sync_directory(&self.path).context("could not sync the profile directory")
    }
}

fn homeserver_url(input: &str) -> Result<Url> {
    let input = input.trim();
    let authority = input
        .split_once("://")
        .and_then(|(_, rest)| rest.split(['/', '?', '#']).next())
        .unwrap_or_default();
    // The URL parser normalizes away empty userinfo and some malformed forms.
    ensure!(
        !authority.is_empty()
            && !authority.contains('@')
            && !input
                .bytes()
                .any(|byte| byte.is_ascii_control() || byte == b'\\'),
        "enter a homeserver URL without credentials"
    );
    let url = Url::parse(input).map_err(|_| anyhow!("invalid homeserver URL"))?;
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "the homeserver URL must not include credentials, a query, or a fragment"
    );
    let loopback = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    ensure!(
        url.has_host() && (url.scheme() == "https" || (url.scheme() == "http" && loopback)),
        "the homeserver URL must use HTTPS, except for loopback HTTP"
    );
    Ok(url)
}

fn effective_homeserver(configured: Url, well_known: Option<&str>) -> Result<Url> {
    let Some(discovered) = well_known else {
        return Ok(configured);
    };
    let discovered =
        homeserver_url(discovered).context("invalid homeserver in the login response")?;
    ensure!(
        discovered.scheme() == "https" || discovered.origin() == configured.origin(),
        "the login response cannot switch to a different HTTP origin"
    );
    Ok(discovered)
}

async fn oauth_homeserver(input: &str) -> Result<Url> {
    let input = input.trim();
    if input.contains("://") {
        let url = homeserver_url(input)?;
        ensure!(
            url.scheme() == "https",
            "browser sign-in requires an HTTPS homeserver"
        );
        return Ok(url);
    }
    let name = <&matrix_sdk::ruma::ServerName>::try_from(input)
        .map_err(|_| anyhow!("enter a Matrix server name or HTTPS homeserver URL"))?;
    let client = Client::builder()
        .http_client(http_client(true)?)
        .server_name_or_homeserver_url(name.as_str())
        .build()
        .await
        .map_err(|_| anyhow!("could not discover the Matrix homeserver"))?;
    let endpoint = homeserver_url(client.homeserver().as_str())?;
    ensure!(
        endpoint.scheme() == "https",
        "browser sign-in requires an HTTPS homeserver"
    );
    Ok(endpoint)
}

fn http_client(https: bool) -> Result<reqwest::Client> {
    let mut http = reqwest::Client::builder()
        .user_agent("Maternix")
        .https_only(https)
        .min_tls_version(reqwest::tls::Version::TLS_1_2)
        // Never forward a login body or authenticated request to a redirect.
        .redirect(reqwest::redirect::Policy::none());
    if !https {
        http = http.no_proxy();
    }
    http.build()
        .context("could not initialize the Matrix HTTP client")
}

fn client_builder(homeserver: &Url) -> Result<ClientBuilder> {
    let http = http_client(homeserver.scheme() == "https")?;
    Ok(Client::builder()
        .homeserver_url(homeserver)
        .http_client(http)
        .disable_well_known_lookup(true)
        .respect_login_well_known(false))
}

async fn verify_device_store(store: &Path, meta: &SessionMeta) -> Result<()> {
    require_private_directory(store).context("could not open the saved Matrix device store")?;
    ensure!(
        credential_metadata(&store.join(CRYPTO_DB))
            .context("invalid saved Matrix crypto store")?
            .is_some_and(|metadata| metadata.len() > 0),
        "the saved Matrix crypto store is missing or empty"
    );
    let crypto = SqliteCryptoStore::open(store, None)
        .await
        .context("could not read the saved device store")?;
    let account = crypto
        .load_account()
        .await
        .context("could not read the saved device identity")?;
    ensure!(
        account.is_some_and(|a| a.user_id() == &*meta.user_id && a.device_id() == &*meta.device_id),
        "the saved Matrix crypto store does not contain the original device identity"
    );
    Ok(())
}

async fn device_client(homeserver: &Url, store: &Path, oauth: bool) -> Result<Client> {
    let mut builder = client_builder(homeserver)?.sqlite_store(store, None);
    if oauth {
        builder = builder.handle_refresh_tokens();
    }
    builder
        .with_encryption_settings(EncryptionSettings {
            auto_enable_cross_signing: false,
            auto_enable_backups: false,
            // Download missing historical keys when opening their events.
            backup_download_strategy: BackupDownloadStrategy::AfterDecryptionFailure,
        })
        .build()
        .await
        .map_err(|_| anyhow!("could not open the Matrix device store"))
}

async fn open_device(homeserver: &Url, store: &Path, session: MatrixSession) -> Result<Client> {
    let client = device_client(homeserver, store, false).await?;
    client
        .restore_session(session)
        .await
        .map_err(|_| anyhow!("could not open the Matrix device session"))?;
    Ok(client)
}

fn private_open_options() -> OpenOptions {
    let options = OpenOptions::new();
    #[cfg(unix)]
    let options = {
        let mut options = options;
        options.mode(0o600);
        options
    };
    options
}

fn credential_metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(metadata.is_file(), "not a regular file");
    #[cfg(unix)]
    ensure!(
        metadata.permissions().mode() & 0o7777 == 0o600,
        "credentials must have file permissions 0600"
    );
    Ok(Some(metadata))
}

fn require_private_directory(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(metadata.is_dir(), "not a directory");
    #[cfg(unix)]
    ensure!(
        metadata.permissions().mode() & 0o777 == 0o700,
        "profile and device directories must have permissions 0700"
    );
    Ok(())
}

fn sync_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_send_shortcut_survives_reopening_the_profile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile");
        {
            let profile = Profile::open_at(path.clone()).unwrap();
            assert!(profile.send_key().unwrap() == SendKey::Enter);
            profile.save_send_key(SendKey::CtrlEnter).unwrap();
        }
        let profile = Profile::open_at(path).unwrap();
        assert!(profile.send_key().unwrap() == SendKey::CtrlEnter);
    }

    #[test]
    fn accepts_https_and_explicit_loopback_http_homeservers() {
        for input in [
            "https://matrix.example.org/base",
            "http://127.0.0.1:8008/",
            "http://[::1]:8008/",
        ] {
            assert!(homeserver_url(input).is_ok());
        }
    }

    #[test]
    fn rejects_insecure_or_credential_bearing_homeservers() {
        for input in [
            "http://matrix.example.org/",
            "http://localhost:8008/",
            "http://localhost.example.org/",
            "http://localhost@matrix.example.org/",
            "https://user@example.org/",
            "https://user:secret@example.org/",
            "https://@example.org/",
            "https://example.org/?access_token=secret",
            "https://example.org/#secret",
            "https:example.org",
            "matrix.example.org",
        ] {
            let error = homeserver_url(input).expect_err("unsafe URL accepted");
            assert!(!format!("{error:#}").contains("secret"));
        }
    }

    #[test]
    fn holds_an_exclusive_profile_lock_until_drop() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("profile");
        let first = Profile::open_at(path.clone()).unwrap();
        assert!(Profile::open_at(path.clone()).is_err());
        drop(first);
        assert!(Profile::open_at(path).is_ok());
    }

    #[test]
    fn login_discovery_requires_https_or_the_original_loopback_origin() {
        let original = homeserver_url("https://matrix.example.org").unwrap();
        let discovered = effective_homeserver(
            original.clone(),
            Some("https://delegate.example.org/matrix"),
        )
        .unwrap();
        assert_eq!(discovered.as_str(), "https://delegate.example.org/matrix");
        assert!(effective_homeserver(original, Some("http://localhost:8008/")).is_err());

        let original = homeserver_url("http://127.0.0.1:8008").unwrap();
        assert!(effective_homeserver(original.clone(), Some("http://127.0.0.1:8008/api")).is_ok());
        assert!(effective_homeserver(original, Some("http://127.0.0.1:8080/")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn creates_a_private_device_directory_and_crypto_file() {
        let temp = tempfile::tempdir().unwrap();
        let profile = Profile::open_at(temp.path().join("profile")).unwrap();
        let store = profile.create_device_store().unwrap();
        assert_eq!(
            store.path().metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        let crypto = store.path().join(CRYPTO_DB).metadata().unwrap();
        assert_eq!(crypto.permissions().mode() & 0o777, 0o600);
    }

    #[tokio::test]
    async fn a_database_without_an_olm_account_cannot_resume_an_existing_device() {
        let temp = tempfile::tempdir().unwrap();
        let profile = Profile::open_at(temp.path().join("profile")).unwrap();
        let store = profile.create_device_store().unwrap();
        drop(SqliteCryptoStore::open(store.path(), None).await.unwrap());
        let meta = SessionMeta {
            user_id: matrix_sdk::ruma::user_id!("@alice:example.org").to_owned(),
            device_id: "ORIGINAL".into(),
        };
        let error = verify_device_store(store.path(), &meta).await.unwrap_err();
        assert!(error.to_string().contains("original device identity"));
    }
}
