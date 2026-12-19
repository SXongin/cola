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

/// How deep the plugin scan descends; a deeper tree is reported as unchecked
/// rather than silently treated as healthy.
const MAX_PLUGIN_DEPTH: usize = 8;

/// Dependency/vendor trees inside a plugin are not plugin roots and can be
/// arbitrarily deep; they never hold a plugin's own `.mcp.json`.
fn skipped_directory(name: &std::ffi::OsStr) -> bool {
    name == "node_modules" || name == ".git"
}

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
    let mut unusable = Vec::new();
    stale.extend(stale_from_config(&codex_home.join("config.toml"), &mut unusable));
    for file in plugin_mcp_files(&codex_home.join("plugins"), &mut unusable) {
        stale.extend(stale_from_plugin(&file, &mut unusable));
    }
    if stale.is_empty() && unusable.is_empty() {
        return Check::pass(
            "Codex MCP 路径",
            format!(
                "`{}` 与插件 `.mcp.json` 中引用的 MCP command 路径存在",
                codex_home.join("config.toml").display()
            ),
        );
    }
    let mut details = Vec::new();
    if !stale.is_empty() {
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
        details.push(format!("以下 MCP command 路径已失效：{listed}"));
    }
    if !unusable.is_empty() {
        details.push(format!("以下 MCP 配置无法读取或解析：{}", unusable.join("；")));
    }
    Check::warn("Codex MCP 路径", format!("{}。{REMEDY}", details.join("。")))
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

fn stale_from_config(path: &Path, unusable: &mut Vec<String>) -> Vec<StalePath> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            unusable.push(format!("`{}` 无法读取：{error}", path.display()));
            return Vec::new();
        }
    };
    let value = match toml::from_str::<toml::Value>(&raw) {
        Ok(value) => value,
        Err(error) => {
            unusable.push(format!("`{}` 无法解析：{error}", path.display()));
            return Vec::new();
        }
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

fn stale_from_plugin(path: &Path, unusable: &mut Vec<String>) -> Vec<StalePath> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) => {
            unusable.push(format!("`{}` 无法读取：{error}", path.display()));
            return Vec::new();
        }
    };
    let parsed = match serde_json::from_str::<Value>(&raw) {
        Ok(parsed) => parsed,
        Err(error) => {
            unusable.push(format!("`{}` 无法解析：{error}", path.display()));
            return Vec::new();
        }
    };
    if !parsed.is_object() {
        unusable.push(format!("`{}` 不是 JSON 对象", path.display()));
        return Vec::new();
    }
    let Some(servers) = parsed.get("mcpServers").and_then(Value::as_object) else {
        if parsed.get("mcpServers").is_some() {
            unusable.push(format!("`{}` 的 `mcpServers` 不是对象", path.display()));
        }
        return Vec::new();
    };
    let mut stale = Vec::new();
    for (name, server) in servers {
        let Some(object) = server.as_object() else {
            unusable.push(format!("`{}` 的 `mcpServers.{name}` 不是对象", path.display()));
            continue;
        };
        let Some(command) = object.get("command").and_then(Value::as_str) else {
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
/// Unreadable directories and a depth-cap stop are reported as unchecked, not
/// dropped silently.
fn plugin_mcp_files(root: &Path, unusable: &mut Vec<String>) -> Vec<PathBuf> {
    let mut found = Vec::new();
    walk(root, 0, &mut found, unusable, true);
    found.sort();
    found
}

fn walk(directory: &Path, depth: usize, found: &mut Vec<PathBuf>, unusable: &mut Vec<String>, is_root: bool) {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if is_root && error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            unusable.push(format!("`{}` 无法读取：{error}", directory.display()));
            return;
        }
    };
    let mut paths = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => paths.push(entry.path()),
            Err(error) => unusable.push(format!("`{}` 读取目录项失败：{error}", directory.display())),
        }
    }
    paths.sort();
    for path in paths {
        if path.is_dir() {
            if path.file_name().is_some_and(skipped_directory) {
                continue;
            }
            if depth >= MAX_PLUGIN_DEPTH {
                unusable.push(format!(
                    "`{}` 超过插件扫描深度上限 {MAX_PLUGIN_DEPTH}，无法确认其中的 `.mcp.json`",
                    path.display()
                ));
            } else {
                walk(&path, depth + 1, found, unusable, false);
            }
        } else if path.file_name().is_some_and(|name| name == ".mcp.json") {
            found.push(path);
        }
    }
}
