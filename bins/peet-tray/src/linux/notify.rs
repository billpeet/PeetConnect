//! Desktop notifications (`org.freedesktop.Notifications`), including the ones that ask
//! whether to let a device in.
//!
//! Dismissing such a question counts as Deny, like closing the dialog does on Windows. When
//! the host withdraws it, or the desktop takes it away by itself, no answer is sent.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use futures_util::StreamExt as _;
use peet_control::AccessAnswer;
use tokio::sync::mpsc::UnboundedSender;
use zbus::{Connection, Proxy, Variant};

use super::Event;

const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

const ACCEPT: &str = "accept";
const ALWAYS: &str = "always";
const DENY: &str = "deny";
/// `NotificationClosed`'s reason when the person closed it.
const DISMISSED: u32 = 2;

/// Which access request each question on the screen is about, by notification.
type Asked = Arc<Mutex<HashMap<u32, u64>>>;

pub struct Notifier {
    bus: Connection,
    proxy: Proxy<'static>,
    asked: Asked,
}

impl Notifier {
    pub async fn connect(events: UnboundedSender<Event>) -> Result<Self> {
        let bus = Connection::session()
            .await
            .context("connecting to the session bus")?;
        let proxy = Proxy::new(&bus, NAME, PATH, NAME).await?;
        let asked = Asked::default();
        let mut chosen = proxy.receive_signal("ActionInvoked").await?;
        let mut closed = proxy.receive_signal("NotificationClosed").await?;
        tokio::spawn({
            let asked = asked.clone();
            async move {
                loop {
                    let (notification, answer) = tokio::select! {
                        // A choice also closes the notification: read the choice first.
                        biased;
                        Some(message) = chosen.next() => {
                            let Ok((id, action)) = message.body().deserialize::<(u32, String)>() else {
                                continue;
                            };
                            (id, match action.as_str() {
                                ACCEPT => Some(AccessAnswer::Accept),
                                ALWAYS => Some(AccessAnswer::AlwaysAllow),
                                DENY => Some(AccessAnswer::Deny),
                                _ => continue,
                            })
                        }
                        Some(message) = closed.next() => {
                            let Ok((id, reason)) = message.body().deserialize::<(u32, u32)>() else {
                                continue;
                            };
                            (id, (reason == DISMISSED).then_some(AccessAnswer::Deny))
                        }
                        else => return,
                    };
                    let request = asked.lock().expect("asked poisoned").remove(&notification);
                    if let (Some(request), Some(answer)) = (request, answer) {
                        let _ = events.send(Event::Answered(request, answer));
                    }
                }
            }
        });
        Ok(Self { bus, proxy, asked })
    }

    /// Shows a message that goes away by itself.
    pub async fn say(&self, title: &str, body: &str) {
        if let Err(err) = self.notify(title, body, &[], false).await {
            eprintln!("{title}: {body} (notification failed: {err:#})");
        }
    }

    /// Asks about access request `request`.
    pub async fn ask(&self, request: u64, title: &str, body: &str) {
        let actions = [(ACCEPT, "Accept"), (ALWAYS, "Always allow"), (DENY, "Deny")];
        match self.notify(title, body, &actions, true).await {
            Ok(id) => {
                self.asked
                    .lock()
                    .expect("asked poisoned")
                    .insert(id, request);
            }
            Err(err) => eprintln!("{title} (notification failed: {err:#})"),
        }
    }

    /// Takes the question about `request` off the screen.
    pub async fn withdraw(&self, request: u64) {
        let notification = {
            let mut asked = self.asked.lock().expect("asked poisoned");
            let id = asked
                .iter()
                .find_map(|(id, about)| (*about == request).then_some(*id));
            id.inspect(|id| {
                asked.remove(id);
            })
        };
        if let Some(id) = notification {
            let _ = self.proxy.call_method("CloseNotification", &(id,)).await;
        }
    }

    async fn notify(
        &self,
        title: &str,
        body: &str,
        actions: &[(&str, &str)],
        stay: bool,
    ) -> Result<u32> {
        let mut hints: HashMap<&str, Variant<'_>> =
            HashMap::from([("desktop-entry", Variant::from("peetconnect"))]);
        if stay {
            // Critical: shown over full-screen windows and in Do Not Disturb.
            hints.insert("urgency", Variant::from(2u8));
        }
        let actions: Vec<&str> = actions
            .iter()
            .flat_map(|(id, label)| [*id, *label])
            .collect();
        let reply = self
            .proxy
            .call_method(
                "Notify",
                &(
                    "PeetConnect",
                    0u32,
                    "peetconnect",
                    title,
                    escape(body),
                    actions,
                    hints,
                    if stay { 0i32 } else { -1 },
                ),
            )
            .await?;
        Ok(reply.body().deserialize::<u32>()?)
    }

    /// Puts `text` on the clipboard: through Plasma's clipboard manager, or without one by
    /// itself. The tray has no window, which an ordinary program would need for it.
    pub async fn copy(&self, text: &str) -> Result<()> {
        let klipper = self
            .bus
            .call_method(
                Some("org.kde.klipper"),
                "/klipper",
                Some("org.kde.klipper.klipper"),
                "setClipboardContents",
                &(text,),
            )
            .await;
        if klipper.is_ok() {
            return Ok(());
        }
        let text = text.to_string();
        // It waits for the compositor.
        tokio::task::spawn_blocking(move || peet_wayland::Desktop::get()?.set_clipboard_text(&text))
            .await?
            .context("setting the clipboard")
    }
}

/// Notification bodies are markup, and the names in them come from other computers.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
