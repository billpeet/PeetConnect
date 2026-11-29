//! The accept prompt: a task dialog asking whether an unpaired device may connect.
//!
//! Each request gets its own thread, because `TaskDialogIndirect` runs a modal loop and the
//! tray's own window must keep working. The dialog closes by itself when the host's deadline
//! passes or the host withdraws the request ([`Prompts::end`]); then it sends no answer. Closing
//! it by hand counts as Deny. Deny is also the default button, so a stray Enter refuses.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use peet_control::{AccessAnswer, Request};
use tokio::sync::mpsc::UnboundedSender;
use windows::core::{HRESULT, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, S_OK, WPARAM};
use windows::Win32::UI::Controls::{
    TaskDialogIndirect, TASKDIALOGCONFIG, TASKDIALOGCONFIG_0, TASKDIALOG_BUTTON,
    TASKDIALOG_NOTIFICATIONS, TDE_FOOTER, TDF_ALLOW_DIALOG_CANCELLATION, TDF_CALLBACK_TIMER,
    TDF_SIZE_TO_CONTENT, TDM_CLICK_BUTTON, TDM_SET_ELEMENT_TEXT, TDN_CREATED, TDN_TIMER,
    TD_WARNING_ICON,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SendMessageW, SetForegroundWindow, SetWindowPos, HWND_TOPMOST, IDCANCEL, SWP_NOMOVE, SWP_NOSIZE,
};

const ACCEPT: i32 = 100;
const ALWAYS: i32 = 101;
const DENY: i32 = 102;

/// Requests the host has withdrawn, so their dialogs close without answering.
#[derive(Debug, Clone, Default)]
pub struct Prompts {
    ended: Arc<Mutex<HashSet<u64>>>,
    open: Arc<Mutex<HashSet<u64>>>,
}

impl Prompts {
    /// Closes request `id`'s dialog, if one is open, without answering.
    pub fn end(&self, id: u64) {
        if self.open.lock().expect("prompts poisoned").contains(&id) {
            self.ended.lock().expect("prompts poisoned").insert(id);
        }
    }
}

/// What the dialog shows.
#[derive(Debug, Clone)]
pub struct Question {
    pub id: u64,
    pub name: String,
    pub fingerprint: String,
    pub path: String,
    pub timeout_secs: u32,
}

/// Shows the dialog on its own thread and sends the answer to the host.
pub fn ask(question: Question, prompts: &Prompts, requests: UnboundedSender<Request>) {
    {
        let mut open = prompts.open.lock().expect("prompts poisoned");
        if !open.insert(question.id) {
            return; // already showing (the host repeats a pending request to a new client)
        }
    }
    let id = question.id;
    let spawned = std::thread::Builder::new()
        .name(format!("access-{id}"))
        .spawn({
            let prompts = prompts.clone();
            move || {
                let answer = show(&question, &prompts);
                prompts.open.lock().expect("prompts poisoned").remove(&id);
                prompts.ended.lock().expect("prompts poisoned").remove(&id);
                if let Some(answer) = answer {
                    let _ = requests.send(Request::AnswerAccess { id, answer });
                }
            }
        });
    if spawned.is_err() {
        prompts.open.lock().expect("prompts poisoned").remove(&id);
    }
}

/// State the dialog callback reads.
struct Watch<'a> {
    id: u64,
    deadline: Instant,
    prompts: &'a Prompts,
    /// Set when the dialog closed itself, so the result is not an answer.
    closed_itself: bool,
    last_shown_secs: u64,
}

fn show(question: &Question, prompts: &Prompts) -> Option<AccessAnswer> {
    let title = wide("PeetConnect");
    let main = wide(&format!(
        "{} wants to connect to this computer",
        question.name
    ));
    let via = match question.path.as_str() {
        "relayed" => "through the broker's relay".to_string(),
        p => p
            .strip_prefix("direct ")
            .map_or_else(|| p.to_string(), |addr| format!("directly from {addr}")),
    };
    let content = wide(&format!(
        "Device {} is connecting over the internet, {via}. It is not paired with this \
         computer.\n\nAccept only if you are expecting it: it will see this screen and can \
         use the mouse and keyboard.",
        question.fingerprint
    ));
    let footer = wide(&countdown(u64::from(question.timeout_secs)));
    let labels = [
        wide("Accept\nAllow this connection only"),
        wide("Always allow\nPair this device so it connects without asking"),
        wide("Deny"),
    ];
    let buttons = [
        TASKDIALOG_BUTTON {
            nButtonID: ACCEPT,
            pszButtonText: PCWSTR(labels[0].as_ptr()),
        },
        TASKDIALOG_BUTTON {
            nButtonID: ALWAYS,
            pszButtonText: PCWSTR(labels[1].as_ptr()),
        },
        TASKDIALOG_BUTTON {
            nButtonID: DENY,
            pszButtonText: PCWSTR(labels[2].as_ptr()),
        },
    ];
    let mut watch = Watch {
        id: question.id,
        deadline: Instant::now() + Duration::from_secs(u64::from(question.timeout_secs)),
        prompts,
        closed_itself: false,
        last_shown_secs: u64::from(question.timeout_secs),
    };
    let config = TASKDIALOGCONFIG {
        cbSize: u32::try_from(std::mem::size_of::<TASKDIALOGCONFIG>()).unwrap_or(0),
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION
            | TDF_CALLBACK_TIMER
            | TDF_SIZE_TO_CONTENT
            | windows::Win32::UI::Controls::TDF_USE_COMMAND_LINKS,
        pszWindowTitle: PCWSTR(title.as_ptr()),
        Anonymous1: TASKDIALOGCONFIG_0 {
            pszMainIcon: TD_WARNING_ICON,
        },
        pszMainInstruction: PCWSTR(main.as_ptr()),
        pszContent: PCWSTR(content.as_ptr()),
        cButtons: u32::try_from(buttons.len()).unwrap_or(0),
        pButtons: buttons.as_ptr(),
        nDefaultButton: DENY,
        pszFooter: PCWSTR(footer.as_ptr()),
        pfCallback: Some(callback),
        lpCallbackData: (&raw mut watch) as isize,
        ..Default::default()
    };
    let mut button = 0i32;
    // SAFETY: every pointer in `config` refers to locals that outlive this call, and the
    // callback only touches `watch` while the dialog runs on this thread.
    let shown = unsafe { TaskDialogIndirect(&config, Some(&mut button), None, None) };
    if shown.is_err() || watch.closed_itself {
        return None;
    }
    Some(match button {
        ACCEPT => AccessAnswer::Accept,
        ALWAYS => AccessAnswer::AlwaysAllow,
        _ => AccessAnswer::Deny,
    })
}

unsafe extern "system" fn callback(
    hwnd: HWND,
    msg: TASKDIALOG_NOTIFICATIONS,
    _wparam: WPARAM,
    _lparam: LPARAM,
    data: isize,
) -> HRESULT {
    // SAFETY: `data` is the `Watch` that `show` keeps alive for the whole dialog.
    let watch = unsafe { &mut *(data as *mut Watch<'_>) };
    match msg {
        TDN_CREATED => {
            // SAFETY: our own dialog window. Taking the foreground can be refused, which is
            // fine: the dialog is still on top and flashes in the taskbar.
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE,
                );
                let _ = SetForegroundWindow(hwnd);
            }
        }
        TDN_TIMER => {
            let now = Instant::now();
            let withdrawn = watch
                .prompts
                .ended
                .lock()
                .expect("prompts poisoned")
                .contains(&watch.id);
            if withdrawn || now >= watch.deadline {
                watch.closed_itself = true;
                // SAFETY: our own dialog window.
                unsafe {
                    SendMessageW(
                        hwnd,
                        TDM_CLICK_BUTTON.0 as u32,
                        Some(WPARAM(IDCANCEL.0 as usize)),
                        Some(LPARAM(0)),
                    );
                }
            } else {
                let left = watch.deadline.saturating_duration_since(now).as_secs() + 1;
                if left != watch.last_shown_secs {
                    watch.last_shown_secs = left;
                    let text = wide(&countdown(left));
                    // SAFETY: `text` outlives the synchronous SendMessage.
                    unsafe {
                        SendMessageW(
                            hwnd,
                            TDM_SET_ELEMENT_TEXT.0 as u32,
                            Some(WPARAM(TDE_FOOTER.0 as usize)),
                            Some(LPARAM(text.as_ptr() as isize)),
                        );
                    }
                }
            }
        }
        _ => {}
    }
    S_OK
}

fn countdown(secs: u64) -> String {
    format!("Turned away automatically in {secs} s.")
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}
