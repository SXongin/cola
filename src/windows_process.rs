//! Windows detached-process helpers shared by the main binary and the hidden
//! companion launcher. Windows' default process creation inherits every
//! inheritable handle, so a PowerShell pipe/redirection handle would leak into
//! a detached child and keep the caller's pipeline open; `CreateProcess` here
//! passes `inherit_handles = false`.

#![cfg_attr(not(windows), allow(dead_code))]

/// Quote one Windows command-line argument using the `CommandLineToArgvW`
/// rules shared with Rust's own process launcher.
#[cfg(any(windows, test))]
pub(crate) fn command_line(program: &std::path::Path, args: &[String]) -> String {
    let mut line = String::new();
    let program = program.to_string_lossy();
    push_arg(&mut line, &program);
    for arg in args {
        line.push(' ');
        push_arg(&mut line, arg);
    }
    line
}

#[cfg(any(windows, test))]
fn push_arg(line: &mut String, arg: &str) {
    let needs_quotes = arg.is_empty() || arg.chars().any(|ch| matches!(ch, ' ' | '\t' | '"'));
    if !needs_quotes {
        line.push_str(arg);
        return;
    }
    line.push('"');
    let mut backslashes = 0;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    line.push('\\');
                }
                line.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    line.push('\\');
                }
                backslashes = 0;
                line.push(ch);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        line.push('\\');
    }
    line.push('"');
}

/// Spawn a detached hidden child with inherited parent environment and no
/// inherited handles. The child receives its companion marker through a
/// hidden command-line argument, so no custom environment block is needed.
#[cfg(windows)]
pub(crate) fn spawn_detached_hidden(
    program: &std::path::Path,
    args: &[String],
    cwd: Option<&std::path::Path>,
) -> std::io::Result<u32> {
    let command_line = command_line(program, args);
    let program = program.to_string_lossy();
    let cwd = cwd.map(|path| path.to_string_lossy().into_owned());
    let mut startup = winsafe::STARTUPINFO::default();
    let process = winsafe::CreateProcess(
        Some(&program),
        Some(&command_line),
        None,
        None,
        false,
        winsafe::co::CREATE::DETACHED_PROCESS | winsafe::co::CREATE::NEW_PROCESS_GROUP,
        &[],
        cwd.as_deref(),
        &mut startup,
    )
    .map_err(|error| std::io::Error::other(error.to_string()))?;
    Ok(process.dwProcessId)
}
