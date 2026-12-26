//! Direct tests for the shared `bridge.default_client` config writer (#1554).

use crate::config::{ClientKind, Config};
use crate::setup::default_client::{DefaultClientSource, write_bridge_default_client_with};

const FEISHU: &str = "[feishu]\napp_id = \"a\"\napp_secret = \"s\"\n";

fn write_bridge_default_client(
    path: &std::path::Path,
    target_id: &str,
    expected_kind: ClientKind,
) -> anyhow::Result<()> {
    let written = write_bridge_default_client_with(path, target_id, expected_kind, |content| {
        Ok(DefaultClientSource::Write(content.to_string()))
    })?;
    assert!(written, "the identity preparation always writes on success");
    Ok(())
}

fn codex_client(id: &str) -> String {
    format!("\n[clients.{id}]\nkind = \"codex\"\n")
}

fn assert_codex_target(path: &std::path::Path) -> Config {
    let cfg: Config = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(cfg.bridge.default_client.as_deref(), Some("ada"));
    let active = cfg.active_client().unwrap();
    assert_eq!(active.id, "ada");
    assert_eq!(active.kind, ClientKind::Codex);
    cfg
}

#[test]
fn default_client_writer_updates_every_toml_shape_without_disturbing_the_rest() {
    let dir = tempfile::tempdir().unwrap();

    // [bridge] table: inserts next to the other bridge keys, preserving comments.
    let table = dir.path().join("table.toml");
    let original = format!(
        "# head\n{FEISHU}{}\n[notes]\nkeep = \"yes\" # n\n\n[bridge]\nlog_days = 5 # keep\n",
        codex_client("ada")
    );
    std::fs::write(&table, &original).unwrap();
    write_bridge_default_client(&table, "ada", ClientKind::Codex).unwrap();
    let updated = std::fs::read_to_string(&table).unwrap();
    assert_eq!(
        updated,
        original.replace("[bridge]\n", "[bridge]\ndefault_client = \"ada\"\n")
    );
    let cfg = assert_codex_target(&table);
    assert_eq!(cfg.bridge.log_days, 5);
    assert!(updated.contains("# head"), "{updated}");
    assert!(updated.contains("[notes]\nkeep = \"yes\" # n"), "{updated}");
    assert!(updated.contains("log_days = 5 # keep"), "{updated}");

    // inline `bridge = { ... }`: appends into the inline table, preserving the comment.
    let inline = dir.path().join("inline.toml");
    let original = format!(
        "# head\nbridge = {{ log_days = 4 }} # keep\n{FEISHU}{}\n[notes]\nkeep = \"yes\"\n",
        codex_client("ada")
    );
    std::fs::write(&inline, &original).unwrap();
    write_bridge_default_client(&inline, "ada", ClientKind::Codex).unwrap();
    let updated = std::fs::read_to_string(&inline).unwrap();
    assert_eq!(
        updated,
        original.replace(
            "bridge = { log_days = 4 }",
            "bridge = { log_days = 4, default_client = \"ada\" }"
        )
    );
    let cfg = assert_codex_target(&inline);
    assert_eq!(cfg.bridge.log_days, 4);

    // top-level dotted key: replaces only the value and keeps the trailing comment.
    let dotted = dir.path().join("dotted.toml");
    let original = format!(
        "# head\nbridge.default_client = \"default\" # keep\nbridge.log_days = 6\n{FEISHU}{}\n",
        codex_client("ada")
    );
    std::fs::write(&dotted, &original).unwrap();
    write_bridge_default_client(&dotted, "ada", ClientKind::Codex).unwrap();
    let updated = std::fs::read_to_string(&dotted).unwrap();
    assert_eq!(
        updated,
        original.replace(
            "bridge.default_client = \"default\"",
            "bridge.default_client = \"ada\""
        )
    );
    let cfg = assert_codex_target(&dotted);
    assert_eq!(cfg.bridge.log_days, 6);

    // top-level dotted key absent beside another bridge key: inserts it there.
    let dotted_absent = dir.path().join("dotted-absent.toml");
    let original = format!("bridge.log_days = 7 # keep\n{FEISHU}{}\n", codex_client("ada"));
    std::fs::write(&dotted_absent, &original).unwrap();
    write_bridge_default_client(&dotted_absent, "ada", ClientKind::Codex).unwrap();
    let updated = std::fs::read_to_string(&dotted_absent).unwrap();
    assert_eq!(
        updated,
        original.replace(
            "bridge.log_days = 7 # keep\n",
            "bridge.log_days = 7 # keep\nbridge.default_client = \"ada\"\n"
        )
    );
    let cfg = assert_codex_target(&dotted_absent);
    assert_eq!(cfg.bridge.log_days, 7);

    // absent bridge key and table: appends an explicit block without touching the rest.
    let absent = dir.path().join("absent.toml");
    let original = format!("# head\n{FEISHU}{}", codex_client("ada"));
    std::fs::write(&absent, &original).unwrap();
    write_bridge_default_client(&absent, "ada", ClientKind::Codex).unwrap();
    let updated = std::fs::read_to_string(&absent).unwrap();
    assert!(updated.starts_with(&original), "{updated}");
    assert!(
        updated.ends_with("[bridge]\ndefault_client = \"ada\"\n"),
        "{updated}"
    );
    assert_codex_target(&absent);
}

#[test]
fn default_client_writer_writes_explicit_default_for_the_implicit_opencode_client() {
    let dir = tempfile::tempdir().unwrap();
    let shapes = [
        (
            "table",
            format!(
                "# head\n{FEISHU}\n[clients.ada]\nkind = \"codex\"\n\n[bridge]\ndefault_client = \"ada\" # keep\nlog_days = 5\n"
            ),
        ),
        (
            "inline",
            format!(
                "bridge = {{ default_client = \"ada\", log_days = 4 }} # keep\n{FEISHU}\n[clients.ada]\nkind = \"codex\"\n"
            ),
        ),
        (
            "dotted",
            format!(
                "bridge.default_client = \"ada\" # keep\nbridge.log_days = 6\n{FEISHU}\n[clients.ada]\nkind = \"codex\"\n"
            ),
        ),
        ("absent", format!("{FEISHU}\n[clients.ada]\nkind = \"codex\"\n")),
    ];
    for (name, original) in shapes {
        let path = dir.path().join(format!("{name}.toml"));
        std::fs::write(&path, &original).unwrap();

        write_bridge_default_client(&path, "default", ClientKind::Opencode).unwrap();

        let updated = std::fs::read_to_string(&path).unwrap();
        assert!(
            updated.contains("default_client = \"default\""),
            "{name}: the implicit client is written explicitly: {updated}"
        );
        let cfg: Config = toml::from_str(&updated).unwrap();
        assert_eq!(cfg.bridge.default_client.as_deref(), Some("default"), "{name}");
        let active = cfg.active_client().unwrap();
        assert_eq!(active.id, "default", "{name}");
        assert_eq!(active.kind, ClientKind::Opencode, "{name}");
        assert!(
            updated.contains("# head") || !original.contains("# head"),
            "{name}: {updated}"
        );
    }
}

#[test]
fn default_client_writer_preserves_crlf_comments_and_multiline_string_lookalikes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("crlf.toml");
    let original = format!(
        "# keep head\r\n{}\r\n[notes]\r\nexample = \"\"\"\r\n[bridge]\r\n\"\"\" # note\r\n\r\n[clients.ada]\r\nkind = \"codex\"\r\n",
        FEISHU.replace('\n', "\r\n")
    );
    std::fs::write(&path, &original).unwrap();

    write_bridge_default_client(&path, "ada", ClientKind::Codex).unwrap();

    let updated = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        updated.matches("\r\n").count(),
        updated.matches('\n').count(),
        "every line ending stays CRLF: {updated:?}"
    );
    assert!(updated.starts_with("# keep head\r\n"), "{updated:?}");
    assert!(updated.contains("# note\r\n"), "{updated:?}");
    let raw: toml::Value = toml::from_str(&updated).unwrap();
    assert_eq!(
        raw["notes"]["example"].as_str(),
        Some("[bridge]\r\n"),
        "the lookalike inside the multiline string is preserved"
    );
    assert_eq!(
        updated.matches("[bridge]").count(),
        2,
        "the string lookalike and the real table both remain: {updated}"
    );
    assert_codex_target(&path);
}

#[cfg(unix)]
#[test]
fn default_client_writer_uses_0600_and_leaves_no_backup_or_temp_file() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cola.toml");
    std::fs::write(
        &path,
        format!(
            "# head\n{FEISHU}{}\n[bridge]\nlog_days = 5\n",
            codex_client("ada")
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

    write_bridge_default_client(&path, "ada", ClientKind::Codex).unwrap();

    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "the replaced config is owner-only");
    let names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        vec!["cola.toml".to_string()],
        "no backup or temp file is kept: {names:?}"
    );
    assert_codex_target(&path);
}

#[test]
fn default_client_writer_refuses_validation_failures_leaving_the_original_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        (
            "wrong-kind.toml",
            "ada",
            ClientKind::Codex,
            format!("{FEISHU}\n[clients.ada]\nkind = \"opencode\"\n"),
        ),
        (
            "unknown-target.toml",
            "ghost",
            ClientKind::Opencode,
            format!("{FEISHU}\n"),
        ),
        (
            "structural-error.toml",
            "ada",
            ClientKind::Codex,
            format!("{FEISHU}\n[clients.ada]\nkind = \"codex\"\nunknown_key = 1\n"),
        ),
        (
            "malformed.toml",
            "ada",
            ClientKind::Codex,
            "[feishu\napp_id = ???\n".to_string(),
        ),
    ];
    for (name, target, kind, original) in cases {
        let path = dir.path().join(name);
        std::fs::write(&path, &original).unwrap();

        let error =
            write_bridge_default_client(&path, target, kind).expect_err("the candidate must not validate");
        assert!(
            error.to_string().contains("cola config validate"),
            "{name}: {error}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            original,
            "{name}: validation failure leaves the file untouched"
        );
    }
}

#[test]
fn default_client_writer_preserves_a_concurrent_edit_through_its_retry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cola.toml");
    let original = format!("{FEISHU}{}\n[bridge]\nlog_days = 5\n", codex_client("ada"));
    std::fs::write(&path, &original).unwrap();
    let external = original.replace("log_days = 5", "log_days = 9 # external edit");
    let mut calls = 0;

    let written = write_bridge_default_client_with(&path, "ada", ClientKind::Codex, |content| {
        calls += 1;
        if calls == 1 {
            std::fs::write(&path, &external).unwrap();
        }
        Ok(DefaultClientSource::Write(content.to_string()))
    })
    .unwrap();

    assert!(written, "the retry lands once the source settles");
    assert_eq!(calls, 2, "one refused attempt, then the settled source");
    let updated = std::fs::read_to_string(&path).unwrap();
    assert!(
        updated.contains("log_days = 9 # external edit"),
        "the concurrent edit is preserved: {updated}"
    );
    assert!(updated.contains("default_client = \"ada\""), "{updated}");
    assert_codex_target(&path);
}

#[test]
fn default_client_writer_refuses_a_source_that_keeps_changing_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cola.toml");
    let original = format!("{FEISHU}{}\n", codex_client("ada"));
    std::fs::write(&path, &original).unwrap();
    let mut calls = 0;

    let error = write_bridge_default_client_with(&path, "ada", ClientKind::Codex, |content| {
        calls += 1;
        let external = format!("{content}# external {calls}\n");
        std::fs::write(&path, &external).unwrap();
        Ok(DefaultClientSource::Write(content.to_string()))
    })
    .unwrap_err();

    assert_eq!(calls, 4, "the retry is bounded");
    assert!(
        error.to_string().contains("持续修改"),
        "the refusal names the persistent change: {error}"
    );
    let remaining = std::fs::read_to_string(&path).unwrap();
    assert!(
        remaining.starts_with(&original),
        "the writer never overwrote the concurrent content: {remaining}"
    );
    assert!(
        !remaining.contains("default_client"),
        "no partial default_client write landed: {remaining}"
    );
    assert!(remaining.contains("# external 4"), "{remaining}");
}

#[test]
fn default_client_writer_skips_when_preparation_reports_no_write_needed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cola.toml");
    let original = format!("{FEISHU}{}\n", codex_client("ada"));
    std::fs::write(&path, &original).unwrap();

    let written =
        write_bridge_default_client_with(&path, "ada", ClientKind::Codex, |_| Ok(DefaultClientSource::Skip))
            .unwrap();

    assert!(!written);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
}
