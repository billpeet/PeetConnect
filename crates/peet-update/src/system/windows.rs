//! The Windows side: where we are installed, what runs from there, and the installer.

use std::fs::{self, File};
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use windows::core::{w, HSTRING, PCWSTR, PWSTR};
use windows::Networking::Connectivity::{NetworkCostType, NetworkInformation};
use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED};
use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Registry::{
    RegGetValueW, RegSetKeyValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, REG_SZ,
    RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT,
    SERVICE_QUERY_STATUS, SERVICE_STATUS, SERVICE_STOPPED,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, TerminateProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::{download, Channel, Installation, Offered, Scope, Verified, VERSION};

/// Inno Setup's uninstall key for our AppId (packaging/peetconnect.iss).
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{0E61BA3A-C989-4990-BA9E-BBDF1304BDDD}_is1";

/// The installation this executable runs from, or `None` for a development build or a
/// portable copy (which never update themselves).
pub fn installation() -> Option<Installation> {
    let exe = std::env::current_exe().ok()?;
    let here = fs::canonicalize(exe.parent()?).ok()?;
    [
        (Scope::Machine, HKEY_LOCAL_MACHINE),
        (Scope::User, HKEY_CURRENT_USER),
    ]
    .into_iter()
    .find_map(|(scope, root)| {
        let location = read_string(root, UNINSTALL_KEY, "InstallLocation")?;
        let dir = fs::canonicalize(location.trim_end_matches('\\')).ok()?;
        same_path(&dir, &here).then_some(Installation { scope, dir })
    })
}

fn read_string(root: HKEY, key: &str, value: &str) -> Option<String> {
    let key = wide(key);
    let value = wide(value);
    let mut buffer = vec![0u16; 1024];
    let mut size = u32::try_from(buffer.len() * 2).unwrap_or(u32::MAX);
    // SAFETY: the buffer and its size in bytes describe writable memory we own.
    unsafe {
        RegGetValueW(
            root,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
    }
    .ok()
    .ok()?;
    let len = (size as usize / 2).saturating_sub(1);
    Some(String::from_utf16_lossy(&buffer[..len.min(buffer.len())]))
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.as_os_str()
        .to_string_lossy()
        .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
}

/// A running process started from the installation folder.
#[derive(Debug, Clone)]
pub struct InstallProcess {
    pub pid: u32,
    /// File name, e.g. `peet.exe`.
    pub name: String,
    /// Windows session it runs in.
    pub session: u32,
    /// The process that started it.
    pub parent: u32,
}

/// Every process whose executable lives directly in `dir`. Processes we may not query (other
/// users' when we are not elevated) are skipped.
pub fn processes(dir: &Path) -> Vec<InstallProcess> {
    let Ok(dir) = fs::canonicalize(dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    // SAFETY: a process snapshot, walked with a correctly sized entry and closed at the end.
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return found;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: u32::try_from(std::mem::size_of::<PROCESSENTRY32W>()).unwrap_or(0),
            ..Default::default()
        };
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            let ours = name.to_ascii_lowercase().starts_with("peet");
            if ours {
                if let Some(image) = image_path(entry.th32ProcessID) {
                    let in_dir = image
                        .parent()
                        .and_then(|p| fs::canonicalize(p).ok())
                        .is_some_and(|p| same_path(&p, &dir));
                    if in_dir {
                        let mut session = 0;
                        let _ = ProcessIdToSessionId(entry.th32ProcessID, &mut session);
                        found.push(InstallProcess {
                            pid: entry.th32ProcessID,
                            name,
                            session,
                            parent: entry.th32ParentProcessID,
                        });
                    }
                }
            }
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
    found
}

fn image_path(pid: u32) -> Option<PathBuf> {
    // SAFETY: a query-only process handle, closed before returning.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buffer = vec![0u16; 32_768];
        let mut size = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
        let result = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut size,
        );
        let _ = CloseHandle(process);
        result.ok()?;
        Some(PathBuf::from(String::from_utf16_lossy(
            &buffer[..size as usize],
        )))
    }
}

/// Files of an update that is being installed, in the staging folder: the sessions whose tray
/// the service closed for it, to start them again afterwards.
pub const CLOSED_TRAYS: &str = "relaunch-trays.json";

/// The version that starts from now on: this one. Windows does not let go of the file of a
/// running program.
pub fn installed_version(_: &Installation) -> String {
    VERSION.to_string()
}

/// A program of the installation.
pub fn program(installation: &Installation, name: &str) -> PathBuf {
    installation.dir.join(format!("{name}.exe"))
}

pub(crate) fn data_dir(scope: Scope) -> PathBuf {
    let base = match scope {
        Scope::User => dirs::data_local_dir().unwrap_or_else(std::env::temp_dir),
        Scope::Machine => std::env::var_os("ProgramData")
            .map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from),
    };
    base.join("PeetConnect")
}

/// "Install updates automatically" as versions up to 0.5.0 kept it.
pub(crate) fn earlier_automatic() -> Option<bool> {
    let mut value = 1u32;
    let mut size = 4u32;
    // SAFETY: a DWORD read into a local of the right size.
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\PeetConnect"),
            w!("AutoInstallUpdates"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
    }
    .is_ok()
    .then_some(value != 0)
}

/// Opens a file so that nobody can change or replace it while it is open.
pub(crate) fn open_locked(path: &Path) -> std::io::Result<File> {
    File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(path)
}

/// Whether Windows says that data costs money on this connection.
pub(crate) fn metered() -> bool {
    NetworkInformation::GetInternetConnectionProfile()
        .and_then(|profile| profile.GetConnectionCost())
        .and_then(|cost| cost.NetworkCostType())
        .is_ok_and(|cost| cost == NetworkCostType::Fixed || cost == NetworkCostType::Variable)
}

/// Programs that keep an update from installing, other than this one, as a person would call
/// them.
pub(crate) fn blockers(installation: &Installation) -> Vec<String> {
    let me = std::process::id();
    let mut found = Vec::new();
    for process in processes(&installation.dir) {
        let text = match process.name.to_ascii_lowercase().as_str() {
            "peet-viewer.exe" => "the viewer",
            "peet.exe" => "peet.exe (an agent's MCP server or a command)",
            _ => continue,
        };
        if process.pid != me && !found.iter().any(|f| f == text) {
            found.push(text.to_string());
        }
    }
    found
}

/// Ends every program that runs from `dir`.
pub(crate) fn end_processes(dir: &Path) {
    for process in processes(dir) {
        // SAFETY: a handle opened for this and closed again.
        unsafe {
            if let Ok(handle) = OpenProcess(PROCESS_TERMINATE, false, process.pid) {
                let _ = TerminateProcess(handle, 1);
                let _ = CloseHandle(handle);
            }
        }
    }
}

/// The version that Windows lists for the installation.
pub(crate) fn set_listed_version(scope: Scope, version: &str) {
    let root = match scope {
        Scope::User => HKEY_CURRENT_USER,
        Scope::Machine => HKEY_LOCAL_MACHINE,
    };
    let (key, name, value) = (wide(UNINSTALL_KEY), wide("DisplayVersion"), wide(version));
    // SAFETY: NUL-terminated UTF-16 strings; the size is the value's in bytes.
    let _ = unsafe {
        RegSetKeyValueW(
            root,
            PCWSTR(key.as_ptr()),
            PCWSTR(name.as_ptr()),
            REG_SZ.0,
            Some(value.as_ptr().cast()),
            u32::try_from(value.len() * 2).unwrap_or(0),
        )
    };
}

/// Whether the PeetConnect service is installed and not stopped. Its SYSTEM worker is then the
/// host.
pub fn service_active() -> bool {
    // SAFETY: plain SCM queries; every handle opened is closed.
    unsafe {
        let Ok(manager) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) else {
            return false;
        };
        let active = match OpenServiceW(manager, w!("PeetConnect"), SERVICE_QUERY_STATUS) {
            Ok(service) => {
                let mut status = SERVICE_STATUS::default();
                let running = QueryServiceStatus(service, &mut status).is_ok()
                    && status.dwCurrentState != SERVICE_STOPPED;
                let _ = CloseServiceHandle(service);
                running
            }
            Err(_) => false,
        };
        let _ = CloseServiceHandle(manager);
        active
    }
}

/// The installer's command line. `quiet`: nothing at all to see, instead of a progress window.
pub(crate) fn installer(package: &Verified, scope: Scope, quiet: bool, log: &Path) -> Command {
    let mut command = Command::new(&package.path);
    command
        .arg(if quiet { "/VERYSILENT" } else { "/SILENT" })
        .args(["/SUPPRESSMSGBOXES", "/NORESTART", "/UPDATE"])
        .arg(match scope {
            Scope::User => "/CURRENTUSER",
            Scope::Machine => "/ALLUSERS",
        })
        .raw_arg(format!("/LOG=\"{}\"", log.display()));
    command
}

/// Keeps a console program from opening a window of its own.
pub(crate) fn hidden(command: &mut Command) -> &mut Command {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW)
}

/// Starts a program that carries on when this one is closed.
pub(crate) fn detach(command: &mut Command) -> Result<()> {
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

    // Leave any job we are in (a service's, a terminal's) so stopping us does not stop it. Not
    // every job allows that; then stay in it.
    let base = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    let result = match command
        .creation_flags(base | CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
    {
        Err(err) if err.raw_os_error() == Some(ERROR_ACCESS_DENIED.0 as i32) => {
            command.creation_flags(base).spawn()
        }
        other => other,
    };
    result
        .map(drop)
        .with_context(|| format!("starting {}", command.get_program().to_string_lossy()))
}

/// Runs a program as administrator, after a UAC prompt. Declining it just does nothing.
pub fn run_elevated(program: &Path, args: &str) {
    let (program, args) = (HSTRING::from(program.as_os_str()), HSTRING::from(args));
    // SAFETY: plain shell call with valid NUL-terminated strings.
    let _ = unsafe { ShellExecuteW(None, w!("runas"), &program, &args, None, SW_SHOWNORMAL) };
}

/// Updates a copy for everyone on behalf of a user: downloads as that user and starts the
/// installer, which asks for administrator rights. Returns the version, or `None` when there is
/// nothing newer.
pub fn install_for_everyone(
    channel: Channel,
    progress: impl FnMut(u64) -> bool,
) -> Result<Option<String>> {
    let Offered::Update(manifest) = download::check(VERSION, channel)? else {
        return Ok(None);
    };
    let staging = std::env::temp_dir().join("PeetConnect-updates");
    let package = download::download(&manifest, &staging, progress)?;
    let log = staging.join("install.log");
    detach(&mut installer(&package, Scope::Machine, false, &log))?;
    Ok(Some(manifest.version))
}
