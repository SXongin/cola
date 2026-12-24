#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]
#![cfg_attr(not(test), forbid(unsafe_code))]

//! Thin no-console launcher registered under Windows autostart. It re-execs
//! `cola companion run` detached and hidden, so login startup never opens a
//! console window (#1048/#1348).

use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::process::Command;

#[cfg(any(windows, test))]
#[path = "../windows_process.rs"]
mod windows_process;

#[path = "../state_paths.rs"]
mod state_paths;

fn main() {
    if let Err(error) = launch() {
        log_failure(&error.to_string());
    }
}

fn launch() -> std::io::Result<()> {
    let current = std::env::current_exe()?;
    let cola = cola_sibling(&current);
    launch_from(&cola)
}

pub(crate) fn cola_sibling(current: &Path) -> PathBuf {
    current.with_file_name(if cfg!(windows) { "cola.exe" } else { "cola" })
}

pub(crate) fn launch_from(cola: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let args = vec!["companion".to_string(), "run".to_string()];
        windows_process::spawn_detached_hidden(cola, &args, cola.parent()).map(|_| ())
    }
    #[cfg(not(windows))]
    {
        launch_command(cola).spawn().map(|_| ())
    }
}

#[cfg(not(windows))]
pub(crate) fn launch_command(cola: &Path) -> Command {
    let mut command = Command::new(cola);
    command
        .args(["companion", "run"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some(parent) = cola.parent() {
        command.current_dir(parent);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
}

fn log_failure(message: &str) {
    let Some(home) = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
    else {
        return;
    };
    let _ = log_failure_at(&home, message);
}

pub(crate) fn log_failure_at(home: &Path, message: &str) -> std::io::Result<()> {
    let path = state_paths::home_state_dir(home).join("companion-launcher.log");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let line = format!("companion launcher failed: {message}\n");
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())
}
