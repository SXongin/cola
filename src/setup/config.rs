//! Reading and writing the user's `cola.toml` for `cola setup`.
//!
//! The write is deliberately textual so the rest of the user's hand-maintained
//! file — tables, comments and formatting — survives unchanged; only the two
//! `[feishu]` credential keys are replaced or inserted.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use crate::config::{Config, FeishuConfig};

/// What `cola setup` found at the config path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConfigState {
    Missing,
    /// A syntactically valid file whose `[feishu]` credentials are absent or
    /// incomplete — app creation still applies, and the merge adds the keys.
    NoCredentials,
    Existing(FeishuConfig),
    Malformed(String),
}

/// The path setup should write when no existing config resolved:
/// `--config` verbatim, else an existing `./cola.toml`, else
/// `~/.cola/cola.toml`.
pub(crate) fn resolve_write_path(explicit: Option<&str>, cwd: &Path, home: &Path) -> PathBuf {
    if let Some(path) = explicit {
        return PathBuf::from(path);
    }
    let cwd_config = cwd.join("cola.toml");
    if cwd_config.exists() {
        return cwd_config;
    }
    crate::state::StateLayout::for_home(home).config_file()
}

pub(crate) fn inspect(path: &Path) -> ConfigState {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == ErrorKind::NotFound => return ConfigState::Missing,
        Err(error) => return ConfigState::Malformed(format!("读取失败：{error}")),
    };
    match inspect_content(&content) {
        Ok(state) => state,
        Err(detail) => ConfigState::Malformed(detail),
    }
}

fn inspect_content(content: &str) -> Result<ConfigState, String> {
    let mut table: toml::Table = content
        .parse()
        .map_err(|error: toml::de::Error| format!("TOML 解析失败：{}", error.message()))?;
    let feishu = table.remove("feishu");
    let (state, probe_feishu) = match feishu {
        None => (ConfigState::NoCredentials, placeholder_feishu()),
        Some(toml::Value::Table(feishu)) => inspect_feishu_table(feishu)?,
        Some(_) => return Err("`feishu` 必须是表".to_string()),
    };
    table.insert("feishu".to_string(), toml::Value::Table(probe_feishu));
    table
        .try_into::<Config>()
        .map_err(|error| format!("配置结构无效：{}", error.message()))?;
    Ok(state)
}

fn inspect_feishu_table(feishu: toml::Table) -> Result<(ConfigState, toml::Table), String> {
    let check_string = |key: &str| -> Result<Option<String>, String> {
        match feishu.get(key) {
            None => Ok(None),
            Some(value) => value
                .as_str()
                .map(|text| Some(text.to_string()))
                .ok_or_else(|| format!("`feishu.{key}` 必须是字符串")),
        }
    };
    let app_id = check_string("app_id")?;
    let app_secret = check_string("app_secret")?;
    match (app_id, app_secret) {
        (Some(app_id), Some(app_secret)) if !app_id.trim().is_empty() && !app_secret.trim().is_empty() => {
            let creds = FeishuConfig { app_id, app_secret };
            let mut probe = feishu;
            probe.insert("app_id".to_string(), toml::Value::String(String::new()));
            probe.insert("app_secret".to_string(), toml::Value::String(String::new()));
            Ok((ConfigState::Existing(creds), probe))
        }
        _ => Ok((ConfigState::NoCredentials, placeholder_feishu())),
    }
}

fn placeholder_feishu() -> toml::Table {
    let mut table = toml::Table::new();
    table.insert("app_id".to_string(), toml::Value::String(String::new()));
    table.insert("app_secret".to_string(), toml::Value::String(String::new()));
    table
}

pub(crate) fn malformed_message(path: &Path, detail: &str) -> String {
    format!(
        "配置文件 {} 无法解析：{detail}\n未改写该文件；请运行 `cola config validate` 检查并修复。",
        path.display()
    )
}

/// Write `app_id` / `app_secret` into `path`, preserving everything else.
/// An existing malformed config is refused before any write.
pub(crate) fn write_credentials(path: &Path, app_id: &str, app_secret: &str) -> anyhow::Result<()> {
    if let ConfigState::Malformed(detail) = inspect(path) {
        anyhow::bail!("{}", malformed_message(path, &detail));
    }
    let content = match std::fs::read_to_string(path) {
        Ok(content) => Some(content),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => anyhow::bail!("读取配置 {} 失败：{error}", path.display()),
    };
    let merged = merge_credentials(content.as_deref(), app_id, app_secret);
    write_0600_atomic(path, merged.as_bytes())
        .map_err(|error| anyhow::anyhow!("写入配置 {} 失败：{error}", path.display()))
}

/// Merge the two credential keys into existing TOML text without rewriting
/// unrelated tables, comments or formatting.
pub(crate) fn merge_credentials(content: Option<&str>, app_id: &str, app_secret: &str) -> String {
    let newline = if content.is_some_and(|text| text.contains("\r\n")) {
        "\r\n"
    } else {
        "\n"
    };
    let existing = content.unwrap_or("");
    if existing.trim().is_empty() {
        return format!(
            "[feishu]{newline}app_id = {}{newline}app_secret = {}{newline}",
            toml_string(app_id),
            toml_string(app_secret)
        );
    }

    let lines: Vec<String> = existing.split_inclusive('\n').map(str::to_string).collect();
    let Some((header_idx, section_end)) = find_feishu_section(&lines) else {
        let mut out = existing.to_string();
        if !existing.ends_with('\n') {
            out.push_str(newline);
        }
        out.push_str(&format!(
            "[feishu]{newline}app_id = {}{newline}app_secret = {}{newline}",
            toml_string(app_id),
            toml_string(app_secret)
        ));
        return out;
    };

    let mut app_id_idx = None;
    let mut app_secret_idx = None;
    for (idx, line) in lines.iter().enumerate().take(section_end).skip(header_idx + 1) {
        let (body, _) = split_eol(line);
        match assignment_key(body) {
            Some("app_id") => app_id_idx = Some(idx),
            Some("app_secret") => app_secret_idx = Some(idx),
            _ => {}
        }
    }
    let replacements = [
        (app_id_idx, "app_id", app_id),
        (app_secret_idx, "app_secret", app_secret),
    ];
    let missing: Vec<(&str, &str)> = replacements
        .iter()
        .filter(|(slot, _, _)| slot.is_none())
        .map(|(_, key, value)| (*key, *value))
        .collect();
    let insert_at = if missing.is_empty() {
        None
    } else {
        Some(
            [app_id_idx, app_secret_idx]
                .into_iter()
                .flatten()
                .max()
                .map(|idx| idx + 1)
                .unwrap_or(header_idx + 1),
        )
    };

    let mut out = String::with_capacity(existing.len() + 64);
    for (idx, line) in lines.iter().enumerate() {
        if insert_at == Some(idx) {
            push_missing(&mut out, &missing, newline);
        }
        if let Some((_, key, value)) = replacements.iter().find(|(slot, _, _)| *slot == Some(idx)) {
            let (body, eol) = split_eol(line);
            out.push_str(&replace_assignment(body, key, value));
            out.push_str(eol);
        } else {
            out.push_str(line);
        }
    }
    if insert_at == Some(lines.len()) {
        push_missing(&mut out, &missing, newline);
    }
    out
}

fn push_missing(out: &mut String, missing: &[(&str, &str)], newline: &str) {
    if missing.is_empty() {
        return;
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push_str(newline);
    }
    for (key, value) in missing {
        out.push_str(&format!("{key} = {}{newline}", toml_string(value)));
    }
}

fn find_feishu_section(lines: &[String]) -> Option<(usize, usize)> {
    let header_idx = lines.iter().position(|line| {
        let (body, _) = split_eol(line);
        header_name(body).as_deref() == Some("feishu")
    })?;
    let section_end = lines
        .iter()
        .enumerate()
        .skip(header_idx + 1)
        .find(|(_, line)| {
            let (body, _) = split_eol(line);
            header_name(body).is_some()
        })
        .map(|(idx, _)| idx)
        .unwrap_or(lines.len());
    Some((header_idx, section_end))
}

fn split_eol(line: &str) -> (&str, &str) {
    if let Some(stripped) = line.strip_suffix("\r\n") {
        (stripped, "\r\n")
    } else if let Some(stripped) = line.strip_suffix('\n') {
        (stripped, "\n")
    } else {
        (line, "")
    }
}

fn header_name(text: &str) -> Option<String> {
    let trimmed = text.trim_start();
    if !trimmed.starts_with('[') || trimmed.starts_with("[[") {
        return None;
    }
    let end = trimmed.find(']')?;
    let name = trimmed[1..end].trim();
    let rest = trimmed[end + 1..].trim_start();
    if !name.is_empty() && (rest.is_empty() || rest.starts_with('#')) {
        Some(name.to_string())
    } else {
        None
    }
}

fn assignment_key(text: &str) -> Option<&str> {
    let trimmed = text.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('[') {
        return None;
    }
    let (key, _) = trimmed.split_once('=')?;
    let key = key.trim();
    match key {
        "app_id" | "\"app_id\"" | "'app_id'" => Some("app_id"),
        "app_secret" | "\"app_secret\"" | "'app_secret'" => Some("app_secret"),
        _ => None,
    }
}

fn replace_assignment(body: &str, key: &str, value: &str) -> String {
    let indent_len = body.len() - body.trim_start().len();
    let indent = &body[..indent_len];
    let comment = trailing_comment(body);
    let mut line = format!("{indent}{key} = {}", toml_string(value));
    if let Some(comment) = comment {
        line.push(' ');
        line.push_str(comment);
    }
    line
}

/// The inline `# ...` comment after the value, when one exists outside a
/// string literal.
fn trailing_comment(body: &str) -> Option<&str> {
    let bytes = body.as_bytes();
    let mut in_basic = false;
    let mut in_literal = false;
    let mut escaped = false;
    for (idx, byte) in bytes.iter().enumerate() {
        if in_basic {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' {
                escaped = true;
            } else if *byte == b'"' {
                in_basic = false;
            }
        } else if in_literal {
            if *byte == b'\'' {
                in_literal = false;
            }
        } else {
            match byte {
                b'"' => in_basic = true,
                b'\'' => in_literal = true,
                b'#' => return Some(body[idx..].trim()),
                _ => {}
            }
        }
    }
    None
}

fn toml_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch.is_control() => out.push_str(&format!("\\u{:04X}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn write_0600_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let target = replace_target(path);
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".cola.toml.")
        .tempfile_in(parent)?;
    temp.write_all(data)?;
    temp.as_file().sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    temp.persist(&target).map_err(|error| error.error)?;
    Ok(())
}

fn replace_target(path: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }
    #[cfg(not(unix))]
    {
        path.to_path_buf()
    }
}

/// Resolve the Access List path from the config file's `[bridge] access_file`,
/// falling back to the home layout's default when the key is absent.
pub(crate) fn access_file_path(config_path: &Path, home: &Path) -> PathBuf {
    let fallback = crate::state::StateLayout::for_home(home).access_file();
    let Ok(content) = std::fs::read_to_string(config_path) else {
        return fallback;
    };
    let Ok(table) = content.parse::<toml::Table>() else {
        return fallback;
    };
    table
        .get("bridge")
        .and_then(|bridge| bridge.get("access_file"))
        .and_then(|value| value.as_str())
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or(fallback)
}
