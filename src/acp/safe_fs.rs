//! Component-verified host filesystem operations (ticket #1592): a path swap
//! after resolution must fail closed instead of letting the operation escape
//! the Root Set through a symlinked parent.

use std::io::BufRead;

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

#[cfg(unix)]
mod platform {
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::path::{Component, Path};

    use rustix::fs::{CWD, Mode, OFlags};
    use rustix::io::Errno;

    pub(crate) struct VerifiedDir {
        dir: File,
    }

    impl VerifiedDir {
        pub(crate) fn open(path: &Path) -> Result<Self, String> {
            let dir = open_directory(path)?;
            Ok(Self { dir })
        }

        pub(crate) fn configure_command(&self, command: &mut tokio::process::Command) -> Result<(), String> {
            let fd = self.dir.as_raw_fd();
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
    }

    pub(crate) fn read_file_verified(
        path: &Path,
        line: Option<usize>,
        limit: Option<usize>,
    ) -> Result<String, String> {
        let components = absolute_components(path)?;
        let (parent, name) = open_parent(&components, false)?;
        let fd = rustix::fs::openat(
            &parent,
            &name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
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
        if line.is_none() && limit.is_none() {
            let mut content = String::new();
            let mut file = file;
            file.read_to_string(&mut content)
                .map_err(|error| format!("could not read `{}`: {error}", path.display()))?;
            return Ok(content);
        }
        let mut reader = std::io::BufReader::new(file);
        super::read_line_range(&mut reader, line, limit)
            .map_err(|error| format!("could not read `{}`: {error}", path.display()))
    }

    pub(crate) fn write_file_verified(path: &Path, content: &str) -> Result<(), String> {
        let components = absolute_components(path)?;
        let (parent, name) = open_parent(&components, true)?;
        let fd = rustix::fs::openat(
            &parent,
            &name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o644),
        )
        .map_err(|error| format!("could not open `{}`: {error}", path.display()))?;
        let mut file = File::from(fd);
        file.write_all(content.as_bytes())
            .map_err(|error| format!("could not write `{}`: {error}", path.display()))?;
        Ok(())
    }

    fn open_directory(path: &Path) -> Result<File, String> {
        let components = absolute_components(path)?;
        let mut dir = open_root()?;
        for component in components {
            dir = open_dir_component(&dir, &component, false)
                .map_err(|error| format!("could not open `{}`: {error}", path.display()))?;
        }
        Ok(File::from(dir))
    }

    fn open_parent(components: &[OsString], create: bool) -> Result<(OwnedFd, OsString), String> {
        let Some((name, parents)) = components.split_last() else {
            return Err("path names no file".to_string());
        };
        let mut dir = open_root()?;
        for component in parents {
            dir = open_dir_component(&dir, component, create)?;
        }
        Ok((dir, name.clone()))
    }

    fn open_dir_component(dir: &OwnedFd, name: &OsStr, create: bool) -> Result<OwnedFd, String> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        match rustix::fs::openat(dir, name, flags, Mode::empty()) {
            Ok(opened) => Ok(opened),
            Err(Errno::NOENT) if create => {
                match rustix::fs::mkdirat(dir, name, Mode::from_bits_truncate(0o755)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => {
                        return Err(format!(
                            "could not create directory `{}`: {error}",
                            name.to_string_lossy()
                        ));
                    }
                }
                rustix::fs::openat(dir, name, flags, Mode::empty()).map_err(|error| {
                    format!(
                        "cannot open directory `{}` after creating it: {error}",
                        name.to_string_lossy()
                    )
                })
            }
            Err(error) => Err(format!(
                "cannot open directory `{}` without following symlinks: {error}",
                name.to_string_lossy()
            )),
        }
    }

    fn open_root() -> Result<OwnedFd, String> {
        rustix::fs::openat(
            CWD,
            "/",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| format!("could not open `/`: {error}"))
    }

    fn absolute_components(path: &Path) -> Result<Vec<OsString>, String> {
        if !path.is_absolute() {
            return Err(format!("`{}` is not an absolute path", path.display()));
        }
        let mut out = Vec::new();
        for component in path.components() {
            match component {
                Component::RootDir | Component::CurDir => {}
                Component::Normal(part) => out.push(part.to_os_string()),
                _ => {
                    return Err(format!(
                        "`{}` cannot be opened component-verified",
                        path.display()
                    ));
                }
            }
        }
        if out.is_empty() {
            return Err("path names the filesystem root".to_string());
        }
        Ok(out)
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
        pub(crate) fn open(path: &Path) -> Result<Self, String> {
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
            let (handles, _final_path) = walk_directories(&root, &names, false)?;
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
        path: &Path,
        line: Option<usize>,
        limit: Option<usize>,
    ) -> Result<String, String> {
        let (handles, parent_path, leaf) = open_parent_dirs(path, false)?;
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

    pub(crate) fn write_file_verified(path: &Path, content: &str) -> Result<(), String> {
        let (handles, parent_path, leaf) = open_parent_dirs(path, true)?;
        let full = parent_path.join(&leaf);
        let mut file = match OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&full)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => OpenOptions::new()
                .write(true)
                .create_new(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&full)
                .map_err(|error| format!("could not create `{}`: {error}", full.display()))?,
            Err(error) => return Err(format!("could not open `{}`: {error}", full.display())),
        };
        verify_regular(&file, &full)?;
        file.set_len(0)
            .map_err(|error| format!("could not truncate `{}`: {error}", full.display()))?;
        file.write_all(content.as_bytes())
            .map_err(|error| format!("could not write `{}`: {error}", full.display()))?;
        drop(handles);
        Ok(())
    }

    fn open_parent_dirs(path: &Path, create_missing: bool) -> Result<(Vec<File>, PathBuf, OsString), String> {
        let (root, names) = path_parts(path)?;
        let Some((leaf, parents)) = names.split_last() else {
            return Err("path names no file".to_string());
        };
        let (handles, parent_path) = walk_directories(&root, parents, create_missing)?;
        Ok((handles, parent_path, leaf.clone()))
    }

    fn walk_directories(
        root: &Path,
        names: &[OsString],
        create_missing: bool,
    ) -> Result<(Vec<File>, PathBuf), String> {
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
            let handle = match open_directory_component(&current) {
                Ok(handle) => handle,
                Err(error) if create_missing && error.kind() == std::io::ErrorKind::NotFound => {
                    match std::fs::create_dir(&current) {
                        Ok(()) => {}
                        Err(create_error) if create_error.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(create_error) => {
                            return Err(format!(
                                "could not create directory `{}`: {create_error}",
                                current.display()
                            ));
                        }
                    }
                    open_directory_component(&current).map_err(|error| {
                        format!(
                            "cannot open directory `{}` after creating it: {error}",
                            current.display()
                        )
                    })?
                }
                Err(error) => {
                    return Err(format!(
                        "cannot open directory `{}` without following reparse points: {error}",
                        current.display()
                    ));
                }
            };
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
        pub(crate) fn open(path: &Path) -> Result<Self, String> {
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
        path: &Path,
        _line: Option<usize>,
        _limit: Option<usize>,
    ) -> Result<String, String> {
        Err(format!(
            "verified host filesystem access is unsupported on this platform (`{}`)",
            path.display()
        ))
    }

    pub(crate) fn write_file_verified(path: &Path, _content: &str) -> Result<(), String> {
        Err(format!(
            "verified host filesystem access is unsupported on this platform (`{}`)",
            path.display()
        ))
    }
}

pub(crate) use platform::{VerifiedDir, read_file_verified, write_file_verified};
