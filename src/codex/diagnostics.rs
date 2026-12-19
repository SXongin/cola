//! Read-only Codex runtime-path diagnostics (issue #1440).
//!
//! Codex's global `config.toml` and installed plugin `.mcp.json` files name the
//! executables that back the shared capability servers (`node_repl`,
//! `cua_repl`, …). After a Codex/ChatGPT Desktop update those paths can go
//! stale: the daemon then fails to start a server with `os error 3` /
//! "No such file or directory", while a Desktop-created thread can still look
//! healthy because Desktop injects its own fresh per-thread config.
//!
//! `cola doctor` checks the paths on disk — a read-only filesystem check, never
//! a repair — and names every stale path with the actionable remedy: open and
//! restart ChatGPT Desktop once so it refreshes its runtime/config/plugins.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::status::Check;

/// The one remedy the check gives. Pinned here so the doctor row and its tests
/// cannot drift.
const REMEDY: &str =
    "请打开并重启一次 ChatGPT Desktop 以刷新 runtime/config/plugins，然后重新运行 `cola doctor`";

/// How deep and how many `.mcp.json` files the plugin scan visits, so a
/// pathological plugin tree cannot hold doctor.
const MAX_PLUGIN_DEPTH: usize = 8;
const MAX_PLUGIN_FILES: usize = 512;

struct StalePath {
    label: String,
    file: PathBuf,
    command: String,
}

/// Check `$CODEX_HOME/config.toml`'s `mcp_servers.node_repl.command` and every
/// plugin `.mcp.json` under `$CODEX_HOME/plugins` for a command path that no
/// longer exists. Missing path → `Warn` naming the path and the remedy;
/// otherwise `Pass`.
pub(crate) fn stale_mcp_path_check(codex_home: &Path) -> Check {
    let mut stale = Vec::new();
    stale.extend(stale_from_config(&codex_home.join("config.toml")));
    for file in plugin_mcp_files(&codex_home.join("plugins")) {
        stale.extend(stale_from_plugin(&file));
    }
    if stale.is_empty() {
        return Check::pass(
            "Codex MCP 路径",
            format!(
                "`{}` 与插件 `.mcp.json` 中引用的 MCP command 路径存在",
                codex_home.join("config.toml").display()
            ),
        );
    }
    let listed = stale
        .iter()
        .map(|stale| {
            format!(
                "`{}` → `{}`（{}）",
                stale.label,
                stale.command,
                stale.file.display()
            )
        })
        .collect::<Vec<_>>()
        .join("；");
    Check::warn(
        "Codex MCP 路径",
        format!("以下 MCP command 路径已失效：{listed}。{REMEDY}"),
    )
}

/// Whether a command is a filesystem path cola can check directly. A bare
/// `node`/`python` name resolves through PATH at spawn time and is not a stale
/// runtime path, even when this process's PATH differs from the daemon's.
fn checkable_path(command: &str) -> bool {
    let path = Path::new(command);
    path.is_absolute() || command.contains('/') || command.contains('\\')
}

fn missing_command(command: &str) -> bool {
    checkable_path(command) && !Path::new(command).exists()
}

fn stale_from_config(path: &Path) -> Vec<StalePath> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(value) = toml::from_str::<toml::Value>(&raw) else {
        return Vec::new();
    };
    let Some(command) = value
        .get("mcp_servers")
        .and_then(|servers| servers.get("node_repl"))
        .and_then(|server| server.get("command"))
        .and_then(toml::Value::as_str)
    else {
        return Vec::new();
    };
    if !missing_command(command) {
        return Vec::new();
    }
    vec![StalePath {
        label: "mcp_servers.node_repl.command".to_string(),
        file: path.to_path_buf(),
        command: command.to_string(),
    }]
}

fn stale_from_plugin(path: &Path) -> Vec<StalePath> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(servers) = parsed.get("mcpServers").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut stale = Vec::new();
    for (name, server) in servers {
        let Some(command) = server.get("command").and_then(Value::as_str) else {
            continue;
        };
        if !missing_command(command) {
            continue;
        }
        stale.push(StalePath {
            label: format!("mcpServers.{name}.command"),
            file: path.to_path_buf(),
            command: command.to_string(),
        });
    }
    stale
}

/// Every `.mcp.json` below `root`, sorted by path for a deterministic report.
fn plugin_mcp_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    walk(root, 0, &mut found);
    found.sort();
    found
}

fn walk(directory: &Path, depth: usize, found: &mut Vec<PathBuf>) {
    if depth > MAX_PLUGIN_DEPTH || found.len() >= MAX_PLUGIN_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    paths.sort();
    for path in paths {
        if found.len() >= MAX_PLUGIN_FILES {
            return;
        }
        if path.is_dir() {
            walk(&path, depth + 1, found);
        } else if path.file_name().is_some_and(|name| name == ".mcp.json") {
            found.push(path);
        }
    }
}
