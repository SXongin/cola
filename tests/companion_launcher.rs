//! Unit coverage for the hidden Windows companion launcher's pure command and
//! failure-log seams (the bin target is a thin re-exec shim).

#[allow(dead_code)]
#[path = "../src/bin/cola-companion.rs"]
mod launcher;

#[cfg(not(windows))]
use launcher::launch_command;
#[cfg(unix)]
use launcher::launch_from;
use launcher::{cola_sibling, log_failure_at};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::time::{Duration, Instant};

#[test]
fn targets_the_sibling_cola_binary() {
    let current = Path::new("/opt/cola/cola-companion");
    let expected = if cfg!(windows) {
        PathBuf::from("/opt/cola/cola.exe")
    } else {
        PathBuf::from("/opt/cola/cola")
    };
    assert_eq!(cola_sibling(current), expected);
}

#[cfg(not(windows))]
#[test]
fn launch_command_runs_companion_run_from_the_install_directory() {
    let cola = Path::new("/opt/cola/cola");
    let command = launch_command(cola);
    assert_eq!(command.get_program(), cola.as_os_str());
    assert_eq!(
        command.get_args().collect::<Vec<_>>(),
        vec![std::ffi::OsStr::new("companion"), std::ffi::OsStr::new("run")]
    );
    assert_eq!(command.get_current_dir(), cola.parent());
}

#[test]
fn failure_log_stays_separate_from_the_supervisor_log() {
    let home = tempfile::tempdir().unwrap();
    log_failure_at(home.path(), "no such binary").unwrap();
    log_failure_at(home.path(), "second failure").unwrap();
    let launcher_log = home.path().join(".cola").join("companion-launcher.log");
    let contents = std::fs::read_to_string(&launcher_log).unwrap();
    assert!(contents.contains("no such binary"), "{contents}");
    assert!(contents.contains("second failure"), "{contents}");
    assert!(
        !home.path().join(".cola").join("companion.log").exists(),
        "launcher failures must not append raw lines to the supervisor's rotating log"
    );
}

#[cfg(unix)]
#[test]
fn launch_from_spawns_cola_with_companion_run() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("args.txt");
    let cola = dir.path().join("cola");
    let script = format!("#!/bin/sh\nprintf '%s' \"$*\" > '{}'\n", marker.display());
    std::fs::write(&cola, script).unwrap();
    std::fs::set_permissions(&cola, std::fs::Permissions::from_mode(0o755)).unwrap();

    launch_from(&cola).expect("spawn fake cola");

    let deadline = Instant::now() + Duration::from_secs(5);
    while !marker.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "companion run");
}
