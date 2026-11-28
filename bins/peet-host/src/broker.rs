//! The host's side of the broker: registration and heartbeat with the directory, the relay
//! link and the router port mapping. Everything here reports into the control hub, so the
//! tray can show the host's ID and whether it is reachable off the tailnet.
//!
//! The first registration runs before the iroh endpoint binds (see [`first_registration`]):
//! the relay admits only registered keys, and an endpoint refused once waits out iroh's
//! backoff before it tries again.

use std::sync::Arc;
use std::time::Duration;

use peet_control::{BrokerStatus, Registration, RelayLink};
use peet_transport::broker_api::{DeviceKind, HostId, HEARTBEAT_INTERVAL};
use peet_transport::{BrokerEndpoint, DeviceKey, Directory, DirectoryError, RelayState};
use tokio::sync::watch;

use crate::config::BrokerSettings;
use crate::session::HostState;

/// The first registration may hold up the endpoint this long; after that the endpoint binds
/// and registration carries on in the background.
const FIRST_ATTEMPT: Duration = Duration::from_secs(5);
/// Retry delays after the broker could not be reached: doubling up to the cap.
const RETRY_MIN: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_mins(5);
/// After the broker refused us. Only an operator can change its mind (or a config edit, which
/// restarts the host), so this can be slow.
const RETRY_REFUSED: Duration = Duration::from_mins(10);

/// The directory client and what is needed to register.
#[derive(Debug, Clone)]
pub struct Enrolment {
    directory: Directory,
    token: Option<String>,
    name: String,
}

impl Enrolment {
    /// `None` without a broker URL (direct connections only). A URL the client cannot use is
    /// logged and treated the same way.
    pub fn new(settings: &BrokerSettings, key: &DeviceKey, name: &str) -> Option<Self> {
        let url = settings.url.as_deref()?;
        match Directory::new(url, key) {
            Ok(directory) => Some(Self {
                directory,
                token: settings.token.clone(),
                name: name.to_string(),
            }),
            Err(err) => {
                tracing::error!(%err, url, "cannot use the broker URL");
                None
            }
        }
    }

    async fn register(&self) -> Result<Option<HostId>, DirectoryError> {
        self.directory
            .register(DeviceKind::Host, &self.name, self.token.as_deref())
            .await
    }

    /// The registration state an error leaves us in.
    fn failure(&self, err: &DirectoryError) -> Registration {
        match err {
            DirectoryError::Refused { status: 403, .. } if self.token.is_none() => {
                Registration::NeedsToken
            }
            DirectoryError::Refused { message, .. } => Registration::Refused {
                message: message.clone(),
            },
            DirectoryError::Unreachable(error) | DirectoryError::BadResponse(error) => {
                Registration::Unreachable {
                    error: error.clone(),
                }
            }
        }
    }
}

/// The outcome of a registration attempt, for the status.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub registration: Registration,
    pub host_id: Option<HostId>,
}

/// Registers once, giving up after [`FIRST_ATTEMPT`] so a slow broker cannot hold up the
/// endpoint for long.
pub async fn first_registration(enrolment: &Enrolment) -> Outcome {
    match tokio::time::timeout(FIRST_ATTEMPT, enrolment.register()).await {
        Ok(Ok(id)) => {
            log_registered(enrolment, id);
            Outcome {
                registration: Registration::Registered,
                host_id: id,
            }
        }
        Ok(Err(err)) => {
            let registration = enrolment.failure(&err);
            log_failure(enrolment, &registration);
            Outcome {
                registration,
                host_id: None,
            }
        }
        Err(_) => Outcome {
            registration: Registration::Unreachable {
                error: "no answer yet".into(),
            },
            host_id: None,
        },
    }
}

/// The status before the background tasks have run.
pub fn initial_status(
    settings: &BrokerSettings,
    endpoint: Result<&BrokerEndpoint, String>,
    outcome: Option<&Outcome>,
) -> BrokerStatus {
    let (listen, listen_error) = match endpoint {
        Ok(e) => (e.local_addrs().first().map(ToString::to_string), None),
        Err(err) => (None, Some(err)),
    };
    BrokerStatus {
        url: settings.url.clone(),
        listen,
        listen_error,
        registration: outcome.map_or(Registration::Disabled, |o| o.registration.clone()),
        host_id: outcome.and_then(|o| o.host_id),
        relay: if settings.url.is_some() {
            RelayLink::Connecting
        } else {
            RelayLink::Disabled
        },
        mapped: None,
    }
}

/// Keeps the host registered: heartbeats while registered, registers again when the broker
/// forgets us (an operator removed the device), and retries with backoff while it cannot be
/// reached. Runs until the process exits.
pub async fn keep_registered(
    state: Arc<HostState>,
    enrolment: Enrolment,
    endpoint: Option<Arc<BrokerEndpoint>>,
    first: Outcome,
) {
    let mut registered = first.registration == Registration::Registered;
    let mut delay = retry_after(&first.registration, RETRY_MIN);
    if !registered {
        tokio::time::sleep(delay).await;
    }
    loop {
        if !registered {
            match enrolment.register().await {
                Ok(id) => {
                    log_registered(&enrolment, id);
                    registered = true;
                    delay = RETRY_MIN;
                    state.hub.update_broker(|b| {
                        b.registration = Registration::Registered;
                        b.host_id = id;
                    });
                    // The relay admits us from now on; do not wait out iroh's backoff.
                    if let Some(endpoint) = &endpoint {
                        if *endpoint.relay_state().borrow() != RelayState::Connected {
                            endpoint.network_changed().await;
                        }
                    }
                }
                Err(err) => {
                    let registration = enrolment.failure(&err);
                    // A refusal means the broker has no ID for us any more; an unreachable
                    // broker most likely still has the one we last saw.
                    let refused = !matches!(registration, Registration::Unreachable { .. });
                    let changed = state.hub.update_broker(|b| {
                        b.registration = registration.clone();
                        if refused {
                            b.host_id = None;
                        }
                    });
                    if changed {
                        log_failure(&enrolment, &registration);
                    }
                    delay = retry_after(&registration, delay);
                    tokio::time::sleep(delay).await;
                    continue;
                }
            }
        }
        tokio::time::sleep(HEARTBEAT_INTERVAL).await;
        match enrolment.directory.heartbeat().await {
            Ok(id) => {
                let recovered = state.hub.update_broker(|b| {
                    b.registration = Registration::Registered;
                    b.host_id = id;
                });
                if recovered {
                    tracing::info!("broker reachable again");
                }
            }
            Err(err) if err.status() == Some(403) => {
                tracing::warn!("the broker no longer knows this host; registering again");
                registered = false;
            }
            Err(err) => {
                let registration = enrolment.failure(&err);
                if state
                    .hub
                    .update_broker(|b| b.registration = registration.clone())
                {
                    tracing::warn!(%err, "broker heartbeat failed; retrying");
                }
            }
        }
    }
}

/// Mirrors the endpoint's relay link into the status.
pub async fn watch_relay(state: Arc<HostState>, endpoint: Arc<BrokerEndpoint>) {
    let mut relay = endpoint.relay_state();
    loop {
        let link = match &*relay.borrow_and_update() {
            RelayState::Disabled => RelayLink::Disabled,
            RelayState::Connecting => RelayLink::Connecting,
            RelayState::Connected => RelayLink::Connected,
            RelayState::Refused(reason) => RelayLink::Refused {
                reason: reason.clone(),
            },
            RelayState::Failed(error) => RelayLink::Failed {
                error: error.clone(),
            },
        };
        let connected = link == RelayLink::Connected;
        if state.hub.update_broker(|b| b.relay = link) {
            if connected {
                tracing::info!("connected to the broker's relay");
            } else {
                tracing::debug!(state = %*relay.borrow(), "relay link");
            }
        }
        if relay.changed().await.is_err() {
            break;
        }
    }
}

/// Maps the endpoint's port on the router until `stop` turns true, then removes the mapping.
pub async fn map_port(
    state: Arc<HostState>,
    endpoint: Arc<BrokerEndpoint>,
    mut stop: watch::Receiver<bool>,
) {
    endpoint
        .keep_port_mapped(
            async move {
                let _ = stop.wait_for(|s| *s).await;
            },
            |external| {
                state
                    .hub
                    .update_broker(|b| b.mapped = external.map(|a| a.to_string()));
            },
        )
        .await;
}

fn retry_after(registration: &Registration, previous: Duration) -> Duration {
    match registration {
        Registration::NeedsToken | Registration::Refused { .. } => RETRY_REFUSED,
        Registration::Unreachable { .. } => (previous * 2).clamp(RETRY_MIN, RETRY_MAX),
        _ => RETRY_MIN,
    }
}

fn log_registered(enrolment: &Enrolment, id: Option<HostId>) {
    tracing::info!(
        broker = enrolment.directory.url(),
        id = %id.map_or_else(|| "none".into(), |i| i.to_string()),
        "registered with the broker"
    );
}

fn log_failure(enrolment: &Enrolment, registration: &Registration) {
    let broker = enrolment.directory.url();
    match registration {
        Registration::NeedsToken => tracing::error!(
            broker,
            "the broker does not know this host: add its enrolment token to [broker] token in host.toml"
        ),
        Registration::Refused { message } => {
            tracing::error!(broker, %message, "the broker refused to register this host");
        }
        Registration::Unreachable { error } => {
            tracing::warn!(broker, %error, "cannot reach the broker; retrying");
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_back_off() {
        let unreachable = Registration::Unreachable { error: "x".into() };
        assert_eq!(retry_after(&unreachable, RETRY_MIN), RETRY_MIN * 2);
        assert_eq!(retry_after(&unreachable, RETRY_MAX), RETRY_MAX);
        assert_eq!(
            retry_after(&Registration::NeedsToken, RETRY_MIN),
            RETRY_REFUSED
        );
    }
}
