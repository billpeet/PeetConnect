//! The tray icon, its tooltip and its menu.

use anyhow::{Context, Result};
use ksni::menu::{CheckmarkItem, StandardItem, Submenu};
use ksni::MenuItem;
use peet_control::{AccessAnswer, HostStatus, Request};
use peet_update::store::Settings;
use peet_update::{Channel, Status};
use tokio::sync::mpsc::UnboundedSender;

use super::{Action, Event};
use crate::{text, update};

/// A device waiting for an answer.
#[derive(Debug, Clone)]
pub struct Question {
    pub name: String,
    pub fingerprint: String,
}

pub struct Icon {
    events: UnboundedSender<Event>,
    pictures: Pictures,
    pub status: Option<HostStatus>,
    /// This tray started the host.
    pub owns_host: bool,
    /// systemd runs the host.
    pub service: bool,
    pub autostart: bool,
    pub questions: Vec<(u64, Question)>,
    /// For a copy that updates itself.
    pub updates: Option<(Status, Settings)>,
}

struct Pictures {
    normal: Vec<ksni::Icon>,
    active: Vec<ksni::Icon>,
    paused: Vec<ksni::Icon>,
    offline: Vec<ksni::Icon>,
}

impl Icon {
    pub fn new(events: UnboundedSender<Event>) -> Result<Self> {
        Ok(Self {
            events,
            pictures: Pictures {
                normal: picture(include_bytes!("../../../../assets/peetconnect.ico"))?,
                active: picture(include_bytes!("../../../../assets/tray-active.ico"))?,
                paused: picture(include_bytes!("../../../../assets/tray-paused.ico"))?,
                offline: picture(include_bytes!("../../../../assets/tray-offline.ico"))?,
            },
            status: None,
            owns_host: false,
            service: false,
            autostart: false,
            questions: Vec::new(),
            updates: None,
        })
    }

    fn send(&self, action: Action) {
        let _ = self.events.send(Event::Menu(action));
    }

    /// What can be done about the host itself.
    fn host_items(&self) -> Vec<MenuItem<Self>> {
        let Some(status) = &self.status else {
            return vec![
                check("Pause new connections", false, None),
                item("Start host", Action::StartHost),
            ];
        };
        let mut items = vec![check(
            "Pause new connections",
            status.paused,
            Some(Action::Request(Request::SetPaused {
                paused: !status.paused,
            })),
        )];
        if self.owns_host || self.service {
            items.push(item("Restart host", Action::RestartHost));
        }
        items.push(item("Stop host", Action::StopHost));
        items
    }

    fn status_items(s: &HostStatus) -> Vec<MenuItem<Self>> {
        let mut items = vec![note(&text::state_line(s))];
        if let Some(broker) = &s.broker {
            items.push(note(&text::shorten(&broker.summary())));
            if let Some(id) = broker.host_id {
                items.push(item(&format!("Copy host ID {id}"), Action::CopyId));
            }
            if let Some(fingerprint) = text::key_fingerprint(s) {
                items.push(note(&format!("Host key {fingerprint}")));
            }
            items.push(paired_menu(s));
        }
        items.push(MenuItem::Separator);
        if s.sessions.is_empty() {
            items.push(note("No viewers connected"));
        }
        let now = text::now_unix_ms();
        for session in &s.sessions {
            let minutes = now.saturating_sub(session.started_unix_ms) / 60_000;
            let time = text::duration(minutes);
            items.push(item(
                &format!("Disconnect {} ({time})", session.describe()),
                Action::Request(Request::Disconnect {
                    session: session.id,
                }),
            ));
        }
        items
    }
}

impl ksni::Tray for Icon {
    fn id(&self) -> String {
        "peetconnect".into()
    }

    fn title(&self) -> String {
        "PeetConnect".into()
    }

    fn status(&self) -> ksni::Status {
        if self.questions.is_empty() {
            ksni::Status::Active
        } else {
            ksni::Status::NeedsAttention
        }
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        match &self.status {
            None => &self.pictures.offline,
            Some(s) if s.paused => &self.pictures.paused,
            Some(s) if s.sessions.is_empty() => &self.pictures.normal,
            Some(_) => &self.pictures.active,
        }
        .clone()
    }

    fn attention_icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icon_pixmap()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let tip = match &self.status {
            None => "PeetConnect\nHost not running".to_string(),
            Some(s) => text::tooltip(s),
        };
        let (title, rest) = tip.split_once('\n').unwrap_or((&tip, ""));
        ksni::ToolTip {
            title: title.to_string(),
            description: rest.replace('\n', " · "),
            ..Default::default()
        }
    }

    /// A left click opens the viewer; the menu is on the right button.
    fn activate(&mut self, _x: i32, _y: i32, token: Option<String>) {
        self.send(Action::OpenViewer(token));
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items = Vec::new();
        // Also here because notifications can be switched off or missed.
        for (id, question) in &self.questions {
            items.push(question_menu(*id, question));
        }
        if !self.questions.is_empty() {
            items.push(MenuItem::Separator);
        }
        items.push(
            StandardItem {
                label: "Connect to a computer…".into(),
                activate: Box::new(|icon: &mut Self, token| icon.send(Action::OpenViewer(token))),
                ..Default::default()
            }
            .into(),
        );
        items.push(MenuItem::Separator);
        items.push(note(&text::heading(self.status.as_ref())));
        if let Some(status) = &self.status {
            items.extend(Self::status_items(status));
        }
        items.push(MenuItem::Separator);
        items.extend(self.host_items());
        items.push(MenuItem::Separator);
        items.push(item("Open configuration", Action::OpenConfig));
        items.push(item("Open host log", Action::OpenLog));
        items.push(check(
            "Start when you sign in",
            self.autostart,
            Some(Action::ToggleAutostart),
        ));
        if let Some((status, settings)) = &self.updates {
            items.push(MenuItem::Separator);
            items.extend(update_items(status, settings));
        }
        items.push(MenuItem::Separator);
        items.push(item(
            if self.owns_host {
                "Quit (stops the host)"
            } else {
                "Quit"
            },
            Action::Quit,
        ));
        items
    }
}

fn update_items(status: &Status, settings: &Settings) -> Vec<MenuItem<Icon>> {
    let mut items = Vec::new();
    if let Some(line) = status.line() {
        items.push(note(&text::shorten(&line)));
    }
    match status {
        Status::Ready { version, .. } | Status::Available { version } => items.push(item(
            &format!("Install PeetConnect {version} now"),
            Action::InstallUpdate,
        )),
        Status::Checking | Status::Downloading { .. } | Status::Installing { .. } => {}
        _ => {
            if matches!(
                status,
                Status::Failed {
                    went_back: true,
                    ..
                }
            ) {
                items.push(item("Try that update again", Action::InstallUpdate));
            }
            items.push(item("Check for updates", Action::CheckForUpdates));
        }
    }
    let channels = Channel::ALL.map(|channel| {
        check(
            update::channel_label(channel),
            channel == settings.channel(),
            Some(Action::SetChannel(channel)),
        )
    });
    items.push(submenu("Update channel", channels.into()));
    items.push(check(
        "Install updates automatically",
        settings.automatic(),
        Some(Action::ToggleAutomaticUpdates),
    ));
    items
}

fn question_menu(id: u64, question: &Question) -> MenuItem<Icon> {
    let answer = |label, answer| item(label, Action::Request(Request::AnswerAccess { id, answer }));
    submenu(
        &format!("{} wants to connect", question.name),
        vec![
            note(&format!("Device {}", question.fingerprint)),
            MenuItem::Separator,
            answer("Accept", AccessAnswer::Accept),
            answer("Always allow", AccessAnswer::AlwaysAllow),
            answer("Deny", AccessAnswer::Deny),
        ],
    )
}

/// How new devices get in, then each paired device with a way to remove it, one level down so
/// that a stray click does not.
fn paired_menu(s: &HostStatus) -> MenuItem<Icon> {
    let mut items = vec![note(text::ways_to_pair(s)), MenuItem::Separator];
    if s.paired.is_empty() {
        items.push(note("No paired devices"));
    }
    for device in &s.paired {
        items.push(submenu(
            &text::shorten(&device.describe()),
            vec![
                note(&format!("Paired {}", device.paired_by)),
                note("Once removed it has to pair again"),
                item(
                    "Remove and end its sessions",
                    Action::Request(Request::Unpair {
                        key: device.key.clone(),
                    }),
                ),
            ],
        ));
    }
    submenu(&format!("Paired devices ({})", s.paired.len()), items)
}

/// Menu labels take an underscore as the mark of an access key.
fn label(text: &str) -> String {
    text.replace('_', "__")
}

fn item(text: &str, action: Action) -> MenuItem<Icon> {
    StandardItem {
        label: label(text),
        activate: Box::new(move |icon: &mut Icon, _| icon.send(action.clone())),
        ..Default::default()
    }
    .into()
}

/// A line that only informs.
fn note(text: &str) -> MenuItem<Icon> {
    StandardItem {
        label: label(text),
        enabled: false,
        ..Default::default()
    }
    .into()
}

/// A switch; without an action it is greyed out.
fn check(text: &str, checked: bool, action: Option<Action>) -> MenuItem<Icon> {
    CheckmarkItem {
        label: label(text),
        checked,
        enabled: action.is_some(),
        activate: Box::new(move |icon: &mut Icon, _| {
            if let Some(action) = &action {
                icon.send(action.clone());
            }
        }),
        ..Default::default()
    }
    .into()
}

fn submenu(text: &str, items: Vec<MenuItem<Icon>>) -> MenuItem<Icon> {
    Submenu {
        label: label(text),
        submenu: items,
        ..Default::default()
    }
    .into()
}

/// The frames of an `.ico` that suit a panel, as the ARGB the desktop takes.
fn picture(ico: &[u8]) -> Result<Vec<ksni::Icon>> {
    let dir = ico::IconDir::read(std::io::Cursor::new(ico)).context("reading an icon")?;
    dir.entries()
        .iter()
        .filter(|entry| entry.width() <= 64)
        .map(|entry| {
            let image = entry.decode().context("decoding an icon")?;
            let mut data = image.rgba_data().to_vec();
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel.rotate_right(1);
            }
            Ok(ksni::Icon {
                width: image.width().cast_signed(),
                height: image.height().cast_signed(),
                data,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_decode() {
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        let icon = Icon::new(events).unwrap();
        for frames in [&icon.pictures.normal, &icon.pictures.offline] {
            assert!(frames.iter().any(|f| f.width == 32));
            for f in frames {
                assert_eq!(
                    f.data.len(),
                    (f.width * f.height * 4).cast_unsigned() as usize
                );
            }
        }
    }

    #[test]
    fn labels_keep_underscores() {
        assert_eq!(label("my_pc"), "my__pc");
    }
}
