//! The thin layer between `reqwest` and the protocol: URLs, bearers, and what a status
//! code means.

use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::connect::proto::{ConnectError, SessionErrorMessage};
use crate::connect::tls::TlsClient;

/// What an S2 Connect endpoint answered.
///
/// The specification assigns meanings to particular codes on particular operations, and
/// they are not interchangeable — a `401` on `requestConnectionDetails` means "restart the
/// pairing", a `403` on the same operation means "this attempt is dead". Keeping the code
/// rather than collapsing everything into one error is what lets a driver tell them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status(pub u16);

impl Status {
    /// Whether the request succeeded.
    #[must_use]
    pub const fn is_success(self) -> bool {
        self.0 >= 200 && self.0 < 300
    }

    /// `401` — the bearer was not accepted.
    #[must_use]
    pub const fn is_unauthorized(self) -> bool {
        self.0 == 401
    }

    /// `403` — the challenge response was wrong; the attempt cannot proceed.
    #[must_use]
    pub const fn is_forbidden(self) -> bool {
        self.0 == 403
    }

    /// `503`, "try again soon", or `429`, which deployed servers answer instead.
    #[must_use]
    pub const fn is_busy(self) -> bool {
        matches!(self.0, 429 | 503)
    }
}

impl core::fmt::Display for Status {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Any error, as what a host's own storage fails with.
pub type BoxError = Box<dyn core::error::Error + Send + Sync>;

/// Anything that can go wrong talking to an S2 Connect endpoint.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The protocol refused to advance. Everything that is a *rule* surfaces here.
    #[error(transparent)]
    Protocol(#[from] ConnectError),
    /// TLS could not be set up, or the certificate could not be read.
    #[error(transparent)]
    Tls(#[from] crate::connect::tls::Error),
    /// The request never completed.
    #[error("{operation} failed: {source}")]
    Transport {
        /// Which operation.
        operation: &'static str,
        /// Why.
        source: BoxError,
    },
    /// The endpoint answered, but not with success.
    #[error("{operation} answered {status}{}", match .detail { Some(d) => alloc::format!(": {d}"), None => String::new() })]
    Http {
        /// Which operation.
        operation: &'static str,
        /// What it answered.
        status: Status,
        /// The body, when there was one worth keeping.
        detail: Option<String>,
    },
    /// The endpoint answered with success and a body we could not read.
    #[error("{operation} answered with a body that is not what the schema defines: {source}")]
    Body {
        /// Which operation.
        operation: &'static str,
        /// Why.
        source: serde_json::Error,
    },
    /// The URL is not one we can dial.
    #[error("{0} is not a usable URL")]
    Url(String),
    /// What was to be persisted could not be, so the server was not told that it was.
    #[error("could not persist: {0}")]
    Store(BoxError),
    /// Roles and deployments make this node the communication server, and it is none:
    /// see [`Pairing::with_communication_server`](super::Pairing::with_communication_server).
    #[error("this node would have to be the communication server")]
    NoCommunicationServer,
    /// The endpoint's version index offers no API version this crate speaks.
    #[error(
        "the endpoint offers API versions {offered:?}, none of which this crate speaks ({supported:?})"
    )]
    NoCommonApiVersion {
        /// What `GET {base}` answered.
        offered: Vec<String>,
        /// What this crate speaks.
        supported: &'static [&'static str],
    },
    /// The endpoint answered with more bytes than any S2 Connect body can legitimately be.
    #[error("{operation} answered with more than {max} bytes")]
    ResponseTooLarge {
        /// Which operation.
        operation: &'static str,
        /// The cap that was exceeded.
        max: usize,
    },
}

impl Error {
    /// Whether trying again after a [back-off](super::Session::backoff) can work.
    ///
    /// `S2C §Session initiation` answers almost every failure with "Retry later". The
    /// exceptions are a peer that no longer knows this node, for which see
    /// [`is_unpaired`](Self::is_unpaired), and a pairing a person has to start again.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        match self {
            Error::Transport { .. }
            | Error::Store(_)
            | Error::Protocol(ConnectError::RateLimited) => true,
            Error::Protocol(ConnectError::SessionRefused(_)) => !self.is_unpaired(),
            Error::Http {
                operation, status, ..
            } => {
                status.is_busy()
                    || status.0 >= 500
                    // "The client can try again later": it has the older token still.
                    || (status.is_unauthorized() && *operation == super::session::CONFIRM)
            }
            _ => false,
        }
    }

    /// Whether the peer says the nodes are not paired, so that only a new pairing helps.
    #[must_use]
    pub fn is_unpaired(&self) -> bool {
        match self {
            Error::Protocol(ConnectError::NotPaired) => true,
            Error::Protocol(ConnectError::SessionRefused(refused)) => {
                refused.error_message == SessionErrorMessage::NoLongerPaired
            }
            _ => false,
        }
    }
}

/// The most of an endpoint's answer that is read. During a LAN pairing whoever answers is
/// not authenticated yet, and the longest real answer is a list of node descriptions.
pub const MAX_RESPONSE_BYTES: usize = 256 * 1024;

/// The S2 Connect API versions this crate speaks, most preferred first.
pub const API_VERSIONS: &[&str] = &["v1"];

/// An HTTPS connection to one S2 Connect endpoint.
#[derive(Debug)]
pub(super) struct Http {
    client: reqwest::Client,
    /// The endpoint's **unversioned** URL, whose index lists the versions it serves.
    base: url::Url,
    /// What every operation is joined onto, once the index has been read.
    versioned: tokio::sync::OnceCell<url::Url>,
    tls: TlsClient,
}

impl Http {
    /// Connect to `base`: a DNS-SD `pairingUrl`, or an `initiateSessionUrl`.
    ///
    /// `S2C §Selecting the version`: "the client **must** always first determine which
    /// version of the API it will use". A base that already ends in a version (`…/v1/`) is
    /// used as it is, for peers that hand those out.
    pub(super) fn new(
        base: &str,
        tls: TlsClient,
        timeout: core::time::Duration,
    ) -> Result<Self, Error> {
        let base = normalize(base)?;
        let client = reqwest::Client::builder()
            .use_preconfigured_tls(Arc::unwrap_or_clone(tls.config()))
            .timeout(timeout)
            // Shorter than servers keep an idle connection, so that none is reused as it closes.
            .pool_idle_timeout(core::time::Duration::from_secs(5))
            .https_only(true)
            // A redirect would leave the server the challenge response names.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("s2-kit/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(transport("building the HTTPS client"))?;
        let is_versioned = base
            .path_segments()
            .and_then(|mut segments| segments.rfind(|s| !s.is_empty()))
            .is_some_and(is_version_segment);
        Ok(Self {
            client,
            versioned: tokio::sync::OnceCell::new_with(is_versioned.then(|| base.clone())),
            base,
            tls,
        })
    }

    async fn versioned(&self) -> Result<&url::Url, Error> {
        self.versioned
            .get_or_try_init(|| async {
                const OPERATION: &str = "the API version index";
                let request = self.client.get(self.base.clone());
                let offered: Vec<String> =
                    parse(OPERATION, &self.send(OPERATION, None, request).await?)?;
                let Some(chosen) = API_VERSIONS
                    .iter()
                    .find(|ours| offered.iter().any(|theirs| theirs == *ours))
                else {
                    return Err(Error::NoCommonApiVersion {
                        offered,
                        supported: API_VERSIONS,
                    });
                };
                join(&self.base, &alloc::format!("{chosen}/"))
            })
            .await
    }

    pub(super) fn tls(&self) -> &TlsClient {
        &self.tls
    }

    pub(super) fn base(&self) -> &url::Url {
        &self.base
    }

    /// `POST` an operation and return the body of its answer.
    ///
    /// `None` sends no body at all, which is what `confirmAccessToken` defines.
    pub(super) async fn post<B: Serialize>(
        &self,
        operation: &'static str,
        bearer: Option<&str>,
        body: Option<&B>,
    ) -> Result<String, Error> {
        let mut request = self.client.post(join(self.versioned().await?, operation)?);
        if let Some(body) = body {
            request = request.json(body);
        }
        self.send(operation, bearer, request).await
    }

    /// `GET` an operation.
    pub(super) async fn get<R: DeserializeOwned>(
        &self,
        operation: &'static str,
    ) -> Result<R, Error> {
        let request = self.client.get(join(self.versioned().await?, operation)?);
        parse(operation, &self.send(operation, None, request).await?)
    }

    async fn send(
        &self,
        operation: &'static str,
        bearer: Option<&str>,
        mut request: reqwest::RequestBuilder,
    ) -> Result<String, Error> {
        if let Some(bearer) = bearer {
            request = request.bearer_auth(bearer);
        }
        let response = request.send().await.map_err(transport(operation))?;
        let status = Status(response.status().as_u16());
        let text = read_bounded(operation, response).await?;
        if status.is_success() {
            return Ok(text);
        }
        Err(Error::Http {
            operation,
            status,
            detail: (!text.is_empty()).then_some(text),
        })
    }
}

/// Read a body the schema defines.
pub(super) fn parse<R: DeserializeOwned>(operation: &'static str, text: &str) -> Result<R, Error> {
    serde_json::from_str(text).map_err(|source| Error::Body { operation, source })
}

fn transport<E: Into<BoxError>>(operation: &'static str) -> impl Fn(E) -> Error {
    move |source| Error::Transport {
        operation,
        source: source.into(),
    }
}

/// Bytes from the operating system's generator.
pub(super) fn random<const N: usize>() -> Result<[u8; N], Error> {
    use rand::TryRng as _;
    let mut bytes = [0; N];
    rand::rngs::SysRng
        .try_fill_bytes(&mut bytes)
        .map_err(transport("drawing randomness"))?;
    Ok(bytes)
}

fn join(base: &url::Url, path: &str) -> Result<url::Url, Error> {
    base.join(path)
        .map_err(|_| Error::Url(alloc::format!("{base}{path}")))
}

/// `v` followed by digits: a path segment that names an API version.
fn is_version_segment(segment: &str) -> bool {
    segment
        .strip_prefix('v')
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Read a response body chunk by chunk, so that an endless one is refused in time.
async fn read_bounded(
    operation: &'static str,
    mut response: reqwest::Response,
) -> Result<String, Error> {
    let too_large = || Error::ResponseTooLarge {
        operation,
        max: MAX_RESPONSE_BYTES,
    };
    if response
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
    {
        return Err(too_large());
    }

    let mut body: Vec<u8> = Vec::new();
    loop {
        let chunk = response.chunk().await.map_err(transport(operation))?;
        let Some(chunk) = chunk else { break };
        if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(transport(operation))
}

/// Make a base URL joinable: HTTPS, and ending in a slash.
///
/// `url::Url::join` replaces the last path segment when the base does not end in one, so
/// `https://host/v1` + `requestPairing` gives `https://host/requestPairing` — an endpoint
/// that exists on no server and a bug that is very hard to see.
fn normalize(base: &str) -> Result<url::Url, Error> {
    let mut url = url::Url::parse(base).map_err(|_| Error::Url(base.to_string()))?;
    if url.scheme() != "https" {
        return Err(Error::Url(alloc::format!(
            "{base} is not HTTPS, and S2 Connect is HTTPS only"
        )));
    }
    if !url.path().ends_with('/') {
        let path = alloc::format!("{}/", url.path());
        url.set_path(&path);
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_base_url_without_a_trailing_slash_still_joins_correctly() {
        // Without this, `https://host/v1` + `requestPairing` resolves to
        // `https://host/requestPairing` — an endpoint that exists nowhere.
        let url = normalize("https://evse.local/v1").unwrap();
        assert_eq!(url.as_str(), "https://evse.local/v1/");
        assert_eq!(
            url.join("requestPairing").unwrap().as_str(),
            "https://evse.local/v1/requestPairing"
        );
        // And one that already has the slash is left alone.
        assert_eq!(
            normalize("https://evse.local/v1/").unwrap().as_str(),
            "https://evse.local/v1/"
        );
    }

    #[test]
    fn a_versioned_base_is_recognised_and_an_unversioned_one_is_not() {
        assert!(is_version_segment("v1"));
        assert!(is_version_segment("v12"));
        assert!(!is_version_segment("v"));
        assert!(!is_version_segment("pairing"));
        assert!(!is_version_segment("v1beta"));
    }

    #[test]
    fn plain_http_is_refused_rather_than_upgraded() {
        // Silently upgrading would be worse: the caller would believe it had a binding.
        assert!(matches!(
            normalize("http://evse.local/v1/"),
            Err(Error::Url(_))
        ));
        assert!(matches!(normalize("ws://evse.local/"), Err(Error::Url(_))));
        assert!(matches!(normalize("not a url"), Err(Error::Url(_))));
    }

    #[test]
    fn what_is_worth_retrying_says_so() {
        let http = |operation, status| Error::Http {
            operation,
            status: Status(status),
            detail: None,
        };
        let refused = |error_message| {
            Error::Protocol(ConnectError::SessionRefused(
                crate::connect::proto::SessionRefused {
                    error_message,
                    additional_info: None,
                },
            ))
        };
        for error in [
            http("requestPairing", 429),
            http("requestPairing", 503),
            http("initiateSession", 500),
            http("initiateSession", 502),
            http("confirmAccessToken", 401),
            refused(SessionErrorMessage::Other),
            refused(SessionErrorMessage::IncompatibleS2MessageVersions),
            Error::Protocol(ConnectError::RateLimited),
            Error::Store("disk full".into()),
        ] {
            assert!(error.is_transient() && !error.is_unpaired(), "{error}");
        }
        for (error, unpaired) in [
            (http("requestPairing", 400), false),
            (http("requestConnectionDetails", 401), false),
            (http("requestConnectionDetails", 403), false),
            (Error::Protocol(ConnectError::ChallengeFailed), false),
            (Error::Protocol(ConnectError::NotPaired), true),
            (refused(SessionErrorMessage::NoLongerPaired), true),
        ] {
            assert!(!error.is_transient(), "{error}");
            assert_eq!(error.is_unpaired(), unpaired, "{error}");
        }
    }
}
