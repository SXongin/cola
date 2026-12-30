//! ACP launch-command resolution and Windows batch invocation.
//!
//! Kept beside the client so the command/path policy can be tested without
//! spawning an agent; the client re-exports these items at its old paths.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::config::AcpConfig;

/// Resolve a configured command the way a spawn will: a path is checked as-is,
/// a bare name is searched on the effective `PATH` (the configured `env`
/// override, else the ambient environment). Windows `PATHEXT` follows the same
/// effective-environment rule.
pub(crate) fn resolve_command(command: &str, env: &BTreeMap<String, String>) -> Option<PathBuf> {
    if command.trim().is_empty() {
        return None;
    }
    let candidate = Path::new(command);
    if candidate.is_absolute() || command.contains('/') || command.contains('\\') {
        return crate::update::is_executable_file(candidate).then(|| candidate.to_path_buf());
    }
    let path = effective_env(env, "PATH")?;
    let pathext = effective_env(env, "PATHEXT");
    for directory in std::env::split_paths(&path) {
        if let Some(found) = executable_in_dir(&directory, command, pathext.as_deref()) {
            return Some(found);
        }
    }
    None
}

fn effective_env(env: &BTreeMap<String, String>, key: &str) -> Option<OsString> {
    let configured = if cfg!(windows) {
        env.iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| OsString::from(value))
    } else {
        env.get(key).map(OsString::from)
    };
    configured.or_else(|| std::env::var_os(key))
}

fn executable_in_dir(directory: &Path, command: &str, pathext: Option<&OsStr>) -> Option<PathBuf> {
    let direct = directory.join(command);
    if crate::update::is_executable_file(&direct) {
        return Some(direct);
    }
    #[cfg(windows)]
    {
        let extensions = pathext
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_string());
        for extension in extensions.split(';') {
            let extension = extension.trim_start_matches('.').trim();
            if extension.is_empty() {
                continue;
            }
            let candidate = directory.join(format!("{command}.{extension}"));
            if crate::update::is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = pathext;
    None
}

/// One resolved launch invocation: a direct executable or a Windows batch
/// script wrapped through the command interpreter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProcessInvocation {
    Direct { program: PathBuf, args: Vec<String> },
    WindowsBatch(WindowsBatchInvocation),
}

/// The Windows `cmd.exe` invocation for one `.cmd`/`.bat` agent script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowsBatchInvocation {
    pub(crate) program: OsString,
    pub(crate) flags: Vec<&'static str>,
    pub(crate) command_line: String,
}

pub(crate) fn process_invocation(
    resolved: &Path,
    settings: &AcpConfig,
) -> std::result::Result<ProcessInvocation, String> {
    if cfg!(windows) && is_windows_batch_script(resolved) {
        return batch_invocation(resolved, &settings.args, &settings.env)
            .map(ProcessInvocation::WindowsBatch);
    }
    Ok(ProcessInvocation::Direct {
        program: resolved.to_path_buf(),
        args: settings.args.clone(),
    })
}

fn is_windows_batch_script(path: &Path) -> bool {
    path.extension().and_then(OsStr::to_str).is_some_and(|extension| {
        extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
    })
}

/// Build the `cmd.exe` invocation for a batch script. The command line mirrors
/// Rust std's batch-file escaping: an outer quote around the script plus each
/// argument, `%` neutralized with the `%cd:~,%` no-op, and embedded quotes
/// doubled behind their backslash run.
pub(crate) fn batch_invocation(
    script: &Path,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> std::result::Result<WindowsBatchInvocation, String> {
    let script = script.to_string_lossy();
    if script.contains('"') || script.ends_with('\\') {
        return Err("a Windows batch script path may not contain `\"` or end with `\\`".to_string());
    }
    let mut command_line = String::from("\"\"");
    command_line.push_str(&script);
    command_line.push('"');
    for arg in args {
        if arg.contains(['\r', '\n', '\0']) {
            return Err("a Windows batch argument may not contain CR, LF or NUL".to_string());
        }
        command_line.push(' ');
        append_bat_arg(&mut command_line, arg);
    }
    command_line.push('"');
    Ok(WindowsBatchInvocation {
        program: batch_interpreter(env),
        flags: vec!["/e:ON", "/v:OFF", "/d", "/c"],
        command_line,
    })
}

fn batch_interpreter(env: &BTreeMap<String, String>) -> OsString {
    let Some(raw) = effective_env(env, "COMSPEC") else {
        return OsString::from("cmd.exe");
    };
    let text = raw.to_string_lossy();
    let trimmed = text.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(trimmed);
    if unquoted.is_empty() {
        OsString::from("cmd.exe")
    } else {
        OsString::from(unquoted)
    }
}

fn append_bat_arg(out: &mut String, arg: &str) {
    let mut quote = arg.is_empty() || arg.ends_with('\\');
    const UNQUOTED: &str = r"#$*+-./:?@\_";
    for ch in arg.chars() {
        if (ch.is_ascii() && !(ch.is_ascii_alphanumeric() || UNQUOTED.contains(ch))) || ch.is_control() {
            quote = true;
        }
    }
    if quote {
        out.push('"');
    }
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else {
            if ch == '"' {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                out.push('"');
            } else if ch == '%' || ch == '\r' {
                out.push_str("%%cd:~,");
            }
            backslashes = 0;
        }
        out.push(ch);
    }
    if quote {
        for _ in 0..backslashes {
            out.push('\\');
        }
        out.push('"');
    }
}
