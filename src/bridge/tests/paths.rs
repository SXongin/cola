//! `paths` helpers: Windows verbatim-prefix stripping and plain
//! canonicalization.

use std::path::PathBuf;

use crate::paths::{canonical_or_plain, canonical_plain, plain_display, strip_windows_verbatim_prefix};

/// The Windows extended-length prefixes Rust's `canonicalize` adds become the
/// spelling a Windows user recognises.
#[test]
fn strips_windows_verbatim_prefix_from_drive_and_unc_paths() {
    assert_eq!(
        strip_windows_verbatim_prefix(PathBuf::from(r"\\?\C:\Users\SXong")).to_string_lossy(),
        r"C:\Users\SXong"
    );
    assert_eq!(
        strip_windows_verbatim_prefix(PathBuf::from(r"\\?\UNC\server\share\.codex")).to_string_lossy(),
        r"\\server\share\.codex"
    );
    assert_eq!(
        strip_windows_verbatim_prefix(PathBuf::from(r"\\?\c:\work")).to_string_lossy(),
        r"c:\work"
    );
}

/// Ordinary paths and verbatim forms whose tail is not a drive/UNC path pass
/// through unchanged.
#[test]
fn leaves_plain_and_volume_guid_paths_alone() {
    let plain = PathBuf::from(r"C:\Users\SXong");
    assert_eq!(strip_windows_verbatim_prefix(plain.clone()), plain);
    let volume = PathBuf::from(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\work");
    assert_eq!(strip_windows_verbatim_prefix(volume.clone()), volume);
}

/// Win32 trims trailing dots/spaces, interprets reserved device names, and
/// rejects characters like `?`; stripping those tails would change the target,
/// so the verbatim spelling must survive.
#[test]
fn keeps_verbatim_paths_that_normal_win32_syntax_would_reinterpret() {
    for unsafe_path in [
        r"\\?\C:\work\folder.",
        r"\\?\C:\work\folder ",
        r"\\?\C:\work\dir.\child",
        r"\\?\C:\work\CON",
        r"\\?\C:\work\nul.txt",
        r"\\?\C:\work\COM1",
        r"\\?\C:\work\COM¹",
        r"\\?\C:\work\COM²",
        r"\\?\C:\work\COM³",
        r"\\?\C:\work\LPT9.log",
        r"\\?\C:\work\LPT¹",
        r"\\?\C:\work\LPT²",
        r"\\?\C:\work\LPT³",
        r"\\?\C:\work\CONIN$",
        r"\\?\C:\work\bad?name",
        r"\\?\C:\work\stream:name",
        r"\\?\UNC\server\share\folder.",
    ] {
        let path = PathBuf::from(unsafe_path);
        assert_eq!(
            strip_windows_verbatim_prefix(path.clone()),
            path,
            "must stay verbatim: {unsafe_path}"
        );
    }
}

/// Safe Windows tails lose the verbatim prefix.
#[test]
fn strips_safe_windows_verbatim_paths() {
    for safe_path in [
        r"\\?\C:\work\CONsole",
        r"\\?\C:\work\COM10",
        r"\\?\C:\work\folder",
    ] {
        let path = PathBuf::from(safe_path);
        assert_ne!(
            strip_windows_verbatim_prefix(path.clone()),
            path,
            "safe tail should become plain: {safe_path}"
        );
    }
}

/// Existing paths canonicalize and return plain; missing ones fall back to
/// their original spelling.
#[test]
fn canonical_helpers_resolve_existing_and_keep_missing_paths() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("exists.txt");
    std::fs::write(&file, "hi").unwrap();
    let canonical = canonical_plain(&file).expect("existing file canonicalizes");
    assert_eq!(canonical_or_plain(&file), canonical);
    #[cfg(windows)]
    assert!(
        !canonical.to_string_lossy().starts_with(r"\\?\"),
        "a Windows canonical path is plain: {}",
        canonical.display()
    );
    let missing = dir.path().join("not-created");
    assert_eq!(canonical_plain(&missing), None);
    assert_eq!(canonical_or_plain(&missing), missing);
}

/// Plain strings stay unchanged, including the empty directory.
#[test]
fn plain_display_keeps_plain_strings() {
    assert_eq!(plain_display(""), "");
    assert_eq!(plain_display("/work/plain"), "/work/plain");
}
