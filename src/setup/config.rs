//! Reading and writing the user's `cola.toml` for `cola setup`.
//!
//! The write is deliberately textual so the rest of the user's hand-maintained
//! file — tables, comments and formatting — survives unchanged; only the two
//! `[feishu]` credential keys are replaced or inserted.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use crate::config::{Config, DEFAULT_CLIENT_ID, FeishuConfig};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScaffoldOutcome {
    pub path: PathBuf,
    pub written: bool,
    pub client: Option<String>,
}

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
        "配置文件 {} 无效：{detail}\n未改写该文件；请运行 `cola config validate` 检查并修复。",
        path.display()
    )
}

pub(super) fn merge_refusal_message(path: &Path, detail: &str) -> String {
    format!(
        "无法安全更新配置文件 {}：{detail}\n未改写该文件；请运行 `cola config validate` 检查并修复。",
        path.display()
    )
}

/// Write the minimal deterministic Agent Client table only when the config has
/// no explicit `[opencode]` or `[clients.*]` declaration (ADR-0133). Existing
/// unrelated tables, comments and formatting stay untouched.
pub(crate) fn ensure_minimal_client_scaffold(
    path: &Path,
    opencode_on_path: bool,
    codex_on_path: bool,
) -> anyhow::Result<ScaffoldOutcome> {
    if let ConfigState::Malformed(detail) = inspect(path) {
        anyhow::bail!("{}", malformed_message(path, &detail));
    }
    for _ in 0..4 {
        let content = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Ok(ScaffoldOutcome {
                    path: path.to_path_buf(),
                    written: false,
                    client: None,
                });
            }
            Err(error) => anyhow::bail!("读取配置 {} 失败：{error}", path.display()),
        };
        let table: toml::Table = content.parse().map_err(|error: toml::de::Error| {
            anyhow::anyhow!(merge_refusal_message(
                path,
                &format!("TOML 解析失败：{}", error.message())
            ))
        })?;
        let declared_clients = table
            .get("clients")
            .and_then(toml::Value::as_table)
            .is_some_and(|clients| !clients.is_empty());
        if table.contains_key("opencode") || declared_clients {
            return Ok(ScaffoldOutcome {
                path: path.to_path_buf(),
                written: false,
                client: None,
            });
        }
        let explicit_default = table
            .get("bridge")
            .and_then(|bridge| bridge.get("default_client"))
            .and_then(toml::Value::as_str);
        if let Some(id) = explicit_default
            && id != DEFAULT_CLIENT_ID
        {
            return Ok(ScaffoldOutcome {
                path: path.to_path_buf(),
                written: false,
                client: None,
            });
        }
        let use_codex = codex_on_path && !opencode_on_path;
        if use_codex {
            if !build_codex_scaffold(path)? {
                continue;
            }
            return Ok(ScaffoldOutcome {
                path: path.to_path_buf(),
                written: true,
                client: Some("codex".to_string()),
            });
        }
        let candidate = build_opencode_scaffold(&content);
        let cfg: Config = toml::from_str(&candidate).map_err(|error: toml::de::Error| {
            anyhow::anyhow!(merge_refusal_message(
                path,
                &format!("合并后的配置校验失败：{}", error.message())
            ))
        })?;
        let active = cfg.active_client().map_err(|error| {
            anyhow::anyhow!(merge_refusal_message(
                path,
                &format!("合并后的配置无法解析活动 Agent 客户端：{error}"),
            ))
        })?;
        let expected = crate::config::ClientKind::Opencode;
        if active.kind != expected {
            anyhow::bail!(
                "{}",
                merge_refusal_message(
                    path,
                    &format!(
                        "合并后的配置仍解析为活动客户端 `{}`（kind = {}），不是预期的 {}；未改写该文件",
                        active.id,
                        active.kind.as_str(),
                        expected.as_str()
                    )
                )
            );
        }
        if write_if_source_unchanged(path, Some(&content), candidate.as_bytes())? {
            return Ok(ScaffoldOutcome {
                path: path.to_path_buf(),
                written: true,
                client: Some("opencode".to_string()),
            });
        }
    }
    anyhow::bail!(
        "配置文件 {} 在写入期间被其他进程持续修改；为避免覆盖，本次未改写配置，请稍后重试。",
        path.display()
    )
}

fn detect_newline(content: &str) -> &'static str {
    if content.contains("\r\n") { "\r\n" } else { "\n" }
}

fn append_scaffold_block(content: &str, block: &str) -> String {
    let newline = detect_newline(content);
    let mut out = content.to_string();
    if !out.is_empty() {
        if !out.ends_with('\n') {
            out.push_str(newline);
        }
        if !out.ends_with(&format!("{newline}{newline}")) {
            out.push_str(newline);
        }
    }
    for line in block.lines() {
        out.push_str(line);
        out.push_str(newline);
    }
    out
}

fn build_opencode_scaffold(content: &str) -> String {
    append_scaffold_block(
        content,
        "# Agent Client (minimal scaffold; see docs/user-guide.md for options)\n[opencode]",
    )
}

fn build_codex_scaffold(path: &Path) -> anyhow::Result<bool> {
    use super::default_client::{DefaultClientSource, write_bridge_default_client_with};

    write_bridge_default_client_with(path, "codex", crate::config::ClientKind::Codex, |content| {
        let table: toml::Table = content.parse().map_err(|error: toml::de::Error| {
            anyhow::anyhow!(merge_refusal_message(
                path,
                &format!("TOML 解析失败：{}", error.message())
            ))
        })?;
        let declared_clients = table
            .get("clients")
            .and_then(toml::Value::as_table)
            .is_some_and(|clients| !clients.is_empty());
        let explicit_default = table
            .get("bridge")
            .and_then(|bridge| bridge.get("default_client"))
            .and_then(toml::Value::as_str);
        if table.contains_key("opencode")
            || declared_clients
            || explicit_default.is_some_and(|id| id != DEFAULT_CLIENT_ID)
        {
            return Ok(DefaultClientSource::Skip);
        }
        let with_clients = match replace_empty_inline_clients_with_codex(content) {
            Some(replaced) => replaced,
            None => append_scaffold_block(
                content,
                "# Agent Client (minimal scaffold; only `codex` was found on PATH)\n[clients.codex]\nkind = \"codex\"",
            ),
        };
        Ok(DefaultClientSource::Write(with_clients))
    })
}

fn replace_empty_inline_clients_with_codex(content: &str) -> Option<String> {
    let newline = detect_newline(content);
    let lines: Vec<String> = content.split_inclusive('\n').map(str::to_string).collect();
    let masked = mask_multiline_strings_and_comments(content);
    let masked_lines: Vec<String> = masked.split_inclusive('\n').map(str::to_string).collect();
    let top_end = masked_lines
        .iter()
        .position(|line| {
            let (body, _) = split_eol(line);
            header_name(body).is_some()
        })
        .unwrap_or(masked_lines.len());
    let spans = assignment_spans(&masked_lines, 0, top_end);
    let span = spans.iter().find(|span| span.segments == ["clients"])?;
    let open = span.value_start;
    let (line, _) = split_eol(&lines[span.start]);
    if !line[open..].trim_start().starts_with('{') {
        return None;
    }
    let comment = trailing_comment(line)
        .map(|comment| format!(" {comment}"))
        .unwrap_or_default();
    let mut out = String::new();
    for (idx, line) in lines.iter().enumerate() {
        if idx == span.start {
            out.push_str(&format!(
                "# Agent Client (minimal scaffold; only `codex` was found on PATH){newline}[clients.codex]{comment}{newline}kind = \"codex\"{newline}"
            ));
        } else if idx > span.start && idx <= span.end {
            continue;
        } else {
            out.push_str(line);
        }
    }
    Some(out)
}

pub(crate) fn merge_bridge_default_client(content: &str, id: &str) -> Option<String> {
    let newline = detect_newline(content);
    let lines: Vec<String> = content.split_inclusive('\n').map(str::to_string).collect();
    let masked = mask_multiline_strings_and_comments(content);
    let masked_lines: Vec<String> = masked.split_inclusive('\n').map(str::to_string).collect();
    if let Some((header_idx, section_end)) = find_named_section(&masked_lines, "bridge") {
        let spans = assignment_spans(&masked_lines, header_idx + 1, section_end);
        if let Some(span) = spans.iter().find(|span| span.segments == ["default_client"]) {
            let line = replacement_line(&lines, span, "default_client", id);
            let replacement = Replacement {
                start: span.start,
                end: span.end,
                line,
                eol: split_eol(&lines[span.end]).1.to_string(),
            };
            return Some(render_merged(&lines, &[replacement], &[], None, newline));
        }
        let mut out = String::new();
        for (idx, line) in lines.iter().enumerate() {
            out.push_str(line);
            if idx == header_idx {
                if !line.ends_with('\n') {
                    out.push_str(newline);
                }
                out.push_str(&format!("default_client = {}{newline}", toml_string(id)));
            }
        }
        return Some(out);
    }
    let top_end = masked_lines
        .iter()
        .position(|line| {
            let (body, _) = split_eol(line);
            header_name(body).is_some()
        })
        .unwrap_or(masked_lines.len());
    let spans = assignment_spans(&masked_lines, 0, top_end);
    if let Some(span) = spans
        .iter()
        .find(|span| span.segments == ["bridge", "default_client"])
    {
        let line = replacement_line(&lines, span, "bridge.default_client", id);
        let replacement = Replacement {
            start: span.start,
            end: span.end,
            line,
            eol: split_eol(&lines[span.end]).1.to_string(),
        };
        return Some(render_merged(&lines, &[replacement], &[], None, newline));
    }
    if let Some(insert_at) = spans
        .iter()
        .filter(|span| {
            span.segments.len() > 1 && span.segments.first().is_some_and(|segment| segment == "bridge")
        })
        .map(|span| span.end + 1)
        .max()
    {
        let mut out = String::new();
        for (idx, line) in lines.iter().enumerate() {
            if idx == insert_at && !out.is_empty() && !out.ends_with('\n') {
                out.push_str(newline);
            }
            if idx == insert_at {
                out.push_str(&format!("bridge.default_client = {}{newline}", toml_string(id)));
            }
            out.push_str(line);
        }
        if insert_at == lines.len() {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push_str(newline);
            }
            out.push_str(&format!("bridge.default_client = {}{newline}", toml_string(id)));
        }
        return Some(out);
    }
    if let Some((open, close)) = find_inline_named_table(&masked, &masked_lines, "bridge")
        && let Some(merged) = merge_inline_default_client(content, open, close, id)
    {
        return Some(merged);
    }
    Some(append_scaffold_block(
        content,
        &format!("[bridge]\ndefault_client = {}", toml_string(id)),
    ))
}

/// Replace comment and multi-line-string interiors with spaces while preserving
/// line and byte offsets, so line-based insertion never mistakes string text
/// for a table header or assignment.
fn mask_multiline_strings_and_comments(content: &str) -> String {
    let bytes = content.as_bytes();
    let mut out = bytes.to_vec();
    let mut idx = 0usize;
    while idx < bytes.len() {
        match bytes[idx] {
            b'#' => {
                while idx < bytes.len() && bytes[idx] != b'\n' {
                    out[idx] = b' ';
                    idx += 1;
                }
            }
            b'"' | b'\'' => {
                let quote = bytes[idx];
                let triple = bytes.get(idx..idx + 3) == Some(&[quote, quote, quote]);
                let Some(end) = skip_string(content, idx) else {
                    idx += 1;
                    continue;
                };
                if triple && content[idx..end].contains('\n') {
                    for byte in &mut out[idx + 3..end - 3] {
                        if !matches!(*byte, b'\n' | b'\r') {
                            *byte = b' ';
                        }
                    }
                }
                idx = end;
            }
            _ => idx += 1,
        }
    }
    String::from_utf8(out).expect("masking only replaces bytes with ASCII spaces")
}

fn find_named_section(lines: &[String], name: &str) -> Option<(usize, usize)> {
    let header_idx = lines.iter().position(|line| {
        let (body, _) = split_eol(line);
        header_name(body).as_deref() == Some(name)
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

fn find_inline_named_table(content: &str, lines: &[String], name: &str) -> Option<(usize, usize)> {
    let top_end = lines
        .iter()
        .position(|line| {
            let (body, _) = split_eol(line);
            header_name(body).is_some()
        })
        .unwrap_or(lines.len());
    let mut offset = 0usize;
    let starts: Vec<usize> = lines
        .iter()
        .map(|line| {
            let start = offset;
            offset += line.len();
            start
        })
        .collect();
    for span in assignment_spans(lines, 0, top_end) {
        if span.segments.len() != 1 || span.segments[0] != name {
            continue;
        }
        let value_start = *starts.get(span.start)? + span.value_start;
        let open = skip_ws_and_comments(content, value_start, content.len());
        if content.as_bytes().get(open) != Some(&b'{') {
            continue;
        }
        return matching_brace(content, open).map(|close| (open, close));
    }
    None
}

fn merge_inline_default_client(content: &str, open: usize, close: usize, id: &str) -> Option<String> {
    let entries = parse_inline_entries(content, open + 1, close)?;
    for entry in &entries {
        if entry.segments == ["default_client"] {
            return apply_edits(
                content,
                vec![(entry.value_start, entry.value_end, toml_string(id))],
            );
        }
    }
    let body = format!("default_client = {}", toml_string(id));
    let edit = match entries.last() {
        Some(last) => (last.value_end, last.value_end, format!(", {body}")),
        None => (close, close, body),
    };
    apply_edits(content, vec![edit])
}

/// Write `app_id` / `app_secret` into `path`, preserving everything else.
/// An existing malformed config is refused before any write, and the merged
/// output is re-validated through the same parser/schema before it lands.
pub(crate) fn write_credentials(path: &Path, app_id: &str, app_secret: &str) -> anyhow::Result<String> {
    if let ConfigState::Malformed(detail) = inspect(path) {
        anyhow::bail!("{}", malformed_message(path, &detail));
    }
    for _ in 0..4 {
        let content = match std::fs::read_to_string(path) {
            Ok(content) => Some(content),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => anyhow::bail!("读取配置 {} 失败：{error}", path.display()),
        };
        let merged = merge_credentials(content.as_deref(), app_id, app_secret);
        match inspect_content(&merged) {
            Ok(ConfigState::Existing(creds)) if creds.app_id == app_id && creds.app_secret == app_secret => {}
            Ok(_) => anyhow::bail!(
                "{}",
                merge_refusal_message(path, "合并后的配置未包含预期的飞书凭证")
            ),
            Err(detail) => anyhow::bail!(
                "{}",
                merge_refusal_message(path, &format!("合并后的配置校验失败：{detail}"))
            ),
        }
        if write_if_source_unchanged(path, content.as_deref(), merged.as_bytes())? {
            return Ok(merged);
        }
    }
    anyhow::bail!(
        "配置文件 {} 在写入期间被其他进程持续修改；为避免覆盖，本次未改写配置，请稍后重试。",
        path.display()
    )
}

pub(crate) fn write_if_source_unchanged(
    path: &Path,
    source: Option<&str>,
    merged: &[u8],
) -> anyhow::Result<bool> {
    let result = match source {
        None => write_if_absent(path, merged),
        Some(source) => replace_if_source_unchanged(path, source.as_bytes(), merged, Some(0o600)),
    };
    result.map_err(|error| anyhow::anyhow!("写入配置 {} 失败：{error}", path.display()))
}

fn prepare_temp(target: &Path, data: &[u8], mode: Option<u32>) -> std::io::Result<tempfile::NamedTempFile> {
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
            .set_permissions(std::fs::Permissions::from_mode(mode.unwrap_or(0o600)))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    Ok(temp)
}

fn write_if_absent(path: &Path, merged: &[u8]) -> std::io::Result<bool> {
    let target = replace_target(path);
    let temp = prepare_temp(&target, merged, Some(0o600))?;
    match temp.persist_noclobber(&target) {
        Ok(_) => Ok(true),
        Err(error) if error.error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error.error),
    }
}

/// Atomically replace `target` with `merged` only while it still equals
/// `source`. The exchange keeps the target name present at every instant; a
/// concurrent edit that wins the race is moved back to the target instead of
/// being overwritten or left stranded.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
fn replace_if_source_unchanged(
    path: &Path,
    source: &[u8],
    merged: &[u8],
    mode: Option<u32>,
) -> std::io::Result<bool> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};

    let target = replace_target(path);
    let temp = prepare_temp(&target, merged, mode)?;
    let mut temp_path = temp.into_temp_path();
    let temp_ref: &Path = temp_path.as_ref();
    let exchange = || {
        renameat_with(CWD, temp_ref, CWD, &target, RenameFlags::EXCHANGE)
            .map_err(|error| std::io::Error::from_raw_os_error(error.raw_os_error()))
    };
    match exchange() {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    let previous = std::fs::read(&temp_path)?;
    if previous == source {
        return match std::fs::read(&target) {
            Ok(current) if current == merged => Ok(true),
            Ok(_) => Ok(false),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        };
    }
    // The target changed after it was read. The first exchange put the
    // external edit at temp_path and our stale merge at target; keep exchanging
    // until the latest external content sits at target without ever deleting
    // content we did not write.
    let mut placed = merged.to_vec();
    for _ in 0..16 {
        let candidate = std::fs::read(&temp_path)?;
        exchange()?;
        let actual_previous = std::fs::read(&temp_path)?;
        if actual_previous == placed {
            return Ok(false);
        }
        placed = candidate;
    }
    temp_path.disable_cleanup(true);
    let kept = temp_path.to_path_buf();
    Err(std::io::Error::other(format!(
        "配置文件 {} 在写入期间持续被其他进程修改；更新的内容暂存于 {}，请先手动合并。",
        target.display(),
        kept.display()
    )))
}

/// Windows has no rename-exchange in std, but ReplaceFileW atomically swaps
/// target and replacement while preserving the old target under a backup name.
/// That gives the same "never lose a concurrent edit" loop as RENAME_EXCHANGE.
#[cfg(windows)]
fn replace_if_source_unchanged(
    path: &Path,
    source: &[u8],
    merged: &[u8],
    mode: Option<u32>,
) -> std::io::Result<bool> {
    fn replace_file(replaced: &Path, replacement: &Path, backup: &Path) -> std::io::Result<()> {
        let replaced = replaced.to_str().ok_or_else(|| {
            std::io::Error::new(ErrorKind::InvalidInput, "config path is not valid Unicode")
        })?;
        let replacement = replacement
            .to_str()
            .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidInput, "temp path is not valid Unicode"))?;
        let backup = backup.to_str().ok_or_else(|| {
            std::io::Error::new(ErrorKind::InvalidInput, "backup path is not valid Unicode")
        })?;
        winsafe::ReplaceFile(
            replaced,
            replacement,
            Some(backup),
            winsafe::co::REPLACEFILE::default(),
        )
        .map_err(|error| std::io::Error::from_raw_os_error(error.raw() as i32))
    }

    let target = replace_target(path);
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let temp = prepare_temp(&target, merged, mode)?;
    let mut merged_slot = temp.into_temp_path();
    let backup_placeholder = tempfile::Builder::new()
        .prefix(".cola.toml.old.")
        .tempfile_in(parent)?;
    let mut backup_slot = backup_placeholder.into_temp_path();
    std::fs::remove_file(&backup_slot)?;
    match replace_file(&target, &merged_slot, &backup_slot) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    let previous = match std::fs::read(&backup_slot) {
        Ok(bytes) => bytes,
        Err(error) => {
            backup_slot.disable_cleanup(true);
            return Err(std::io::Error::new(
                error.kind(),
                format!(
                    "读取配置失败（{error}）；原内容暂存于 {}。",
                    backup_slot.display()
                ),
            ));
        }
    };
    if previous == source {
        return match std::fs::read(&target) {
            Ok(current) if current == merged => Ok(true),
            Ok(_) => Ok(false),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        };
    }
    let mut placed = merged.to_vec();
    let mut candidate_path = backup_slot.to_path_buf();
    let mut spare_path = merged_slot.to_path_buf();
    for _ in 0..16 {
        let candidate = match std::fs::read(&candidate_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                let path = candidate_path.clone();
                keep_windows_path(&path, &mut merged_slot, &mut backup_slot);
                return Err(std::io::Error::new(
                    error.kind(),
                    format!("读取配置失败（{error}）；原内容暂存于 {}。", path.display()),
                ));
            }
        };
        replace_file(&target, &candidate_path, &spare_path)?;
        let actual_previous = match std::fs::read(&spare_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                let path = spare_path.clone();
                keep_windows_path(&path, &mut merged_slot, &mut backup_slot);
                return Err(std::io::Error::new(
                    error.kind(),
                    format!("读取配置失败（{error}）；原内容暂存于 {}。", path.display()),
                ));
            }
        };
        if actual_previous == placed {
            return Ok(false);
        }
        placed = candidate;
        std::mem::swap(&mut candidate_path, &mut spare_path);
    }
    keep_windows_path(&spare_path, &mut merged_slot, &mut backup_slot);
    Err(std::io::Error::other(format!(
        "配置文件 {} 在写入期间持续被其他进程修改；更新的内容暂存于 {}，请先手动合并。",
        target.display(),
        spare_path.display()
    )))
}

#[cfg(windows)]
fn keep_windows_path(
    path: &Path,
    merged_slot: &mut tempfile::TempPath,
    backup_slot: &mut tempfile::TempPath,
) {
    let merged_path: &Path = merged_slot.as_ref();
    if merged_path == path {
        merged_slot.disable_cleanup(true);
    }
    let backup_path: &Path = backup_slot.as_ref();
    if backup_path == path {
        backup_slot.disable_cleanup(true);
    }
}

/// Fallback for remaining platforms without an exchange primitive.
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos", windows)))]
fn replace_if_source_unchanged(
    path: &Path,
    source: &[u8],
    merged: &[u8],
    mode: Option<u32>,
) -> std::io::Result<bool> {
    let target = replace_target(path);
    match std::fs::read(&target) {
        Ok(current) if current == source => {}
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    let temp = prepare_temp(&target, merged, mode)?;
    temp.persist(&target).map_err(|error| error.error)?;
    Ok(true)
}

/// Restore the displaced config to `target` without overwriting a newer file.
/// If the no-clobber link fails for any reason, keep the displaced bytes under
/// their private name instead of letting the temp-path guard delete them.
pub(crate) fn restore_displaced(displaced: &mut tempfile::TempPath, target: &Path) -> std::io::Result<()> {
    match std::fs::hard_link(&*displaced, target) {
        Ok(()) => Ok(()),
        Err(error) => {
            displaced.disable_cleanup(true);
            let kept = displaced.to_path_buf();
            Err(std::io::Error::new(
                error.kind(),
                format!(
                    "无法恢复配置文件 {}（{error}）；原内容暂存于 {}，请先手动合并。",
                    target.display(),
                    kept.display()
                ),
            ))
        }
    }
}

/// A snapshot of the config file before setup writes credentials, so a later
/// Host Claim failure can leave the prior config byte-for-byte intact (or
/// remove a newly created file).
pub(crate) struct ConfigBackup {
    path: PathBuf,
    prior: Option<ConfigSnapshot>,
}

struct ConfigSnapshot {
    bytes: Vec<u8>,
    #[cfg(unix)]
    mode: u32,
}

pub(crate) fn backup(path: &Path) -> std::io::Result<ConfigBackup> {
    match std::fs::read(path) {
        Ok(bytes) => {
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                std::fs::metadata(path)?.permissions().mode() & 0o777
            };
            Ok(ConfigBackup {
                path: path.to_path_buf(),
                prior: Some(ConfigSnapshot {
                    bytes,
                    #[cfg(unix)]
                    mode,
                }),
            })
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(ConfigBackup {
            path: path.to_path_buf(),
            prior: None,
        }),
        Err(error) => Err(error),
    }
}

impl ConfigBackup {
    /// Whether the file on disk still matches the captured baseline.
    pub(crate) fn unchanged(&self) -> std::io::Result<bool> {
        match &self.prior {
            Some(snapshot) => match std::fs::read(&self.path) {
                Ok(bytes) => Ok(bytes == snapshot.bytes),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error),
            },
            None => match std::fs::metadata(&self.path) {
                Ok(_) => Ok(false),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(true),
                Err(error) => Err(error),
            },
        }
    }

    /// Restore the prior config only if the current file is exactly what this
    /// setup wrote. An external writer that replaced the file in the meantime
    /// must not have its file deleted or overwritten.
    pub(crate) fn restore_if_matches(&self, written: &[u8]) -> std::io::Result<bool> {
        match &self.prior {
            Some(snapshot) => {
                #[cfg(unix)]
                let mode = Some(snapshot.mode);
                #[cfg(not(unix))]
                let mode = None;
                replace_if_source_unchanged(&self.path, written, &snapshot.bytes, mode)
            }
            None => remove_if_source_matches(&self.path, written),
        }
    }
}

/// Remove `path` only if its content matches `source`. The target is moved to
/// a private sibling first so an edit landing after the check cannot be
/// deleted, and a concurrent replacement survives at its own path.
fn remove_if_source_matches(path: &Path, source: &[u8]) -> std::io::Result<bool> {
    let target = replace_target(path);
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let placeholder = tempfile::Builder::new()
        .prefix(".cola.toml.removed.")
        .tempfile_in(parent)?;
    let mut quarantined = placeholder.into_temp_path();
    match std::fs::rename(&target, &quarantined) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    let moved = match std::fs::read(&quarantined) {
        Ok(bytes) => bytes,
        Err(error) => {
            let restore = restore_displaced(&mut quarantined, &target);
            return Err(match restore {
                Ok(()) => error,
                Err(restore_error) => std::io::Error::new(
                    restore_error.kind(),
                    format!("读取配置失败（{error}），且{restore_error}"),
                ),
            });
        }
    };
    if moved == source {
        return Ok(true);
    }
    match restore_displaced(&mut quarantined, &target) {
        Ok(()) => Ok(false),
        Err(error) => Err(error),
    }
}

/// An exclusive OS advisory lock around the final setup config commit so two
/// `cola setup` invocations cannot race their baseline check and write. The
/// lock file is persistent: the OS releases the lock on process death, so
/// stale bytes never grant or block a takeover. The holder PID lives in an
/// unlocked companion file (`<config>.setup.lock.owner`) because Windows
/// byte-range locks prevent a contending process from reading the locked file;
/// the PID is only a diagnostic while another live holder answers `WouldBlock`.
#[derive(Debug)]
pub(crate) struct SetupLock {
    file: std::fs::File,
}

impl SetupLock {
    pub(crate) fn acquire(config_path: &Path) -> anyhow::Result<Self> {
        Self::acquire_with_writer(config_path, write_lock_owner)
    }

    pub(crate) fn acquire_with_writer(
        config_path: &Path,
        write_owner: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
    ) -> anyhow::Result<Self> {
        let identity = canonical_config_target(config_path);
        let lock_path = companion_path(&identity, ".setup.lock");
        let owner_path = companion_path(&identity, ".setup.lock.owner");
        if let Some(parent) = lock_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                let owner = std::fs::read_to_string(&owner_path)
                    .ok()
                    .and_then(|text| text.trim().parse::<i32>().ok());
                let holder = owner.map(|pid| format!("（PID {pid}）")).unwrap_or_default();
                anyhow::bail!(
                    "另一个 `cola setup` 正在写入配置文件 {}{holder}；请等待其完成后重试，或先结束该进程。",
                    config_path.display()
                );
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        // The OS lock is the authority; PID bytes are best-effort diagnostics.
        // Clear partial or unparseable bytes on failure instead of treating a
        // write error as a setup failure that would strand the lock.
        write_owner_best_effort(&owner_path, write_owner);
        Ok(Self { file })
    }
}

impl Drop for SetupLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn companion_path(config_path: &Path, suffix: &str) -> PathBuf {
    let mut name = config_path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn write_owner_best_effort(
    owner_path: &Path,
    write_owner: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) {
    let Ok(mut owner) = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(owner_path)
    else {
        return;
    };
    if write_owner(&mut owner).is_err() {
        let _ = owner.set_len(0);
    }
}

fn write_lock_owner(file: &mut std::fs::File) -> std::io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    writeln!(file, "{}", std::process::id())?;
    file.flush()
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
    if let Some(target) = locate_target(&lines) {
        return merge_in_target(&lines, target, app_id, app_secret, newline);
    }
    if let Some((open, close)) = find_inline_feishu_table(existing, &lines)
        && let Some(merged) = merge_inline_table(existing, open, close, app_id, app_secret)
    {
        return merged;
    }
    let mut out = existing.to_string();
    if !existing.ends_with('\n') {
        out.push_str(newline);
    }
    out.push_str(&format!(
        "[feishu]{newline}app_id = {}{newline}app_secret = {}{newline}",
        toml_string(app_id),
        toml_string(app_secret)
    ));
    out
}

struct InlineEntry {
    segments: Vec<String>,
    value_start: usize,
    value_end: usize,
}

fn find_inline_feishu_table(content: &str, lines: &[String]) -> Option<(usize, usize)> {
    let top_end = lines
        .iter()
        .position(|line| {
            let (body, _) = split_eol(line);
            header_name(body).is_some()
        })
        .unwrap_or(lines.len());
    let mut offset = 0usize;
    let starts: Vec<usize> = lines
        .iter()
        .map(|line| {
            let start = offset;
            offset += line.len();
            start
        })
        .collect();
    for span in assignment_spans(lines, 0, top_end) {
        if span.segments.len() != 1 || span.segments[0] != "feishu" {
            continue;
        }
        let value_start = *starts.get(span.start)? + span.value_start;
        let open = skip_ws_and_comments(content, value_start, content.len());
        if content.as_bytes().get(open) != Some(&b'{') {
            continue;
        }
        return matching_brace(content, open).map(|close| (open, close));
    }
    None
}

fn matching_brace(text: &str, open: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut idx = open;
    while idx < bytes.len() {
        match bytes[idx] {
            b'"' | b'\'' => idx = skip_string(text, idx)?,
            b'#' => {
                while idx < bytes.len() && bytes[idx] != b'\n' {
                    idx += 1;
                }
            }
            b'{' => {
                depth += 1;
                idx += 1;
            }
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(idx);
                }
                idx += 1;
            }
            _ => idx += 1,
        }
    }
    None
}

fn skip_ws_and_comments(text: &str, mut pos: usize, limit: usize) -> usize {
    let bytes = text.as_bytes();
    while pos < limit {
        match bytes[pos] {
            b' ' | b'\t' | b'\r' | b'\n' => pos += 1,
            b'#' => {
                while pos < limit && bytes[pos] != b'\n' {
                    pos += 1;
                }
            }
            _ => break,
        }
    }
    pos
}

fn skip_string(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let quote = *bytes.get(start)?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let triple = if quote == b'"' {
        b"\"\"\"".as_slice()
    } else {
        b"'''".as_slice()
    };
    if bytes[start..].starts_with(triple) {
        let mut idx = start + 3;
        while idx + 3 <= bytes.len() {
            if quote == b'"' && bytes[idx] == b'\\' {
                idx += 2;
                continue;
            }
            if bytes[idx..].starts_with(triple) {
                return Some(idx + 3);
            }
            idx += 1;
        }
        return None;
    }
    let mut idx = start + 1;
    while idx < bytes.len() {
        match bytes[idx] {
            b'\\' if quote == b'"' => idx += 2,
            byte if byte == quote => return Some(idx + 1),
            b'\n' | b'\r' => return None,
            _ => idx += 1,
        }
    }
    None
}

fn scan_value_end(text: &str, start: usize, limit: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut idx = start;
    let mut braces = 0usize;
    let mut brackets = 0usize;
    while idx < limit {
        match bytes[idx] {
            b'"' | b'\'' => {
                idx = skip_string(text, idx)?;
                if idx > limit {
                    return None;
                }
            }
            b'#' => {
                if braces == 0 && brackets == 0 {
                    return Some(trim_end_ws(text, start, idx));
                }
                while idx < limit && bytes[idx] != b'\n' {
                    idx += 1;
                }
            }
            b'{' => {
                braces += 1;
                idx += 1;
            }
            b'}' => {
                if braces == 0 && brackets == 0 {
                    return Some(trim_end_ws(text, start, idx));
                }
                braces = braces.saturating_sub(1);
                idx += 1;
            }
            b'[' => {
                brackets += 1;
                idx += 1;
            }
            b']' => {
                brackets = brackets.saturating_sub(1);
                idx += 1;
            }
            b',' if braces == 0 && brackets == 0 => {
                return Some(trim_end_ws(text, start, idx));
            }
            b'\n' | b'\r' if braces == 0 && brackets == 0 => {
                return Some(trim_end_ws(text, start, idx));
            }
            _ => idx += 1,
        }
    }
    None
}

fn trim_end_ws(text: &str, start: usize, mut end: usize) -> usize {
    let bytes = text.as_bytes();
    while end > start && matches!(bytes[end - 1], b' ' | b'\t' | b'\r' | b'\n') {
        end -= 1;
    }
    end
}

fn parse_inline_entries(text: &str, start: usize, close: usize) -> Option<Vec<InlineEntry>> {
    let bytes = text.as_bytes();
    let mut entries = Vec::new();
    let mut pos = start;
    loop {
        pos = skip_ws_and_comments(text, pos, close);
        if pos >= close {
            return Some(entries);
        }
        if bytes[pos] == b',' {
            pos += 1;
            continue;
        }
        let eq = pos + find_unquoted_eq(&text[pos..close])?;
        let segments = split_dotted_key(text[pos..eq].trim())?;
        let value_start = skip_ws_and_comments(text, eq + 1, close);
        if value_start >= close {
            return None;
        }
        let value_end = scan_value_end(text, value_start, close + 1)?;
        if value_end <= value_start {
            return None;
        }
        entries.push(InlineEntry {
            segments,
            value_start,
            value_end,
        });
        pos = value_end;
    }
}

fn merge_inline_table(
    content: &str,
    open: usize,
    close: usize,
    app_id: &str,
    app_secret: &str,
) -> Option<String> {
    let entries = parse_inline_entries(content, open + 1, close)?;
    let mut edits = Vec::new();
    let mut seen_id = false;
    let mut seen_secret = false;
    let mut last_value_end = None;
    for entry in &entries {
        last_value_end = Some(entry.value_end);
        if entry.segments.len() != 1 {
            continue;
        }
        match entry.segments[0].as_str() {
            "app_id" => {
                seen_id = true;
                edits.push((entry.value_start, entry.value_end, toml_string(app_id)));
            }
            "app_secret" => {
                seen_secret = true;
                edits.push((entry.value_start, entry.value_end, toml_string(app_secret)));
            }
            _ => {}
        }
    }
    let mut missing = Vec::new();
    if !seen_id {
        missing.push(format!("app_id = {}", toml_string(app_id)));
    }
    if !seen_secret {
        missing.push(format!("app_secret = {}", toml_string(app_secret)));
    }
    if !missing.is_empty() {
        let body = missing.join(", ");
        if let Some(last_end) = last_value_end {
            edits.push((last_end, last_end, format!(", {body}")));
        } else {
            edits.push((close, close, body));
        }
    }
    apply_edits(content, edits)
}

fn apply_edits(text: &str, mut edits: Vec<(usize, usize, String)>) -> Option<String> {
    edits.sort_by_key(|(start, end, _)| (*start, *end));
    let mut out = String::with_capacity(text.len() + 64);
    let mut cursor = 0usize;
    for (start, end, replacement) in edits {
        if start < cursor || end < start || end > text.len() {
            return None;
        }
        out.push_str(&text[cursor..start]);
        out.push_str(&replacement);
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    Some(out)
}

enum MergeTarget {
    Section { header_idx: usize, section_end: usize },
    Dotted { top_end: usize },
}

fn locate_target(lines: &[String]) -> Option<MergeTarget> {
    if let Some((header_idx, section_end)) = find_feishu_section(lines) {
        return Some(MergeTarget::Section {
            header_idx,
            section_end,
        });
    }
    let top_end = lines
        .iter()
        .position(|line| {
            let (body, _) = split_eol(line);
            header_name(body).is_some()
        })
        .unwrap_or(lines.len());
    let spans = assignment_spans(lines, 0, top_end);
    spans
        .iter()
        .any(|span| dotted_key_name(&span.segments).is_some())
        .then_some(MergeTarget::Dotted { top_end })
}

fn merge_in_target(
    lines: &[String],
    target: MergeTarget,
    app_id: &str,
    app_secret: &str,
    newline: &str,
) -> String {
    let (scope_start, scope_end, insert_base, dotted) = match target {
        MergeTarget::Section {
            header_idx,
            section_end,
        } => (header_idx + 1, section_end, header_idx + 1, false),
        MergeTarget::Dotted { top_end } => (0, top_end, top_end, true),
    };
    let spans = assignment_spans(lines, scope_start, scope_end);
    let mut found_id = None;
    let mut found_secret = None;
    for span in spans {
        let name = if dotted {
            dotted_key_name(&span.segments)
        } else {
            section_key_name(&span.segments)
        };
        match name {
            Some("app_id") => found_id = Some(span),
            Some("app_secret") => found_secret = Some(span),
            _ => {}
        }
    }
    let mut replacements = Vec::new();
    let mut missing = Vec::new();
    for (span, key, value) in [
        (found_id, "app_id", app_id),
        (found_secret, "app_secret", app_secret),
    ] {
        let output_key = if dotted {
            format!("feishu.{key}")
        } else {
            key.to_string()
        };
        match span {
            Some(span) => {
                let line = replacement_line(lines, &span, &output_key, value);
                let eol = split_eol(&lines[span.end]).1.to_string();
                replacements.push(Replacement {
                    start: span.start,
                    end: span.end,
                    line,
                    eol,
                });
            }
            None => missing.push((output_key, value)),
        }
    }
    let insert_at = if missing.is_empty() {
        None
    } else {
        Some(
            replacements
                .iter()
                .map(|replacement| replacement.end + 1)
                .max()
                .unwrap_or(insert_base),
        )
    };
    render_merged(lines, &replacements, &missing, insert_at, newline)
}

struct Replacement {
    start: usize,
    end: usize,
    line: String,
    eol: String,
}

fn render_merged(
    lines: &[String],
    replacements: &[Replacement],
    missing: &[(String, &str)],
    insert_at: Option<usize>,
    newline: &str,
) -> String {
    let mut out = String::new();
    let mut idx = 0;
    while idx < lines.len() {
        if insert_at == Some(idx) {
            push_missing(&mut out, missing, newline);
        }
        if let Some(replacement) = replacements.iter().find(|replacement| replacement.start == idx) {
            out.push_str(&replacement.line);
            out.push_str(&replacement.eol);
            idx = replacement.end + 1;
            continue;
        }
        out.push_str(&lines[idx]);
        idx += 1;
    }
    if insert_at == Some(lines.len()) {
        push_missing(&mut out, missing, newline);
    }
    out
}

fn push_missing(out: &mut String, missing: &[(String, &str)], newline: &str) {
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
    find_named_section(lines, "feishu")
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
    if !trimmed.starts_with('[') {
        return None;
    }
    if let Some(body) = trimmed.strip_prefix("[[") {
        let end = body.find("]]")?;
        let name = unquote_key(body[..end].trim())?;
        let rest = body[end + 2..].trim_start();
        return (!name.is_empty() && (rest.is_empty() || rest.starts_with('#'))).then_some(name);
    }
    let body = &trimmed[1..];
    let end = body.find(']')?;
    let name = unquote_key(body[..end].trim())?;
    let rest = body[end + 1..].trim_start();
    (!name.is_empty() && (rest.is_empty() || rest.starts_with('#'))).then_some(name)
}

fn unquote_key(text: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let table: toml::Table = format!("{text} = 0").parse().ok()?;
    if table.len() != 1 {
        return None;
    }
    let (key, value) = table.iter().next()?;
    value.as_integer().filter(|value| *value == 0)?;
    Some(key.clone())
}

fn section_key_name(segments: &[String]) -> Option<&'static str> {
    if segments.len() != 1 {
        return None;
    }
    match segments[0].as_str() {
        "app_id" => Some("app_id"),
        "app_secret" => Some("app_secret"),
        _ => None,
    }
}

fn dotted_key_name(segments: &[String]) -> Option<&'static str> {
    if segments.len() != 2 || segments[0] != "feishu" {
        return None;
    }
    match segments[1].as_str() {
        "app_id" => Some("app_id"),
        "app_secret" => Some("app_secret"),
        _ => None,
    }
}

struct AssignmentSpan {
    segments: Vec<String>,
    start: usize,
    end: usize,
    value_start: usize,
}

fn assignment_spans(lines: &[String], region_start: usize, region_end: usize) -> Vec<AssignmentSpan> {
    let mut spans = Vec::new();
    let mut idx = region_start;
    while idx < region_end {
        let (body, _) = split_eol(&lines[idx]);
        let trimmed = body.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('[') {
            idx += 1;
            continue;
        }
        let Some((segments, value_start)) = parse_assignment(body) else {
            idx += 1;
            continue;
        };
        let end = multiline_value_end(lines, idx, value_start).min(region_end.saturating_sub(1));
        spans.push(AssignmentSpan {
            segments,
            start: idx,
            end,
            value_start,
        });
        idx = end + 1;
    }
    spans
}

fn parse_assignment(body: &str) -> Option<(Vec<String>, usize)> {
    let eq = find_unquoted_eq(body)?;
    let segments = split_dotted_key(&body[..eq])?;
    Some((segments, eq + 1))
}

fn find_unquoted_eq(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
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
                b'=' => return Some(idx),
                _ => {}
            }
        }
    }
    None
}

fn split_dotted_key(text: &str) -> Option<Vec<String>> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let bytes = text.as_bytes();
    let mut idx = 0;
    let mut in_basic = false;
    let mut in_literal = false;
    let mut escaped = false;
    while idx < bytes.len() {
        let byte = bytes[idx];
        if in_basic {
            if escaped {
                current.push(byte as char);
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_basic = false;
                current.push('"');
            } else {
                current.push(byte as char);
            }
        } else if in_literal {
            current.push(byte as char);
            if byte == b'\'' {
                in_literal = false;
            }
        } else {
            match byte {
                b'"' => {
                    in_basic = true;
                    current.push('"');
                }
                b'\'' => {
                    in_literal = true;
                    current.push('\'');
                }
                b'.' => {
                    push_key_segment(&mut segments, &mut current)?;
                }
                b' ' | b'\t' => {}
                _ => current.push(byte as char),
            }
        }
        idx += 1;
    }
    push_key_segment(&mut segments, &mut current)?;
    Some(segments)
}

fn push_key_segment(segments: &mut Vec<String>, current: &mut String) -> Option<()> {
    let segment = unquote_key(current.trim())?;
    if segment.is_empty() {
        return None;
    }
    segments.push(segment);
    current.clear();
    Some(())
}

fn multiline_value_end(lines: &[String], start: usize, value_start: usize) -> usize {
    let (body, _) = split_eol(&lines[start]);
    let value = body[value_start..].trim_start();
    if let Some(rest) = value.strip_prefix("\"\"\"") {
        if find_triple_basic(rest).is_some() {
            return start;
        }
        for (idx, line) in lines.iter().enumerate().skip(start + 1) {
            let (line, _) = split_eol(line);
            if find_triple_basic(line).is_some() {
                return idx;
            }
        }
    } else if let Some(rest) = value.strip_prefix("'''") {
        if rest.contains("'''") {
            return start;
        }
        for (idx, line) in lines.iter().enumerate().skip(start + 1) {
            let (line, _) = split_eol(line);
            if line.contains("'''") {
                return idx;
            }
        }
    }
    start
}

/// Index of the first unescaped `"""` in `text`.
fn find_triple_basic(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut idx = 0;
    while idx + 3 <= bytes.len() {
        if bytes[idx] == b'\\' {
            idx += 2;
            continue;
        }
        if bytes[idx] == b'"' && bytes[idx + 1] == b'"' && bytes[idx + 2] == b'"' {
            return Some(idx);
        }
        idx += 1;
    }
    None
}

fn replacement_line(lines: &[String], span: &AssignmentSpan, key: &str, value: &str) -> String {
    let (body, _) = split_eol(&lines[span.start]);
    let indent_len = body.len() - body.trim_start().len();
    let indent = &body[..indent_len];
    let comment = assignment_comment(lines, span);
    let mut line = format!("{indent}{key} = {}", toml_string(value));
    if let Some(comment) = comment {
        line.push(' ');
        line.push_str(&comment);
    }
    line
}

fn assignment_comment(lines: &[String], span: &AssignmentSpan) -> Option<String> {
    let (start_body, _) = split_eol(&lines[span.start]);
    let value = &start_body[span.value_start..];
    let trimmed = value.trim_start();
    if span.end != span.start {
        let (end_body, _) = split_eol(&lines[span.end]);
        return if trimmed.starts_with("\"\"\"") {
            let close = find_triple_basic(end_body)?;
            comment_after(end_body, close + 3)
        } else if trimmed.starts_with("'''") {
            let close = end_body.find("'''")?;
            comment_after(end_body, close + 3)
        } else {
            trailing_comment(end_body).map(str::to_string)
        };
    }
    let offset = span.value_start + (value.len() - trimmed.len());
    for (delimiter, literal) in [("\"\"\"", false), ("'''", true)] {
        if let Some(rest) = trimmed.strip_prefix(delimiter) {
            let close = if literal {
                rest.find(delimiter)
            } else {
                find_triple_basic(rest)
            }?;
            return comment_after(start_body, offset + 3 + close + 3);
        }
    }
    trailing_comment(start_body).map(str::to_string)
}

fn comment_after(body: &str, index: usize) -> Option<String> {
    let rest = body.get(index..)?.trim_start();
    rest.starts_with('#').then(|| rest.trim().to_string())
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

fn replace_target(path: &Path) -> PathBuf {
    canonical_config_target(path)
}

/// The config file's canonical identity, used by both credential writes and
/// setup locks so `./cola.toml`, an absolute path, or a symlink to the same
/// file share one lock and one write target. An existing file canonicalizes
/// itself (resolving symlinks); a not-yet-existing file canonicalizes its
/// parent (or nearest existing ancestor) and re-attaches the remaining path.
fn canonical_config_target(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return crate::paths::plain_path(canonical);
    }
    let absolute = lexical_absolute(path);
    canonicalize_with_missing_tail(&absolute)
}

fn lexical_absolute(path: &Path) -> PathBuf {
    use std::path::Component;

    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
        }
    }
    normalized
}

fn canonicalize_with_missing_tail(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        // Append the missing tail to the still-verbatim canonical ancestor,
        // then normalize the whole path: a missing component such as `folder.`
        // must keep the verbatim spelling rather than becoming a reinterpreted
        // Win32 path.
        if let Ok(mut canonical) = std::fs::canonicalize(current) {
            for part in missing.iter().rev() {
                canonical.push(part);
            }
            return crate::paths::plain_path(canonical);
        }
        let Some(name) = current.file_name() else {
            return path.to_path_buf();
        };
        missing.push(name.to_os_string());
        match current.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => current = parent,
            _ => return path.to_path_buf(),
        }
    }
}

/// Resolve the Access List path from the config file's `[bridge] access_file`,
/// falling back to the home layout's default when the key is absent, and
/// anchoring a relative value at the config file's directory.
pub(crate) fn access_file_path(config_path: &Path, home: &Path) -> PathBuf {
    let fallback = crate::state::StateLayout::for_home(home).access_file();
    let configured = std::fs::read_to_string(config_path)
        .ok()
        .and_then(|content| content.parse::<toml::Table>().ok())
        .and_then(|table| {
            table
                .get("bridge")
                .and_then(|bridge| bridge.get("access_file"))
                .and_then(|value| value.as_str())
                .filter(|path| !path.trim().is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or(fallback);
    crate::config::resolve_access_file_path(config_path, &configured, Some(home))
}
