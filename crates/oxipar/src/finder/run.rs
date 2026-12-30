//! The work of one action, for the app that shows it.
//!
//! The job is a directory. `mode` and `items` say what to do. `progress` is kept up to
//! date, and `result` is written at the end: its kind, a heading, then the details.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use oxipar_core::on_disk_path;

use crate::actions::{Kind, check, create};
use crate::progress::Watcher;

pub fn run(job: &Path) -> io::Result<()> {
    let mode = fs::read_to_string(job.join("mode"))?;
    let items: Vec<PathBuf> = fs::read(job.join("items"))?
        .split(|b| *b == 0)
        .filter(|i| !i.is_empty())
        // Finder does not write accents as the disk does.
        .map(|i| on_disk_path(Path::new(OsStr::from_bytes(i))))
        .collect();
    let watcher = Watcher::to_file(job.join("progress"));
    let message = match mode.trim() {
        "create" => create(&items, &watcher),
        "check" => check(&items, |_| false, &watcher),
        "repair" => check(&items, |_| true, &watcher),
        _ => return Err(io::Error::other("unknown action")),
    }
    .unwrap_or_else(|problem| problem);
    let kind = match message.kind {
        Kind::Ok => "ok",
        Kind::Repairable => "repairable",
        Kind::Error => "error",
    };
    fs::write(
        job.join("result"),
        format!("{kind}\n{}\n{}\n", message.heading, message.details),
    )?;
    watcher.finish();
    Ok(())
}
