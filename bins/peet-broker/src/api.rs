//! The directory: `/v1` over HTTP. TLS is the reverse proxy's job.
//!
//! See `peet_broker_api` for the routes and how requests are signed.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use peet_broker_api::{
    hex, DeviceKind, ErrorBody, Health, HeartbeatRequest, HeartbeatResponse, HostId, HostInfo,
    RegisterRequest, RegisterResponse, MAX_NAME_CHARS, ONLINE_WINDOW,
};
use serde::de::DeserializeOwned;

use crate::db::Db;
use crate::relay::Registry;

#[derive(Debug, Clone)]
pub struct AppState {
    pub db: Arc<Db>,
    pub registry: Arc<Registry>,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route(peet_broker_api::HEALTH, get(health))
        .route(peet_broker_api::REGISTER, post(register))
        .route(peet_broker_api::HEARTBEAT, post(heartbeat))
        .route("/v1/hosts/{id}", get(host))
        .route("/v1/host-keys/{key}", get(host_by_key))
        .with_state(state)
}

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> Self {
        tracing::error!(err = %format!("{err:#}"), "request failed");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorBody {
                error: self.message,
            }),
        )
            .into_response()
    }
}

type ApiResult<T> = Result<Json<T>, ApiError>;

/// A signed request: who sent it and its body.
struct Signed {
    key: [u8; 32],
    body: Bytes,
}

impl Signed {
    fn check(
        method: &Method,
        uri: &Uri,
        headers: &HeaderMap,
        body: Bytes,
    ) -> Result<Self, ApiError> {
        let path = uri.path_and_query().map_or(uri.path(), |p| p.as_str());
        let key = peet_broker_api::verify_request(
            |name| {
                headers
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string)
            },
            method.as_str(),
            path,
            &body,
            crate::now_unix(),
        )
        .map_err(|e| ApiError::new(StatusCode::UNAUTHORIZED, e.to_string()))?;
        Ok(Self { key, body })
    }

    fn json<T: DeserializeOwned>(&self) -> Result<T, ApiError> {
        serde_json::from_slice(&self.body)
            .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("bad request body: {e}")))
    }

    fn key_hex(&self) -> String {
        hex(&self.key)
    }
}

/// Runs a database call off the async threads.
async fn db<T: Send + 'static>(
    state: &AppState,
    f: impl FnOnce(&Db) -> anyhow::Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || f(&db))
        .await
        .map_err(|e| anyhow::anyhow!("database task failed: {e}"))?
        .map_err(ApiError::from)
}

/// Trimmed, control characters dropped, at most [`MAX_NAME_CHARS`].
fn clean_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(MAX_NAME_CHARS)
        .collect();
    if cleaned.is_empty() {
        "unnamed".into()
    } else {
        cleaned
    }
}

async fn health() -> Json<Health> {
    Json(Health {
        ok: true,
        version: env!("CARGO_PKG_VERSION").into(),
    })
}

async fn register(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<RegisterResponse> {
    let signed = Signed::check(&method, &uri, &headers, body)?;
    let req: RegisterRequest = signed.json()?;
    let key = signed.key_hex();
    let name = clean_name(&req.name);
    let now = crate::now_unix();

    let lookup = key.clone();
    if let Some(device) = db(&state, move |db| db.device(&lookup)).await? {
        if device.kind != req.kind {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                format!("this key is already registered as a {}", device.kind),
            ));
        }
        let k = key.clone();
        db(&state, move |db| db.touch(&k, Some(&name), now)).await?;
        state.registry.add(signed.key);
        return Ok(Json(RegisterResponse { id: device.host_id }));
    }

    let Some(token) = req.token else {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "a new device needs an enrolment token",
        ));
    };
    let Some(token_id) = db(&state, move |db| db.valid_token(&token)).await? else {
        tracing::warn!(key = %&key[..12], "registration refused: bad enrolment token");
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "the enrolment token is not valid",
        ));
    };
    let kind = req.kind;
    let k = key.clone();
    let n = name.clone();
    let device = db(&state, move |db| {
        db.insert_device(&k, kind, &n, token_id, now)
    })
    .await?;
    state.registry.add(signed.key);
    tracing::info!(
        key = %&key[..12], %kind, %name, id = ?device.host_id.map(|i| i.to_string()), token = token_id,
        "registered"
    );
    Ok(Json(RegisterResponse { id: device.host_id }))
}

async fn heartbeat(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<HeartbeatResponse> {
    let signed = Signed::check(&method, &uri, &headers, body)?;
    let req: HeartbeatRequest = signed.json()?;
    let key = signed.key_hex();
    let name = req.name.as_deref().map(clean_name);
    let now = crate::now_unix();
    let k = key.clone();
    let device = db(&state, move |db| {
        db.touch(&k, name.as_deref(), now)?;
        db.device(&k)
    })
    .await?
    .ok_or_else(|| ApiError::new(StatusCode::FORBIDDEN, "this device is not registered"))?;
    Ok(Json(HeartbeatResponse { id: device.host_id }))
}

async fn host(
    State(state): State<AppState>,
    Path(id): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<HostInfo> {
    let signed = Signed::check(&method, &uri, &headers, body)?;
    caller_registered(&state, &signed)?;
    let id: HostId = id
        .parse()
        .map_err(|e: String| ApiError::new(StatusCode::BAD_REQUEST, e))?;
    let device = db(&state, move |db| db.host(id))
        .await?
        .filter(|d| d.kind == DeviceKind::Host)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, format!("no host {id}")))?;
    host_info(&state, device)
}

/// `GET /v1/host-keys/{key}`: like [`host`], by the host's device key.
async fn host_by_key(
    State(state): State<AppState>,
    Path(key): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<HostInfo> {
    let signed = Signed::check(&method, &uri, &headers, body)?;
    caller_registered(&state, &signed)?;
    let key = key.to_ascii_lowercase();
    if peet_broker_api::unhex::<32>(&key).is_none() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("{key:?} is not a device key (64 hex digits)"),
        ));
    }
    let lookup = key.clone();
    let device = db(&state, move |db| db.device(&lookup))
        .await?
        .filter(|d| d.kind == DeviceKind::Host)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no host has that key"))?;
    host_info(&state, device)
}

/// Lookups are for registered devices only, so IDs cannot be enumerated from outside.
fn caller_registered(state: &AppState, signed: &Signed) -> Result<(), ApiError> {
    if state.registry.is_registered(&signed.key) {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "this device is not registered",
        ))
    }
}

fn host_info(state: &AppState, device: crate::db::Device) -> ApiResult<HostInfo> {
    let id = device
        .host_id
        .ok_or_else(|| anyhow::anyhow!("host {} has no ID", device.key))?;
    let key: [u8; 32] = peet_broker_api::unhex(&device.key)
        .ok_or_else(|| anyhow::anyhow!("bad key in the database: {}", device.key))?;
    let recent = crate::now_unix().saturating_sub(device.last_seen) <= ONLINE_WINDOW.as_secs();
    Ok(Json(HostInfo {
        id,
        key: device.key,
        name: device.name,
        online: recent || state.registry.is_connected(&key),
        last_seen_unix: device.last_seen,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use ring::signature::KeyPair;
    use tower::ServiceExt;

    struct Client {
        seed: [u8; 32],
        app: Router,
    }

    impl Client {
        fn key(&self) -> [u8; 32] {
            let pair = ring::signature::Ed25519KeyPair::from_seed_unchecked(&self.seed).unwrap();
            pair.public_key().as_ref().try_into().unwrap()
        }

        async fn call(
            &self,
            method: &str,
            path: &str,
            body: &str,
        ) -> (StatusCode, serde_json::Value) {
            let mut req = Request::builder().method(method).uri(path);
            for (name, value) in peet_broker_api::sign_request(
                &self.seed,
                method,
                path,
                crate::now_unix(),
                body.as_bytes(),
            ) {
                req = req.header(name, value);
            }
            let resp = self
                .app
                .clone()
                .oneshot(req.body(Body::from(body.to_string())).unwrap())
                .await
                .unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap();
            (status, serde_json::from_slice(&bytes).unwrap_or_default())
        }
    }

    fn setup() -> (AppState, String) {
        let state = AppState {
            db: Arc::new(Db::in_memory().unwrap()),
            registry: Arc::new(Registry::default()),
        };
        let (_, token) = state.db.create_token("test", 1).unwrap();
        (state, token)
    }

    #[tokio::test]
    async fn enrol_heartbeat_and_look_up() {
        let (state, token) = setup();
        let app = router(state.clone());
        let host = Client {
            seed: [1; 32],
            app: app.clone(),
        };
        let viewer = Client {
            seed: [2; 32],
            app: app.clone(),
        };
        let stranger = Client { seed: [3; 32], app };

        let (status, body) = host
            .call("POST", "/v1/register", r#"{"kind":"host","name":"pc"}"#)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        let (status, body) = host
            .call(
                "POST",
                "/v1/register",
                &format!(r#"{{"kind":"host","name":" studio\n","token":"{token}"}}"#),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let id = HostId(u32::try_from(body["id"].as_u64().unwrap()).unwrap());
        assert!(state.registry.is_registered(&host.key()));

        // Re-registering keeps the ID and needs no token.
        let (status, body) = host
            .call("POST", "/v1/register", r#"{"kind":"host","name":"studio"}"#)
            .await;
        assert_eq!(
            (status, body["id"].as_u64()),
            (StatusCode::OK, Some(u64::from(id.0)))
        );
        let (status, _) = host
            .call("POST", "/v1/register", r#"{"kind":"viewer","name":"x"}"#)
            .await;
        assert_eq!(status, StatusCode::CONFLICT);

        let (status, body) = viewer
            .call(
                "POST",
                "/v1/register",
                &format!(r#"{{"kind":"viewer","name":"laptop","token":"{token}"}}"#),
            )
            .await;
        assert_eq!(
            (status, body["id"].clone()),
            (StatusCode::OK, serde_json::Value::Null)
        );

        let path = peet_broker_api::host_path(id);
        let (status, body) = viewer.call("GET", &path, "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["key"].as_str(), Some(hex(&host.key()).as_str()));
        assert_eq!(body["name"], "studio");
        assert_eq!(body["online"], true);

        let (status, _) = stranger.call("GET", &path, "").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = viewer.call("GET", "/v1/hosts/100000000", "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = viewer.call("GET", "/v1/hosts/12", "").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // By key: the same answer; a viewer's key or a malformed one is not a host.
        let by_key = peet_broker_api::host_by_key_path(&hex(&host.key()).to_ascii_uppercase());
        let (status, body) = viewer.call("GET", &by_key, "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["id"].as_u64(), Some(u64::from(id.0)));
        let (status, _) = stranger.call("GET", &by_key, "").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let viewer_key = peet_broker_api::host_by_key_path(&hex(&viewer.key()));
        let (status, _) = viewer.call("GET", &viewer_key, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = viewer.call("GET", "/v1/host-keys/abc", "").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, body) = host
            .call("POST", "/v1/heartbeat", r#"{"name":"renamed"}"#)
            .await;
        assert_eq!(
            (status, body["id"].as_u64()),
            (StatusCode::OK, Some(u64::from(id.0)))
        );
        let (_, body) = viewer.call("GET", &path, "").await;
        assert_eq!(body["name"], "renamed");
        let (status, _) = stranger.call("POST", "/v1/heartbeat", "{}").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn unsigned_and_forged_requests_are_refused() {
        let (state, _) = setup();
        let app = router(state);
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/heartbeat")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Headers signed for another path.
        let mut req = Request::builder().method("POST").uri("/v1/heartbeat");
        for (name, value) in peet_broker_api::sign_request(
            &[1; 32],
            "POST",
            "/v1/register",
            crate::now_unix(),
            b"{}",
        ) {
            req = req.header(name, value);
        }
        let resp = app
            .clone()
            .oneshot(req.body(Body::from("{}")).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/v1/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// The client the host and viewer use, over real HTTP.
    #[tokio::test]
    async fn directory_client_against_the_router() {
        use peet_broker_api::DeviceKind;
        use peet_transport::{DeviceKey, Directory, DirectoryError};

        let (state, token) = setup();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let app = router(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });

        let host_key = DeviceKey::from_seed([7; 32]);
        let host = Directory::new(&url, &host_key).unwrap();
        let viewer = Directory::new(&url, &DeviceKey::from_seed([8; 32])).unwrap();

        let refused = host
            .register(DeviceKind::Host, "pc", None)
            .await
            .unwrap_err();
        assert_eq!(refused.status(), Some(403), "{refused}");
        assert!(refused.to_string().contains("enrolment token"), "{refused}");
        assert_eq!(host.heartbeat().await.unwrap_err().status(), Some(403));

        let id = host
            .register(DeviceKind::Host, "pc", Some(&token))
            .await
            .unwrap()
            .expect("hosts get an ID");
        assert_eq!(
            host.register(DeviceKind::Host, "pc", None).await.unwrap(),
            Some(id)
        );
        assert_eq!(host.heartbeat().await.unwrap(), Some(id));
        let viewer_id = viewer
            .register(DeviceKind::Viewer, "laptop", Some(&token))
            .await
            .unwrap();
        assert_eq!(viewer_id, None);
        let info = viewer.host(id).await.unwrap();
        assert_eq!(info.key, host_key.public().to_string());
        assert!(info.online);
        assert_eq!(viewer.host_by_key(host_key.public()).await.unwrap(), info);

        state
            .db
            .remove_device(&host_key.public().to_string())
            .unwrap();
        assert_eq!(host.heartbeat().await.unwrap_err().status(), Some(403));

        let nobody = Directory::new("http://127.0.0.1:1", &host_key).unwrap();
        match nobody.heartbeat().await {
            Err(DirectoryError::Unreachable(why)) => {
                assert!(why.starts_with("cannot connect: "), "{why}");
                assert!(!why.contains("error sending request"), "{why}");
            }
            other => panic!("expected unreachable, got {other:?}"),
        }
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name("  pc\t\n"), "pc");
        assert_eq!(clean_name("\u{7}"), "unnamed");
        assert_eq!(clean_name(&"x".repeat(100)).chars().count(), MAX_NAME_CHARS);
    }
}
