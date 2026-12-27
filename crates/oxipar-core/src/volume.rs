//! Discovery of the files that make up a PAR2 set on disk.

use std::path::{Path, PathBuf};

use crate::error::Error;

/// Splits a PAR2 file name into its base name and, for recovery volumes, the
/// first exponent.
///
/// - `name.par2` gives `("name", None)`.
/// - `name.vol05+10.par2` (par2cmdline style: first exponent + count) and
///   `name.vol05-14.par2` (spec style: exponent range) give `("name", Some(5))`.
///
/// The `.par2` extension and the `vol` marker are matched case-insensitively.
/// Returns `None` if the name does not end in `.par2`.
pub fn split_par2_name(file_name: &str) -> Option<(&str, Option<u64>)> {
    let stem = strip_suffix_ignore_case(file_name, ".par2")?;
    let volume = stem.rfind('.').and_then(|dot| {
        let (base, tail) = (&stem[..dot], &stem[dot + 1..]);
        let first = parse_vol_tag(tail)?;
        (!base.is_empty()).then_some((base, Some(first)))
    });
    Some(volume.unwrap_or((stem, None)))
}

/// Parses `volA+B` or `volA-B` and returns `A`.
fn parse_vol_tag(tag: &str) -> Option<u64> {
    let rest = strip_prefix_ignore_case(tag, "vol")?;
    let sep = rest.find(['+', '-'])?;
    let (a, b) = (&rest[..sep], &rest[sep + 1..]);
    let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    if !all_digits(a) || !all_digits(b) {
        return None;
    }
    a.parse().ok()
}

fn strip_suffix_ignore_case<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let split = s.len().checked_sub(suffix.len())?;
    let tail = s.get(split..)?;
    tail.eq_ignore_ascii_case(suffix).then_some(&s[..split])
}

fn strip_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then_some(&s[prefix.len()..])
}

/// Returns `path` with its file name spelled as in its directory.
///
/// macOS finds a file whether its accents are composed (`é`) or not (`e` and an accent),
/// and usually whatever the case, and Finder hands over names that are not composed.
/// Such a name opens the file but does not compare equal to the names next to it.
///
/// `path` is returned unchanged when its name is listed as it is, when the file does not
/// exist or its directory cannot be read, when several names could be meant (hard links),
/// and on systems other than Unix.
pub fn on_disk_path(path: &Path) -> PathBuf {
    #[cfg(unix)]
    if let Some(name) = listed_name(path) {
        return path.with_file_name(name);
    }
    path.to_path_buf()
}

/// The one name that the file of `path` has in its directory, if it is another.
#[cfg(unix)]
fn listed_name(path: &Path) -> Option<std::ffi::OsString> {
    use std::os::unix::fs::{DirEntryExt, MetadataExt};

    let name = path.file_name()?;
    let inode = std::fs::symlink_metadata(path).ok()?.ino();
    let mut found = None;
    for entry in std::fs::read_dir(directory_of(path)).ok()? {
        let entry = entry.ok()?;
        let listed = entry.file_name();
        if listed == name {
            return None;
        }
        if entry.ino() == inode && found.replace(listed).is_some() {
            return None;
        }
    }
    found
}

fn directory_of(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

/// Returns `path` followed by the other files of the same PAR2 set in its directory:
/// the index file `base.par2` and every `base.volXX+YY.par2` / `base.volXX-YY.par2`,
/// ordered by first exponent.
///
/// `path` itself is always first, even if its name does not follow the conventions.
pub fn discover_volumes(path: &Path) -> Result<Vec<PathBuf>, Error> {
    let mut out = vec![path.to_path_buf()];
    let listed = on_disk_path(path);
    let Some(file_name) = listed.file_name().and_then(|n| n.to_str()) else {
        return Ok(out);
    };
    let Some((base, _)) = split_par2_name(file_name) else {
        return Ok(out);
    };
    let dir = directory_of(path);
    let entries = std::fs::read_dir(dir).map_err(|e| Error::io(&dir.display().to_string(), e))?;

    let mut siblings: Vec<(Option<u64>, String, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| Error::io(&dir.display().to_string(), e))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name == file_name {
            continue;
        }
        match split_par2_name(name) {
            Some((other_base, first))
                if other_base == base && entry.file_type().is_ok_and(|t| !t.is_dir()) =>
            {
                siblings.push((first, name.to_owned(), entry.path()));
            }
            _ => {}
        }
    }
    // Index file first (None sorts before Some), then volumes by exponent.
    siblings.sort();
    out.extend(siblings.into_iter().map(|(_, _, p)| p));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn volumes_are_found_however_the_accents_are_written() {
        let dir = std::env::temp_dir().join(format!("oxipar-accents-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (composed, decomposed) = ("\u{e9}", "e\u{301}");
        for name in ["", ".vol0+1", ".vol1+2"] {
            std::fs::write(dir.join(format!("{composed}{name}.par2")), name).unwrap();
        }
        let index = dir.join(format!("{composed}.par2"));
        let asked = dir.join(format!("{decomposed}.par2"));
        let resolved = on_disk_path(&asked);
        let found = discover_volumes(&asked).unwrap();
        let missing = dir.join("missing.par2");
        let unchanged = on_disk_path(&missing);
        // Two names for one file: there is no way to tell which one is meant.
        std::fs::hard_link(&index, dir.join("other")).unwrap();
        let ambiguous = on_disk_path(&asked);
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(resolved, index);
        assert_eq!(found.len(), 3, "{found:?}");
        assert_eq!(found[0], asked);
        assert_eq!(unchanged, missing);
        assert_eq!(ambiguous, asked);
    }

    #[test]
    fn splits_names() {
        assert_eq!(split_par2_name("a.par2"), Some(("a", None)));
        assert_eq!(split_par2_name("a.PAR2"), Some(("a", None)));
        assert_eq!(split_par2_name("a.vol0+1.par2"), Some(("a", Some(0))));
        assert_eq!(split_par2_name("a.b.vol07-13.par2"), Some(("a.b", Some(7))));
        assert_eq!(split_par2_name("a.VOL10+05.Par2"), Some(("a", Some(10))));
        assert_eq!(split_par2_name("a.volume.par2"), Some(("a.volume", None)));
        assert_eq!(split_par2_name("a.vol1+.par2"), Some(("a.vol1+", None)));
        assert_eq!(split_par2_name(".vol1+1.par2"), Some((".vol1+1", None)));
        assert_eq!(split_par2_name("a.txt"), None);
        assert_eq!(split_par2_name("é.par2"), Some(("é", None)));
    }
}
