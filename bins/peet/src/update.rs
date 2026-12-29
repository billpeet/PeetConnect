//! `peet update`: look for a newer version and install it now, or change what gets installed.
//! `peet setup`: install the unpacked Linux download.

use std::path::PathBuf;

use anyhow::Result;
use clap::Args;

#[derive(Debug, Args)]
pub struct Update {
    /// Only report whether an update is available.
    #[arg(long)]
    check: bool,
    /// Which versions this computer gets from now on: stable (releases) or canary (every
    /// change, as soon as it is built).
    #[arg(long)]
    channel: Option<String>,
    /// Whether updates install by themselves once nothing is in use.
    #[arg(long, value_name = "on|off", value_parser = on_off)]
    automatic: Option<bool>,
    /// Internal: do the installation that this file describes.
    #[arg(long, hide = true, exclusive = true)]
    apply: Option<PathBuf>,
    /// Internal: this is already the second try, as administrator.
    #[arg(long, hide = true)]
    elevated: bool,
}

fn on_off(text: &str) -> Result<bool, String> {
    match text {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err("on or off".into()),
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug, Args)]
pub struct Setup {
    /// Remove PeetConnect. Settings and pairings stay.
    #[arg(long)]
    remove: bool,
    /// Internal: point links and menu entries at the version in use.
    #[arg(long, hide = true)]
    refresh: bool,
}

#[cfg(target_os = "linux")]
pub fn setup(args: &Setup) -> Result<()> {
    if args.refresh {
        return peet_update::integrate();
    }
    if args.remove {
        peet_update::remove()?;
        println!(
            "Removed PeetConnect. Settings and pairings stay in ~/.config/PeetConnect and \
             ~/.local/share/PeetConnect."
        );
        return Ok(());
    }
    let before = peet_update::set_up()?;
    if let Err(err) = peet_update::apply::restart_host() {
        eprintln!("{err:#}");
    }
    let version = peet_update::VERSION;
    match before {
        Some(before) if before != version => {
            println!("PeetConnect {version} takes the place of {before}.");
        }
        _ => println!("PeetConnect {version} is installed."),
    }
    println!(
        "It is in the application menu, and updates itself.\n\n\
         To share this computer:\n  \
         ~/.local/bin/peet-host --install --allow-user <your Tailscale login>\n\
         and start PeetConnect Tray from the menu."
    );
    let on_path = std::env::home_dir().is_some_and(|home| {
        std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|dir| dir == home.join(".local/bin"))
        })
    });
    if !on_path {
        println!("\nAdd ~/.local/bin to your PATH to run peet from a terminal.");
    }
    Ok(())
}

#[cfg(any(windows, target_os = "linux"))]
pub fn run(args: &Update, json: bool) -> Result<()> {
    use anyhow::Context as _;
    use peet_update::store::Store;
    #[cfg(windows)]
    use peet_update::Scope;
    use peet_update::{Channel, Offered, VERSION};

    if let Some(plan) = &args.apply {
        return peet_update::apply::run(plan);
    }
    let channel = args
        .channel
        .as_deref()
        .map(str::parse::<Channel>)
        .transpose()?;
    let installation = peet_update::installation();
    let store = installation.as_ref().map(Store::of);
    if channel.is_some() || args.automatic.is_some() {
        store
            .as_ref()
            .context("this copy does not update itself, so it has no update settings")?
            .change(|settings| {
                settings.channel = channel.or(settings.channel);
                settings.automatic = args.automatic.or(settings.automatic);
            })
            .context("changing the update settings (a copy for everyone needs an administrator)")?;
        if channel.is_none() && !args.check {
            return Ok(());
        }
    }
    #[cfg(windows)]
    if let (Some(installation), Some(store), false) = (&installation, &store, args.check) {
        if installation.scope == Scope::Machine && install_for_everyone(installation, store, args)?
        {
            return Ok(());
        }
    }
    let settings = store.as_ref().map(Store::settings).unwrap_or_default();
    let channel = settings.channel();
    let offered = peet_update::check(VERSION, channel)?;
    let manifest = match &offered {
        Offered::Update(manifest) => Some(manifest),
        _ => None,
    };
    if json {
        crate::print_json(&serde_json::json!({
            "current": VERSION,
            "channel": channel,
            "automatic": settings.automatic(),
            "available": manifest.map(|m| &m.version),
            "notes": manifest.map(|m| &m.notes),
            "installed": installation.as_ref().map(|i| i.scope),
        }))?;
    }
    let Some(manifest) = manifest else {
        if !json {
            if offered == Offered::WaitForStable {
                println!(
                    "PeetConnect {VERSION} is newer than the last stable release. It moves to \
                     the next one."
                );
            } else {
                println!(
                    "PeetConnect {VERSION} is up to date ({} channel).",
                    channel.name()
                );
            }
        }
        return Ok(());
    };
    if !json {
        println!(
            "PeetConnect {} is available (this is {VERSION}): {}",
            manifest.version, manifest.notes
        );
    }
    if args.check {
        return Ok(());
    }
    let (Some(installation), Some(store)) = (installation, store) else {
        anyhow::bail!(
            "this copy cannot update itself (it was built here, unpacked somewhere, or belongs \
             to a package manager). Get the new version from {}",
            manifest.notes
        );
    };

    eprintln!("Downloading PeetConnect {}...", manifest.version);
    peet_update::download(manifest, &store.staging(), |_| true)?;
    let id = peet_update::apply::start(
        &installation,
        &store,
        manifest,
        peet_update::apply::Options::default(),
    )?;
    eprintln!(
        "Installing PeetConnect {}. The host and tray start again by themselves.",
        manifest.version
    );
    // On Windows the installer closes this program too.
    if cfg!(windows) {
        eprintln!("Log: {}", store.staging().join("apply.log").display());
        return Ok(());
    }
    let outcome =
        peet_update::apply::wait(&store, &id, std::time::Duration::from_mins(5), |pause| {
            std::thread::sleep(pause);
            true
        })?
        .context("nobody waited")?;
    match outcome.error {
        None => {
            println!("PeetConnect {} is installed.", outcome.to);
            Ok(())
        }
        Some(error) => Err(anyhow::anyhow!(error)),
    }
}

/// A copy for everyone takes an administrator, and its service does the work if there is one.
/// Returns false when this program is to do it.
#[cfg(windows)]
fn install_for_everyone(
    installation: &peet_update::Installation,
    store: &peet_update::store::Store,
    args: &Update,
) -> Result<bool> {
    if !store.can_install() {
        anyhow::ensure!(!args.elevated, "this needs an administrator");
        peet_update::update_elevated(installation, "");
        eprintln!("Windows asks for an administrator, who can install the update.");
        return Ok(true);
    }
    if !peet_update::service_active() {
        return Ok(false);
    }
    store.request(peet_update::store::Request::Install { viewer: false })?;
    eprintln!(
        "The PeetConnect service looks for a new version now and installs it. PeetConnect \
         programs close and start again by themselves."
    );
    Ok(true)
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn run(_: &Update, _: bool) -> Result<()> {
    anyhow::bail!("PeetConnect does not update itself on this system")
}
