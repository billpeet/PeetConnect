//! Updates as the viewer shows them, and what changed since the version used last.
//!
//! The viewer can be the updater too (`peet_update::worker`), for computers that only connect to
//! others and run no tray.

use std::time::{Duration, Instant};

use peet_update::store::{Request, Settings, Store};
use peet_update::worker::{self, Hooks, Worker};
use peet_update::{Channel, Installation, Status, VERSION};

const CHANGELOG: &str = include_str!("../../../CHANGELOG.md");
/// How often to look at what the updater reports.
const POLL: Duration = Duration::from_secs(1);
/// How long after choosing to update the viewer still starts over by itself.
const RESTART_WITHIN: Duration = Duration::from_mins(15);

pub struct Updates {
    /// `None` for a copy that does not update itself.
    installed: Option<Installed>,
    /// What changed since the version used last; empty when there is nothing new to read.
    news: Vec<Line>,
    /// `news` was opened.
    pub news_open: bool,
    /// Something that went wrong with what a person just asked for.
    pub error: Option<String>,
}

struct Installed {
    installation: Installation,
    store: Store,
    worker: Option<Worker>,
    read: Instant,
    view: View,
    /// What a check from here found, for a copy whose updater only an administrator can ask.
    #[cfg(windows)]
    found: std::sync::Arc<std::sync::Mutex<Option<Status>>>,
    /// When someone chose to update: start over as the new version once it is there. Not much
    /// later, when it may be another update and they are busy.
    restart: Option<Instant>,
}

/// What to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub status: Status,
    /// Installs without asking.
    pub automatic: bool,
    /// Installed for everyone: the viewer closes for an update and nothing opens it again.
    pub everyone: bool,
    pub settings: Settings,
}

impl Updates {
    /// `last_used`: the version whose news were read last.
    pub fn start(last_used: Option<&str>) -> Self {
        let installed = peet_update::installation().map(|installation| {
            let store = Store::of(&installation);
            let worker = (installation.scope == peet_update::Scope::User)
                .then(|| {
                    let hooks = Hooks {
                        // Windows has to close it. On Linux it keeps running as it is.
                        in_use: Box::new(|| {
                            if cfg!(windows) {
                                vec!["the viewer".to_string()]
                            } else {
                                Vec::new()
                            }
                        }),
                        log: |text| tracing::info!("updater: {text}"),
                        ..Hooks::default()
                    };
                    worker::spawn(installation.clone(), hooks)
                })
                .and_then(|started| {
                    started
                        .inspect_err(|err| tracing::warn!("no updates: {err}"))
                        .ok()
                });
            Installed {
                view: View {
                    status: Status::Unknown,
                    automatic: store.settings().automatic(),
                    everyone: installation.scope == peet_update::Scope::Machine,
                    settings: store.settings(),
                },
                #[cfg(windows)]
                found: std::sync::Arc::default(),
                installation,
                store,
                worker,
                read: Instant::now(),
                restart: None,
            }
        });
        Self {
            installed,
            news: last_used.map_or_else(Vec::new, |last| news(CHANGELOG, last, VERSION)),
            news_open: false,
            error: None,
        }
    }

    /// Reads what the updater reports, now and then. Returns true when the viewer should start
    /// over as the version that is installed now.
    pub fn poll(&mut self) -> bool {
        let Some(installed) = &mut self.installed else {
            return false;
        };
        if installed.read.elapsed() < POLL {
            return false;
        }
        installed.read = Instant::now();
        installed.read();
        installed
            .restart
            .is_some_and(|at| at.elapsed() < RESTART_WITHIN)
            && matches!(installed.view.status, Status::Installed { .. })
    }

    pub fn view(&self) -> Option<&View> {
        self.installed.as_ref().map(|i| &i.view)
    }

    pub fn news(&self) -> &[Line] {
        &self.news
    }

    pub fn check(&mut self) {
        self.act(|installed| {
            #[cfg(windows)]
            if installed.for_everyone() {
                installed.look();
                return Ok(());
            }
            installed.store.request(Request::Check)
        });
    }

    /// Installs what is ready, and has the viewer start over as that version.
    pub fn install(&mut self) {
        self.act(|installed| {
            installed.restart = Some(Instant::now());
            #[cfg(windows)]
            if installed.for_everyone() {
                peet_update::update_elevated(&installed.installation, "");
                return Ok(());
            }
            installed.store.request(Request::Install { viewer: true })
        });
    }

    pub fn set_channel(&mut self, channel: Channel) {
        self.act(|installed| {
            #[cfg(windows)]
            if installed.for_everyone() {
                *installed.found.lock().expect("found poisoned") = None;
                peet_update::update_elevated(
                    &installed.installation,
                    &format!("--check --channel {}", channel.name()),
                );
                return Ok(());
            }
            installed.store.change(|s| s.channel = Some(channel))
        });
    }

    pub fn set_automatic(&mut self, automatic: bool) {
        self.act(|installed| {
            #[cfg(windows)]
            if installed.for_everyone() {
                let choice = if automatic { "on" } else { "off" };
                peet_update::update_elevated(
                    &installed.installation,
                    &format!("--automatic {choice}"),
                );
                return Ok(());
            }
            installed.store.change(|s| s.automatic = Some(automatic))
        });
    }

    fn act(&mut self, act: impl FnOnce(&mut Installed) -> anyhow::Result<()>) {
        if let Some(installed) = &mut self.installed {
            self.error = act(installed).err().map(|err| format!("{err:#}"));
            installed.read();
        }
    }

    /// Starts the viewer that is installed now.
    pub fn start_over(&mut self) -> std::io::Result<()> {
        if let Some(installed) = &mut self.installed {
            installed.restart = None;
            let viewer = peet_update::program(&installed.installation, "peet-viewer");
            std::process::Command::new(viewer).spawn()?;
        }
        Ok(())
    }

    /// The viewer closes. If that is what an update waited for, it installs now.
    pub fn leave(&mut self) {
        let worker = self.installed.as_mut().and_then(|i| i.worker.take());
        if let Some(worker) = worker {
            worker.leave();
        }
    }
}

impl Installed {
    fn read(&mut self) {
        let version = peet_update::installed_version(&self.installation);
        let report = self.store.report();
        let settings = self.store.settings();
        self.view = View {
            // The service has a setting of its own, for as long as nobody chose here.
            everyone: self.view.everyone,
            automatic: settings
                .automatic
                .or(report.automatic.filter(|_| report.current == VERSION))
                .unwrap_or(true),
            status: if version != VERSION {
                Status::Installed { version }
            } else if report.current == VERSION {
                report.status
            } else {
                Status::Unknown
            },
            settings,
        };
        #[cfg(windows)]
        if matches!(self.view.status, Status::Unknown | Status::UpToDate { .. }) {
            if let Some(found) = &*self.found.lock().expect("found poisoned") {
                self.view.status = found.clone();
            }
        }
    }

    /// Checks from here. Installing what it finds is then up to an administrator.
    #[cfg(windows)]
    fn look(&self) {
        use peet_update::Offered;

        let (found, channel) = (self.found.clone(), self.store.settings().channel());
        let set = move |status| *found.lock().expect("found poisoned") = Some(status);
        set(Status::Checking);
        std::thread::spawn(move || {
            set(match peet_update::check(VERSION, channel) {
                Ok(Offered::Update(manifest)) => Status::Available {
                    version: manifest.version,
                },
                Ok(Offered::WaitForStable) => Status::WaitingForStable,
                Ok(Offered::Current) => Status::UpToDate {
                    checked: peet_update::now_unix(),
                },
                Err(err) => Status::Failed {
                    message: format!("{err:#}"),
                    since: peet_update::now_unix(),
                    went_back: false,
                },
            });
        });
    }

    #[cfg(windows)]
    fn for_everyone(&self) -> bool {
        self.installation.scope == peet_update::Scope::Machine
    }
}

/// A line of the changelog, as it is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    /// A version.
    Title(String),
    /// Added, Fixed and so on.
    Heading(String),
    Text(String),
    /// A point, and how deep it is.
    Point(usize, String),
}

/// The changelog's sections that are newer than `last` and no newer than `current`. A canary
/// also has what is not released yet, whichever canary it was updated from.
fn news(changelog: &str, last: &str, current: &str) -> Vec<Line> {
    let mut lines = Vec::new();
    if last == current {
        return lines;
    }
    let mut wanted = false;
    for line in changelog.lines() {
        let text = line.trim();
        if let Some(title) = line.strip_prefix("## ") {
            let version = title.split_whitespace().next().unwrap_or("");
            wanted = if version == "Unreleased" {
                Channel::of(current) == Channel::Canary
            } else {
                peet_update::is_newer(version, last) && !peet_update::is_newer(version, current)
            };
            if wanted {
                lines.push(Line::Title(if version == "Unreleased" {
                    "Not released yet".into()
                } else {
                    version.into()
                }));
            }
        } else if !wanted || text.is_empty() {
        } else if let Some(heading) = line.strip_prefix("### ") {
            lines.push(Line::Heading(heading.into()));
        } else if let Some(point) = text.strip_prefix("- ") {
            let depth = (line.len() - line.trim_start().len()) / 2;
            lines.push(Line::Point(depth, plain(point)));
        } else if let Some(Line::Point(_, before) | Line::Text(before)) = lines.last_mut() {
            before.push(' ');
            before.push_str(&plain(text));
        } else {
            lines.push(Line::Text(plain(text)));
        }
    }
    // A title with nothing under it.
    let mut kept: Vec<Line> = Vec::new();
    for line in lines {
        if matches!(line, Line::Title(_)) && matches!(kept.last(), Some(Line::Title(_))) {
            kept.pop();
        }
        kept.push(line);
    }
    if matches!(kept.last(), Some(Line::Title(_))) {
        kept.pop();
    }
    kept
}

fn plain(markdown: &str) -> String {
    markdown.replace(['`', '*'], "")
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "# Changelog\n\n## Unreleased\n\n### Added\n\n- A `thing` that\n  \
        spans lines\n  - and has a part\n\n## 1.1.0 - 2026-01-02\n\nBoth ends.\n\n- One\n\n\
        ## 1.0.0 - 2026-01-01\n\n- Zero\n";

    #[test]
    fn news_are_what_is_new() {
        let titles = |last, current| {
            news(LOG, last, current)
                .into_iter()
                .filter_map(|line| match line {
                    Line::Title(title) => Some(title),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(titles("1.0.0", "1.1.0"), ["1.1.0"]);
        assert_eq!(titles("0.9.0", "1.1.0"), ["1.1.0", "1.0.0"]);
        let none = Vec::<String>::new();
        assert_eq!(titles("1.1.0", "1.1.0"), none);
        assert_eq!(titles("1.1.0", "1.0.0"), none);
        assert_eq!(titles("1.1.0", "1.1.1-canary.5"), ["Not released yet"]);
    }

    #[test]
    fn points_are_whole() {
        let lines = news(LOG, "1.0.0", "1.1.1-canary.5");
        assert_eq!(lines[1], Line::Heading("Added".into()));
        assert_eq!(lines[2], Line::Point(0, "A thing that spans lines".into()));
        assert_eq!(lines[3], Line::Point(1, "and has a part".into()));
        assert_eq!(lines[5], Line::Text("Both ends.".into()));
    }

    #[test]
    fn the_real_changelog_reads() {
        assert_eq!(
            news(CHANGELOG, "0.4.3", "0.5.0").first(),
            Some(&Line::Title("0.5.0".into()))
        );
    }
}
