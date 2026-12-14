use std::{borrow::Cow, io::Read};

use matrix_sdk::{
    Client,
    media::{MediaFormat, MediaRequestParameters},
    reqwest::{Request, Response, StatusCode, header::LOCATION},
    ruma::{
        MxcUri,
        api::{
            Metadata, OutgoingRequestExt,
            auth_scheme::SendAccessToken,
            client::{authenticated_media, media},
        },
        events::room::MediaSource,
    },
};
use matrix_sdk_crypto::{AttachmentDecryptor, MediaEncryptionInfo};
use url::Url;

pub(crate) const MAX_BYTES: usize = 8 * 1024 * 1024;

pub(crate) fn uri(source: &MediaSource) -> &MxcUri {
    match source {
        MediaSource::Plain(uri) => uri,
        MediaSource::Encrypted(file) => &file.url,
    }
}

async fn request(client: &Client, params: &MediaRequestParameters) -> Option<Request> {
    let versions = client.supported_versions().await.ok()?;
    let base = client.homeserver();
    let uri = uri(&params.source);
    let thumbnail = match (&params.source, &params.format) {
        (MediaSource::Plain(_), MediaFormat::Thumbnail(settings)) => Some(settings),
        _ => None,
    };
    let request = if authenticated_media::get_content::v1::Request::PATH_BUILDER
        .is_supported(&versions)
    {
        let token = client.access_token()?;
        let auth = SendAccessToken::IfRequired(&token);
        if let Some(settings) = thumbnail {
            let mut request = authenticated_media::get_content_thumbnail::v1::Request::from_uri(
                uri,
                settings.width,
                settings.height,
            )
            .ok()?;
            request.method = Some(settings.method.clone());
            request.try_into_http_request::<Vec<u8>>(base.as_str(), auth, Cow::Borrowed(&versions))
        } else {
            authenticated_media::get_content::v1::Request::from_uri(uri)
                .ok()?
                .try_into_http_request::<Vec<u8>>(base.as_str(), auth, Cow::Borrowed(&versions))
        }
    } else if let Some(settings) = thumbnail {
        #[allow(deprecated)]
        let request = {
            let mut request = media::get_content_thumbnail::v3::Request::from_url(
                uri,
                settings.width,
                settings.height,
            )
            .ok()?;
            request.method = Some(settings.method.clone());
            request
        };
        request.try_into_http_request::<Vec<u8>>(
            base.as_str(),
            SendAccessToken::None,
            Cow::Borrowed(&versions),
        )
    } else {
        #[allow(deprecated)]
        let request = media::get_content::v3::Request::from_url(uri).ok()?;
        request.try_into_http_request::<Vec<u8>>(
            base.as_str(),
            SendAccessToken::None,
            Cow::Borrowed(&versions),
        )
    }
    .ok()?;
    Request::try_from(request).ok()
}

fn cdn_url(base: &Url, location: &str) -> Option<Url> {
    let url = base.join(location).ok()?;
    (url.scheme() == "https" && url.username().is_empty() && url.password().is_none())
        .then_some(url)
}

#[derive(Debug)]
pub(crate) enum DownloadError {
    TooLarge,
    Unavailable,
    InvalidCiphertext,
}

async fn bounded_body(mut response: Response, limit: usize) -> Result<Vec<u8>, DownloadError> {
    let length = response.content_length().unwrap_or(0);
    if length > limit as u64 {
        return Err(DownloadError::TooLarge);
    }
    let mut data = Vec::with_capacity(length as usize);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| DownloadError::Unavailable)?
    {
        if chunk.len() > limit - data.len() {
            return Err(DownloadError::TooLarge);
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

pub(crate) async fn download(client: &Client, params: &MediaRequestParameters) -> Option<Vec<u8>> {
    download_bounded(client, params, MAX_BYTES).await.ok()
}

pub(crate) async fn download_bounded(
    client: &Client,
    params: &MediaRequestParameters,
    limit: usize,
) -> Result<Vec<u8>, DownloadError> {
    // The SDK's normal response parser buffers the entire response, so use its
    // typed Matrix request and the profile's HTTP client, but stream the body.
    let http = client.http_client().raw();
    let request = request(client, params)
        .await
        .ok_or(DownloadError::Unavailable)?;
    let mut response = http
        .execute(request)
        .await
        .map_err(|_| DownloadError::Unavailable)?;
    for _ in 0..3 {
        if !matches!(
            response.status(),
            StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT
        ) {
            break;
        }
        let location = response
            .headers()
            .get(LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or(DownloadError::Unavailable)?;
        let url = cdn_url(response.url(), location).ok_or(DownloadError::Unavailable)?;
        // Redirects are media-only and carry no Matrix authorization header.
        response = http
            .get(url)
            .send()
            .await
            .map_err(|_| DownloadError::Unavailable)?;
    }
    if !response.status().is_success() {
        return Err(DownloadError::Unavailable);
    }
    let data = bounded_body(response, limit).await?;
    if let MediaSource::Encrypted(file) = &params.source {
        let info = file.as_ref().clone().into();
        return tokio::task::spawn_blocking(move || decrypt_attachment(data, info))
            .await
            .map_err(|_| DownloadError::Unavailable)?;
    }
    Ok(data)
}

fn decrypt_attachment(data: Vec<u8>, info: MediaEncryptionInfo) -> Result<Vec<u8>, DownloadError> {
    // Read through EOF so the SDK checks the ciphertext hash before use.
    let mut input = data.as_slice();
    let mut decryptor =
        AttachmentDecryptor::new(&mut input, info).map_err(|_| DownloadError::InvalidCiphertext)?;
    let mut plaintext = Vec::with_capacity(data.len());
    decryptor
        .read_to_end(&mut plaintext)
        .map_err(|_| DownloadError::InvalidCiphertext)?;
    Ok(plaintext)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };

    #[tokio::test]
    async fn chat_preview_rejects_oversized_chunked_response_without_a_content_length() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut input = [0; 1024];
            assert_ne!(socket.read(&mut input).unwrap(), 0);
            socket.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n").unwrap();
        });
        let response = matrix_sdk::reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(url)
            .send()
            .await
            .unwrap();
        assert!(matches!(
            bounded_body(response, 5).await,
            Err(DownloadError::TooLarge)
        ));
        server.join().unwrap();
    }

    #[test]
    fn chat_media_returns_only_hash_verified_plaintext() {
        use matrix_sdk_crypto::AttachmentEncryptor;

        let message = b"Attachment";
        let mut input = message.as_slice();
        let mut encryptor = AttachmentEncryptor::new(&mut input);
        let mut ciphertext = Vec::new();
        encryptor.read_to_end(&mut ciphertext).unwrap();
        let info = encryptor.finish();
        let truncated = ciphertext[..ciphertext.len() - 1].to_vec();
        let truncated_info = MediaEncryptionInfo {
            encryption_info: info.encryption_info.clone(),
            hashes: info.hashes.clone(),
        };
        assert_eq!(
            decrypt_attachment(ciphertext, info).unwrap(),
            message.as_slice()
        );
        assert!(matches!(
            decrypt_attachment(truncated, truncated_info),
            Err(DownloadError::InvalidCiphertext)
        ));
    }

    #[test]
    fn chat_media_cdn_locations_require_https_and_no_embedded_credentials() {
        let base =
            Url::parse("https://matrix.example.org/_matrix/client/v1/media/download/id").unwrap();
        assert_eq!(
            cdn_url(&base, "/cdn/file").unwrap().as_str(),
            "https://matrix.example.org/cdn/file"
        );
        assert!(cdn_url(&base, "https://cdn.example.org/file").is_some());
        assert!(cdn_url(&base, "http://cdn.example.org/file").is_none());
        assert!(cdn_url(&base, "https://user:password@cdn.example.org/file").is_none());
    }
}
