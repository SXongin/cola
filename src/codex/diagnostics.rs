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

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use semver::Version;
use serde_json::Value;

use crate::status::Check;

/// The one remedy the check gives. Pinned here so the doctor row and its tests
/// cannot drift.
const REMEDY: &str =
    "请打开并重启一次 ChatGPT Desktop 以刷新 runtime/config/plugins，然后重新运行 `cola doctor`";

/// Codex's default local plugin version directory; preferred over any semver
/// directory when both exist.
const DEFAULT_PLUGIN_VERSION: &str = "local";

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
    for file in active_plugin_mcp_files(&codex_home.join("plugins"), &mut unusable) {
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

/// Every active plugin's `.mcp.json`, sorted by path for a deterministic
/// report. Matches Codex's own active-version selection per marketplace/plugin:
/// `local` wins, otherwise the highest semver; inactive cached versions are not
/// loaded by Codex and must not produce false stale-path warnings.
fn active_plugin_mcp_files(plugins_root: &Path, unusable: &mut Vec<String>) -> Vec<PathBuf> {
    let cache = plugins_root.join("cache");
    match std::fs::read_dir(plugins_root) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            unusable.push(format!("`{}` 无法读取：{error}", plugins_root.display()));
            return Vec::new();
        }
    }
    if !cache.exists() {
        return Vec::new();
    }
    if !cache.is_dir() {
        unusable.push(format!("`{}` 不是目录", cache.display()));
        return Vec::new();
    }
    let mut found = Vec::new();
    let marketplaces = match std::fs::read_dir(&cache) {
        Ok(entries) => entries,
        Err(error) => {
            unusable.push(format!("`{}` 无法读取：{error}", cache.display()));
            return Vec::new();
        }
    };
    for marketplace in marketplaces {
        let marketplace = match marketplace {
            Ok(entry) => entry,
            Err(error) => {
                unusable.push(format!("`{}` 读取目录项失败：{error}", cache.display()));
                continue;
            }
        };
        if !marketplace.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let marketplace_path = marketplace.path();
        let plugins = match std::fs::read_dir(&marketplace_path) {
            Ok(entries) => entries,
            Err(error) => {
                unusable.push(format!("`{}` 无法读取：{error}", marketplace_path.display()));
                continue;
            }
        };
        for plugin in plugins {
            let plugin = match plugin {
                Ok(entry) => entry,
                Err(error) => {
                    unusable.push(format!(
                        "`{}` 读取目录项失败：{error}",
                        marketplace_path.display()
                    ));
                    continue;
                }
            };
            if !plugin.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let base = plugin.path();
            if let Some(version) = active_plugin_version(&base, unusable) {
                let file = base.join(version).join(".mcp.json");
                if file.is_file() {
                    found.push(file);
                }
            }
        }
    }
    found.sort();
    found
}

fn valid_plugin_version(version: &str) -> bool {
    !version.is_empty()
        && !matches!(version, "." | "..")
        && version
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '+'))
}

fn compare_plugin_versions(left: &str, right: &str) -> Ordering {
    match (Version::parse(left), Version::parse(right)) {
        (Ok(left), Ok(right)) => left.cmp(&right),
        _ => left.cmp(right),
    }
}

pub(crate) fn active_plugin_version(plugin_base: &Path, unusable: &mut Vec<String>) -> Option<String> {
    let entries = match std::fs::read_dir(plugin_base) {
        Ok(entries) => entries,
        Err(error) => {
            unusable.push(format!("`{}` 无法读取：{error}", plugin_base.display()));
            return None;
        }
    };
    let mut versions = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                unusable.push(format!("`{}` 读取目录项失败：{error}", plugin_base.display()));
                continue;
            }
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Some(name) = entry.file_name().into_string().ok() else {
            continue;
        };
        if valid_plugin_version(&name) {
            versions.push(name);
        }
    }
    if versions.is_empty() {
        return None;
    }
    if versions.iter().any(|version| version == DEFAULT_PLUGIN_VERSION) {
        return Some(DEFAULT_PLUGIN_VERSION.to_string());
    }
    versions.sort_by(|left, right| compare_plugin_versions(left, right));
    versions.pop()
}
