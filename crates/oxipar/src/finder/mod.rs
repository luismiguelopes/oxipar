//! `oxipar finder`: Quick Actions that create, verify and repair PAR2 sets from Finder.
//!
//! `install` generates everything on this Mac, for this user, so nothing is downloaded
//! and Gatekeeper has nothing to block:
//!
//! - two workflows in `~/Library/Services`, which hand the selection to the app;
//! - in `~/Library/Application Support/oxipar`, the app that shows the progress and the
//!   result (compiled by `osacompile`), the script it uses, and where oxipar is.
//!
//! The app runs `oxipar finder run JOB` (see [`run`]) and talks to it through files.

mod run;

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use clap::Subcommand;

use crate::exit;

/// The version of what the installed files expect from `finder run`. `helper.sh` checks it.
const PROTOCOL: u32 = 1;
/// Starts the bundle identifier of everything installed. Nothing else is ever replaced
/// or deleted.
const ID_PREFIX: &str = "io.github.luismiguelopes.oxipar";
const APP: &str = "PAR2.app";
const HELPER: &str = include_str!("helper.sh");

struct Action {
    name: &'static str,
    id: &'static str,
    mode: &'static str,
    /// The kind of item it is offered for. `.par2` files have no type of their own
    /// unless some app declares one, so the second action takes any file and says so
    /// when it is not a `.par2` file.
    file_type: &'static str,
}

const ACTIONS: [Action; 2] = [
    Action {
        name: "Create PAR2",
        id: "create",
        mode: "create",
        file_type: "public.item",
    },
    Action {
        name: "Verify or Repair PAR2",
        id: "check",
        mode: "check",
        file_type: "public.data",
    },
];

#[derive(Debug, Subcommand)]
pub enum FinderCommand {
    /// Add the actions to Finder, or update them.
    Install,
    /// Say whether the actions are installed.
    Status,
    /// Remove the actions, leaving nothing behind.
    Remove,
    /// Print the version of the interface used by the installed files.
    #[command(hide = true)]
    Protocol,
    /// Do the work of one action.
    #[command(hide = true)]
    Run { job: PathBuf },
}

pub fn main(command: FinderCommand) -> ExitCode {
    let result = match command {
        FinderCommand::Protocol => {
            println!("{PROTOCOL}");
            return ExitCode::SUCCESS;
        }
        FinderCommand::Run { job } => run::run(&job),
        FinderCommand::Install => Places::find().and_then(|p| install(&p)),
        FinderCommand::Status => Places::find().map(|p| status(&p)),
        FinderCommand::Remove => Places::find().and_then(|p| remove(&p)),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(exit::IO_ERROR)
        }
    }
}

struct Places {
    services: PathBuf,
    support: PathBuf,
}

impl Places {
    fn find() -> io::Result<Self> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|h| h.is_absolute())
            .ok_or_else(|| io::Error::other("HOME is not set"))?;
        Ok(Self {
            services: home.join("Library/Services"),
            support: home.join("Library/Application Support/oxipar"),
        })
    }

    fn workflow(&self, action: &Action) -> PathBuf {
        self.services.join(format!("{}.workflow", action.name))
    }
}

/// Whether `bundle` was installed by oxipar.
fn is_ours(bundle: &Path) -> bool {
    fs::read_to_string(bundle.join("Contents/Info.plist"))
        .is_ok_and(|plist| plist.contains(&format!("<string>{ID_PREFIX}.")))
}

fn install(places: &Places) -> io::Result<()> {
    for action in &ACTIONS {
        let path = places.workflow(action);
        if path.symlink_metadata().is_ok() && !is_ours(&path) {
            return Err(io::Error::other(format!(
                "{} exists and was not installed by oxipar; nothing was changed",
                path.display()
            )));
        }
    }
    let oxipar = std::env::current_exe()?;
    remove_installed(places)?;
    let installed = write_files(places, &oxipar);
    if installed.is_err() {
        // Leave nothing half installed.
        let _ = remove_installed(places);
    }
    installed?;
    println!("Installed in Finder: right-click a file or folder, then Quick Actions.");
    for action in &ACTIONS {
        println!("  {}", action.name);
    }
    println!("If they are not there, turn them on in System Settings, under Extensions, Finder.");
    println!("To remove them: oxipar finder remove");
    Ok(())
}

fn write_files(places: &Places, oxipar: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    fs::create_dir_all(&places.services)?;
    fs::create_dir_all(&places.support)?;
    fs::write(places.support.join("helper.sh"), HELPER)?;
    fs::write(
        places.support.join("oxipar-path"),
        oxipar.as_os_str().as_bytes(),
    )?;

    let app = places.support.join(APP);
    let source = places.support.join("app.applescript");
    fs::write(&source, include_str!("app.applescript"))?;
    let compiled = tool(
        "osacompile",
        [OsStr::new("-o"), app.as_ref(), source.as_ref()],
    );
    fs::remove_file(&source)?;
    compiled?;
    tool(
        "plutil",
        [
            OsStr::new("-replace"),
            "CFBundleIdentifier".as_ref(),
            "-string".as_ref(),
            format!("{ID_PREFIX}.app").as_ref(),
            app.join("Contents/Info.plist").as_ref(),
        ],
    )?;
    // The change above broke the signature made by osacompile. "-" signs without an
    // identity, as osacompile does.
    tool(
        "codesign",
        [
            OsStr::new("--force"),
            "--sign".as_ref(),
            "-".as_ref(),
            app.as_ref(),
        ],
    )?;

    for action in &ACTIONS {
        let contents = places.workflow(action).join("Contents");
        fs::create_dir_all(&contents)?;
        let info = include_str!("Info.plist")
            .replace("@ID@", &format!("{ID_PREFIX}.{}", action.id))
            .replace("@NAME@", action.name)
            .replace("@TYPE@", action.file_type);
        fs::write(contents.join("Info.plist"), info)?;
        let script = include_str!("service.sh").replace("@MODE@", action.mode);
        let document = include_str!("document.wflow").replace("@SCRIPT@", &escape_xml(&script));
        fs::write(contents.join("document.wflow"), document)?;
    }
    Ok(())
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Runs a tool that is part of macOS.
fn tool<'a>(name: &str, args: impl IntoIterator<Item = &'a OsStr>) -> io::Result<()> {
    let out = Command::new(format!("/usr/bin/{name}"))
        .args(args)
        .output()
        .map_err(|e| io::Error::other(format!("{name}: {e}")))?;
    if out.status.success() {
        return Ok(());
    }
    let message = String::from_utf8_lossy(&out.stderr);
    Err(io::Error::other(format!("{name}: {}", message.trim())))
}

fn status(places: &Places) {
    let count = ACTIONS
        .iter()
        .filter(|a| is_ours(&places.workflow(a)))
        .count();
    let app = places.support.join(APP).is_dir();
    if count == 0 && !app {
        println!("Not installed. To install: oxipar finder install");
        return;
    }
    if count < ACTIONS.len() || !app {
        println!("Partly installed. To repair: oxipar finder install");
    } else {
        println!("Installed.");
    }
    for action in &ACTIONS {
        println!("  {}", places.workflow(action).display());
    }
    println!("  {}", places.support.display());
}

/// The script removes everything, because it must also work once oxipar is gone.
fn remove_installed(places: &Places) -> io::Result<()> {
    let status = Command::new("/bin/sh")
        .args(["-c", HELPER, "helper.sh", "remove"])
        .status()?;
    let left = ACTIONS
        .iter()
        .map(|a| places.workflow(a))
        .filter(|p| is_ours(p))
        .chain(Some(places.support.join(APP)).filter(|p| p.exists()))
        .next();
    match left {
        Some(path) => Err(io::Error::other(format!(
            "{} could not be removed",
            path.display()
        ))),
        None if status.success() => Ok(()),
        None => Err(io::Error::other("the actions could not be removed")),
    }
}

fn remove(places: &Places) -> io::Result<()> {
    remove_installed(places)?;
    println!("The PAR2 actions are no longer in Finder.");
    Ok(())
}
