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

/// Returns `path` followed by the other files of the same PAR2 set in its directory:
/// the index file `base.par2` and every `base.volXX+YY.par2` / `base.volXX-YY.par2`,
/// ordered by first exponent.
///
/// `path` itself is always first, even if its name does not follow the conventions.
pub fn discover_volumes(path: &Path) -> Result<Vec<PathBuf>, Error> {
    let mut out = vec![path.to_path_buf()];
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return Ok(out);
    };
    let Some((base, _)) = split_par2_name(file_name) else {
        return Ok(out);
    };
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let entries = std::fs::read_dir(&dir).map_err(|e| Error::io(&dir.display().to_string(), e))?;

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
