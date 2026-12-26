//! User-facing spellings for canonicalized paths: Windows' `\\?\` prefix stays
//! out of session state, cards, prompts, logs and `/status`.

use std::path::{Path, PathBuf};

use serde::Deserialize;

/// `std::fs::canonicalize`, normalized for display or persisted state.
pub(crate) fn canonical_plain(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok().map(plain_path)
}

/// [`canonical_plain`], falling back to the path as given.
pub(crate) fn canonical_or_plain(path: &Path) -> PathBuf {
    canonical_plain(path).unwrap_or_else(|| plain_path(path.to_path_buf()))
}

/// Strip Windows' verbatim prefix (`\\?\`, `\\?\UNC\`) from a canonicalized
/// path when its tail can be spelled in normal Win32 syntax; identity on other
/// platforms.
pub(crate) fn plain_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        strip_windows_verbatim_prefix(path)
    }
    #[cfg(not(windows))]
    {
        path
    }
}

/// Normalize a directory already carried as a string (state, wire, records).
pub(crate) fn plain_display(path: &str) -> String {
    #[cfg(any(windows, test))]
    {
        strip_windows_verbatim_prefix(PathBuf::from(path))
            .to_string_lossy()
            .into_owned()
    }
    #[cfg(not(any(windows, test)))]
    {
        path.to_string()
    }
}

/// Serde deserializer for directory strings; see [`plain_display`].
pub(crate) fn deserialize_plain_directory<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let directory = String::deserialize(deserializer)?;
    Ok(plain_display(&directory))
}

/// Only normal drive and UNC paths with Win32-representable components lose the
/// prefix; a `\\?\Volume{…}` path or a component with a trailing dot/space,
/// reserved device name, or character Win32 rejects keeps its verbatim spelling
/// so the filesystem target cannot change. Pure string work, tested everywhere.
#[cfg(any(windows, test))]
pub(crate) fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\")
        && plain_components_safe(rest)
    {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\")
        && let Some(tail) = drive_tail(rest)
        && plain_components_safe(tail)
    {
        return PathBuf::from(rest);
    }
    path
}

/// The tail after a `C:` drive prefix, when `rest` is an absolute drive path.
#[cfg(any(windows, test))]
fn drive_tail(rest: &str) -> Option<&str> {
    let bytes = rest.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        .then_some(&rest[2..])
}

/// Whether Win32's non-verbatim path parser leaves every component unchanged.
#[cfg(any(windows, test))]
fn plain_components_safe(path: &str) -> bool {
    path.split(['\\', '/']).all(|component| {
        component.is_empty()
            || (!component.ends_with(['.', ' '])
                && !component
                    .chars()
                    .any(|ch| matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\0'..='\u{1f}'))
                && !is_reserved_device_name(component))
    })
}

/// Win32 treats these stems as devices even with an extension (`NUL.txt`).
#[cfg(any(windows, test))]
fn is_reserved_device_name(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or(component);
    let upper = stem.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let Some(suffix) = upper.strip_prefix("COM").or_else(|| upper.strip_prefix("LPT")) else {
        return false;
    };
    matches!(
        suffix,
        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
    )
}
