#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]
#![cfg_attr(not(test), forbid(unsafe_code))]

//! Thin no-console launcher registered under Windows autostart. It re-execs
//! `cola companion run` detached and hidden, so login startup never opens a
//! console window (#1048/#1348).

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn main() {
    if let Err(error) = launch() {
        log_failure(&error.to_string());
    }
}

fn launch() -> std::io::Result<()> {
    let current = std::env::current_exe()?;
    let sibling = if cfg!(windows) { "cola.exe" } else { "cola" };
    let cola = current.with_file_name(sibling);
    let mut command = Command::new(&cola);
    command
        .args(["companion", "run"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(parent) = cola.parent() {
        command.current_dir(parent);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command.spawn().map(|_| ())
}

fn log_failure(message: &str) {
    let Some(home) = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
    else {
        return;
    };
    let dir = home.join(".cola");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let line = format!("companion launcher failed: {message}\n");
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("companion.log"))
    {
        let _ = file.write_all(line.as_bytes());
    }
}
