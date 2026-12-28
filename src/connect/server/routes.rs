//! The router: URLs in, status codes out.

use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;

use axum::Json;
use axum::extract::{FromRequest, FromRequestParts, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::de::DeserializeOwned;

use crate::connect::proto::{
    AccessToken, CancelPreparePairing, CommunicationDetails, ConnectError, ConnectionDetails,
    ConnectionDetailsPost, ConnectionDetailsRequest, EndpointDescription, FinalizePairing,
    NodeDescription, PairingAccepted, PairingErrorMessage, PairingRefused, PairingRequest,
    PreparePairing, SessionErrorMessage, SessionGrant, SessionRefused, SessionRequest,
    UnpairRequest, WaitForPairing,
};

use super::endpoint::{Endpoint, Event};
use super::subnet::LocalSubnets;

/// The API versions served, newest first: what `GET /` answers.
pub const API_VERSIONS: &[&str] = &["v1"];

/// The largest request body read. `requestPairing` needs no bearer, so this is what an
/// unauthenticated caller can make the endpoint buffer; the largest real body is a few
/// kilobytes.
pub const MAX_BODY_BYTES: usize = 64 * 1024;

/// The router of a **WAN** endpoint: the version index at `/`, the operations under `/v1`.
///
/// Mount it where the base URL you advertise points: `S2C §Versioning of OpenAPI files`
/// has clients read the index there first. The LAN operations answer `404`, as `S2C
/// §LAN-LAN only interactions` recommends.
pub fn router(endpoint: Arc<Endpoint>) -> axum::Router {
    versioned(authenticated(endpoint))
}

/// The router of a **LAN** endpoint: [`router`], and the operations only LAN endpoints
/// have, for peers in the same subnet.
///
/// Those operations are unauthenticated and say which devices are in the building, so the
/// subnet check is their only protection. It needs the peer's address: [`serve`](super::serve)
/// provides it, and another server must be started with
/// `into_make_service_with_connect_info::<SocketAddr>()`. Without it they are all refused.
pub fn lan_router(endpoint: Arc<Endpoint>, subnets: LocalSubnets) -> axum::Router {
    let lan_only = axum::Router::new()
        .route("/endpoint", get(get_endpoint))
        .route("/nodes", get(get_nodes))
        .route("/preparePairing", post(prepare_pairing))
        .route("/cancelPreparePairing", post(cancel_prepare_pairing))
        .route("/waitForPairing", post(wait_for_pairing))
        .with_state(endpoint.clone())
        .layer(axum::middleware::from_fn_with_state(
            subnets,
            super::subnet::same_subnet,
        ));
    versioned(authenticated(endpoint).merge(lan_only))
}

fn versioned(v1: axum::Router) -> axum::Router {
    axum::Router::new()
        .route("/", get(|| async { Json(API_VERSIONS) }))
        .nest("/v1", v1)
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
}

fn authenticated(endpoint: Arc<Endpoint>) -> axum::Router {
    axum::Router::new()
        .route("/requestPairing", post(request_pairing))
        .route(
            "/requestConnectionDetails",
            post(request_connection_details),
        )
        .route("/postConnectionDetails", post(post_connection_details))
        .route("/finalizePairing", post(finalize_pairing))
        .route("/initiateSession", post(initiate_session))
        .route("/confirmAccessToken", post(confirm_access_token))
        .route("/unpair", post(unpair))
        .with_state(endpoint)
}

type Shared = State<Arc<Endpoint>>;

// ---------------------------------------------------------------------------
// Pairing
// ---------------------------------------------------------------------------

async fn request_pairing(
    State(endpoint): Shared,
    Body(request): Body<PairingRequest>,
) -> Result<Json<PairingAccepted>, ConnectError> {
    let (send_after, accepted) = endpoint.request_pairing(&request)?;
    // `S2C §2`: "the server **must** enforce a mandatory delay of one second".
    let wait = send_after.saturating_duration_since(endpoint.now());
    tokio::time::sleep(wait.into()).await;
    Ok(Json(accepted))
}

async fn request_connection_details(
    State(endpoint): Shared,
    Bearer(bearer): Bearer,
    Body(request): Body<ConnectionDetailsRequest>,
) -> Result<Json<ConnectionDetails>, ConnectError> {
    endpoint
        .request_connection_details(&bearer, &request)
        .map(Json)
}

async fn post_connection_details(
    State(endpoint): Shared,
    Bearer(bearer): Bearer,
    Body(post): Body<ConnectionDetailsPost>,
) -> Result<StatusCode, ConnectError> {
    endpoint.post_connection_details(&bearer, &post)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn finalize_pairing(
    State(endpoint): Shared,
    Bearer(bearer): Bearer,
    Body(body): Body<FinalizePairing>,
) -> Result<StatusCode, ConnectError> {
    endpoint.finalize_pairing(&bearer, body)?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// LAN only
// ---------------------------------------------------------------------------

async fn get_endpoint(State(endpoint): Shared) -> Json<EndpointDescription> {
    Json(endpoint.description().clone())
}

/// The alias of each node is not in the answer (erratum E21).
async fn get_nodes(State(endpoint): Shared) -> Result<Json<Vec<NodeDescription>>, ConnectError> {
    endpoint.nodes().map(Json)
}

/// "204: Notification received (also used when provided serverNodeId is not known)".
async fn prepare_pairing(State(endpoint): Shared, Body(body): Body<PreparePairing>) -> StatusCode {
    endpoint.emit(Event::PreparePairing(body));
    StatusCode::NO_CONTENT
}

async fn cancel_prepare_pairing(
    State(endpoint): Shared,
    Body(body): Body<CancelPreparePairing>,
) -> StatusCode {
    endpoint.emit(Event::CancelPreparePairing(body));
    StatusCode::NO_CONTENT
}

/// Held open until there is an instruction, or `204` when the hold runs out: the list of a
/// `200` has at least one item.
async fn wait_for_pairing(
    State(endpoint): Shared,
    Body(nodes): Body<Vec<WaitForPairing>>,
) -> Response {
    let instructions = endpoint.long_poll.poll(&nodes).await;
    if instructions.is_empty() {
        return StatusCode::NO_CONTENT.into_response();
    }
    Json(instructions).into_response()
}

// ---------------------------------------------------------------------------
// Session initiation
// ---------------------------------------------------------------------------

async fn initiate_session(
    State(endpoint): Shared,
    Bearer(bearer): Bearer,
    SessionBody(request): SessionBody<SessionRequest>,
) -> Result<Json<SessionGrant>, ConnectError> {
    endpoint
        .initiate_session(&AccessToken::new(bearer), request)
        .map(Json)
}

async fn confirm_access_token(
    State(endpoint): Shared,
    Bearer(bearer): Bearer,
) -> Result<Json<CommunicationDetails>, ConnectError> {
    endpoint
        .confirm_access_token(&AccessToken::new(bearer))
        .map(Json)
}

async fn unpair(
    State(endpoint): Shared,
    Bearer(bearer): Bearer,
    SessionBody(request): SessionBody<UnpairRequest>,
) -> Result<StatusCode, ConnectError> {
    endpoint.unpair_request(&AccessToken::new(bearer), &request)?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Plumbing
// ---------------------------------------------------------------------------

/// What a client can do next depends on the code, so they are not interchangeable.
impl IntoResponse for ConnectError {
    fn into_response(self) -> Response {
        crate::trace::event!(warn, error = %self, "refused a request");
        match self {
            // "try again soon"
            ConnectError::RateLimited => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            // The bearer opens nothing: start again, or try another token.
            ConnectError::UnknownAttempt | ConnectError::NotPaired => {
                StatusCode::UNAUTHORIZED.into_response()
            }
            // "The PairingAttempt has failed and cannot proceed."
            ConnectError::ChallengeFailed => StatusCode::FORBIDDEN.into_response(),
            ConnectError::Internal => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            ConnectError::Refused(body) => (StatusCode::BAD_REQUEST, Json(body)).into_response(),
            ConnectError::SessionRefused(body) => {
                (StatusCode::BAD_REQUEST, Json(body)).into_response()
            }
            _ => StatusCode::BAD_REQUEST.into_response(),
        }
    }
}

/// The token of an `Authorization: Bearer …` header. Compare it in constant time.
pub(super) struct Bearer(pub(super) String);

impl<S: Send + Sync> FromRequestParts<S> for Bearer {
    type Rejection = StatusCode;

    #[allow(clippy::unused_async_trait_impl)] // the trait says so
    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()?.split_once(' '))
            // RFC 9110 §11.1: the scheme is case-insensitive.
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Bearer"))
            .map(|(_, token)| Self(token.trim().to_string()))
            .filter(|bearer| !bearer.0.is_empty())
            .ok_or(StatusCode::UNAUTHORIZED)
    }
}

/// A JSON body of the pairing API: `S2C §1. Request pairing`, "Is the request properly
/// formatted …? | `ParsingError`".
struct Body<T>(T);

/// The same for session initiation, whose error body is another type.
struct SessionBody<T>(T);

async fn json<S: Send + Sync, T: DeserializeOwned>(
    request: Request,
    state: &S,
    parsing_error: ConnectError,
) -> Result<T, Response> {
    match Json::<T>::from_request(request, state).await {
        Ok(Json(value)) => Ok(value),
        Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => Err(e.into_response()),
        Err(_) => Err(parsing_error.into_response()),
    }
}

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Body<T> {
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let parsing_error = ConnectError::Refused(PairingRefused {
            error_message: PairingErrorMessage::ParsingError,
            additional_info: None,
        });
        json(request, state, parsing_error).await.map(Self)
    }
}

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for SessionBody<T> {
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let parsing_error = ConnectError::SessionRefused(SessionRefused {
            error_message: SessionErrorMessage::ParsingError,
            additional_info: None,
        });
        json(request, state, parsing_error).await.map(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect::proto::Fingerprint;
    use std::net::SocketAddr;
    use tower::ServiceExt as _;

    const LOCAL: &str = "192.168.1.50:9000";

    fn endpoint() -> Arc<Endpoint> {
        Arc::new(Endpoint::lan(
            super::super::Memory::new(),
            EndpointDescription::default(),
            Fingerprint::from_bytes([0xAA; 32]),
        ))
    }

    fn lan() -> axum::Router {
        let subnets = LocalSubnets::from_prefixes([("192.168.1.10".parse().unwrap(), 24)]);
        lan_router(endpoint(), subnets)
    }

    async fn send(
        app: axum::Router,
        path: &str,
        body: Option<&str>,
        peer: Option<&str>,
    ) -> (StatusCode, String) {
        let mut request = Request::builder()
            .method(if body.is_some() { "POST" } else { "GET" })
            .uri(path)
            .header("content-type", "application/json")
            .header("authorization", "Bearer x")
            .body(axum::body::Body::from(body.unwrap_or_default().to_string()))
            .unwrap();
        if let Some(peer) = peer {
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                peer.parse::<SocketAddr>().unwrap(),
            ));
        }
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), MAX_BODY_BYTES)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn the_lan_routes_admit_a_local_peer_and_nobody_else() {
        for (peer, expected) in [
            (Some(LOCAL), StatusCode::OK),
            (Some("8.8.8.8:9000"), StatusCode::UNAUTHORIZED),
            // The server was not started with connect info.
            (None, StatusCode::UNAUTHORIZED),
        ] {
            assert_eq!(send(lan(), "/v1/endpoint", None, peer).await.0, expected);
        }
        let wan = send(router(endpoint()), "/v1/endpoint", None, Some(LOCAL)).await;
        assert_eq!(wan.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_poll_with_nothing_to_say_is_no_content() {
        let body = r#"[{"clientNodeId":"rm-1"}]"#;
        let (status, _) = send(lan(), "/v1/waitForPairing", Some(body), Some(LOCAL)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn the_version_index_answers_at_the_root() {
        let answer = send(router(endpoint()), "/", None, None).await;
        assert_eq!(answer, (StatusCode::OK, r#"["v1"]"#.to_string()));
    }

    #[tokio::test]
    async fn a_body_that_does_not_parse_is_a_named_parsing_error() {
        for path in ["/v1/requestPairing", "/v1/initiateSession"] {
            let (status, body) = send(router(endpoint()), path, Some("{}"), None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
            assert!(body.contains("ParsingError"), "{path}: {body}");
        }
    }

    #[test]
    fn the_status_codes_are_the_ones_the_specification_distinguishes() {
        for (error, status) in [
            (ConnectError::RateLimited, 503),
            (ConnectError::UnknownAttempt, 401),
            (ConnectError::NotPaired, 401),
            (ConnectError::ChallengeFailed, 403),
            (ConnectError::Internal, 500),
            (
                ConnectError::OutOfOrder {
                    got: "a",
                    expected: "b",
                },
                400,
            ),
        ] {
            assert_eq!(error.into_response().status().as_u16(), status);
        }
    }
}
