//! Component-verified host filesystem operations (ticket #1592): a path swap
//! after resolution must fail closed instead of letting the operation escape
//! the Root Set through a symlinked parent.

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

    pub(crate) fn read_file_verified(path: &Path) -> Result<String, String> {
        let components = absolute_components(path)?;
        let (parent, name) = open_parent(&components, false)?;
        let fd = rustix::fs::openat(
            &parent,
            &name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| format!("could not open `{}`: {error}", path.display()))?;
        let mut file = File::from(fd);
        let meta = file
            .metadata()
            .map_err(|error| format!("could not inspect `{}`: {error}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("`{}` is not a regular file", path.display()));
        }
        let mut content = String::new();
        file.read_to_string(&mut content)
            .map_err(|error| format!("could not read `{}`: {error}", path.display()))?;
        Ok(content)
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
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Write};
    use std::path::{Component, Path, PathBuf};

    pub(crate) struct VerifiedDir {
        path: PathBuf,
        handle: same_file::Handle,
    }

    impl VerifiedDir {
        pub(crate) fn open(path: &Path) -> Result<Self, String> {
            let canonical = std::fs::canonicalize(path)
                .map_err(|error| format!("could not resolve `{}`: {error}", path.display()))?;
            let handle = same_file::Handle::from_path(&canonical)
                .map_err(|error| format!("could not open `{}`: {error}", canonical.display()))?;
            let recheck = same_file::Handle::from_path(&canonical)
                .map_err(|error| format!("could not re-open `{}`: {error}", canonical.display()))?;
            if handle != recheck {
                return Err(format!("`{}` changed while opening", canonical.display()));
            }
            Ok(Self {
                path: canonical,
                handle,
            })
        }

        fn revalidate(&self) -> Result<(), String> {
            let current = same_file::Handle::from_path(&self.path)
                .map_err(|error| format!("could not re-open `{}`: {error}", self.path.display()))?;
            if current != self.handle {
                return Err(format!("`{}` changed", self.path.display()));
            }
            Ok(())
        }

        pub(crate) fn configure_command(&self, command: &mut tokio::process::Command) -> Result<(), String> {
            self.revalidate()?;
            command.current_dir(&self.path);
            Ok(())
        }
    }

    pub(crate) fn read_file_verified(path: &Path) -> Result<String, String> {
        verify_canonical(path)?;
        let file =
            File::open(path).map_err(|error| format!("could not open `{}`: {error}", path.display()))?;
        let opened = same_file::Handle::from_file(
            file.try_clone()
                .map_err(|error| format!("could not clone handle for `{}`: {error}", path.display()))?,
        )
        .map_err(|error| format!("could not identify `{}`: {error}", path.display()))?;
        let named = same_file::Handle::from_path(path)
            .map_err(|error| format!("could not identify `{}`: {error}", path.display()))?;
        if opened != named
            || std::fs::canonicalize(path)
                .map_err(|error| error.to_string())?
                .as_path()
                != path
        {
            return Err(format!("`{}` changed while opening", path.display()));
        }
        let meta = file
            .metadata()
            .map_err(|error| format!("could not inspect `{}`: {error}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("`{}` is not a regular file", path.display()));
        }
        let mut content = String::new();
        let mut file = file;
        file.read_to_string(&mut content)
            .map_err(|error| format!("could not read `{}`: {error}", path.display()))?;
        Ok(content)
    }

    pub(crate) fn write_file_verified(path: &Path, content: &str) -> Result<(), String> {
        verify_canonical(path)?;
        if let Some(parent) = path.parent()
            && !parent.exists()
        {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("could not create `{}`: {error}", parent.display()))?;
        }
        verify_canonical(path)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .map_err(|error| format!("could not open `{}`: {error}", path.display()))?;
        let opened = same_file::Handle::from_file(
            file.try_clone()
                .map_err(|error| format!("could not clone handle for `{}`: {error}", path.display()))?,
        )
        .map_err(|error| format!("could not identify `{}`: {error}", path.display()))?;
        let named = same_file::Handle::from_path(path)
            .map_err(|error| format!("could not identify `{}`: {error}", path.display()))?;
        if opened != named
            || std::fs::canonicalize(path)
                .map_err(|error| error.to_string())?
                .as_path()
                != path
        {
            return Err(format!("`{}` changed while opening", path.display()));
        }
        file.write_all(content.as_bytes())
            .map_err(|error| format!("could not write `{}`: {error}", path.display()))?;
        Ok(())
    }

    fn verify_canonical(path: &Path) -> Result<(), String> {
        let mut existing = path;
        loop {
            if std::fs::symlink_metadata(existing).is_ok() {
                break;
            }
            let Some(parent) = existing.parent() else {
                return Err(format!("could not resolve `{}`", path.display()));
            };
            if parent == existing {
                return Err(format!("could not resolve `{}`", path.display()));
            }
            existing = parent;
        }
        let canonical = std::fs::canonicalize(existing)
            .map_err(|error| format!("could not resolve `{}`: {error}", path.display()))?;
        let tail = path
            .strip_prefix(existing)
            .map_err(|_| format!("could not resolve `{}`", path.display()))?;
        let mut expected = canonical;
        for component in tail.components() {
            match component {
                Component::Normal(part) => expected.push(part),
                _ => return Err(format!("`{}` cannot be verified", path.display())),
            }
        }
        if expected.as_path() != path {
            return Err(format!("`{}` changed after resolution", path.display()));
        }
        Ok(())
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

    pub(crate) fn read_file_verified(path: &Path) -> Result<String, String> {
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
