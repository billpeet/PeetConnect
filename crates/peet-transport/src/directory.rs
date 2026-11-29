//! Client for the broker's directory: the signed JSON API under `/v1` that registers devices
//! and looks hosts up by ID. The routes and the signing scheme are in `peet-broker-api`.
//!
//! HTTPS goes through reqwest, which iroh already links, with rustls and the same embedded
//! Mozilla roots iroh trusts for the relay. Host names resolve through the operating system,
//! like the relay's (see [`crate::broker`]).

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use peet_broker_api::{
    DeviceKind, ErrorBody, HeartbeatRequest, HeartbeatResponse, HostId, HostInfo, RegisterRequest,
    RegisterResponse,
};
use serde::de::DeserializeOwned;

use crate::DeviceKey;

/// A whole request, connection included, gives up after this long.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Larger responses are refused; the directory's are a few hundred bytes.
const MAX_RESPONSE: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DirectoryError {
    /// No answer: DNS, TCP, TLS or a timeout.
    #[error("{0}")]
    Unreachable(String),
    /// The broker answered and said no. `message` is its explanation.
    #[error("{message} (HTTP {status})")]
    Refused { status: u16, message: String },
    /// The broker answered with something we cannot read.
    #[error("unexpected answer from the broker: {0}")]
    BadResponse(String),
}

impl DirectoryError {
    /// The HTTP status of a refusal.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Refused { status, .. } => Some(*status),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, DirectoryError>;

/// Talks to one broker's directory as one device.
#[derive(Clone)]
pub struct Directory {
    http: reqwest::Client,
    /// The broker URL without a trailing slash.
    base: String,
    seed: [u8; 32],
}

impl std::fmt::Debug for Directory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Directory")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl Directory {
    /// A client for the broker at `url` (`https://broker.example.net`; plain `http://` works
    /// for a local broker), signing as `key`.
    pub fn new(url: &str, key: &DeviceKey) -> Result<Self> {
        let base = url.trim_end_matches('/').to_string();
        if !(base.starts_with("https://") || base.starts_with("http://")) {
            return Err(DirectoryError::Unreachable(format!(
                "{url} is not an http(s) URL"
            )));
        }
        let http = reqwest::Client::builder()
            .tls_backend_preconfigured(tls_config())
            .user_agent(concat!("PeetConnect/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|e| DirectoryError::Unreachable(format!("HTTP client: {}", chain(&e))))?;
        Ok(Self {
            http,
            base,
            seed: *key.seed(),
        })
    }

    /// The broker URL this client talks to.
    pub fn url(&self) -> &str {
        &self.base
    }

    /// Registers this device, or re-registers it under a new name. A key the broker has not
    /// seen needs an enrolment `token`. Returns the host ID (`None` for a viewer).
    pub async fn register(
        &self,
        kind: DeviceKind,
        name: &str,
        token: Option<&str>,
    ) -> Result<Option<HostId>> {
        let body = RegisterRequest {
            kind,
            name: name.to_string(),
            token: token.map(str::to_string),
        };
        let response: RegisterResponse = self
            .call("POST", peet_broker_api::REGISTER, Some(&body))
            .await?;
        Ok(response.id)
    }

    /// Tells the broker this host is up. Refused with 403 once the device has been removed.
    pub async fn heartbeat(&self) -> Result<Option<HostId>> {
        let response: HeartbeatResponse = self
            .call(
                "POST",
                peet_broker_api::HEARTBEAT,
                Some(&HeartbeatRequest::default()),
            )
            .await?;
        Ok(response.id)
    }

    /// Looks a host up by ID. Only registered devices may.
    pub async fn host(&self, id: HostId) -> Result<HostInfo> {
        self.call::<(), _>("GET", &peet_broker_api::host_path(id), None)
            .await
    }

    /// Looks a host up by its device key. Only registered devices may.
    pub async fn host_by_key(&self, key: crate::PublicKey) -> Result<HostInfo> {
        self.call::<(), _>(
            "GET",
            &peet_broker_api::host_by_key_path(&key.to_string()),
            None,
        )
        .await
    }

    async fn call<B: serde::Serialize, T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: Option<&B>,
    ) -> Result<T> {
        let body = match body {
            Some(b) => {
                serde_json::to_vec(b).map_err(|e| DirectoryError::BadResponse(e.to_string()))?
            }
            None => Vec::new(),
        };
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let headers = peet_broker_api::sign_request(&self.seed, method, path, time, &body);
        let method = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|e| DirectoryError::BadResponse(e.to_string()))?;
        let mut request = self.http.request(method, format!("{}{path}", self.base));
        for (name, value) in headers {
            request = request.header(name, value);
        }
        if !body.is_empty() {
            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body);
        }
        let response = request
            .send()
            .await
            .map_err(|e| DirectoryError::Unreachable(describe(&e)))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .map_err(|e| DirectoryError::Unreachable(describe(&e)))?;
        if bytes.len() > MAX_RESPONSE {
            return Err(DirectoryError::BadResponse(format!(
                "{} bytes is too large",
                bytes.len()
            )));
        }
        if !status.is_success() {
            // The directory explains itself in JSON; a proxy in the way may not.
            let message = serde_json::from_slice::<ErrorBody>(&bytes).map_or_else(
                |_| {
                    status
                        .canonical_reason()
                        .unwrap_or("no explanation")
                        .to_string()
                },
                |b| b.error,
            );
            return Err(DirectoryError::Refused {
                status: status.as_u16(),
                message,
            });
        }
        serde_json::from_slice(&bytes).map_err(|e| DirectoryError::BadResponse(e.to_string()))
    }
}

fn tls_config() -> rustls::ClientConfig {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("ring supports the default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

/// Why a request got no answer, short enough for a menu line. reqwest's own message ("error
/// sending request for url (...)") wraps the cause that matters several layers down.
fn describe(err: &reqwest::Error) -> String {
    if err.is_timeout() {
        return "timed out".to_string();
    }
    let mut root: &dyn std::error::Error = err;
    while let Some(cause) = root.source() {
        root = cause;
    }
    let cause = root.to_string();
    if err.is_connect() {
        format!("cannot connect: {cause}")
    } else {
        cause
    }
}

/// An error and its causes on one line.
fn chain(err: &dyn std::error::Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        let message = cause.to_string();
        if !text.contains(&message) {
            text.push_str(": ");
            text.push_str(&message);
        }
        source = cause.source();
    }
    text
}
