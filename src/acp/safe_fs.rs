//! Component-verified host filesystem operations (ticket #1592): a symlink
//! swap or a parent directory moved after resolution must fail closed instead
//! of letting the operation escape the Root Set.

use std::io::BufRead;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn unique_temp_name(kind: &str) -> String {
    format!(
        ".cola-acp-{kind}-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn parent_and_leaf(
    relative: &std::path::Path,
    path: &std::path::Path,
) -> Result<(std::path::PathBuf, std::ffi::OsString), String> {
    let Some(leaf) = relative.file_name().map(std::ffi::OsStr::to_os_string) else {
        return Err(format!("`{}` names a directory", path.display()));
    };
    let parent = relative
        .parent()
        .unwrap_or(std::path::Path::new(""))
        .to_path_buf();
    Ok((parent, leaf))
}

/// Read only the requested 1-based line range from a verified file handle.
/// Skipped lines are consumed without buffering, and once the requested range
/// is complete the rest of the file is never read or decoded.
fn read_line_range<R: BufRead>(
    reader: &mut R,
    line: Option<usize>,
    limit: Option<usize>,
) -> Result<String, String> {
    let start = line.unwrap_or(1).max(1) - 1;
    let end = limit.map(|limit| start.saturating_add(limit));
    if end == Some(start) {
        return Ok(String::new());
    }
    let mut index = 0usize;
    let mut collected: Vec<String> = Vec::new();
    let mut current: Option<Vec<u8>> = None;
    let mut saw_any = false;
    let mut ended_with_newline = false;
    loop {
        let consumed = {
            let buffer = reader.fill_buf().map_err(|error| format!("I/O error: {error}"))?;
            if buffer.is_empty() {
                break;
            }
            saw_any = true;
            let mut position = 0usize;
            while position < buffer.len() {
                let newline = buffer[position..].iter().position(|byte| *byte == b'\n');
                let segment_end = newline.map_or(buffer.len(), |offset| position + offset);
                let segment = &buffer[position..segment_end];
                let in_range = index >= start && end.is_none_or(|end| index < end);
                if !segment.is_empty() && in_range {
                    current.get_or_insert_with(Vec::new).extend_from_slice(segment);
                }
                match newline {
                    Some(offset) => {
                        if in_range {
                            let bytes = current.take().unwrap_or_default();
                            let text = String::from_utf8(bytes)
                                .map_err(|_| "file is not valid UTF-8".to_string())?;
                            collected.push(text);
                        }
                        ended_with_newline = true;
                        index += 1;
                        if let Some(end) = end
                            && index >= end
                        {
                            return Ok(collected.join("\n"));
                        }
                        position = position + offset + 1;
                    }
                    None => {
                        position = buffer.len();
                    }
                }
            }
            position
        };
        reader.consume(consumed);
    }
    if let Some(bytes) = current {
        if index >= start && end.is_none_or(|end| index < end) {
            let text = String::from_utf8(bytes).map_err(|_| "file is not valid UTF-8".to_string())?;
            collected.push(text);
        }
    } else if (ended_with_newline || !saw_any) && index >= start && end.is_none_or(|end| index < end) {
        collected.push(String::new());
    }
    Ok(collected.join("\n"))
}

#[cfg(target_os = "linux")]
mod platform {
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::path::{Component, Path, PathBuf};

    use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
    use std::os::unix::fs::MetadataExt;

    fn resolve_flags() -> ResolveFlags {
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS
    }

    pub(crate) struct VerifiedDir {
        dir: File,
    }

    impl VerifiedDir {
        pub(crate) fn open(anchor: &Path, path: &Path) -> Result<Self, String> {
            let root = open_anchor(anchor)?;
            let relative = relative_to_anchor(anchor, path)?;
            let dir = if relative.as_os_str().is_empty() {
                root
            } else {
                openat2(
                    &root,
                    &relative,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                    Mode::empty(),
                    resolve_flags(),
                )
                .map_err(|error| format!("could not open directory `{}`: {error}", path.display()))?
            };
            Ok(Self { dir: File::from(dir) })
        }

        pub(crate) fn configure_command(&self, command: &mut tokio::process::Command) -> Result<(), String> {
            pin_command_dir(self.dir.as_raw_fd(), command)
        }
    }

    pub(crate) fn read_file_verified(
        anchor: &Path,
        path: &Path,
        line: Option<usize>,
        limit: Option<usize>,
    ) -> Result<String, String> {
        let root = open_anchor(anchor)?;
        let relative = relative_to_anchor(anchor, path)?;
        if relative.as_os_str().is_empty() {
            return Err(format!("`{}` names the anchor directory", path.display()));
        }
        let fd = openat2(
            &root,
            &relative,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
            resolve_flags(),
        )
        .map_err(|error| format!("could not open `{}`: {error}", path.display()))?;
        let file = File::from(fd);
        let meta = file
            .metadata()
            .map_err(|error| format!("could not inspect `{}`: {error}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("`{}` is not a regular file", path.display()));
        }
        if meta.nlink() > 1 {
            return Err(format!(
                "`{}` has multiple hard links and cannot be confined to the root set",
                path.display()
            ));
        }
        super::verify_open_file(anchor, path, &file, false)?;
        let read_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let (content, file) = if line.is_none() && limit.is_none() {
            let mut content = String::new();
            let mut file = file;
            file.read_to_string(&mut content)
                .map_err(|error| format!("could not read `{}`: {error}", path.display()))?;
            (content, file)
        } else {
            let mut reader = std::io::BufReader::new(file);
            let content = super::read_line_range(&mut reader, line, limit)
                .map_err(|error| format!("could not read `{}`: {error}", path.display()))?;
            (content, reader.into_inner())
        };
        verify_opened_at_root(&root, &relative, &file, read_flags, path)?;
        Ok(content)
    }

    fn prepare_temp_file(
        root: &OwnedFd,
        parent_fd: &OwnedFd,
        parent_relative: &Path,
        existing_mode: Option<rustix::fs::Mode>,
        content: &str,
        path: &Path,
    ) -> Result<(File, String, OFlags), String> {
        let temp_name = super::unique_temp_name("write");
        let temp_fd = openat2(
            parent_fd,
            &temp_name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o644),
            ResolveFlags::empty(),
        )
        .map_err(|error| format!("could not create temp for `{}`: {error}", path.display()))?;
        let mut temp = File::from(temp_fd);
        if let Some(mode) = existing_mode
            && let Err(error) = rustix::fs::fchmod(&temp, mode)
        {
            let _ = rustix::fs::unlinkat(parent_fd, &temp_name, rustix::fs::AtFlags::empty());
            return Err(format!(
                "could not set permissions on `{}`: {error}",
                path.display()
            ));
        }
        if let Err(error) = temp.write_all(content.as_bytes()) {
            let _ = rustix::fs::unlinkat(parent_fd, &temp_name, rustix::fs::AtFlags::empty());
            return Err(format!("could not write `{}`: {error}", path.display()));
        }
        let temp_relative = if parent_relative.as_os_str().is_empty() {
            PathBuf::from(&temp_name)
        } else {
            parent_relative.join(&temp_name)
        };
        let read_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        if let Err(error) = verify_opened_at_root(root, &temp_relative, &temp, read_flags, path) {
            let _ = rustix::fs::unlinkat(parent_fd, &temp_name, rustix::fs::AtFlags::empty());
            return Err(error);
        }
        Ok((temp, temp_name, read_flags))
    }

    pub(crate) fn write_file_verified(anchor: &Path, path: &Path, content: &str) -> Result<(), String> {
        let root = open_anchor(anchor)?;
        let relative = relative_to_anchor(anchor, path)?;
        let (parent_relative, leaf) = super::parent_and_leaf(&relative, path)?;
        let parent_arg = if parent_relative.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent_relative.as_path()
        };
        let parent_fd = openat2(
            &root,
            parent_arg,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            resolve_flags(),
        )
        .map_err(|error| format!("could not open parent of `{}`: {error}", path.display()))?;
        let existing_mode = match rustix::fs::statat(&parent_fd, &leaf, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
        {
            Ok(stat) => {
                if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::RegularFile {
                    return Err(format!("`{}` is not a regular file", path.display()));
                }
                if stat.st_nlink > 1 {
                    return Err(format!(
                        "`{}` has multiple hard links and cannot be confined to the root set",
                        path.display()
                    ));
                }
                Some(rustix::fs::Mode::from_bits_truncate(stat.st_mode & 0o777))
            }
            Err(error) if error == rustix::io::Errno::NOENT => None,
            Err(error) => return Err(format!("could not inspect `{}`: {error}", path.display())),
        };
        let backup_name = existing_mode.map(|_| super::unique_temp_name("backup"));
        let (temp, temp_name, read_flags) =
            prepare_temp_file(&root, &parent_fd, &parent_relative, existing_mode, content, path)?;
        if let Some(backup) = &backup_name
            && let Err(error) = rustix::fs::linkat(
                &parent_fd,
                &leaf,
                &parent_fd,
                backup,
                rustix::fs::AtFlags::empty(),
            )
        {
            let _ = rustix::fs::unlinkat(&parent_fd, &temp_name, rustix::fs::AtFlags::empty());
            return Err(format!("could not back up `{}`: {error}", path.display()));
        }
        if let Err(error) = rustix::fs::renameat(&parent_fd, &temp_name, &parent_fd, &leaf) {
            let _ = rustix::fs::unlinkat(&parent_fd, &temp_name, rustix::fs::AtFlags::empty());
            if let Some(backup) = &backup_name {
                let _ = rustix::fs::unlinkat(&parent_fd, backup, rustix::fs::AtFlags::empty());
            }
            return Err(format!("could not replace `{}`: {error}", path.display()));
        }
        if let Err(error) = verify_opened_at_root(&root, &relative, &temp, read_flags, path) {
            let rollback = match &backup_name {
                Some(backup) => rustix::fs::renameat(&parent_fd, backup, &parent_fd, &leaf)
                    .map_err(|restore| format!("{error}; restoring `{}` failed: {restore}", path.display())),
                None => rustix::fs::unlinkat(&parent_fd, &leaf, rustix::fs::AtFlags::empty())
                    .map_err(|restore| format!("{error}; removing `{}` failed: {restore}", path.display())),
            };
            return Err(match rollback {
                Ok(()) => error,
                Err(error) => error,
            });
        }
        if let Some(backup) = &backup_name {
            let _ = rustix::fs::unlinkat(&parent_fd, backup, rustix::fs::AtFlags::empty());
        }
        Ok(())
    }

    fn verify_opened_at_root(
        root: &OwnedFd,
        relative: &Path,
        file: &File,
        flags: OFlags,
        path: &Path,
    ) -> Result<(), String> {
        let fd = openat2(root, relative, flags, Mode::empty(), resolve_flags())
            .map_err(|error| format!("`{}` is no longer inside the root set: {error}", path.display()))?;
        let reopened = File::from(fd);
        let opened = file
            .metadata()
            .map_err(|error| format!("could not inspect `{}`: {error}", path.display()))?;
        let current = reopened
            .metadata()
            .map_err(|error| format!("could not inspect `{}`: {error}", path.display()))?;
        if opened.dev() != current.dev() || opened.ino() != current.ino() {
            return Err(format!("`{}` changed after open", path.display()));
        }
        Ok(())
    }

    pub(crate) fn verify_open_file(
        anchor: &Path,
        path: &Path,
        file: &File,
        writable: bool,
    ) -> Result<(), String> {
        let root = open_anchor(anchor)?;
        let relative = relative_to_anchor(anchor, path)?;
        let flags = if writable {
            OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC
        } else {
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC
        };
        verify_opened_at_root(&root, &relative, file, flags, path)
    }

    fn open_anchor(anchor: &Path) -> Result<OwnedFd, String> {
        let root = rustix::fs::openat(
            CWD,
            "/",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| format!("could not open `/`: {error}"))?;
        if anchor == Path::new("/") {
            return Ok(root);
        }
        let relative = relative_to_anchor(Path::new("/"), anchor)?;
        if relative.as_os_str().is_empty() {
            return Ok(root);
        }
        openat2(
            &root,
            &relative,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            resolve_flags(),
        )
        .map_err(|error| format!("could not open anchor `{}`: {error}", anchor.display()))
    }

    fn pin_command_dir(fd: i32, command: &mut tokio::process::Command) -> Result<(), String> {
        let base = if Path::new("/proc/self/fd").is_dir() {
            "/proc/self/fd"
        } else if Path::new("/dev/fd").is_dir() {
            "/dev/fd"
        } else {
            return Err("no descriptor path is available to pin the terminal cwd".to_string());
        };
        // The child resolves the opened directory through its own fd, so
        // renaming or replacing the pathname after open cannot redirect it.
        command.current_dir(format!("{base}/{fd}"));
        Ok(())
    }

    fn relative_to_anchor(anchor: &Path, path: &Path) -> Result<PathBuf, String> {
        if !anchor.is_absolute() || !path.is_absolute() {
            return Err(format!(
                "`{}` and anchor `{}` must be absolute",
                path.display(),
                anchor.display()
            ));
        }
        let relative = path
            .strip_prefix(anchor)
            .map_err(|_| format!("`{}` is outside anchor `{}`", path.display(), anchor.display()))?;
        let mut out = PathBuf::new();
        for component in relative.components() {
            match component {
                Component::Normal(part) => out.push(part),
                Component::CurDir => {}
                _ => {
                    return Err(format!(
                        "`{}` cannot be resolved beneath `{}`",
                        path.display(),
                        anchor.display()
                    ));
                }
            }
        }
        Ok(out)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::path::{Component, Path, PathBuf};

    use rustix::fs::{CWD, Mode, OFlags};
    use std::os::unix::fs::MetadataExt;

    /// macOS rejects `O_NOFOLLOW` combined with `O_NOFOLLOW_ANY` with `EINVAL`;
    /// `O_NOFOLLOW_ANY` already rejects a symlink at the final component.
    const PATH_NOFOLLOW: OFlags = OFlags::NOFOLLOW_ANY;

    pub(crate) struct VerifiedDir {
        dir: File,
    }

    impl VerifiedDir {
        pub(crate) fn open(anchor: &Path, path: &Path) -> Result<Self, String> {
            let root = open_anchor(anchor)?;
            let relative = relative_to_anchor(anchor, path)?;
            let dir = if relative.as_os_str().is_empty() {
                root
            } else {
                rustix::fs::openat(
                    &root,
                    &relative,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | PATH_NOFOLLOW,
                    Mode::empty(),
                )
                .map_err(|error| format!("could not open directory `{}`: {error}", path.display()))?
            };
            Ok(Self { dir: File::from(dir) })
        }

        pub(crate) fn configure_command(&self, command: &mut tokio::process::Command) -> Result<(), String> {
            let fd = self.dir.as_raw_fd();
            if !Path::new("/dev/fd").is_dir() {
                return Err("no descriptor path is available to pin the terminal cwd".to_string());
            }
            command.current_dir(format!("/dev/fd/{fd}"));
            Ok(())
        }
    }

    pub(crate) fn read_file_verified(
        anchor: &Path,
        path: &Path,
        line: Option<usize>,
        limit: Option<usize>,
    ) -> Result<String, String> {
        let root = open_anchor(anchor)?;
        let relative = relative_to_anchor(anchor, path)?;
        if relative.as_os_str().is_empty() {
            return Err(format!("`{}` names the anchor directory", path.display()));
        }
        let fd = rustix::fs::openat(
            &root,
            &relative,
            OFlags::RDONLY | PATH_NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| format!("could not open `{}`: {error}", path.display()))?;
        let file = File::from(fd);
        let meta = file
            .metadata()
            .map_err(|error| format!("could not inspect `{}`: {error}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("`{}` is not a regular file", path.display()));
        }
        if meta.nlink() > 1 {
            return Err(format!(
                "`{}` has multiple hard links and cannot be confined to the root set",
                path.display()
            ));
        }
        super::verify_open_file(anchor, path, &file, false)?;
        let read_flags = OFlags::RDONLY | PATH_NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let (content, file) = if line.is_none() && limit.is_none() {
            let mut content = String::new();
            let mut file = file;
            file.read_to_string(&mut content)
                .map_err(|error| format!("could not read `{}`: {error}", path.display()))?;
            (content, file)
        } else {
            let mut reader = std::io::BufReader::new(file);
            let content = super::read_line_range(&mut reader, line, limit)
                .map_err(|error| format!("could not read `{}`: {error}", path.display()))?;
            (content, reader.into_inner())
        };
        verify_opened_at_root(&root, &relative, &file, read_flags, path)?;
        Ok(content)
    }

    fn prepare_temp_file(
        root: &OwnedFd,
        parent_fd: &OwnedFd,
        parent_relative: &Path,
        existing_mode: Option<rustix::fs::Mode>,
        content: &str,
        path: &Path,
    ) -> Result<(File, String, OFlags), String> {
        let temp_name = super::unique_temp_name("write");
        let temp_fd = rustix::fs::openat(
            parent_fd,
            &temp_name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o644),
        )
        .map_err(|error| format!("could not create temp for `{}`: {error}", path.display()))?;
        let mut temp = File::from(temp_fd);
        if let Some(mode) = existing_mode
            && let Err(error) = rustix::fs::fchmod(&temp, mode)
        {
            let _ = rustix::fs::unlinkat(parent_fd, &temp_name, rustix::fs::AtFlags::empty());
            return Err(format!(
                "could not set permissions on `{}`: {error}",
                path.display()
            ));
        }
        if let Err(error) = temp.write_all(content.as_bytes()) {
            let _ = rustix::fs::unlinkat(parent_fd, &temp_name, rustix::fs::AtFlags::empty());
            return Err(format!("could not write `{}`: {error}", path.display()));
        }
        let temp_relative = if parent_relative.as_os_str().is_empty() {
            PathBuf::from(&temp_name)
        } else {
            parent_relative.join(&temp_name)
        };
        let read_flags = OFlags::RDONLY | PATH_NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        if let Err(error) = verify_opened_at_root(root, &temp_relative, &temp, read_flags, path) {
            let _ = rustix::fs::unlinkat(parent_fd, &temp_name, rustix::fs::AtFlags::empty());
            return Err(error);
        }
        Ok((temp, temp_name, read_flags))
    }

    pub(crate) fn write_file_verified(anchor: &Path, path: &Path, content: &str) -> Result<(), String> {
        let root = open_anchor(anchor)?;
        let relative = relative_to_anchor(anchor, path)?;
        let (parent_relative, leaf) = super::parent_and_leaf(&relative, path)?;
        let parent_arg = if parent_relative.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent_relative.as_path()
        };
        let parent_fd = rustix::fs::openat(
            &root,
            parent_arg,
            OFlags::RDONLY | OFlags::DIRECTORY | PATH_NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| format!("could not open parent of `{}`: {error}", path.display()))?;
        let existing_mode = match rustix::fs::statat(&parent_fd, &leaf, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
        {
            Ok(stat) => {
                if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::RegularFile {
                    return Err(format!("`{}` is not a regular file", path.display()));
                }
                if stat.st_nlink > 1 {
                    return Err(format!(
                        "`{}` has multiple hard links and cannot be confined to the root set",
                        path.display()
                    ));
                }
                Some(rustix::fs::Mode::from_bits_truncate(stat.st_mode & 0o777))
            }
            Err(error) if error == rustix::io::Errno::NOENT => None,
            Err(error) => return Err(format!("could not inspect `{}`: {error}", path.display())),
        };
        let backup_name = existing_mode.map(|_| super::unique_temp_name("backup"));
        let (temp, temp_name, read_flags) =
            prepare_temp_file(&root, &parent_fd, &parent_relative, existing_mode, content, path)?;
        if let Some(backup) = &backup_name
            && let Err(error) = rustix::fs::linkat(
                &parent_fd,
                &leaf,
                &parent_fd,
                backup,
                rustix::fs::AtFlags::empty(),
            )
        {
            let _ = rustix::fs::unlinkat(&parent_fd, &temp_name, rustix::fs::AtFlags::empty());
            return Err(format!("could not back up `{}`: {error}", path.display()));
        }
        if let Err(error) = rustix::fs::renameat(&parent_fd, &temp_name, &parent_fd, &leaf) {
            let _ = rustix::fs::unlinkat(&parent_fd, &temp_name, rustix::fs::AtFlags::empty());
            if let Some(backup) = &backup_name {
                let _ = rustix::fs::unlinkat(&parent_fd, backup, rustix::fs::AtFlags::empty());
            }
            return Err(format!("could not replace `{}`: {error}", path.display()));
        }
        if let Err(error) = verify_opened_at_root(&root, &relative, &temp, read_flags, path) {
            let rollback = match &backup_name {
                Some(backup) => rustix::fs::renameat(&parent_fd, backup, &parent_fd, &leaf)
                    .map_err(|restore| format!("{error}; restoring `{}` failed: {restore}", path.display())),
                None => rustix::fs::unlinkat(&parent_fd, &leaf, rustix::fs::AtFlags::empty())
                    .map_err(|restore| format!("{error}; removing `{}` failed: {restore}", path.display())),
            };
            return Err(match rollback {
                Ok(()) => error,
                Err(error) => error,
            });
        }
        if let Some(backup) = &backup_name {
            let _ = rustix::fs::unlinkat(&parent_fd, backup, rustix::fs::AtFlags::empty());
        }
        Ok(())
    }

    fn verify_opened_at_root(
        root: &OwnedFd,
        relative: &Path,
        file: &File,
        flags: OFlags,
        path: &Path,
    ) -> Result<(), String> {
        let fd = rustix::fs::openat(root, relative, flags, Mode::empty())
            .map_err(|error| format!("`{}` is no longer inside the root set: {error}", path.display()))?;
        let reopened = File::from(fd);
        let opened = file
            .metadata()
            .map_err(|error| format!("could not inspect `{}`: {error}", path.display()))?;
        let current = reopened
            .metadata()
            .map_err(|error| format!("could not inspect `{}`: {error}", path.display()))?;
        if opened.dev() != current.dev() || opened.ino() != current.ino() {
            return Err(format!("`{}` changed after open", path.display()));
        }
        Ok(())
    }

    pub(crate) fn verify_open_file(
        anchor: &Path,
        path: &Path,
        file: &File,
        writable: bool,
    ) -> Result<(), String> {
        let root = open_anchor(anchor)?;
        let relative = relative_to_anchor(anchor, path)?;
        let flags = if writable {
            OFlags::WRONLY | PATH_NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC
        } else {
            OFlags::RDONLY | PATH_NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC
        };
        verify_opened_at_root(&root, &relative, file, flags, path)
    }

    fn open_anchor(anchor: &Path) -> Result<OwnedFd, String> {
        let root = rustix::fs::openat(
            CWD,
            "/",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| format!("could not open `/`: {error}"))?;
        if anchor == Path::new("/") {
            return Ok(root);
        }
        let relative = relative_to_anchor(Path::new("/"), anchor)?;
        if relative.as_os_str().is_empty() {
            return Ok(root);
        }
        rustix::fs::openat(
            &root,
            &relative,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | PATH_NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|error| format!("could not open anchor `{}`: {error}", anchor.display()))
    }

    fn relative_to_anchor(anchor: &Path, path: &Path) -> Result<PathBuf, String> {
        if !anchor.is_absolute() || !path.is_absolute() {
            return Err(format!(
                "`{}` and anchor `{}` must be absolute",
                path.display(),
                anchor.display()
            ));
        }
        let relative = path
            .strip_prefix(anchor)
            .map_err(|_| format!("`{}` is outside anchor `{}`", path.display(), anchor.display()))?;
        let mut out = PathBuf::new();
        for component in relative.components() {
            match component {
                Component::Normal(part) => out.push(part),
                Component::CurDir => {}
                _ => {
                    return Err(format!(
                        "`{}` cannot be resolved beneath `{}`",
                        path.display(),
                        anchor.display()
                    ));
                }
            }
        }
        Ok(out)
    }
}

/// Unsupported Unix targets fail closed rather than risking a path escape.
#[cfg(all(unix, not(target_os = "linux"), not(target_os = "macos")))]
mod platform {
    use std::path::Path;

    pub(crate) struct VerifiedDir;

    impl VerifiedDir {
        pub(crate) fn open(_anchor: &Path, path: &Path) -> Result<Self, String> {
            Err(format!(
                "verified host filesystem access is unsupported on this Unix target (`{}`)",
                path.display()
            ))
        }

        pub(crate) fn configure_command(&self, _command: &mut tokio::process::Command) -> Result<(), String> {
            Ok(())
        }
    }

    pub(crate) fn read_file_verified(
        _anchor: &Path,
        path: &Path,
        _line: Option<usize>,
        _limit: Option<usize>,
    ) -> Result<String, String> {
        Err(format!(
            "verified host filesystem access is unsupported on this Unix target (`{}`)",
            path.display()
        ))
    }

    pub(crate) fn write_file_verified(_anchor: &Path, path: &Path, _content: &str) -> Result<(), String> {
        Err(format!(
            "verified host filesystem access is unsupported on this Unix target (`{}`)",
            path.display()
        ))
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::OsString;
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Write};
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::path::{Component, Path, PathBuf};

    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

    pub(crate) struct VerifiedDir {
        path: PathBuf,
        // Held without FILE_SHARE_DELETE so no ancestor can be renamed or
        // replaced by a reparse point while the directory is pinned.
        handles: Vec<File>,
    }

    impl VerifiedDir {
        pub(crate) fn open(_anchor: &Path, path: &Path) -> Result<Self, String> {
            let canonical = std::fs::canonicalize(path)
                .map_err(|error| format!("could not resolve `{}`: {error}", path.display()))?;
            if canonical != path {
                return Err(format!(
                    "`{}` does not name the verified canonical path `{}`",
                    path.display(),
                    canonical.display()
                ));
            }
            let (root, names) = path_parts(&canonical)?;
            let (handles, _final_path) = walk_directories(&root, &names)?;
            Ok(Self {
                path: canonical,
                handles,
            })
        }

        pub(crate) fn configure_command(&self, command: &mut tokio::process::Command) -> Result<(), String> {
            for handle in &self.handles {
                verify_directory(handle, &self.path)?;
            }
            command.current_dir(&self.path);
            Ok(())
        }
    }

    pub(crate) fn read_file_verified(
        _anchor: &Path,
        path: &Path,
        line: Option<usize>,
        limit: Option<usize>,
    ) -> Result<String, String> {
        let (handles, parent_path, leaf) = open_parent_dirs(path)?;
        let full = parent_path.join(&leaf);
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&full)
            .map_err(|error| format!("could not open `{}`: {error}", full.display()))?;
        verify_regular(&file, &full)?;
        if line.is_none() && limit.is_none() {
            let mut content = String::new();
            let mut file = file;
            file.read_to_string(&mut content)
                .map_err(|error| format!("could not read `{}`: {error}", full.display()))?;
            drop(handles);
            return Ok(content);
        }
        let mut reader = std::io::BufReader::new(file);
        let content = super::read_line_range(&mut reader, line, limit)
            .map_err(|error| format!("could not read `{}`: {error}", full.display()))?;
        drop(handles);
        Ok(content)
    }

    pub(crate) fn write_file_verified(_anchor: &Path, path: &Path, content: &str) -> Result<(), String> {
        let (handles, parent_path, leaf) = open_parent_dirs(path)?;
        let full = parent_path.join(&leaf);
        match OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&full)
        {
            Ok(existing) => verify_regular(&existing, &full)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("could not open `{}`: {error}", full.display())),
        }
        let temp_name = super::unique_temp_name("write");
        let temp_path = parent_path.join(&temp_name);
        let mut temp = OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&temp_path)
            .map_err(|error| {
                format!(
                    "could not create a temporary file for `{}`: {error}",
                    full.display()
                )
            })?;
        if let Err(error) = temp.write_all(content.as_bytes()) {
            drop(temp);
            let _ = std::fs::remove_file(&temp_path);
            return Err(format!("could not write `{}`: {error}", full.display()));
        }
        drop(temp);
        if let Err(error) = std::fs::rename(&temp_path, &full) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(format!("could not replace `{}`: {error}", full.display()));
        }
        drop(handles);
        Ok(())
    }

    fn open_parent_dirs(path: &Path) -> Result<(Vec<File>, PathBuf, OsString), String> {
        let (root, names) = path_parts(path)?;
        let Some((leaf, parents)) = names.split_last() else {
            return Err("path names no file".to_string());
        };
        let (handles, parent_path) = walk_directories(&root, parents)?;
        Ok((handles, parent_path, leaf.clone()))
    }

    fn walk_directories(root: &Path, names: &[OsString]) -> Result<(Vec<File>, PathBuf), String> {
        let mut current = root.to_path_buf();
        let mut handles = Vec::new();
        let root_handle = open_directory_component(&current).map_err(|error| {
            format!(
                "cannot open root `{}` without following reparse points: {error}",
                current.display()
            )
        })?;
        handles.push(root_handle);
        for name in names {
            current.push(name);
            let handle = open_directory_component(&current).map_err(|error| {
                format!(
                    "cannot open directory `{}` without following reparse points: {error}",
                    current.display()
                )
            })?;
            handles.push(handle);
        }
        Ok((handles, current))
    }

    fn open_directory_component(path: &Path) -> std::io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        verify_directory(&file, path)
            .map_err(|detail| std::io::Error::new(std::io::ErrorKind::InvalidData, detail))?;
        Ok(file)
    }

    fn verify_directory(file: &File, path: &Path) -> Result<(), String> {
        let meta = file
            .metadata()
            .map_err(|error| format!("could not inspect `{}`: {error}", path.display()))?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(format!("`{}` is a reparse point", path.display()));
        }
        if !meta.is_dir() {
            return Err(format!("`{}` is not a directory", path.display()));
        }
        Ok(())
    }

    fn verify_regular(file: &File, path: &Path) -> Result<(), String> {
        let meta = file
            .metadata()
            .map_err(|error| format!("could not inspect `{}`: {error}", path.display()))?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(format!("`{}` is a reparse point", path.display()));
        }
        if !meta.is_file() {
            return Err(format!("`{}` is not a regular file", path.display()));
        }
        let info = winapi_util::file::information(file)
            .map_err(|error| format!("could not inspect `{}`: {error}", path.display()))?;
        if info.number_of_links() > 1 {
            return Err(format!(
                "`{}` has multiple hard links and cannot be confined to the root set",
                path.display()
            ));
        }
        Ok(())
    }

    fn path_parts(path: &Path) -> Result<(PathBuf, Vec<OsString>), String> {
        if !path.is_absolute() {
            return Err(format!("`{}` is not an absolute path", path.display()));
        }
        let mut root = PathBuf::new();
        let mut names = Vec::new();
        let mut in_root = false;
        for component in path.components() {
            match component {
                Component::Prefix(prefix) => {
                    if in_root {
                        return Err(format!("`{}` has an unexpected prefix", path.display()));
                    }
                    root.push(prefix.as_os_str());
                }
                Component::RootDir => {
                    if in_root {
                        return Err(format!("`{}` has a repeated root", path.display()));
                    }
                    root.push(component.as_os_str());
                    in_root = true;
                }
                Component::Normal(part) if in_root => names.push(part.to_os_string()),
                Component::CurDir if in_root => {}
                _ => {
                    return Err(format!(
                        "`{}` cannot be opened component-verified",
                        path.display()
                    ));
                }
            }
        }
        if !in_root {
            return Err(format!("`{}` has no root", path.display()));
        }
        Ok((root, names))
    }
}

#[cfg(all(not(unix), not(windows)))]
mod platform {
    use std::path::Path;

    pub(crate) struct VerifiedDir;

    impl VerifiedDir {
        pub(crate) fn open(_anchor: &Path, path: &Path) -> Result<Self, String> {
            Err(format!(
                "verified host filesystem access is unsupported on this platform (`{}`)",
                path.display()
            ))
        }

        pub(crate) fn configure_command(&self, _command: &mut tokio::process::Command) -> Result<(), String> {
            Ok(())
        }
    }

    pub(crate) fn read_file_verified(
        _anchor: &Path,
        path: &Path,
        _line: Option<usize>,
        _limit: Option<usize>,
    ) -> Result<String, String> {
        Err(format!(
            "verified host filesystem access is unsupported on this platform (`{}`)",
            path.display()
        ))
    }

    pub(crate) fn write_file_verified(_anchor: &Path, path: &Path, _content: &str) -> Result<(), String> {
        Err(format!(
            "verified host filesystem access is unsupported on this platform (`{}`)",
            path.display()
        ))
    }
}

pub(crate) use platform::{VerifiedDir, read_file_verified, write_file_verified};

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn verify_open_file(
    anchor: &std::path::Path,
    path: &std::path::Path,
    file: &std::fs::File,
    writable: bool,
) -> Result<(), String> {
    platform::verify_open_file(anchor, path, file, writable)
}
