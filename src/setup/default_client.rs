//! Shared comment/format-preserving writer for `bridge.default_client`.
//!
//! `cola setup`'s minimal scaffold and the `/client` switch both rewrite only
//! this one key (ADR-0145). The writer reuses setup's textual edit and atomic
//! source-unchanged replacement, re-validates the merged candidate through
//! `Config` and `Config::active_client()` before writing, and leaves the
//! original bytes untouched when validation fails or the source keeps changing.

use std::io::ErrorKind;
use std::path::Path;

use crate::config::{ActiveClient, ClientKind, Config};

use super::config::{merge_refusal_message, write_if_source_unchanged};
use super::merge_bridge_default_client;

/// What a preparation step hands to [`write_bridge_default_client_with`].
pub(crate) enum DefaultClientSource {
    /// The source text (carrying any setup scaffold) to merge the key into.
    Write(String),
    /// The current file no longer needs this write; leave it untouched.
    Skip,
}

/// Rewrite only `bridge.default_client` in `path` to `target_id`, then verify
/// the candidate resolves its active Agent Client to exactly `target_id` with
/// `expected_kind`. Writes atomically with 0600 permissions and leaves no
/// backup; validation failure or persistent concurrent edits leave the
/// original bytes untouched.
///
/// The `/client` flow pairs [`prepare_bridge_default_client`] with
/// [`commit_prepared_default_client`] instead, so its target Preflight runs
/// on the exact bytes the commit checks; this identity form stays the shared
/// writer contract exercised directly by the setup writer tests.
#[allow(dead_code)]
pub(crate) fn write_bridge_default_client(
    path: &Path,
    target_id: &str,
    expected_kind: ClientKind,
) -> anyhow::Result<()> {
    let written = write_bridge_default_client_with(path, target_id, expected_kind, |content| {
        Ok(DefaultClientSource::Write(content.to_string()))
    })?;
    debug_assert!(written, "the identity preparation always writes on success");
    Ok(())
}

/// The shared retry loop behind [`write_bridge_default_client`]. `prepare`
/// lets `cola setup` add its `[clients.codex]` scaffold to the freshly read
/// source before the `default_client` merge; returning [`DefaultClientSource::Skip`]
/// means a concurrent change made the scaffold unnecessary, so nothing is
/// written.
pub(crate) fn write_bridge_default_client_with(
    path: &Path,
    target_id: &str,
    expected_kind: ClientKind,
    mut prepare: impl FnMut(&str) -> anyhow::Result<DefaultClientSource>,
) -> anyhow::Result<bool> {
    for _ in 0..4 {
        let content = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                anyhow::bail!("配置文件 {} 不存在", path.display())
            }
            Err(error) => anyhow::bail!("读取配置 {} 失败：{error}", path.display()),
        };
        let source = match prepare(&content)? {
            DefaultClientSource::Write(source) => source,
            DefaultClientSource::Skip => return Ok(false),
        };
        let candidate = merge_bridge_default_client(&source, target_id).ok_or_else(|| {
            anyhow::anyhow!(merge_refusal_message(
                path,
                "无法安全写入 `bridge.default_client`"
            ))
        })?;
        validate_candidate(path, &candidate, target_id, expected_kind)?;
        if write_if_source_unchanged(path, Some(&content), candidate.as_bytes())? {
            return Ok(true);
        }
    }
    anyhow::bail!(
        "配置文件 {} 在写入期间被其他进程持续修改；为避免覆盖，本次未改写配置，请稍后重试。",
        path.display()
    )
}

/// Apply the shared textual `bridge.default_client` rewrite to `content`,
/// parse the full candidate and require `Config::active_client()` to resolve
/// to `target_id`, without writing. Returns the candidate text alongside the
/// parsed config and resolved client so the `/client` flow can run its target
/// Preflight on the exact bytes it commits.
pub(crate) fn prepare_bridge_default_client(
    path: &Path,
    content: &str,
    target_id: &str,
) -> anyhow::Result<(String, Config, ActiveClient)> {
    let candidate = merge_bridge_default_client(content, target_id).ok_or_else(|| {
        anyhow::anyhow!(merge_refusal_message(
            path,
            "无法安全写入 `bridge.default_client`"
        ))
    })?;
    let (cfg, active) = parse_and_resolve_candidate(path, &candidate)?;
    if active.id != target_id {
        anyhow::bail!(
            "{}",
            merge_refusal_message(
                path,
                &format!(
                    "合并后的配置解析为活动客户端 `{}`（kind = {}），不是目标 `{target_id}`；未改写该文件",
                    active.id,
                    active.kind.as_str()
                )
            )
        );
    }
    Ok((candidate, cfg, active))
}

/// Commit a pre-Preflighted candidate atomically only while `source` is still
/// the file's exact bytes. `false` means the source changed and the caller
/// must re-read and re-run the full validation/Preflight before retrying, so a
/// commit never lands on bytes whose Preflight was not run.
pub(crate) fn commit_prepared_default_client(
    path: &Path,
    source: &str,
    candidate: &str,
) -> anyhow::Result<bool> {
    write_if_source_unchanged(path, Some(source), candidate.as_bytes())
}

fn parse_and_resolve_candidate(path: &Path, candidate: &str) -> anyhow::Result<(Config, ActiveClient)> {
    let cfg: Config = toml::from_str(candidate).map_err(|error: toml::de::Error| {
        anyhow::anyhow!(merge_refusal_message(
            path,
            &format!("合并后的配置校验失败：{}", error.message())
        ))
    })?;
    let active = cfg.active_client().map_err(|error| {
        anyhow::anyhow!(merge_refusal_message(
            path,
            &format!("合并后的配置无法解析活动 Agent 客户端：{error}")
        ))
    })?;
    Ok((cfg, active))
}

fn validate_candidate(
    path: &Path,
    candidate: &str,
    target_id: &str,
    expected_kind: ClientKind,
) -> anyhow::Result<()> {
    let (_, active) = parse_and_resolve_candidate(path, candidate)?;
    if active.id != target_id || active.kind != expected_kind {
        anyhow::bail!(
            "{}",
            merge_refusal_message(
                path,
                &format!(
                    "合并后的配置解析为活动客户端 `{}`（kind = {}），不是目标 `{target_id}`（kind = {}）；未改写该文件",
                    active.id,
                    active.kind.as_str(),
                    expected_kind.as_str()
                )
            )
        );
    }
    Ok(())
}
