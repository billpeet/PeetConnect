//! What the menu, the tooltip and the notifications say, the same on every platform.

use peet_control::{HostStatus, Notice};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn state_line(s: &HostStatus) -> String {
    let port = s.listen.rsplit(':').next().unwrap_or(&s.listen);
    if !s.admits_anyone {
        "Nobody is allowed to connect: open the configuration".to_string()
    } else if s.paused {
        "Paused: new viewers are turned away".to_string()
    } else {
        let pin = if s.pin_required { ", PIN required" } else { "" };
        format!("Accepting viewers on port {port}{pin}")
    }
}

/// How devices the host does not know yet get in.
pub fn ways_to_pair(s: &HostStatus) -> &'static str {
    match (s.password_set, s.accept_prompt) {
        (true, true) => "New devices pair with the password or at the accept prompt",
        (true, false) => "New devices pair with the password",
        (false, true) => "New devices pair at the accept prompt",
        (false, false) => "New devices pair only over Tailscale",
    }
}

/// The host key's fingerprint. A viewer reaching this host by ID for the first time shows it,
/// so the person there can check they reached the right computer.
pub fn key_fingerprint(s: &HostStatus) -> Option<String> {
    let key = s.host_key.as_deref()?;
    Some(format!(
        "{} {} {}",
        key.get(..4)?,
        key.get(4..8)?,
        key.get(8..12)?
    ))
}

/// The menu's first line.
pub fn heading(status: Option<&HostStatus>) -> String {
    let Some(s) = status else {
        return format!("PeetConnect {VERSION}: host not running");
    };
    let service = if s.mode == peet_control::HostMode::ServiceWorker {
        " (service)"
    } else {
        ""
    };
    // The host is normally the same version; say so when it is not.
    let host_version = if s.version == VERSION {
        String::new()
    } else {
        format!(", host {}", s.version)
    };
    format!("PeetConnect {VERSION}: {}{service}{host_version}", s.name)
}

/// The accept prompt's wording: heading and explanation.
pub fn access_question(name: &str, fingerprint: &str, path: &str) -> (String, String) {
    let via = match path {
        "relayed" => "through the broker's relay".to_string(),
        p => p
            .strip_prefix("direct ")
            .map_or_else(|| p.to_string(), |addr| format!("directly from {addr}")),
    };
    (
        format!("{name} wants to connect to this computer"),
        format!(
            "Device {fingerprint} is connecting over the internet, {via}. It is not paired with \
             this computer.\n\nAccept only if you are expecting it: it will see this screen and \
             can use the mouse and keyboard."
        ),
    )
}

/// Cuts a menu line to 80 characters.
pub fn shorten(line: &str) -> String {
    if line.chars().count() > 80 {
        line.chars().take(79).collect::<String>() + "…"
    } else {
        line.to_string()
    }
}

pub fn tooltip(s: &HostStatus) -> String {
    let detail = match s.sessions.as_slice() {
        [] if !s.admits_anyone => "Nobody is allowed to connect".to_string(),
        [] if s.paused => "Paused".to_string(),
        [] => "No viewers".to_string(),
        [one] => format!("Viewed by {}", one.describe()),
        many => format!("{} viewers connected", many.len()),
    };
    match s.broker.as_ref().and_then(|b| b.host_id) {
        Some(id) => format!("PeetConnect: {}\nID {id}\n{detail}", s.name),
        None => format!("PeetConnect: {}\n{detail}", s.name),
    }
}

/// Title and body for a batch of notices, or `None` when there is nothing to say.
pub fn notice_text(notices: &[Notice]) -> Option<(String, String)> {
    let line = |notice: &Notice| match notice {
        Notice::Connected { session } => (
            "Viewer connected",
            format!("{} is viewing this computer", session.describe()),
        ),
        Notice::Disconnected { session, reason } => (
            "Viewer disconnected",
            format!("{} left ({reason})", session.describe()),
        ),
        Notice::Rejected { who, reason } => ("Connection refused", format!("{who}: {reason}")),
        // Shown as dialogs, never queued here.
        Notice::AccessRequest { name, .. } => {
            ("Connection request", format!("{name} asks to connect"))
        }
        Notice::AccessRequestEnded { .. } => ("Connection request", String::new()),
    };
    match notices {
        [] => None,
        [one] => {
            let (title, text) = line(one);
            Some((title.to_string(), text))
        }
        many => Some((
            "PeetConnect".to_string(),
            many.iter()
                .map(|n| line(n).1)
                .collect::<Vec<_>>()
                .join("\n"),
        )),
    }
}

pub fn duration(minutes: u64) -> String {
    match minutes {
        0 => "just now".to_string(),
        m if m < 60 => format!("{m} min"),
        m => format!("{} h {} min", m / 60, m % 60),
    }
}

pub fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use peet_control::SessionInfo;

    fn session(user: Option<&str>) -> SessionInfo {
        SessionInfo {
            id: 1,
            node: "laptop".into(),
            user: user.map(Into::into),
            remote: String::new(),
            started_unix_ms: 0,
            device_key: None,
        }
    }

    #[test]
    fn notices_read_naturally() {
        let one = [Notice::Connected {
            session: session(Some("a@b.c")),
        }];
        assert_eq!(
            notice_text(&one),
            Some((
                "Viewer connected".into(),
                "a@b.c on laptop is viewing this computer".into()
            ))
        );
        let two = [
            Notice::Rejected {
                who: "100.64.0.9".into(),
                reason: "not allowed".into(),
            },
            Notice::Disconnected {
                session: session(None),
                reason: "viewer disconnected".into(),
            },
        ];
        let (title, text) = notice_text(&two).unwrap();
        assert_eq!(title, "PeetConnect");
        assert_eq!(
            text,
            "100.64.0.9: not allowed\nlaptop left (viewer disconnected)"
        );
        assert!(notice_text(&[]).is_none());
    }

    #[test]
    fn durations() {
        assert_eq!(duration(0), "just now");
        assert_eq!(duration(12), "12 min");
        assert_eq!(duration(125), "2 h 5 min");
    }
}
