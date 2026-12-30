//! `oxipar explorer`: create, verify and repair PAR2 sets from Windows Explorer.
//!
//! `install` adds, for the current user and without administrator rights:
//!
//! - entries to the menu of files, folders and `.par2` files, in the registry. They are
//!   offered for one item only: Explorer would start oxipar once for each;
//! - a shortcut in the "Send to" menu, which hands over everything selected at once.
//!
//! Both start `oxipar explorer run`, in a console window of its own.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};

use clap::{Subcommand, ValueEnum};

use crate::actions::{Kind, Message, check, create};
use crate::exit;
use crate::progress::Watcher;

const CLASSES: &str = r"HKCU\Software\Classes";
const CREATE: &str = "Create PAR2";
const CHECK: &str = "Verify or Repair PAR2";
/// What the shortcut runs. It also tells our shortcut from any other.
const SHORTCUT_ARGUMENTS: &str = "explorer run create";

struct Entry {
    /// Under [`CLASSES`]. Only oxipar uses these names.
    key: &'static str,
    label: &'static str,
    mode: &'static str,
}

const ENTRIES: [Entry; 3] = [
    Entry {
        key: r"*\shell\oxipar.create",
        label: CREATE,
        mode: "create",
    },
    Entry {
        key: r"Directory\shell\oxipar.create",
        label: CREATE,
        mode: "create",
    },
    Entry {
        key: r"SystemFileAssociations\.par2\shell\oxipar.check",
        label: CHECK,
        mode: "check",
    },
];

#[derive(Debug, Subcommand)]
pub enum ExplorerCommand {
    /// Add the actions to Explorer, or update them.
    Install,
    /// Say whether the actions are installed.
    Status,
    /// Remove the actions, leaving nothing behind.
    Remove,
    /// Do the work of one action, then wait for Enter.
    #[command(hide = true)]
    Run { mode: Mode, items: Vec<PathBuf> },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Mode {
    Create,
    Check,
}

pub fn main(command: ExplorerCommand) -> ExitCode {
    let result = match command {
        ExplorerCommand::Run { mode, items } => return run(mode, &items),
        ExplorerCommand::Install => install(),
        ExplorerCommand::Status => status(),
        ExplorerCommand::Remove => remove(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(exit::IO_ERROR)
        }
    }
}

fn run(mode: Mode, items: &[PathBuf]) -> ExitCode {
    println!("Ctrl-C stops the work.\n");
    let watcher = Watcher::start(true);
    let result = match mode {
        Mode::Create => create(items, &watcher),
        Mode::Check => check(items, approve, &watcher),
    };
    let message = result.unwrap_or_else(|problem| problem);
    // Already shown, with the question.
    if message.kind != Kind::Repairable {
        show(&message);
        ask("\nPress Enter to close this window.");
    }
    watcher.finish();
    ExitCode::from(match message.kind {
        Kind::Ok => exit::SUCCESS,
        Kind::Repairable => exit::REPAIR_POSSIBLE,
        Kind::Error => exit::IO_ERROR,
    })
}

fn show(message: &Message) {
    println!("{}\n\n{}", message.heading, message.details);
}

fn approve(found: &Message) -> bool {
    show(found);
    let answer = ask("\nRepair now? Type y and Enter to repair, or only Enter to close: ");
    println!();
    matches!(answer.trim(), "y" | "Y" | "yes")
}

/// Shows `prompt` and reads one line: empty if there is nothing to read from.
fn ask(prompt: &str) -> String {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    let _ = io::stdin().read_line(&mut line);
    line
}

fn key(entry: &Entry) -> String {
    format!(r"{CLASSES}\{}", entry.key)
}

fn shortcut() -> io::Result<PathBuf> {
    let roaming = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| io::Error::other("APPDATA is not set"))?;
    Ok(roaming
        .join(r"Microsoft\Windows\SendTo")
        .join(format!("{CREATE}.lnk")))
}

/// Whether the shortcut at `path` was installed by oxipar.
fn is_ours(path: &Path) -> bool {
    let arguments: Vec<u8> = SHORTCUT_ARGUMENTS
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    fs::read(path).is_ok_and(|data| data.windows(arguments.len()).any(|w| w == arguments))
}

fn install() -> io::Result<()> {
    let shortcut = shortcut()?;
    if shortcut.symlink_metadata().is_ok() && !is_ours(&shortcut) {
        return Err(io::Error::other(format!(
            "{} exists and was not installed by oxipar; nothing was changed",
            shortcut.display()
        )));
    }
    let oxipar = std::env::current_exe()?;
    remove_installed(&shortcut)?;
    let installed = add_entries(&oxipar).and_then(|()| add_shortcut(&shortcut, &oxipar));
    if installed.is_err() {
        // Leave nothing half installed.
        let _ = remove_installed(&shortcut);
    }
    installed?;
    println!("Installed in Explorer. Right-click:");
    println!("  a file or folder, then {CREATE}");
    println!("  a .par2 file, then {CHECK}");
    println!("  several files or folders, then Send to, {CREATE}");
    println!("On Windows 11 they are under \"Show more options\" (Shift+F10).");
    println!("To remove them: oxipar explorer remove");
    Ok(())
}

fn add_entries(oxipar: &Path) -> io::Result<()> {
    let oxipar = oxipar
        .to_str()
        .ok_or_else(|| io::Error::other("the path of oxipar is not valid Unicode"))?;
    for entry in &ENTRIES {
        let key = key(entry);
        let command = format!("\"{oxipar}\" explorer run {} \"%1\"", entry.mode);
        reg_done(["add", &key, "/ve", "/d", entry.label, "/f"])?;
        reg_done(["add", &key, "/v", "MultiSelectModel", "/d", "Single", "/f"])?;
        let command_key = format!(r"{key}\command");
        reg_done(["add", &command_key, "/ve", "/d", &command, "/f"])?;
    }
    Ok(())
}

/// Shortcuts are made by the shell itself, through PowerShell. The paths go in the
/// environment, so that no character in them means anything to PowerShell.
fn add_shortcut(shortcut: &Path, oxipar: &Path) -> io::Result<()> {
    const SCRIPT: &str = "$ErrorActionPreference = 'Stop'
        $folder = (New-Object -ComObject Shell.Application).NameSpace($env:OXIPAR_FOLDER)
        $link = $folder.ParseName($env:OXIPAR_LINK).GetLink
        $link.Path = $env:OXIPAR_EXE
        $link.Arguments = $env:OXIPAR_ARGUMENTS
        $link.Save()";
    let folder = shortcut.parent().unwrap_or(shortcut);
    fs::create_dir_all(folder)?;
    // The shell fills in a file that exists: `WScript.Shell`, which would create it,
    // spoils names outside the ANSI code page.
    fs::write(shortcut, [])?;
    let out = Command::new(system(r"WindowsPowerShell\v1.0\powershell.exe")?)
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .env("OXIPAR_FOLDER", folder)
        .env("OXIPAR_LINK", shortcut.file_name().unwrap_or_default())
        .env("OXIPAR_EXE", oxipar)
        .env("OXIPAR_ARGUMENTS", SHORTCUT_ARGUMENTS)
        .output()?;
    if out.status.success() && is_ours(shortcut) {
        return Ok(());
    }
    // Empty or incomplete, and made above.
    let _ = fs::remove_file(shortcut);
    Err(failure("the Send to shortcut could not be created", &out))
}

/// A program that is part of Windows, by its full path.
fn system(program: &str) -> io::Result<PathBuf> {
    let root =
        std::env::var_os("SystemRoot").ok_or_else(|| io::Error::other("SystemRoot is not set"))?;
    Ok(Path::new(&root).join("System32").join(program))
}

fn reg<'a>(args: impl IntoIterator<Item = &'a str>) -> io::Result<Output> {
    Command::new(system("reg.exe")?)
        .args(args.into_iter().map(OsStr::new))
        .output()
}

fn reg_done<'a>(args: impl IntoIterator<Item = &'a str>) -> io::Result<()> {
    let out = reg(args)?;
    if out.status.success() {
        return Ok(());
    }
    Err(failure("the registry could not be changed", &out))
}

fn failure(what: &str, out: &Output) -> io::Error {
    let message = String::from_utf8_lossy(&out.stderr);
    io::Error::other(format!("{what}: {}", message.trim()))
}

fn is_installed(entry: &Entry) -> io::Result<bool> {
    Ok(reg(["query", &key(entry)])?.status.success())
}

fn status() -> io::Result<()> {
    let shortcut = shortcut()?;
    let mut parts = vec![(shortcut.display().to_string(), is_ours(&shortcut))];
    for entry in &ENTRIES {
        parts.push((key(entry), is_installed(entry)?));
    }
    if parts.iter().all(|(_, installed)| !installed) {
        println!("Not installed. To install: oxipar explorer install");
        return Ok(());
    }
    if parts.iter().all(|(_, installed)| *installed) {
        println!("Installed.");
    } else {
        println!("Partly installed. To repair: oxipar explorer install");
    }
    for (name, _) in parts.iter().filter(|(_, installed)| *installed) {
        println!("  {name}");
    }
    Ok(())
}

fn remove_installed(shortcut: &Path) -> io::Result<()> {
    for entry in &ENTRIES {
        if is_installed(entry)? {
            reg_done(["delete", &key(entry), "/f"])?;
        }
    }
    if is_ours(shortcut) {
        fs::remove_file(shortcut)?;
    }
    Ok(())
}

fn remove() -> io::Result<()> {
    remove_installed(&shortcut()?)?;
    println!("The PAR2 actions are no longer in Explorer.");
    Ok(())
}
