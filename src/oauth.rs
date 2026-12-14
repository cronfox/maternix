use anyhow::{Context, Result, anyhow, ensure};
use matrix_sdk::{
    authentication::oauth::{
        OAuthAuthorizationData,
        registration::{ApplicationType, ClientMetadata, Localized, OAuthGrantType},
    },
    ruma::serde::Raw,
    utils::local_server::{
        LocalServerBuilder, LocalServerIpAddress, LocalServerRedirectHandle, QueryString,
    },
};
use url::Url;
use zeroize::Zeroizing;

use crate::store::BrowserDevice;

pub(crate) struct Attempt {
    pub authorization: OAuthAuthorizationData,
    pub redirect: Url,
    pub listener: LocalServerRedirectHandle,
}

pub(crate) async fn start(device: &BrowserDevice) -> Result<Attempt> {
    let (redirect, listener) = LocalServerBuilder::new()
        .ip_address(LocalServerIpAddress::Localhostv4)
        .spawn()
        .await
        .context("could not open the browser callback listener")?;
    let oauth = device.client.oauth();
    let metadata = if device.previous.is_none() {
        let client_uri = Localized::new(Url::parse("https://stencil.so/tern")?, None);
        let mut registered_redirect = redirect.clone();
        registered_redirect
            .set_port(None)
            .expect("loopback redirect has a port");
        let mut data = ClientMetadata::new(
            ApplicationType::Native,
            vec![OAuthGrantType::AuthorizationCode {
                redirect_uris: vec![registered_redirect],
            }],
            client_uri,
        );
        data.client_name = Some(Localized::new("Maternix".into(), None));
        Some(Raw::new(&data)?.into())
    } else {
        None
    };
    let device_id = device.previous.as_ref().map(|m| m.device_id.clone());
    let mut login = oauth.login(redirect.clone(), device_id, metadata, None);
    if let Some(previous) = &device.previous {
        login = login.user_id_hint(&previous.user_id);
    }
    let authorization = login.build().await.map_err(|_| {
        anyhow!("could not start browser sign-in; check that the homeserver supports Matrix OAuth and client registration")
    })?;
    ensure!(
        authorization.url.scheme() == "https"
            && authorization.url.username().is_empty()
            && authorization.url.password().is_none()
            && authorization.url.fragment().is_none(),
        "the authorization server returned an unsafe sign-in URL"
    );
    Ok(Attempt {
        authorization,
        redirect,
        listener,
    })
}

pub(crate) fn callback_query(
    input: &str,
    redirect: &Url,
    state: &str,
) -> Result<Zeroizing<String>> {
    let url = Url::parse(input.trim())
        .map_err(|_| anyhow!("paste the complete browser callback address"))?;
    ensure!(
        url.origin() == redirect.origin()
            && url.path() == redirect.path()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "the callback address does not match this sign-in"
    );
    let query = url
        .query()
        .context("the callback address lacks authorization data")?;
    ensure!(
        matches_attempt(query, state),
        "the callback does not match this sign-in"
    );
    Ok(Zeroizing::new(query.into()))
}

pub(crate) fn matches_attempt(query: &str, expected: &str) -> bool {
    let mut state = false;
    let mut result = false;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match key.as_ref() {
            "state" if !state && value == expected => state = true,
            "code" | "error" if !result && !value.is_empty() => result = true,
            "state" | "code" | "error" => return false,
            _ => (),
        }
    }
    state && result
}

pub(crate) async fn finish(device: &BrowserDevice, mut query: Zeroizing<String>) -> Result<()> {
    let query = QueryString(std::mem::take(&mut *query));
    device
        .client
        .oauth()
        .finish_login(query.into())
        .await
        .map_err(|_| {
            anyhow!(
                "browser authorization was denied or could not be completed; start a new sign-in"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_callback_must_match_listener_and_attempt() {
        let redirect = Url::parse("http://127.0.0.1:51234/").unwrap();
        let valid = "http://127.0.0.1:51234/?code=abc&state=current";
        assert!(callback_query(valid, &redirect, "current").is_ok());
        for invalid in [
            "http://localhost:51234/?code=abc&state=current",
            "http://127.0.0.1:51235/?code=abc&state=current",
            "http://127.0.0.1:51234/other?code=abc&state=current",
            "http://127.0.0.1:51234/?code=abc&state=old",
            "http://127.0.0.1:51234/?code=abc&state=current&state=old",
            "http://127.0.0.1:51234/?code=abc&error=access_denied&state=current",
            "http://127.0.0.1:51234/?code=abc&state=current#fragment",
        ] {
            assert!(
                callback_query(invalid, &redirect, "current").is_err(),
                "{invalid}"
            );
        }
    }
}
