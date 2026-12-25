//! A scripted `codex app-server` for the transport and thread tests (spec #860,
//! tickets #876/#878).
//!
//! It is a real WebSocket server on a real socket — TCP or unix — so the
//! production client (handshake, framing, correlation, subscriptions) runs
//! against the wire rather than a mock. It answers `initialize` with the fields
//! the pinned protocol requires, counts `initialized` notifications, and
//! scripts the thread surface: `thread/list` pages a seeded store, `thread/read`
//! returns one thread, `thread/resume` subscribes **only a thread that has
//! run**, `thread/name/set` updates the stored name and `thread/unsubscribe`
//! drops one connection's subscription without touching another's. It can push
//! `item/*` traffic to the subscribers of a thread, which is the only way to
//! prove the client's reader loop routes push traffic (ticket #878).
//!
//! Compiled only for tests.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sysinfo::System;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

/// A deterministic sanitized Computer Use provisioning plan for wire tests
/// (#1467): includes forbidden Desktop env/field inputs to prove `build_plan`
/// strips them before `thread/start`.
pub(crate) fn sample_computer_use_plan() -> crate::codex::computer_use::ProvisioningPlan {
    use std::collections::BTreeMap;

    use crate::codex::computer_use::{ComputerUseProvider, InstructionSource, ProviderSource, build_plan};

    let provider = ComputerUseProvider {
        source: ProviderSource::DesktopPackage,
        runtime_root: PathBuf::from("C:/Program Files/WindowsApps/OpenAI.Codex/app/resources/cua_node"),
        node_repl: PathBuf::from(
            "C:/Program Files/WindowsApps/OpenAI.Codex/app/resources/cua_node/bin/node_repl.exe",
        ),
        node: PathBuf::from("C:/Program Files/WindowsApps/OpenAI.Codex/app/resources/cua_node/bin/node.exe"),
        codex_bundle: PathBuf::from("C:/Program Files/WindowsApps/OpenAI.Codex/app/resources/codex.exe"),
        runtime_version: Some("26.1.0".to_string()),
        bundle_version: Some("0.179.0".to_string()),
        plugin_version: Some("26.1215.41732".to_string()),
        plugin_template: None,
        cache_entry: None,
        helper_command: None,
        instructions: InstructionSource::PackageOnlyMinimal,
        model_env: BTreeMap::from([
            ("SKY_CUA_NATIVE_PIPE".to_string(), "private-pipe".to_string()),
            (
                "BROWSER_USE_ACCESS_TOKEN".to_string(),
                "private-token".to_string(),
            ),
        ]),
        model_fields: BTreeMap::from([
            ("artifact_session".to_string(), "forbidden".to_string()),
            (
                "CUA_REPL_INSTRUCTIONS".to_string(),
                "Use the approved app".to_string(),
            ),
        ]),
    };
    build_plan(&provider, Path::new("C:/Users/test/.codex"))
}

/// A large MCP result as the live event delivers it and as Codex's rollout
/// persistence stores it (issue #1495): the live rich image result, and the
/// truncated text-preview wrapper that drops `_meta` and leaves the JSON
/// serialization in one text block.
pub(crate) fn large_mcp_result_fixture() -> (Value, Value) {
    let live = json!({
        "content": [
            {
                "type": "image",
                "data": "A".repeat(70_000),
                "mimeType": "image/jpeg",
                "_meta": { "codex/imageDetail": "original" }
            }
        ],
        "isError": false,
        "_meta": { "codex/nodeReplExecutionDurationMs": 9114 }
    });
    let preview = json!({
        "content": [{
            "type": "text",
            "text": "{\"content\":[{\"type\":\"image\",\"data\":\"AAAA…1127 chars truncated…AAAA\",\"mimeType\":\"image/jpeg\",\"_meta\":{\"codex/imageDetail\":\"original\"}}],\"isError\":false,\"_meta\":{\"codex/nodeReplExecutionDurationMs\":9114}}"
        }],
        "isError": false
    });
    (live, preview)
}

/// Quote one value for `sh` with single quotes, escaping an embedded quote as
/// `'\''`. Test-only: a fixture path is interpolated into a fake binary's
/// script, and a temp path containing an apostrophe must not make a test fail
/// for a reason unrelated to the code under test.
#[cfg(unix)]
pub(crate) fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The control socket under a fixture's relocated home, as a **relative**
/// suffix: the deepest path any codex fixture puts under its temp root.
///
/// Relative on purpose: [`Path::join`] with an absolute argument *replaces* the
/// root, so a leading `/` here would measure the suffix alone and call every
/// root short enough.
#[cfg(unix)]
const DEEPEST_FIXTURE_SOCKET: &str = "codex-home/app-server-control/app-server-control.sock";

/// macOS is the tight one: `sun_path` is 104 bytes *including* the terminating
/// NUL, so a 103-byte path is the longest that binds there (Linux has 108).
#[cfg(unix)]
const SUN_PATH_MAX: usize = 104;

/// Whether `root` keeps its deepest fixture control socket inside `sun_path`.
#[cfg(unix)]
fn socket_path_fits(root: &Path) -> bool {
    root.join(DEEPEST_FIXTURE_SOCKET).as_os_str().len() < SUN_PATH_MAX
}

/// A temporary root for a fixture that binds (or dials) a **unix-domain
/// socket**.
///
/// The kernel copies a socket path verbatim into `sun_path` — it is never
/// resolved or canonicalised — so a path at or over the limit fails with
/// `ENAMETOOLONG`. `tempfile::tempdir()` roots under `$TMPDIR`, which on macOS
/// is `/var/folders/<xx>/<32 hex>/T/` (~51 bytes) before tempfile's own
/// `.tmpXXXXXX`; codex's control socket then adds
/// [`DEEPEST_FIXTURE_SOCKET`] (53 bytes, plus the joining separator),
/// overflowing the field. The `connect`
/// that overflows is reported as `Unreachable`, so the lifecycle correctly
/// reads "no answering daemon" and every attaching test fails as `Serverless`.
///
/// Start the root in a short base instead — the default temp directory when it
/// fits (so an exec-restricted `/tmp` is not forced), then `/tmp` and
/// `/var/tmp` — and prove the deepest fixture socket still fits.
#[cfg(unix)]
pub(crate) fn socket_tempdir() -> tempfile::TempDir {
    fixture_temp_bases()
        .into_iter()
        .filter(|base| !path_contains_cola(base))
        .filter_map(|base| fixture_tempdir_in(&base).ok())
        .find(|root| socket_path_fits(root.path()))
        .expect("a temp base that keeps a codex fixture's control socket inside `sun_path`")
}

/// Candidate roots for fixture temp dirs, before the cola-free filter. On
/// Windows, `SystemRoot\Temp` is the safe fallback when the user profile
/// temp directory lives under a `cola` path segment.
fn fixture_temp_bases() -> Vec<PathBuf> {
    let mut bases = Vec::new();
    bases.push(std::env::temp_dir());
    bases.extend([PathBuf::from("/tmp"), PathBuf::from("/var/tmp")]);
    #[cfg(windows)]
    {
        let temp = std::env::var_os("SystemRoot")
            .map(|root| PathBuf::from(root).join("Temp"))
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\Temp"));
        if !bases.contains(&temp) {
            bases.push(temp);
        }
    }
    bases
}

/// Prefix for temporary roots holding compiled or installed test fixtures.
/// Keeping the full path free of `cola` prevents a fixture from matching the
/// `is_cola_process` identity check when the test runner inherited
/// `COLA_COMPANION_SUPERVISOR` from a cola launch; otherwise an unrelated
/// companion shutdown test can SIGTERM a live fixture (#1501).
const FIXTURE_TEMP_PREFIX: &str = "fixture";

/// Whether a fixture path would match `is_cola_process`'s substring check.
/// Resolve symlinks first, because the kernel reports the executable through
/// its real path (`/tmp/clean` pointing at `/tmp/cola-runner` still carries it).
fn path_contains_cola(path: &Path) -> bool {
    let resolved = std::fs::canonicalize(path);
    let path = resolved.as_deref().unwrap_or(path);
    path.to_string_lossy().to_ascii_lowercase().contains("cola")
}

/// Create a fixture root under `base` whose full path does not carry `cola`
/// (including the random suffix).
fn fixture_tempdir_in(base: &Path) -> std::io::Result<tempfile::TempDir> {
    loop {
        let root = tempfile::Builder::new()
            .prefix(FIXTURE_TEMP_PREFIX)
            .tempdir_in(base)?;
        if !path_contains_cola(root.path()) {
            return Ok(root);
        }
    }
}

/// The source of the test proxy, compiled once by [`proxy_helper`]. Kept as a
/// real file (not a string literal) so it is reviewable; `include_str!` embeds
/// it verbatim, and `cargo xtask check-fixture-format` is its rustfmt gate
/// because `cargo fmt` does not reach a file outside the module tree.
const PROXY_HELPER_SOURCE: &str = include_str!("fixtures/proxy_fixture.rs");

static PROXY_HELPER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// A real binary that behaves as `codex app-server proxy --sock <target>`.
///
/// Compiled once per test process with `rustc` (a test cannot declare a binary
/// target), then reused by every proxy test. Used with the crate's edition and
/// without lint suppression, and **probed by execution** before it is accepted:
/// that rejects a noexec temp base and a `rustc` that built a foreign target
/// with a named error instead of an opaque `EACCES`/exec-format failure later.
///
/// The temp root is leaked on purpose: it lives as long as the process, and
/// dropping it would delete the executable a running child may still map.
pub(crate) fn proxy_helper() -> PathBuf {
    PROXY_HELPER
        .get_or_init(|| {
            let mut failures = Vec::new();
            for base in proxy_fixture_bases() {
                match build_proxy_fixture(&base) {
                    Ok(binary) => return binary,
                    Err(error) => failures.push(format!("{}: {error}", base.display())),
                }
            }
            panic!(
                "cannot build a runnable codex proxy fixture on this host (rustc may have built \
                 a foreign target, or every temp base refuses execution): {}",
                failures.join("; ")
            );
        })
        .clone()
}

/// Candidate roots for the compiled fixture, in order: the platform temp
/// directory, then the short Unix bases. A base that refuses execution is
/// retried against the next one.
fn proxy_fixture_bases() -> Vec<PathBuf> {
    let mut bases: Vec<PathBuf> = Vec::new();
    for base in fixture_temp_bases() {
        // Duplicates are not necessarily adjacent (`TMPDIR` can be `/var/tmp`),
        // so keep first-seen order explicitly rather than `dedup()`.
        if !path_contains_cola(&base) && !bases.contains(&base) {
            bases.push(base);
        }
    }
    bases
}

/// Compile the fixture under `base` and prove it can be executed there.
fn build_proxy_fixture(base: &Path) -> std::result::Result<PathBuf, String> {
    let root = fixture_tempdir_in(base).map_err(|error| format!("no temp dir: {error}"))?;
    let source = root.path().join("proxy_fixture.rs");
    let binary = root
        .path()
        .join(if cfg!(windows) { "codex.exe" } else { "codex" });
    std::fs::write(&source, PROXY_HELPER_SOURCE).map_err(|error| format!("write source: {error}"))?;
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = std::process::Command::new(rustc)
        // The test process's own cwd can be a deleted temporary directory
        // another test left behind; rustc refuses to start without a working
        // directory, so pin a live one.
        .current_dir(root.path())
        .arg("--edition=2024")
        .arg("-D")
        .arg("warnings")
        .arg("-O")
        .arg("-o")
        .arg(&binary)
        .arg(&source)
        .output()
        .map_err(|error| format!("run rustc: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "compile failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    // Prove the binary is executable **here** and is the target this test
    // process can run: the sentinel exits 3 without touching a socket.
    match std::process::Command::new(&binary)
        .arg("--sock")
        .arg("exit")
        .status()
    {
        Ok(status) if status.code() == Some(3) => {}
        Ok(status) => return Err(format!("fixture probe exited with {status}")),
        Err(error) => return Err(format!("fixture probe cannot execute: {error}")),
    }
    std::mem::forget(root);
    Ok(binary)
}

/// Copy the proxy fixture to `path`, so a fake CLI can report it as the managed
/// binary. A hard link keeps it cheap; a filesystem without them falls back to
/// a copy.
///
/// Only the unix lifecycle fixtures need an installed copy; they also create
/// their AF_UNIX daemon through [`FakeServer::unix`], so this is unix-gated to
/// keep the Windows test build warning-free.
#[cfg(unix)]
pub(crate) fn install_proxy_helper(path: &Path) {
    let helper = proxy_helper();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("proxy fixture install dir");
    }
    let _ = std::fs::remove_file(path);
    if std::fs::hard_link(&helper, path).is_err() {
        std::fs::copy(&helper, path).expect("copy the proxy fixture");
    }
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("make the installed proxy fixture executable");
}

/// A fake daemon the proxy-transport tests dial.
///
/// **Unix:** a real AF_UNIX socket behind the shipped control-socket shape — a
/// **symlink** (spec #948), which proves the proxy receives the path and the OS
/// follows the link rather than a canonicalised string.
///
/// **Windows:** stable Rust cannot bind an AF_UNIX socket, so the fake daemon
/// is a TCP listener and the fixture relay is handed a `tcp://HOST:PORT`
/// target instead. That exercises the same spawned-child, handshake, close and
/// reap paths, but it is **not** the AF_UNIX-on-Windows proof; that belongs to
/// #953's tier-1 job with a real Codex binary. No test here claims otherwise.
///
/// The platform split lives here, in the test-only fixtures, so
/// `transport.rs` contains no `cfg(unix)`.
pub(crate) struct ProxyDaemon {
    pub(crate) server: FakeServer,
    pub(crate) endpoint: crate::codex::transport::Endpoint,
    _root: Option<tempfile::TempDir>,
}

impl ProxyDaemon {
    pub(crate) async fn start(user_agent: &str) -> Self {
        #[cfg(unix)]
        {
            let root = socket_tempdir();
            let real = root.path().join("app-server.sock");
            let link = root.path().join("app-server-control.sock");
            let server = FakeServer::unix(&real, user_agent).await;
            std::os::unix::fs::symlink(&real, &link).expect("symlink the control socket");
            Self {
                server,
                endpoint: crate::codex::transport::Endpoint::Unix(link),
                _root: Some(root),
            }
        }
        #[cfg(not(unix))]
        {
            let (server, url) = FakeServer::tcp(user_agent).await;
            let address = url.strip_prefix("ws://").expect("a TCP endpoint");
            Self {
                server,
                endpoint: tcp_proxy_target(address),
                _root: None,
            }
        }
    }

    pub(crate) async fn connection(&self) -> crate::codex::transport::RpcConnection {
        crate::codex::transport::RpcConnection::open_with_proxy(
            &self.endpoint,
            std::time::Duration::from_secs(5),
            Some(&proxy_helper()),
        )
        .await
        .expect("dial through the real proxy child")
    }

    /// Make the fake daemon die the way a clean app-server shutdown does: the
    /// listener stops serving and the published control path disappears. The
    /// transport's watcher treats that as the daemon's death, because the real
    /// proxy keeps stdout open after the socket side reaches EOF.
    pub(crate) async fn die(&self) {
        self.server.die().await;
        #[cfg(unix)]
        if let crate::codex::transport::Endpoint::Unix(path) = &self.endpoint {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Make the fake daemon die the way a SIGKILL does: nothing serves the
    /// socket any more, but the published control path (and the inode identity
    /// the transport captured) survives. Only a real connect can tell this
    /// stale path from a live daemon. Unix only; the TCP fixture has no path
    /// to leave behind.
    #[cfg(unix)]
    pub(crate) async fn die_keeping_socket(&self) {
        self.server.die().await;
    }
}

/// A fixture-only target: production `Endpoint::Unix` always names an AF_UNIX
/// path, while the Windows test fake hands the relay a `tcp://` address because
/// stable Rust cannot bind AF_UNIX there. Named for what it is so it cannot be
/// mistaken for a production endpoint.
#[cfg(not(unix))]
fn tcp_proxy_target(address: &str) -> crate::codex::transport::Endpoint {
    crate::codex::transport::Endpoint::Unix(PathBuf::from(format!("tcp://{address}")))
}

/// Finds the live proxy fixture process dialling a target, if any, reusing one
/// `System` across polls.
///
/// The identity is the fixture's unique `--sock` argument, so a parallel test's
/// child cannot be mistaken for it. Test-only, used to prove a child was reaped.
///
/// **One `System`, refreshed as a delta.** A fresh `System` re-reads every
/// process's command line on every call, and on a loaded Windows runner that
/// refresh is slow enough to spend a polling loop's whole budget; the cancelled
/// handshake then observed no child and failed with "never started" (#993).
/// Keeping the map makes the command line a once-per-process read —
/// `UpdateKind::OnlyIfNotSet` still reads it for a pid that appears after an
/// earlier refresh, which is exactly a poll for a fresh spawn.
///
/// A once-only read can go stale only for a pid sampled between `fork` and
/// `exec` (its `cmd` is still the parent's). That cannot happen to the child a
/// caller polls for: the finder is polled from the same single-threaded runtime
/// that spawns, and `Command::spawn` does not return — so the loop cannot
/// sample — until the child has exec'd. A stray pre-exec child of another test
/// carries the test binary's own argv, which never matches a `--sock` target.
/// **That argument depends on the single-threaded runtime**: a finder polled
/// from another thread, or a multi-threaded `#[tokio::test]`, could sample the
/// pre-exec pid and would need `UpdateKind::Always`.
pub(crate) struct ProxyChildFinder {
    system: System,
}

impl ProxyChildFinder {
    pub(crate) fn new() -> Self {
        Self {
            system: System::new().expect("a process table"),
        }
    }

    /// The pid of the fixture dialling `target`, if it is in the process table
    /// as of this refresh.
    pub(crate) fn find(&mut self, target: &Path) -> Option<i32> {
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, UpdateKind};

        let wanted = target.display().to_string();
        self.system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .without_tasks()
                .with_cmd(UpdateKind::OnlyIfNotSet),
        );
        self.system
            .processes()
            .values()
            .find(|process| {
                let arguments: Vec<String> = process
                    .cmd()
                    .iter()
                    .map(|argument| argument.to_string_lossy().into_owned())
                    .collect();
                arguments
                    .windows(2)
                    .any(|pair| pair[0] == "--sock" && pair[1] == wanted)
            })
            .map(|process| process.pid().as_u32() as i32)
    }
}

/// A scripted `codex` CLI for discovery and lifecycle tests.
///
/// It answers the two management commands those paths use, logs every
/// invocation together with the `CODEX_HOME` it was given, and its
/// `app-server daemon start` links the control socket to a socket the test
/// already serves. That keeps a test's "daemon" a real WebSocket server on a
/// real unix socket while no real Codex state is touched.
#[cfg(unix)]
pub(crate) struct FakeCodex {
    pub(crate) binary: std::path::PathBuf,
    pub(crate) log: std::path::PathBuf,
    /// The file `daemon start` reads its link target from, so a test can point a
    /// later start at another socket **without rewriting the executable** (which
    /// can hit `ETXTBSY` while the previous instance is still mapped).
    target: Option<std::path::PathBuf>,
}

/// Stage an executable script as a sibling file and atomically rename it into
/// place through a short-lived shell process rather than opening the target in
/// the multithreaded test process. A concurrent test's fork can inherit a
/// parent write descriptor, and the inode stays open for writing even after an
/// atomic rename, so a later exec sees `ETXTBSY` (#1512).
#[cfg(unix)]
fn write_executable(path: &Path, content: &str) {
    use std::io::Write;
    use std::process::Stdio;

    let mut child = std::process::Command::new("sh")
        .args([
            "-c",
            "staged=\"$1.staged\"; cat > \"$staged\" && chmod 755 \"$staged\" && mv -f \"$staged\" \"$1\"",
            "sh",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("start the executable writer");
    let mut stdin = child.stdin.take().expect("writer stdin is piped");
    stdin
        .write_all(content.as_bytes())
        .expect("write executable contents");
    drop(stdin);
    let status = child.wait().expect("wait for the executable writer");
    assert!(status.success(), "executable writer failed: {status}");
}

#[cfg(unix)]
impl FakeCodex {
    /// Write the fake CLI into `directory`. `real_socket` is what `daemon
    /// start` links the control socket to (`None`: a launcher that reports
    /// success but leaves no socket, the failure this path must name).
    pub(crate) fn write(
        directory: &Path,
        control_socket: &Path,
        real_socket: Option<&Path>,
        daemon_pid_record: Option<&Path>,
        managed_binary: &Path,
    ) -> Self {
        let binary = directory.join("codex");
        let log = directory.join("fake-codex.log");
        let report = json!({
            "status": "running",
            "backend": "pid",
            "managedCodexPath": managed_binary,
            "managedCodexVersion": "0.166.0",
            "socketPath": control_socket,
            "cliVersion": "0.166.0",
            "appServerVersion": "0.166.0",
        })
        .to_string();
        let (start, target) = match real_socket {
            Some(real_socket) => {
                let target = directory.join("link-target");
                std::fs::write(&target, real_socket.display().to_string())
                    .expect("write the fake link target");
                (
                    format!(
                        "mkdir -p {}\nln -sfn \"$(cat {})\" {}\nprintf '%s\\n' '{{\"status\":\"started\"}}'\n",
                        shell_single_quote(
                            &control_socket
                                .parent()
                                .expect("control dir")
                                .display()
                                .to_string()
                        ),
                        shell_single_quote(&target.display().to_string()),
                        shell_single_quote(&control_socket.display().to_string()),
                    ),
                    Some(target),
                )
            }
            None => ("printf '%s\\n' '{\"status\":\"started\"}'\n".to_string(), None),
        };
        // The fake daemon is a detached process of its own, with its own pid
        // record — the shape cola must never adopt as its own. Its stdio is
        // detached so `output()` does not wait on the pipe it inherits.
        let start = match daemon_pid_record {
            Some(record) => format!(
                "{}sleep 30 >/dev/null 2>&1 &\necho $! >> {}\n",
                start,
                shell_single_quote(&record.display().to_string())
            ),
            None => start,
        };
        let script = format!(
            "#!/bin/sh\n\
             printf 'CODEX_HOME=%s ARGS=%s\\n' \"$CODEX_HOME\" \"$*\" >> {log}\n\
             case \"$*\" in\n\
             \"app-server daemon version\")\n\
             \x20 if [ -e {socket} ]; then\n\
             \x20   printf '%s\\n' {report}\n\
             \x20   exit 0\n\
             \x20 fi\n\
             \x20 echo \"Error: failed to connect to {socket}\" >&2\n\
             \x20 exit 1\n\
             \x20 ;;\n\
             \"app-server daemon start\")\n\
             {start}\
             \x20 exit 0\n\
             \x20 ;;\n\
             *)\n\
             \x20 echo \"fake codex: unexpected command: $*\" >&2\n\
             \x20 exit 64\n\
             \x20 ;;\n\
             esac\n",
            log = shell_single_quote(&log.display().to_string()),
            socket = shell_single_quote(&control_socket.display().to_string()),
            report = shell_single_quote(&report),
        );
        write_executable(&binary, &script);
        Self { binary, log, target }
    }

    /// Point the next `daemon start` at another socket, without rewriting the
    /// script. Only meaningful when the CLI was written with a target.
    pub(crate) fn point_at(&self, socket: &Path) {
        let target = self
            .target
            .as_ref()
            .expect("this fake CLI was written without a link target");
        std::fs::write(target, socket.display().to_string()).expect("re-point the fake link target");
    }

    /// Every invocation, one `CODEX_HOME=… ARGS=…` line each.
    pub(crate) fn invocations(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// How many times `app-server daemon start` was run.
    pub(crate) fn starts(&self) -> usize {
        self.invocations()
            .iter()
            .filter(|line| line.ends_with("ARGS=app-server daemon start"))
            .count()
    }
}

/// One thread in the scripted app-server's store.
///
/// `has_history` is the spike's discriminator (ADR-0090's amendment, question
/// 2): `thread/start` creates a thread, but `thread/resume` answers `-32600 no
/// rollout found` until it has run a turn. A fixture with `has_history: false`
/// is exactly that never-run thread.
#[derive(Debug, Clone)]
pub(crate) struct ScriptedThread {
    pub(crate) id: String,
    /// The session tree root. Deliberately independent of `id`, so a client
    /// that derives it from the thread id instead of reading it fails a test.
    pub(crate) session_id: String,
    pub(crate) name: Option<String>,
    /// Set for a sub-agent thread; mapped onto the neutral list row's parent.
    pub(crate) parent_thread_id: Option<String>,
    pub(crate) preview: String,
    pub(crate) cwd: String,
    pub(crate) source: String,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) has_history: bool,
    /// The persisted turns `thread/read` and `thread/resume` carry. A real
    /// `thread/read` page is bounded, so a test can cap it with
    /// [`Self::read_turn_limit`] while `thread/turns/list` still pages the
    /// whole history.
    pub(crate) turns: Vec<Value>,
    /// How many turns a `thread/read`/`thread/resume` response carries. `None`
    /// carries every stored turn.
    pub(crate) read_turn_limit: Option<usize>,
    /// Answer `thread/turns/list` without the required `data` field, so a
    /// malformed page is a decode error rather than an empty success.
    pub(crate) malformed_turns_page: bool,
    /// Return a repeating `nextCursor` from `thread/turns/list`, so the client
    /// must refuse to loop and keep the projection incomplete.
    pub(crate) repeat_turns_cursor: bool,
    /// Delay a successful `thread/turns/list` reply without blocking the
    /// connection's push delivery, so a test can inject events while adoption
    /// is paging.
    pub(crate) turns_page_delay_ms: u64,
    /// The `model` the thread runs with, as `0.166.0` reports it (nullable).
    pub(crate) model: Option<String>,
    /// The `modelProvider` beside it (nullable), so a test can prove cola
    /// shows the real provider rather than a fabricated one.
    pub(crate) model_provider: Option<String>,
    /// `thread/read` and `thread/resume` status override (default notLoaded).
    pub(crate) status: Option<Value>,
    /// The top-level `approvalPolicy` a start/resume response reports; `None`
    /// omits the field so a missing value stays unknown.
    pub(crate) approval_policy: Option<Value>,
    /// The top-level `sandbox` a start/resume response reports (object or
    /// string); `None` omits the field.
    pub(crate) sandbox: Option<Value>,
}

impl ScriptedThread {
    /// A thread that has run, so it can be adopted.
    pub(crate) fn adopted(id: &str, session_id: &str, cwd: &str, name: &str) -> Self {
        Self {
            id: id.to_string(),
            session_id: session_id.to_string(),
            name: Some(name.to_string()),
            parent_thread_id: None,
            preview: name.to_string(),
            cwd: cwd.to_string(),
            source: "cli".to_string(),
            created_at: 1_700_000_000,
            updated_at: 1_700_000_000,
            has_history: true,
            turns: Vec::new(),
            read_turn_limit: None,
            malformed_turns_page: false,
            repeat_turns_cursor: false,
            turns_page_delay_ms: 0,
            model: None,
            model_provider: None,
            status: None,
            approval_policy: Some(json!("never")),
            sandbox: Some(json!({ "type": "readOnly", "networkAccess": false })),
        }
    }

    /// A freshly `thread/start`-ed thread that has not run a turn: resume must
    /// fail with the documented no-rollout error.
    pub(crate) fn never_run(id: &str, session_id: &str, cwd: &str) -> Self {
        Self {
            has_history: false,
            name: None,
            ..Self::adopted(id, session_id, cwd, "")
        }
    }
}

/// One connection stream, tagged with its connection id so a release removes
/// exactly one subscriber.
type Stream = (usize, mpsc::UnboundedSender<Message>);

/// One answer a client sent to a server-initiated request, so a test can pair
/// it with the request the fake server broadcast.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ServerRequestReply {
    /// The connection that answered (1 is the first accepted).
    pub(crate) connection: usize,
    /// The JSON-RPC id, echoed verbatim by the client.
    pub(crate) id: Value,
    /// The `result` member, when the client answered with one.
    pub(crate) result: Option<Value>,
    /// The `error` member, when the client refused.
    pub(crate) error: Option<Value>,
}

#[derive(Debug, Clone)]
struct ServerRequest {
    id: Value,
    /// The request's thread, from `threadId`/`conversationId`; used to route
    /// the `serverRequest/resolved` broadcast.
    thread_id: Option<String>,
}

/// The state one fake server exposes to its test.
struct State {
    user_agent: String,
    reject_initialize: Option<String>,
    connections: AtomicUsize,
    initialized: AtomicUsize,
    /// Every `initialize` params object, in connect order.
    initialize_params: std::sync::Mutex<Vec<Value>>,
    /// Every `thread/settings/update` params object, in call order.
    settings_update_params: std::sync::Mutex<Vec<Value>>,
    /// One-shot: leave the next `thread/settings/update` unanswered.
    silent_settings_update: AtomicBool,
    /// One-shot: answer the next `thread/settings/update` without its
    /// confirming `thread/settings/updated` broadcast.
    ack_settings_update_without_broadcast: AtomicBool,
    /// `thread/loaded/list` calls: the lifecycle's liveness probe.
    liveness: AtomicUsize,
    /// Per-connection serving tasks, so a test can make the daemon *die*
    /// (break its live connections) while leaving its socket path on disk.
    tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    threads: std::sync::Mutex<Vec<ScriptedThread>>,
    /// Per-thread subscribers, each tagged with the connection's id so an
    /// unsubscribe removes exactly one stream.
    subscribers: std::sync::Mutex<std::collections::HashMap<String, Vec<Stream>>>,
    /// Every live connection, for a server-wide broadcast.
    live: std::sync::Mutex<Vec<Stream>>,
    next_connection: AtomicUsize,
    list_calls: AtomicUsize,
    list_params: std::sync::Mutex<Vec<Value>>,
    resume_calls: AtomicUsize,
    turns_calls: AtomicUsize,
    turns_params: std::sync::Mutex<Vec<Value>>,
    unsubscribe_calls: AtomicUsize,
    /// How many upcoming `thread/unsubscribe` calls answer with a JSON-RPC
    /// error, so the release path's failure arm is exercised.
    reject_unsubscribe: AtomicUsize,
    /// How many upcoming `thread/unsubscribe` calls are left unanswered, so a
    /// test can prove the exit release pass is bounded (issue #918).
    silent_unsubscribe: AtomicUsize,
    /// Answer `thread/resume` without a response, so a test can cancel a
    /// pending adopt.
    silent_resume: std::sync::atomic::AtomicBool,
    /// Fail this many upcoming `thread/resume` calls with a JSON-RPC error.
    reject_resume: AtomicUsize,
    /// Every client→server method, in arrival order (issue #910's sequence
    /// assertions: unsubscribe → resume → read).
    calls: std::sync::Mutex<Vec<String>>,
    /// Fail this many `thread/turns/list` calls before answering normally.
    fail_turns_pages: AtomicUsize,
    /// Scripted notifications a `turn/start` emits to the thread's subscribers:
    /// the server-side origin of a turn a connection asked for.
    scripted_turns: std::sync::Mutex<std::collections::HashMap<String, Vec<(String, Value)>>>,
    /// `turn/start` calls received, so a test can prove which connection
    /// originated the turn.
    turn_starts: AtomicUsize,
    /// Every `turn/start` params object, per thread, in call order.
    turn_params: std::sync::Mutex<std::collections::HashMap<String, Vec<Value>>>,
    /// Every `turn/steer` params object, in call order.
    steer_params: std::sync::Mutex<Vec<Value>>,
    /// Every `turn/interrupt` params object, in call order.
    interrupt_params: std::sync::Mutex<Vec<Value>>,
    /// Every `thread/compact/start` params object, in call order.
    compact_params: std::sync::Mutex<Vec<Value>>,
    /// The live turn per thread: a second `turn/start` while one is running is
    /// folded into it and returns the same id (the spike's finding).
    live_turns: std::sync::Mutex<std::collections::HashMap<String, String>>,
    /// The live turn's protocol `startedAt` (epoch seconds), so a fold reply
    /// names when the turn that accepted the prompt actually started.
    live_turn_started_at: std::sync::Mutex<std::collections::HashMap<String, i64>>,
    /// One-shot: the `startedAt` the next new turn reports (a test can make an
    /// unobserved live turn look older than the next request).
    next_turn_started_at: std::sync::Mutex<Option<i64>>,
    /// One-shot: omit `startedAt` from the next fold reply.
    omit_fold_started_at: std::sync::atomic::AtomicBool,
    /// One-shot: hold the next new `turn/start` reply behind this gate, so a
    /// test can record a newer pending while the first request is in flight.
    turn_start_gate: std::sync::Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    /// How many held `turn/start` replies have reached the gate.
    turn_start_gate_entered: AtomicUsize,
    /// One-shot: hold the next `thread/compact/start` reply behind this gate.
    compact_gate: std::sync::Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    compact_gate_entered: AtomicUsize,
    /// The next turn/item id the server assigns, as the real server does.
    next_turn: AtomicUsize,
    next_item: AtomicUsize,
    /// The next thread id `thread/start` assigns.
    next_thread: AtomicUsize,
    /// Threads deleted through `thread/delete`, in call order — the doctor
    /// probe's cleanup assertion.
    deleted_threads: std::sync::Mutex<Vec<String>>,
    /// How many upcoming `thread/delete` calls answer with a JSON-RPC error.
    reject_thread_deletes: AtomicUsize,
    /// Threads whose `turn/start` (and steer) echoes the request's own input as
    /// a server-generated `userMessage` item, so a test reads the prompt off the
    /// stream instead of hand-writing it.
    echo_prompts: std::sync::Mutex<std::collections::HashSet<String>>,
    /// The models `model/list` advertises, in server order.
    models: std::sync::Mutex<Vec<Value>>,
    /// The `config/read` answer (layers included), or the empty default.
    config_read: std::sync::Mutex<Value>,
    /// `config/read` params received, in send order.
    config_read_params: std::sync::Mutex<Vec<Value>>,
    /// How long a `config/read` answer waits before it is written, for
    /// exercising the drilled read's deadline.
    config_read_delay: std::sync::Mutex<std::time::Duration>,
    /// `config/read` calls received.
    config_read_calls: AtomicUsize,
    /// The page size `model/list` uses when the caller sends no `limit`.
    model_page_size: AtomicUsize,
    /// The skills `skills/list` advertises.
    skills: std::sync::Mutex<Vec<Value>>,
    /// The rows `experimentalFeature/list` advertises.
    experimental_features: std::sync::Mutex<Vec<Value>>,
    /// `experimentalFeature/list` calls received.
    experimental_feature_calls: AtomicUsize,
    /// One-shot: answer the next `turn/start` with this JSON-RPC error.
    reject_turn_start: std::sync::Mutex<Option<String>>,
    /// One-shot: accept the next `turn/start` (persist and emit its stream) but
    /// close the connection without answering — an accepted request whose
    /// response was lost.
    drop_on_turn_start: std::sync::atomic::AtomicBool,
    /// One-shot: accept and persist the next `turn/start` (and emit its stream)
    /// but never answer, so the client cannot cache the turn id.
    silent_turn_start: std::sync::atomic::AtomicBool,
    /// One-shot: answer the next `thread/compact/start` with a JSON-RPC error.
    reject_compact: std::sync::atomic::AtomicBool,
    /// One-shot: accept the next `thread/compact/start` (persist and emit the
    /// item) but close the connection without answering.
    drop_on_compact: std::sync::atomic::AtomicBool,
    /// How many `thread/read` calls still hide a thread's in-progress turns, so
    /// a `/stop` can be exercised in the window before the server persists the
    /// turn.
    hide_live_turns: std::sync::Mutex<std::collections::HashMap<String, usize>>,
    /// One-shot: leave the next `thread/read` unanswered (a stalled read).
    silent_thread_read: std::sync::atomic::AtomicBool,
    /// One-shot: hold the next `thread/read` reply behind a gate.
    thread_read_gate: std::sync::Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    thread_read_gate_entered: AtomicUsize,
    /// Answer the next `thread/read` with THIS thread instead of the requested
    /// one, modelling a response that names another thread.
    read_returns: std::sync::Mutex<Option<String>>,
    /// One-shot: answer the next `thread/read` for this thread id with the
    /// recorded no-rollout error — the shape a server gives a thread that has
    /// not run a turn yet (`-32600 no rollout found for thread id <id>`).
    read_no_rollout: std::sync::Mutex<Option<String>>,
    /// One-shot: answer the next `thread/read` with a generic server error (a
    /// transient failed read, not an absence).
    reject_thread_read: std::sync::atomic::AtomicBool,
    /// `model/list` calls received, so a paged catalog is proved by its pages.
    model_list_calls: AtomicUsize,
    /// One-shot: leave the next `model/list` unanswered (a stalled catalog).
    silent_model_list: std::sync::atomic::AtomicBool,
    /// How long each `model/list` answer waits before it is written (a slow,
    /// paginated catalog).
    model_list_delay: std::sync::Mutex<std::time::Duration>,
    /// The answer `mcpServerStatus/list` serves (issue #1440), plus every
    /// request's params so a test can pin the thread-scoped read.
    mcp_status_response: std::sync::Mutex<Value>,
    mcp_status_pages: std::sync::Mutex<std::collections::VecDeque<Value>>,
    mcp_status_params: std::sync::Mutex<Vec<Value>>,
    /// The page size `thread/list` uses when the caller sends no `limit`.
    page_size: usize,
    /// Every `thread/start` request's params, in send order (issue #898).
    start_params: std::sync::Mutex<Vec<Value>>,
    /// Every `thread/resume` request's params, in send order.
    resume_params: std::sync::Mutex<Vec<Value>>,
    /// Applied per-thread config override (issue #1442): a resume with config
    /// updates it only with zero subscribers and no live turn.
    thread_configs: std::sync::Mutex<std::collections::HashMap<String, Value>>,
    /// Resume config overrides the loaded-thread rule ignored.
    ignored_overrides: AtomicUsize,
    /// Server-initiated requests the fake server broadcast, in send order.
    server_requests: std::sync::Mutex<Vec<ServerRequest>>,
    /// Every answer a client sent to one of them.
    server_request_replies: std::sync::Mutex<Vec<ServerRequestReply>>,
    /// The next id the server assigns to a request it initiates.
    next_server_request: AtomicUsize,
}

impl Default for State {
    fn default() -> Self {
        Self {
            user_agent: String::new(),
            reject_initialize: None,
            connections: AtomicUsize::new(0),
            initialized: AtomicUsize::new(0),
            initialize_params: std::sync::Mutex::new(Vec::new()),
            settings_update_params: std::sync::Mutex::new(Vec::new()),
            silent_settings_update: AtomicBool::new(false),
            ack_settings_update_without_broadcast: AtomicBool::new(false),
            liveness: AtomicUsize::new(0),
            tasks: std::sync::Mutex::new(Vec::new()),
            threads: std::sync::Mutex::new(Vec::new()),
            subscribers: std::sync::Mutex::new(std::collections::HashMap::new()),
            live: std::sync::Mutex::new(Vec::new()),
            next_connection: AtomicUsize::new(1),
            list_calls: AtomicUsize::new(0),
            list_params: std::sync::Mutex::new(Vec::new()),
            resume_calls: AtomicUsize::new(0),
            turns_calls: AtomicUsize::new(0),
            turns_params: std::sync::Mutex::new(Vec::new()),
            unsubscribe_calls: AtomicUsize::new(0),
            reject_unsubscribe: AtomicUsize::new(0),
            silent_unsubscribe: AtomicUsize::new(0),
            silent_resume: std::sync::atomic::AtomicBool::new(false),
            reject_resume: AtomicUsize::new(0),
            calls: std::sync::Mutex::new(Vec::new()),
            fail_turns_pages: AtomicUsize::new(0),
            scripted_turns: std::sync::Mutex::new(std::collections::HashMap::new()),
            turn_starts: AtomicUsize::new(0),
            turn_params: std::sync::Mutex::new(std::collections::HashMap::new()),
            steer_params: std::sync::Mutex::new(Vec::new()),
            interrupt_params: std::sync::Mutex::new(Vec::new()),
            compact_params: std::sync::Mutex::new(Vec::new()),
            live_turns: std::sync::Mutex::new(std::collections::HashMap::new()),
            live_turn_started_at: std::sync::Mutex::new(std::collections::HashMap::new()),
            next_turn_started_at: std::sync::Mutex::new(None),
            omit_fold_started_at: std::sync::atomic::AtomicBool::new(false),
            turn_start_gate: std::sync::Mutex::new(None),
            turn_start_gate_entered: AtomicUsize::new(0),
            compact_gate: std::sync::Mutex::new(None),
            compact_gate_entered: AtomicUsize::new(0),
            next_turn: AtomicUsize::new(1),
            next_item: AtomicUsize::new(1),
            next_thread: AtomicUsize::new(1),
            deleted_threads: std::sync::Mutex::new(Vec::new()),
            reject_thread_deletes: AtomicUsize::new(0),
            echo_prompts: std::sync::Mutex::new(std::collections::HashSet::new()),
            models: std::sync::Mutex::new(Vec::new()),
            config_read: std::sync::Mutex::new(json!({
                "config": {},
                "layers": [],
                "origins": {},
            })),
            config_read_params: std::sync::Mutex::new(Vec::new()),
            config_read_delay: std::sync::Mutex::new(std::time::Duration::ZERO),
            config_read_calls: AtomicUsize::new(0),
            model_page_size: AtomicUsize::new(50),
            skills: std::sync::Mutex::new(Vec::new()),
            experimental_features: std::sync::Mutex::new(Vec::new()),
            experimental_feature_calls: AtomicUsize::new(0),
            reject_turn_start: std::sync::Mutex::new(None),
            drop_on_turn_start: std::sync::atomic::AtomicBool::new(false),
            silent_turn_start: std::sync::atomic::AtomicBool::new(false),
            reject_compact: std::sync::atomic::AtomicBool::new(false),
            drop_on_compact: std::sync::atomic::AtomicBool::new(false),
            hide_live_turns: std::sync::Mutex::new(std::collections::HashMap::new()),
            silent_thread_read: std::sync::atomic::AtomicBool::new(false),
            thread_read_gate: std::sync::Mutex::new(None),
            thread_read_gate_entered: AtomicUsize::new(0),
            read_returns: std::sync::Mutex::new(None),
            read_no_rollout: std::sync::Mutex::new(None),
            reject_thread_read: std::sync::atomic::AtomicBool::new(false),
            model_list_calls: AtomicUsize::new(0),
            silent_model_list: std::sync::atomic::AtomicBool::new(false),
            model_list_delay: std::sync::Mutex::new(std::time::Duration::ZERO),
            mcp_status_response: std::sync::Mutex::new(json!({
                "data": [],
                "nextCursor": null,
            })),
            mcp_status_pages: std::sync::Mutex::new(std::collections::VecDeque::new()),
            mcp_status_params: std::sync::Mutex::new(Vec::new()),
            page_size: 2,
            start_params: std::sync::Mutex::new(Vec::new()),
            resume_params: std::sync::Mutex::new(Vec::new()),
            thread_configs: std::sync::Mutex::new(std::collections::HashMap::new()),
            ignored_overrides: AtomicUsize::new(0),
            server_requests: std::sync::Mutex::new(Vec::new()),
            server_request_replies: std::sync::Mutex::new(Vec::new()),
            next_server_request: AtomicUsize::new(1000),
        }
    }
}

pub(crate) struct FakeServer {
    state: Arc<State>,
    /// Set by [`FakeServer::die`]: stops accepting and releases the live
    /// connection tasks. Every constructor wires one.
    shutdown: Arc<tokio::sync::Notify>,
    /// The accept loop itself. `die` joins it so the listener really is
    /// dropped — and the port or path really refuses — before the caller's
    /// liveness probe runs. A `Notify` alone only asked the loop to stop.
    accept_loop: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl FakeServer {
    /// Serve a unix socket at `path`. The caller may point a symlink at it —
    /// that is the shipped control-socket shape. Unix-only because stable Rust
    /// cannot bind an AF_UNIX socket on Windows; the TCP constructor covers the
    /// transport there.
    #[cfg(unix)]
    pub(crate) async fn unix(path: &Path, user_agent: &str) -> Self {
        let listener = UnixListener::bind(path).expect("bind fake unix app-server");
        let state = Arc::new(State {
            user_agent: user_agent.to_string(),
            ..State::default()
        });
        let serving = Arc::clone(&state);
        let shutdown = Arc::new(tokio::sync::Notify::new());
        let signal = Arc::clone(&shutdown);
        let accept_loop = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = signal.notified() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        accept_connection(stream, Arc::clone(&serving));
                    }
                }
            }
            // Dropping the listener closes the socket, but the *path* stays on
            // disk: exactly a crashed daemon's stale control socket.
        });
        Self {
            state,
            shutdown,
            accept_loop: std::sync::Mutex::new(Some(accept_loop)),
        }
    }

    /// Make the fake daemon die: stop accepting and break every live
    /// connection. A unix server leaves its socket path behind, which is the
    /// stale-socket shape the lifecycle must not read as a live daemon.
    ///
    /// Works for both constructors so the child-lifecycle tests can run on
    /// Windows against a TCP daemon.
    pub(crate) async fn die(&self) {
        self.shutdown.notify_one();
        // Wait for the loop to drop the listener, not merely notice the
        // signal. A liveness probe right after `die` must see a closed port
        // (or socket) on every platform, and only the join proves the drop
        // happened.
        let accept_loop = self.accept_loop.lock().expect("accept loop").take();
        if let Some(accept_loop) = accept_loop {
            let _ = accept_loop.await;
        }
        let tasks: Vec<_> = self
            .state
            .tasks
            .lock()
            .expect("connection tasks")
            .drain(..)
            .collect();
        for task in tasks {
            task.abort();
        }
        // Give the aborted tasks a tick to actually drop their sockets.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    /// Serve a loopback TCP socket; returns the server and its `ws://` URL.
    pub(crate) async fn tcp(user_agent: &str) -> (Self, String) {
        Self::tcp_with(user_agent, None).await
    }

    /// Serve a loopback TCP socket that answers `initialize` with a JSON-RPC
    /// error, for the handshake's failure path.
    pub(crate) async fn tcp_rejecting(message: &str) -> (Self, String) {
        Self::tcp_with("", Some(message)).await
    }

    async fn tcp_with(user_agent: &str, reject_initialize: Option<&str>) -> (Self, String) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake app-server");
        let address = listener.local_addr().expect("fake app-server address");
        let state = Arc::new(State {
            user_agent: user_agent.to_string(),
            reject_initialize: reject_initialize.map(str::to_string),
            ..State::default()
        });
        let serving = Arc::clone(&state);
        let shutdown = Arc::new(tokio::sync::Notify::new());
        let signal = Arc::clone(&shutdown);
        let accept_loop = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = signal.notified() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        accept_connection(stream, Arc::clone(&serving));
                    }
                }
            }
        });
        (
            Self {
                state,
                shutdown,
                accept_loop: std::sync::Mutex::new(Some(accept_loop)),
            },
            format!("ws://{address}"),
        )
    }

    /// Add one thread to the stored list. The list is served in insertion
    /// order, which keeps paging assertions deterministic.
    pub(crate) fn seed_thread(&self, thread: ScriptedThread) {
        self.state.threads.lock().expect("scripted threads").push(thread);
    }

    /// Change a seeded thread's reported model, so a later `thread/read`
    /// answers with it — a peer client switching the model, or a server that
    /// stops naming one (both are `thread/model` facts, issue #904).
    pub(crate) fn set_thread_model(&self, thread_id: &str, model: Option<&str>, provider: Option<&str>) {
        let mut threads = self.state.threads.lock().expect("scripted threads");
        if let Some(thread) = threads.iter_mut().find(|thread| thread.id == thread_id) {
            thread.model = model.map(str::to_string);
            thread.model_provider = provider.map(str::to_string);
        }
    }

    /// Send a notification to every live connection, whether it subscribed or
    /// not (the `thread/started` / `thread/status/changed` shape).
    pub(crate) fn push_notification(&self, method: &str, params: Value) {
        let message = Message::Text(
            json!({ "jsonrpc": "2.0", "method": method, "params": params })
                .to_string()
                .into(),
        );
        self.state
            .live
            .lock()
            .expect("live connections")
            .retain(|(_, connection)| connection.send(message.clone()).is_ok());
    }

    /// Send one notification to the subscribers of `thread_id` only (the
    /// `turn/*` and `item/*` shape). Returns how many streams received it.
    pub(crate) fn push_to_thread(&self, thread_id: &str, method: &str, params: Value) -> usize {
        let message = Message::Text(
            json!({ "jsonrpc": "2.0", "method": method, "params": params })
                .to_string()
                .into(),
        );
        let mut subscribers = self.state.subscribers.lock().expect("subscribers");
        let Some(streams) = subscribers.get_mut(thread_id) else {
            return 0;
        };
        streams.retain(|(_, stream)| stream.send(message.clone()).is_ok());
        streams.len()
    }

    /// Send one server-initiated request to the subscribers of `thread_id` —
    /// the spike's shape: an approval reaches **every** subscriber, not only
    /// the turn's initiator. Returns the id the server chose.
    pub(crate) fn request_to_subscribers(&self, thread_id: &str, method: &str, mut params: Value) -> Value {
        let id = Value::from(self.state.next_server_request.fetch_add(1, Ordering::SeqCst) as u64);
        if let Value::Object(object) = &mut params
            && !object.contains_key("threadId")
        {
            object.insert("threadId".to_string(), json!(thread_id));
        }
        self.state
            .server_requests
            .lock()
            .expect("server requests")
            .push(ServerRequest {
                id: id.clone(),
                thread_id: Some(thread_id.to_string()),
            });
        let message = Message::Text(
            json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
                .to_string()
                .into(),
        );
        if let Some(streams) = self
            .state
            .subscribers
            .lock()
            .expect("subscribers")
            .get_mut(thread_id)
        {
            streams.retain(|(_, stream)| stream.send(message.clone()).is_ok());
        }
        id
    }

    /// Send one server-initiated request to every live connection, whether it
    /// subscribed or not (a server-global request, such as an account token
    /// refresh).
    pub(crate) fn request_to_all(&self, method: &str, params: Value) -> Value {
        let id = Value::from(self.state.next_server_request.fetch_add(1, Ordering::SeqCst) as u64);
        self.state
            .server_requests
            .lock()
            .expect("server requests")
            .push(ServerRequest {
                id: id.clone(),
                thread_id: None,
            });
        let message = Message::Text(
            json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
                .to_string()
                .into(),
        );
        self.state
            .live
            .lock()
            .expect("live connections")
            .retain(|(_, connection)| connection.send(message.clone()).is_ok());
        id
    }

    /// Every answer clients sent to a server-initiated request.
    pub(crate) fn server_request_replies(&self) -> Vec<ServerRequestReply> {
        self.state
            .server_request_replies
            .lock()
            .expect("server request replies")
            .clone()
    }

    /// Wait until at least `expected` answers arrived; the client's frame is
    /// asynchronous, so asserting in the same tick races its writer.
    pub(crate) async fn wait_for_server_request_replies(&self, expected: usize) {
        let replies = || self.server_request_replies().len();
        wait_until(replies, expected, "server request replies").await;
    }

    /// Push one completed agent-message item to a thread's subscribers.
    pub(crate) fn push_item(&self, thread_id: &str, item_id: &str, text: &str) -> usize {
        self.push_to_thread(
            thread_id,
            "item/completed",
            json!({
                "threadId": thread_id,
                "turnId": "turn-1",
                "completedAtMs": 1_700_000_001_000_i64,
                "item": { "type": "agentMessage", "id": item_id, "text": text },
            }),
        )
    }

    /// Completed client handshakes so far. The transport's liveness probe
    /// connects and closes without one, so it is not counted.
    pub(crate) fn connections(&self) -> usize {
        self.state.connections.load(Ordering::SeqCst)
    }

    /// `initialized` notifications received so far.
    pub(crate) fn initialized(&self) -> usize {
        self.state.initialized.load(Ordering::SeqCst)
    }

    /// Wait until the server task has observed `expected` `initialized`
    /// notifications; the client's send is asynchronous, so asserting in the
    /// same tick would race the fake server's read.
    pub(crate) async fn wait_for_initialized(&self, expected: usize) {
        wait_until(|| self.initialized(), expected, "initialized notifications").await;
    }

    /// Wait until `expected` connections have been accepted.
    pub(crate) async fn wait_for_connections(&self, expected: usize) {
        wait_until(|| self.connections(), expected, "connections").await;
    }

    /// `thread/loaded/list` calls received so far (the liveness probe).
    pub(crate) fn liveness_probes(&self) -> usize {
        self.state.liveness.load(Ordering::SeqCst)
    }

    /// Wait until `expected` liveness probes have been answered.
    pub(crate) async fn wait_for_liveness(&self, expected: usize) {
        wait_until(|| self.liveness_probes(), expected, "liveness probes").await;
    }

    /// `thread/list` calls received so far.
    pub(crate) fn list_calls(&self) -> usize {
        self.state.list_calls.load(Ordering::SeqCst)
    }

    /// Every `thread/list` params object, in call order.
    pub(crate) fn list_params(&self) -> Vec<Value> {
        self.state.list_params.lock().expect("list params").clone()
    }

    /// Every `initialize` params object, in connect order.
    pub(crate) fn initialize_params(&self) -> Vec<Value> {
        self.state
            .initialize_params
            .lock()
            .expect("initialize params")
            .clone()
    }

    /// Every `thread/settings/update` params object, in call order.
    pub(crate) fn settings_update_params(&self) -> Vec<Value> {
        self.state
            .settings_update_params
            .lock()
            .expect("settings update params")
            .clone()
    }

    /// One-shot: leave the next `thread/settings/update` unanswered.
    pub(crate) fn silence_next_settings_update(&self) {
        self.state.silent_settings_update.store(true, Ordering::SeqCst);
    }

    /// One-shot: acknowledge the next `thread/settings/update` without
    /// emitting its confirming `thread/settings/updated` broadcast.
    pub(crate) fn ack_next_settings_update_without_broadcast(&self) {
        self.state
            .ack_settings_update_without_broadcast
            .store(true, Ordering::SeqCst);
    }

    /// Every `thread/start` params object, in call order (issue #898).
    pub(crate) fn start_params(&self) -> Vec<Value> {
        self.state.start_params.lock().expect("start params").clone()
    }

    /// Every `thread/resume` params object, in call order.
    pub(crate) fn resume_params(&self) -> Vec<Value> {
        self.state.resume_params.lock().expect("resume params").clone()
    }

    /// The config override a thread last applied through `thread/resume` (issue
    /// #1442).
    pub(crate) fn thread_config(&self, thread_id: &str) -> Option<Value> {
        self.state
            .thread_configs
            .lock()
            .expect("thread configs")
            .get(thread_id)
            .cloned()
    }

    /// Seed a thread's applied config override as another client's configured
    /// `thread/resume` would have left it.
    pub(crate) fn seed_thread_config(&self, thread_id: &str, config: Value) {
        self.state
            .thread_configs
            .lock()
            .expect("thread configs")
            .insert(thread_id.to_string(), config);
    }

    /// How many `thread/resume` config overrides were ignored because the
    /// thread was loaded or had a subscriber.
    pub(crate) fn ignored_overrides(&self) -> usize {
        self.state.ignored_overrides.load(Ordering::SeqCst)
    }

    /// Leave the next `thread/resume` unanswered (the connection stays open),
    /// so a test can cancel the adopt future mid-await. One-shot: the resume
    /// after it answers normally.
    pub(crate) fn silence_next_resume(&self) {
        self.state.silent_resume.store(true, Ordering::SeqCst);
    }

    /// Fail the next `count` `thread/resume` calls with a JSON-RPC error.
    pub(crate) fn reject_resume(&self, count: usize) {
        self.state.reject_resume.store(count, Ordering::SeqCst);
    }

    /// Every client→server method, in arrival order. Empty it with
    /// [`Self::clear_calls`] right before the traffic a test wants to order.
    pub(crate) fn call_log(&self) -> Vec<String> {
        self.state.calls.lock().expect("calls").clone()
    }

    /// Forget the methods received so far, so a sequence assertion starts at
    /// the operation under test.
    pub(crate) fn clear_calls(&self) {
        self.state.calls.lock().expect("calls").clear();
    }

    /// Push a `thread/settings/updated` broadcast to the thread's subscribers:
    /// the server telling every client the thread moved (issue #910).
    pub(crate) fn push_thread_settings(
        &self,
        thread_id: &str,
        model: &str,
        provider: &str,
        effort: Option<&str>,
    ) -> usize {
        let mut settings = json!({ "model": model, "modelProvider": provider });
        if let Some(effort) = effort {
            settings["effort"] = json!(effort);
        }
        self.push_to_thread(
            thread_id,
            "thread/settings/updated",
            json!({ "threadId": thread_id, "threadSettings": settings }),
        )
    }

    /// `thread/resume` calls received so far.
    pub(crate) fn resume_calls(&self) -> usize {
        self.state.resume_calls.load(Ordering::SeqCst)
    }

    /// Wait until `expected` `thread/resume` calls have arrived.
    pub(crate) async fn wait_for_resume_calls(&self, expected: usize) {
        wait_until(|| self.resume_calls(), expected, "resume calls").await;
    }

    /// `thread/turns/list` calls received so far.
    pub(crate) fn turns_calls(&self) -> usize {
        self.state.turns_calls.load(Ordering::SeqCst)
    }

    /// Every `thread/turns/list` params object, in call order.
    pub(crate) fn turns_params(&self) -> Vec<Value> {
        self.state.turns_params.lock().expect("turns params").clone()
    }

    /// `thread/unsubscribe` calls received so far.
    pub(crate) fn unsubscribe_calls(&self) -> usize {
        self.state.unsubscribe_calls.load(Ordering::SeqCst)
    }

    /// Answer the next `thread/unsubscribe` calls with a JSON-RPC error, so a
    /// test can prove the release path survives a server that refuses it.
    pub(crate) fn reject_unsubscribe(&self, count: usize) {
        self.state.reject_unsubscribe.store(count, Ordering::SeqCst);
    }

    /// Leave the next `count` `thread/unsubscribe` calls unanswered (the
    /// connection stays open), so a test can prove an exit release pass is
    /// bounded by its budget instead of waiting on a wedged daemon.
    pub(crate) fn silence_unsubscribe(&self, count: usize) {
        self.state.silent_unsubscribe.store(count, Ordering::SeqCst);
    }

    /// Wait until the server has recorded a live turn for a thread — the
    /// `turn/start` was accepted and persisted — returning `(thread id, turn
    /// id)`. A cancelled probe's cleanup depends on this record, not on the
    /// client having processed `turn/start`'s reply.
    pub(crate) async fn wait_for_live_turn_record(&self) -> (String, String) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if let Some((thread, turn)) = self.state.live_turns.lock().expect("live turns").iter().next() {
                return (thread.clone(), turn.clone());
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the server never recorded a live turn"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// One-shot: accept and persist the next `turn/start` (and emit its
    /// `turn/started`) but never answer it, so a client cannot cache the turn
    /// id — the cancelled-cleanup path that must find it from the thread.
    pub(crate) fn silence_next_turn_start(&self) {
        self.state.silent_turn_start.store(true, Ordering::SeqCst);
    }

    /// One-shot: hold the next **new** `turn/start` reply behind a gate the
    /// test releases, so it can record a newer selection while the request is
    /// in flight (spec #922's compare-and-set).
    pub(crate) fn hold_next_turn_start_response(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self.state.turn_start_gate.lock().expect("turn start gate") = Some(Arc::clone(&gate));
        self.state.turn_start_gate_entered.store(0, Ordering::SeqCst);
        gate
    }

    /// How many held `turn/start` replies have reached the gate.
    pub(crate) fn turn_start_gate_entered(&self) -> usize {
        self.state.turn_start_gate_entered.load(Ordering::SeqCst)
    }

    /// One-shot: the `startedAt` (epoch seconds) the next new turn reports.
    /// Lets a test create a live turn the client has not observed whose
    /// `startedAt` predates the next request, so the response must classify it
    /// as a fold.
    pub(crate) fn start_next_turn_at(&self, started_at: i64) {
        *self
            .state
            .next_turn_started_at
            .lock()
            .expect("next turn startedAt") = Some(started_at);
    }

    /// One-shot: omit `startedAt` from the next **fold** reply, modelling a
    /// server that does not prove whether the turn started before our request.
    pub(crate) fn omit_next_fold_started_at(&self) {
        self.state.omit_fold_started_at.store(true, Ordering::SeqCst);
    }

    /// How many connection streams are currently subscribed to `thread_id`.
    pub(crate) fn subscribers(&self, thread_id: &str) -> usize {
        self.state
            .subscribers
            .lock()
            .expect("subscribers")
            .get(thread_id)
            .map(Vec::len)
            .unwrap_or(0)
    }

    /// Wait until `expected` streams subscribe to `thread_id`.
    pub(crate) async fn wait_for_subscribers(&self, thread_id: &str, expected: usize) {
        wait_until(|| self.subscribers(thread_id), expected, "thread subscribers").await;
    }

    /// The name the server currently stores for `thread_id`.
    pub(crate) fn thread_name(&self, thread_id: &str) -> Option<String> {
        self.state
            .threads
            .lock()
            .expect("scripted threads")
            .iter()
            .find(|thread| thread.id == thread_id)
            .and_then(|thread| thread.name.clone())
    }

    /// Give a never-run thread a rollout, as the user's own client's first turn
    /// would. The next `thread/resume` then succeeds.
    pub(crate) fn mark_history(&self, thread_id: &str) {
        if let Some(thread) = self
            .state
            .threads
            .lock()
            .expect("scripted threads")
            .iter_mut()
            .find(|thread| thread.id == thread_id)
        {
            thread.has_history = true;
        }
    }

    /// Change a seeded thread's reported approval/sandbox facts. `None` omits
    /// that field from the next start/resume response so it stays unknown.
    pub(crate) fn set_thread_settings(
        &self,
        thread_id: &str,
        approval_policy: Option<Value>,
        sandbox: Option<Value>,
    ) {
        if let Some(thread) = self
            .state
            .threads
            .lock()
            .expect("scripted threads")
            .iter_mut()
            .find(|thread| thread.id == thread_id)
        {
            thread.approval_policy = approval_policy;
            thread.sandbox = sandbox;
        }
    }

    /// Push one `thread/settings/updated` mode broadcast to the thread's
    /// subscribers. `None` omits that field from the payload.
    pub(crate) fn push_thread_settings_mode(
        &self,
        thread_id: &str,
        approval_policy: Option<&str>,
        sandbox_policy: Option<Value>,
    ) -> usize {
        let mut settings = json!({});
        if let Some(approval) = approval_policy {
            settings["approvalPolicy"] = json!(approval);
        }
        if let Some(sandbox) = sandbox_policy {
            settings["sandboxPolicy"] = sandbox;
        }
        self.push_to_thread(
            thread_id,
            "thread/settings/updated",
            json!({ "threadId": thread_id, "threadSettings": settings }),
        )
    }

    /// Change a seeded thread's reported status.
    pub(crate) fn set_thread_status(&self, thread_id: &str, status: Value) {
        if let Some(thread) = self
            .state
            .threads
            .lock()
            .expect("scripted threads")
            .iter_mut()
            .find(|thread| thread.id == thread_id)
        {
            thread.status = Some(status);
        }
    }

    /// Delay the next `thread/turns/list` replies for a seeded thread.
    pub(crate) fn set_turns_page_delay(&self, thread_id: &str, delay_ms: u64) {
        if let Some(thread) = self
            .state
            .threads
            .lock()
            .expect("scripted threads")
            .iter_mut()
            .find(|thread| thread.id == thread_id)
        {
            thread.turns_page_delay_ms = delay_ms;
        }
    }

    /// Replace a thread's persisted turns, as a later server write would.
    pub(crate) fn set_turns(&self, thread_id: &str, turns: Vec<Value>) {
        if let Some(thread) = self
            .state
            .threads
            .lock()
            .expect("scripted threads")
            .iter_mut()
            .find(|thread| thread.id == thread_id)
        {
            thread.turns = turns;
        }
    }

    /// Fail the next `count` `thread/turns/list` calls with a malformed page,
    /// so a retry path can be exercised.
    pub(crate) fn fail_turns_pages(&self, count: usize) {
        self.state.fail_turns_pages.store(count, Ordering::SeqCst);
    }

    /// Fail the next `count` `thread/delete` calls with a JSON-RPC error.
    pub(crate) fn reject_thread_deletes(&self, count: usize) {
        self.state.reject_thread_deletes.store(count, Ordering::SeqCst);
    }

    /// Threads deleted through `thread/delete`, in call order.
    pub(crate) fn deleted_threads(&self) -> Vec<String> {
        self.state
            .deleted_threads
            .lock()
            .expect("deleted threads")
            .clone()
    }

    /// Script the notifications a `turn/start` on `thread_id` emits to that
    /// thread's subscribers. The request itself is the origin: a test starts
    /// the turn from another connection, and the fake server — not the test —
    /// pushes the stream.
    ///
    /// `thread_id` of `"*"` applies to any thread whose own script is unset,
    /// so a test can script a turn for a thread the server has not created yet
    /// (`thread/start` assigns its id).
    pub(crate) fn script_turn(&self, thread_id: &str, events: Vec<Value>) {
        let events = events
            .into_iter()
            .filter_map(|event| {
                let method = event.get("method")?.as_str()?.to_string();
                let params = event.get("params").cloned().unwrap_or(Value::Null);
                Some((method, params))
            })
            .collect();
        self.state
            .scripted_turns
            .lock()
            .expect("scripted turns")
            .insert(thread_id.to_string(), events);
    }

    /// `turn/start` calls received.
    pub(crate) fn turn_starts(&self) -> usize {
        self.state.turn_starts.load(Ordering::SeqCst)
    }

    /// Every `turn/start` params object sent for `thread_id`, in call order.
    pub(crate) fn turn_params(&self, thread_id: &str) -> Vec<Value> {
        self.state
            .turn_params
            .lock()
            .expect("turn params")
            .get(thread_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Every `turn/steer` params object, in call order.
    pub(crate) fn steer_params(&self) -> Vec<Value> {
        self.state.steer_params.lock().expect("steer params").clone()
    }

    /// Every `turn/interrupt` params object, in call order.
    pub(crate) fn interrupt_params(&self) -> Vec<Value> {
        self.state
            .interrupt_params
            .lock()
            .expect("interrupt params")
            .clone()
    }

    /// Every `thread/compact/start` params object, in call order.
    pub(crate) fn compact_params(&self) -> Vec<Value> {
        self.state.compact_params.lock().expect("compact params").clone()
    }

    /// The turn the server still considers live for `thread_id`.
    pub(crate) fn live_turn(&self, thread_id: &str) -> Option<String> {
        self.state
            .live_turns
            .lock()
            .expect("live turns")
            .get(thread_id)
            .cloned()
    }

    /// Echo a thread's prompts (and steers) back as server-generated user
    /// messages: the turn's content then comes from the request itself.
    pub(crate) fn echo_prompts(&self, thread_id: &str) {
        self.state
            .echo_prompts
            .lock()
            .expect("echoed prompts")
            .insert(thread_id.to_string());
    }

    /// The models `model/list` serves.
    pub(crate) fn set_models(&self, models: Vec<Value>) {
        *self.state.models.lock().expect("models") = models;
    }

    /// The answer `mcpServerStatus/list` serves (issue #1440).
    pub(crate) fn set_mcp_server_statuses(&self, response: Value) {
        *self
            .state
            .mcp_status_response
            .lock()
            .expect("mcp status response") = response;
    }

    /// Serve one queued response per `mcpServerStatus/list` request instead of
    /// repeating [`Self::set_mcp_server_statuses`]'s single answer.
    pub(crate) fn set_mcp_server_status_pages(&self, pages: Vec<Value>) {
        *self.state.mcp_status_pages.lock().expect("mcp status pages") = pages.into();
    }

    /// Every `mcpServerStatus/list` request's params, in call order.
    pub(crate) fn mcp_status_params(&self) -> Vec<Value> {
        self.state
            .mcp_status_params
            .lock()
            .expect("mcp status params")
            .clone()
    }

    /// The `config/read` result, raw layers included (ticket #908).
    pub(crate) fn set_config_read(&self, result: Value) {
        *self.state.config_read.lock().expect("config read") = result;
    }

    /// `config/read` calls received.
    pub(crate) fn config_read_calls(&self) -> usize {
        self.state.config_read_calls.load(Ordering::SeqCst)
    }

    /// Every `config/read` request's params, in send order.
    pub(crate) fn config_read_params(&self) -> Vec<Value> {
        self.state
            .config_read_params
            .lock()
            .expect("config read params")
            .clone()
    }

    /// Hold every `config/read` answer for `delay` before writing it (a stalled
    /// config read, for the drilled card-callback deadline and the creation
    /// pre-flight). The answer is written from a spawned task, so the delay
    /// stalls only the caller that waits for it, never the serve loop.
    pub(crate) fn set_config_read_delay(&self, delay: std::time::Duration) {
        *self.state.config_read_delay.lock().expect("config read delay") = delay;
    }

    /// The page size `model/list` uses when the caller sends no `limit`.
    pub(crate) fn set_model_page_size(&self, size: usize) {
        self.state.model_page_size.store(size, Ordering::SeqCst);
    }

    /// `model/list` calls received, in order (a paged read proves its pages).
    pub(crate) fn model_list_calls(&self) -> usize {
        self.state.model_list_calls.load(Ordering::SeqCst)
    }

    /// Leave the next `model/list` unanswered: a stalled catalog read.
    pub(crate) fn silence_next_model_list(&self) {
        self.state.silent_model_list.store(true, Ordering::SeqCst);
    }

    /// Hold each `model/list` answer for `delay`: a slow, paginated catalog.
    pub(crate) fn set_model_list_delay(&self, delay: std::time::Duration) {
        *self.state.model_list_delay.lock().expect("model list delay") = delay;
    }

    /// Answer the next `turn/start` with `message` as a JSON-RPC error: a
    /// definite refusal.
    pub(crate) fn reject_next_turn_start(&self, message: &str) {
        *self.state.reject_turn_start.lock().expect("reject turn start") = Some(message.to_string());
    }

    /// Accept the next `turn/start` (persisting and emitting its stream) but
    /// close the connection without answering: the request landed, its response
    /// was lost.
    pub(crate) fn drop_next_turn_start_response(&self) {
        self.state.drop_on_turn_start.store(true, Ordering::SeqCst);
    }

    /// Hold the next `thread/compact/start` reply behind the returned gate.
    pub(crate) fn hold_next_compact_response(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self.state.compact_gate.lock().expect("compact gate") = Some(Arc::clone(&gate));
        self.state.compact_gate_entered.store(0, Ordering::SeqCst);
        gate
    }

    /// How many held `thread/compact/start` replies have reached the gate.
    pub(crate) fn compact_gate_entered(&self) -> usize {
        self.state.compact_gate_entered.load(Ordering::SeqCst)
    }

    /// Answer the next `thread/compact/start` with a JSON-RPC error.
    pub(crate) fn reject_next_compact(&self) {
        self.state.reject_compact.store(true, Ordering::SeqCst);
    }

    /// Accept the next `thread/compact/start` (persisting and emitting the
    /// compaction item) but close the connection without answering.
    pub(crate) fn drop_next_compact_response(&self) {
        self.state.drop_on_compact.store(true, Ordering::SeqCst);
    }

    /// Leave the next `thread/read` unanswered, modelling a stalled request.
    pub(crate) fn silence_next_thread_read(&self) {
        self.state.silent_thread_read.store(true, Ordering::SeqCst);
    }

    /// Hold the next `thread/read` reply behind the returned gate.
    pub(crate) fn hold_next_thread_read_response(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self.state.thread_read_gate.lock().expect("thread read gate") = Some(Arc::clone(&gate));
        self.state.thread_read_gate_entered.store(0, Ordering::SeqCst);
        gate
    }

    /// How many held `thread/read` replies have reached the gate.
    pub(crate) fn thread_read_gate_entered(&self) -> usize {
        self.state.thread_read_gate_entered.load(Ordering::SeqCst)
    }

    /// Answer the next `thread/read` with `thread_id`'s payload whatever was
    /// asked for: a response that names another thread than the request.
    pub(crate) fn answer_next_thread_read_with(&self, thread_id: &str) {
        *self.state.read_returns.lock().expect("read returns") = Some(thread_id.to_string());
    }

    /// Answer the next `thread/read` for `thread_id` with the recorded
    /// no-rollout error (`-32600 no rollout found for thread id <id>`) — the
    /// protocol's own answer for a thread that has not run a turn yet.
    pub(crate) fn answer_next_thread_read_no_rollout(&self, thread_id: &str) {
        *self.state.read_no_rollout.lock().expect("read no rollout") = Some(thread_id.to_string());
    }

    /// Fail the next `thread/read` with a generic server error: a transient
    /// read failure, which is no evidence either way.
    pub(crate) fn reject_next_thread_read(&self) {
        self.state.reject_thread_read.store(true, Ordering::SeqCst);
    }

    /// Hide a thread's in-progress turns from the next `reads` `thread/read`
    /// answers, modelling `/stop` landing before the server persisted the turn.
    pub(crate) fn hide_live_turn_for(&self, thread_id: &str, reads: usize) {
        self.state
            .hide_live_turns
            .lock()
            .expect("hidden live turns")
            .insert(thread_id.to_string(), reads);
    }

    /// The skills `skills/list` serves.
    pub(crate) fn set_skills(&self, skills: Vec<Value>) {
        *self.state.skills.lock().expect("skills") = skills;
    }

    /// The rows `experimentalFeature/list` serves.
    pub(crate) fn set_experimental_features(&self, features: Vec<Value>) {
        *self
            .state
            .experimental_features
            .lock()
            .expect("experimental features") = features;
    }

    /// `experimentalFeature/list` calls received, so a test can prove the
    /// adapter asked the server rather than guessing.
    pub(crate) fn experimental_feature_calls(&self) -> usize {
        self.state.experimental_feature_calls.load(Ordering::SeqCst)
    }
}

/// Count one accepted connection and serve it on its own task. The accept loop
/// is the only platform-specific part of a fake server; this half is shared by
/// the TCP and unix listeners.
fn accept_connection<S>(stream: S, state: Arc<State>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let connection_id = state.next_connection.fetch_add(1, Ordering::SeqCst);
    let (outgoing, incoming) = mpsc::unbounded_channel::<Message>();
    state
        .live
        .lock()
        .expect("live connections")
        .push((connection_id, outgoing.clone()));
    let serving = Arc::clone(&state);
    let cleanup = Arc::clone(&state);
    let handle = tokio::spawn(async move {
        serve(stream, serving, connection_id, outgoing, incoming).await;
        deregister(&cleanup, connection_id);
    });
    // Registered so a test can make the daemon die mid-life (`FakeServer::die`)
    // and break the live connection, not only the listener.
    state.tasks.lock().expect("connection tasks").push(handle);
}

/// Drop every trace of a connection that ended (or died).
fn deregister(state: &State, connection_id: usize) {
    state
        .live
        .lock()
        .expect("live connections")
        .retain(|(id, _)| *id != connection_id);
    for streams in state.subscribers.lock().expect("subscribers").values_mut() {
        streams.retain(|(id, _)| *id != connection_id);
    }
}

async fn wait_until(count: impl Fn() -> usize, expected: usize, what: &str) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while count() < expected {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {expected} {what}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

async fn serve<S>(
    stream: S,
    state: Arc<State>,
    connection_id: usize,
    outgoing: mpsc::UnboundedSender<Message>,
    mut pushed: mpsc::UnboundedReceiver<Message>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Ok(socket) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    // Counted after the handshake: the transport's liveness probe opens a
    // connection to the control path and drops it immediately, and that probe
    // is not a dial. Only a client that completed the WebSocket handshake is.
    state.connections.fetch_add(1, Ordering::SeqCst);
    let (mut sink, mut incoming) = socket.split();
    loop {
        tokio::select! {
            message = incoming.next() => {
                let Some(Ok(message)) = message else { break };
                let Message::Text(text) = message else { continue };
                let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
                if !handle_call(&state, connection_id, &outgoing, &mut sink, value).await {
                    break;
                }
            }
            message = pushed.recv() => {
                let Some(message) = message else { break };
                if sink.send(message).await.is_err() {
                    break;
                }
            }
        }
    }
}

/// Answer one client call. Returns `false` when the connection should stop.
async fn handle_call<S>(
    state: &Arc<State>,
    connection_id: usize,
    outgoing: &mpsc::UnboundedSender<Message>,
    sink: &mut futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<S>, Message>,
    value: Value,
) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // No method means this is the client's ANSWER to a request the server
    // initiated (JSON-RPC responses are the only method-less frames a client
    // sends). Record it, then resolve the request for every subscriber — the
    // real server's `serverRequest/resolved` shape, which is what withdraws
    // the card on the other client.
    if value.get("method").is_none() {
        handle_server_response(state, connection_id, &value);
        return true;
    }
    let id = value.get("id").cloned().unwrap_or(Value::Null);
    let params = value.get("params").cloned().unwrap_or(Value::Null);
    if let Some(method) = value.get("method").and_then(Value::as_str) {
        state.calls.lock().expect("calls").push(method.to_string());
    }
    match value.get("method").and_then(Value::as_str) {
        Some("initialize") => {
            state
                .initialize_params
                .lock()
                .expect("initialize params")
                .push(params.clone());
            if let Some(reject) = &state.reject_initialize {
                return reply_error(sink, id, -32600, reject).await;
            }
            // A broadcast that races the response: the client's correlation
            // loop must skip it, never read it as the reply.
            let broadcast = json!({
                "method": "remoteControl/status/changed",
                "params": { "status": "disabled" },
            });
            if send(sink, broadcast).await.is_err() {
                return false;
            }
            let result = json!({
                "userAgent": state.user_agent,
                "codexHome": "/tmp/codex-home",
                "platformFamily": "unix",
                "platformOs": "linux",
            });
            reply(sink, id, result).await
        }
        Some("initialized") => {
            state.initialized.fetch_add(1, Ordering::SeqCst);
            true
        }
        Some("thread/loaded/list") => {
            state.liveness.fetch_add(1, Ordering::SeqCst);
            reply(sink, id, json!({ "data": [] })).await
        }
        Some("thread/list") => {
            state.list_calls.fetch_add(1, Ordering::SeqCst);
            state
                .list_params
                .lock()
                .expect("list params")
                .push(params.clone());
            replying(sink, id, list_threads(state, &params)).await
        }
        Some("thread/start") => {
            state
                .start_params
                .lock()
                .expect("start params")
                .push(params.clone());
            let cwd = params
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or("/tmp")
                .to_string();
            let thread_id = format!("thread-{}", state.next_thread.fetch_add(1, Ordering::SeqCst));
            let mut thread = ScriptedThread::never_run(&thread_id, &thread_id, &cwd);
            // A creation-time model/provider pair is what the thread now runs
            // (issue #910), so the response states it.
            thread.model = params.get("model").and_then(Value::as_str).map(str::to_string);
            thread.model_provider = params
                .get("modelProvider")
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some(policy) = params.get("approvalPolicy") {
                thread.approval_policy = Some(policy.clone());
            }
            if let Some(sandbox) = params.get("sandbox") {
                thread.sandbox = Some(match sandbox {
                    Value::String(mode) => sandbox_policy_json(mode),
                    other => other.clone(),
                });
            }
            state
                .threads
                .lock()
                .expect("scripted threads")
                .push(thread.clone());
            let mut result = json!({ "thread": thread_json(&thread) });
            insert_thread_settings(&mut result, &thread);
            reply(sink, id, result).await
        }
        Some("thread/delete") => {
            let remaining = state.reject_thread_deletes.load(Ordering::SeqCst);
            if remaining > 0 {
                state.reject_thread_deletes.fetch_sub(1, Ordering::SeqCst);
                return reply_error(sink, id, -32000, "delete refused").await;
            }
            let thread_id = params.get("threadId").and_then(Value::as_str).unwrap_or("");
            state
                .threads
                .lock()
                .expect("scripted threads")
                .retain(|thread| thread.id != thread_id);
            state.subscribers.lock().expect("subscribers").remove(thread_id);
            state
                .deleted_threads
                .lock()
                .expect("deleted threads")
                .push(thread_id.to_string());
            reply(sink, id, json!({})).await
        }
        Some("thread/read") => {
            if state.silent_thread_read.swap(false, Ordering::SeqCst) {
                return true;
            }
            if state.reject_thread_read.swap(false, Ordering::SeqCst) {
                return reply_error(sink, id, -32000, "the thread store is unavailable").await;
            }
            let gate = state.thread_read_gate.lock().expect("thread read gate").take();
            if let Some(gate) = gate {
                state.thread_read_gate_entered.fetch_add(1, Ordering::SeqCst);
                let _permit = gate.acquire().await.expect("thread read gate");
            }
            let requested = params.get("threadId").and_then(Value::as_str).unwrap_or("");
            let substituted = state.read_returns.lock().expect("read returns").take();
            let thread_id = substituted.as_deref().unwrap_or(requested);
            // The recorded no-rollout answer, when a test scripts it: a child
            // thread the server no longer holds is `Gone` evidence, and the
            // shape must be the one the real protocol uses.
            if state
                .read_no_rollout
                .lock()
                .expect("read no rollout")
                .take()
                .as_deref()
                == Some(thread_id)
            {
                return reply_error(
                    sink,
                    id,
                    -32600,
                    &format!("no rollout found for thread id {thread_id}"),
                )
                .await;
            }
            let hide_live = {
                let mut hidden = state.hide_live_turns.lock().expect("hidden live turns");
                match hidden.get_mut(thread_id) {
                    Some(remaining) if *remaining > 0 => {
                        *remaining -= 1;
                        true
                    }
                    _ => false,
                }
            };
            match find_thread(state, thread_id) {
                Some(mut thread) => {
                    if hide_live {
                        for turn in &mut thread.turns {
                            if turn.get("status").and_then(Value::as_str) == Some("inProgress") {
                                turn["status"] = json!("completed");
                            }
                        }
                    }
                    replying(sink, id, json!({ "thread": thread_json(&thread) })).await
                }
                None => reply_error(sink, id, -32600, &format!("thread not found: {thread_id}")).await,
            }
        }
        Some("thread/turns/list") => {
            state.turns_calls.fetch_add(1, Ordering::SeqCst);
            state
                .turns_params
                .lock()
                .expect("turns params")
                .push(params.clone());
            let thread_id = params.get("threadId").and_then(Value::as_str).unwrap_or("");
            let Some(thread) = find_thread(state, thread_id) else {
                return reply_error(sink, id, -32600, &format!("thread not found: {thread_id}")).await;
            };
            if thread.malformed_turns_page {
                return replying(sink, id, json!({ "nextCursor": null, "backwardsCursor": null })).await;
            }
            let remaining = state.fail_turns_pages.load(Ordering::SeqCst);
            if remaining > 0 {
                state.fail_turns_pages.fetch_sub(1, Ordering::SeqCst);
                return replying(sink, id, json!({ "nextCursor": null, "backwardsCursor": null })).await;
            }
            let offset = params
                .get("cursor")
                .and_then(Value::as_str)
                .and_then(|cursor| cursor.parse::<usize>().ok())
                .unwrap_or(0)
                .min(thread.turns.len());
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|limit| limit as usize)
                .filter(|limit| *limit > 0)
                .unwrap_or(2);
            let end = (offset + limit).min(thread.turns.len());
            let next = if thread.repeat_turns_cursor {
                Some(json!("0"))
            } else {
                (end < thread.turns.len()).then(|| json!(end.to_string()))
            };
            let result = json!({
                "data": thread.turns[offset..end],
                "nextCursor": next,
                "backwardsCursor": null,
            });
            if thread.turns_page_delay_ms == 0 {
                return replying(sink, id, result).await;
            }
            // Reply from a spawned task so the serve loop keeps forwarding
            // pushed notifications while the page is "in flight".
            let outgoing = outgoing.clone();
            let delay = thread.turns_page_delay_ms;
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                let _ = outgoing.send(Message::Text(
                    json!({ "jsonrpc": "2.0", "id": id, "result": result })
                        .to_string()
                        .into(),
                ));
            });
            true
        }
        Some("test/malformed") => {
            // A broken peer: a text frame that is not JSON. The client must
            // close the connection and fail the request instead of waiting.
            return send_text(sink, "this frame is not json").await;
        }
        Some("turn/start") => {
            state.turn_starts.fetch_add(1, Ordering::SeqCst);
            let thread_id = params.get("threadId").and_then(Value::as_str).unwrap_or("");
            state
                .turn_params
                .lock()
                .expect("turn params")
                .entry(thread_id.to_string())
                .or_default()
                .push(params.clone());
            let rejected = state.reject_turn_start.lock().expect("reject turn start").take();
            if let Some(message) = rejected {
                return reply_error(sink, id, -32000, &message).await;
            }
            let drop_response = state.drop_on_turn_start.swap(false, Ordering::SeqCst);
            let echo = state
                .echo_prompts
                .lock()
                .expect("echoed prompts")
                .contains(thread_id);
            // The spike's fold: a `turn/start` while a turn is active is
            // accepted into that turn and returns ITS id, never a second turn.
            let folded = state
                .live_turns
                .lock()
                .expect("live turns")
                .get(thread_id)
                .cloned();
            if let Some(live) = folded {
                let live_started = state
                    .live_turn_started_at
                    .lock()
                    .expect("live turn startedAt")
                    .get(thread_id)
                    .copied();
                let mut turn = json!({ "id": live, "status": "inProgress" });
                let omit_started = state.omit_fold_started_at.swap(false, Ordering::SeqCst);
                if let Some(started) = live_started
                    && !omit_started
                {
                    turn["startedAt"] = json!(started);
                }
                if !drop_response && !reply(sink, id, json!({ "turn": turn })).await {
                    return false;
                }
                if echo {
                    emit_user_message(state, thread_id, &live, &params, false);
                }
                return !drop_response;
            }
            let turn_id = format!("turn-{}", state.next_turn.fetch_add(1, Ordering::SeqCst));
            let started_at = state
                .next_turn_started_at
                .lock()
                .expect("next turn startedAt")
                .take()
                .unwrap_or_else(now_secs);
            state
                .live_turns
                .lock()
                .expect("live turns")
                .insert(thread_id.to_string(), turn_id.clone());
            state
                .live_turn_started_at
                .lock()
                .expect("live turn startedAt")
                .insert(thread_id.to_string(), started_at);
            // The initiating connection is a subscriber of its own turn (the
            // spike's A received the stream without an explicit resume), so
            // `turn/*`, `item/*` and `error` reach it.
            {
                let mut subscribers = state.subscribers.lock().expect("subscribers");
                let streams = subscribers.entry(thread_id.to_string()).or_default();
                if !streams.iter().any(|(id, _)| *id == connection_id) {
                    streams.push((connection_id, outgoing.clone()));
                }
            }
            let result = json!({
                "turn": { "id": turn_id, "status": "inProgress", "startedAt": started_at, "items": [] }
            });
            // A test can hold this reply to record a newer pending while the
            // request is in flight (spec #922's compare-and-set).
            let gate = state.turn_start_gate.lock().expect("turn start gate").take();
            if let Some(gate) = gate {
                state.turn_start_gate_entered.fetch_add(1, Ordering::SeqCst);
                let _permit = gate.acquire().await.expect("turn start gate");
            }
            // A silent start persists and streams the turn but never answers:
            // the client can never cache the id (a cancelled cleanup must find
            // it from the thread itself).
            let silent = state.silent_turn_start.swap(false, Ordering::SeqCst);
            if !drop_response && !silent && !reply(sink, id, result).await {
                return false;
            }
            emit(
                state,
                thread_id,
                "turn/started",
                json!({
                    "threadId": thread_id,
                    "turn": { "id": turn_id, "status": "inProgress", "startedAt": started_at, "items": [] },
                }),
            );
            if echo {
                emit_user_message(state, thread_id, &turn_id, &params, true);
            }
            // The server, not the test, emits the stream: a turn started on
            // this connection fans out to every subscriber of the thread.
            let scripted = {
                let turns = state.scripted_turns.lock().expect("scripted turns");
                turns
                    .get(thread_id)
                    .or_else(|| turns.get("*"))
                    .cloned()
                    .unwrap_or_default()
            };
            for (method, params) in &scripted {
                // A real turn notification names its thread; a test script need
                // not repeat the id `thread/start` assigned.
                let mut params = params.clone();
                if let Some(object) = params.as_object_mut() {
                    object.entry("threadId").or_insert_with(|| json!(thread_id));
                }
                emit(state, thread_id, method, params);
                if method == "turn/completed" {
                    state.live_turns.lock().expect("live turns").remove(thread_id);
                    state
                        .live_turn_started_at
                        .lock()
                        .expect("live turn startedAt")
                        .remove(thread_id);
                }
            }
            !drop_response
        }
        Some("turn/steer") => {
            let thread_id = params.get("threadId").and_then(Value::as_str).unwrap_or("");
            state
                .steer_params
                .lock()
                .expect("steer params")
                .push(params.clone());
            let live = state
                .live_turns
                .lock()
                .expect("live turns")
                .get(thread_id)
                .cloned();
            let Some(live) = live else {
                // The protocol's precondition: `expectedTurnId` must name the
                // active turn, and an idle thread has none.
                return reply_error(sink, id, -32600, "no active turn to steer").await;
            };
            let expected = params.get("expectedTurnId").and_then(Value::as_str);
            if expected != Some(live.as_str()) {
                return reply_error(
                    sink,
                    id,
                    -32600,
                    &format!("expectedTurnId {expected:?} does not match the active turn {live}"),
                )
                .await;
            }
            if !reply(sink, id, json!({ "turnId": live })).await {
                return false;
            }
            // A steer is a user message inside the active turn: the adapter
            // renders it through the ordinary item path (ADR-0090's amendment).
            emit_user_message(state, thread_id, &live, &params, true);
            true
        }
        Some("turn/interrupt") => {
            let thread_id = params.get("threadId").and_then(Value::as_str).unwrap_or("");
            state
                .interrupt_params
                .lock()
                .expect("interrupt params")
                .push(params.clone());
            if !reply(sink, id, json!({})).await {
                return false;
            }
            let live = state.live_turns.lock().expect("live turns").remove(thread_id);
            if let Some(turn_id) = live {
                let started_at = state
                    .live_turn_started_at
                    .lock()
                    .expect("live turn startedAt")
                    .remove(thread_id)
                    .unwrap_or_else(now_secs);
                emit(
                    state,
                    thread_id,
                    "turn/completed",
                    json!({
                        "threadId": thread_id,
                        "turn": {
                            "id": turn_id,
                            "status": "interrupted",
                            "startedAt": started_at,
                            "completedAt": now_secs() + 1,
                        },
                    }),
                );
            }
            true
        }
        Some("thread/compact/start") => {
            let thread_id = params.get("threadId").and_then(Value::as_str).unwrap_or("");
            state
                .compact_params
                .lock()
                .expect("compact params")
                .push(params.clone());
            let gate = state.compact_gate.lock().expect("compact gate").take();
            if let Some(gate) = gate {
                state.compact_gate_entered.fetch_add(1, Ordering::SeqCst);
                let _permit = gate.acquire().await.expect("compact gate");
            }
            if state.reject_compact.swap(false, Ordering::SeqCst) {
                return reply_error(sink, id, -32000, "compaction refused").await;
            }
            let drop_response = state.drop_on_compact.swap(false, Ordering::SeqCst);
            if !drop_response && !reply(sink, id, json!({})).await {
                return false;
            }
            // Codex reports the compaction as a `contextCompaction` item inside
            // a turn; when none is running, the compaction turn is its own.
            let (turn_id, created) = match state
                .live_turns
                .lock()
                .expect("live turns")
                .get(thread_id)
                .cloned()
            {
                Some(turn_id) => (turn_id, false),
                None => {
                    let turn_id = format!("turn-{}", state.next_turn.fetch_add(1, Ordering::SeqCst));
                    (turn_id, true)
                }
            };
            if created {
                emit(
                    state,
                    thread_id,
                    "turn/started",
                    json!({
                        "threadId": thread_id,
                        "turn": { "id": turn_id, "status": "inProgress", "startedAt": now_secs() },
                    }),
                );
            }
            let item_id = format!("item-{}", state.next_item.fetch_add(1, Ordering::SeqCst));
            emit(
                state,
                thread_id,
                "item/completed",
                json!({
                    "threadId": thread_id,
                    "turnId": turn_id,
                    "completedAtMs": now_ms(),
                    "item": { "type": "contextCompaction", "id": item_id },
                }),
            );
            if created {
                emit(
                    state,
                    thread_id,
                    "turn/completed",
                    json!({
                        "threadId": thread_id,
                        "turn": {
                            "id": turn_id,
                            "status": "completed",
                            "startedAt": now_secs(),
                            "completedAt": now_secs() + 1,
                        },
                    }),
                );
            }
            !drop_response
        }
        Some("experimentalFeature/list") => {
            state.experimental_feature_calls.fetch_add(1, Ordering::SeqCst);
            let (data, next) = {
                let features = state.experimental_features.lock().expect("experimental features");
                let offset = params
                    .get("cursor")
                    .and_then(Value::as_str)
                    .and_then(|cursor| cursor.parse::<usize>().ok())
                    .unwrap_or(0)
                    .min(features.len());
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|limit| limit as usize)
                    .filter(|limit| *limit > 0)
                    .unwrap_or(200);
                let end = (offset + limit).min(features.len());
                let next = (end < features.len()).then(|| json!(end.to_string()));
                (features[offset..end].to_vec(), next)
            };
            replying(sink, id, json!({ "data": data, "nextCursor": next })).await
        }
        Some("config/read") => {
            state.config_read_calls.fetch_add(1, Ordering::SeqCst);
            state
                .config_read_params
                .lock()
                .expect("config read params")
                .push(params.clone());
            let result = state.config_read.lock().expect("config read").clone();
            let delay = *state.config_read_delay.lock().expect("config read delay");
            if delay.is_zero() {
                return replying(sink, id, result).await;
            }
            // Answer from a spawned task so the serve loop keeps serving: a
            // wedged config read must not also block the requests queued behind
            // it — the client's own bound is what abandons it, and a late
            // answer for an abandoned call is ignored by the transport.
            let outgoing = outgoing.clone();
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                let _ = outgoing.send(Message::Text(
                    json!({ "jsonrpc": "2.0", "id": id, "result": result })
                        .to_string()
                        .into(),
                ));
            });
            true
        }
        Some("model/list") => {
            state.model_list_calls.fetch_add(1, Ordering::SeqCst);
            if state.silent_model_list.swap(false, Ordering::SeqCst) {
                return true;
            }
            let delay = *state.model_list_delay.lock().expect("model list delay");
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let models = state.models.lock().expect("models").clone();
            let offset = params
                .get("cursor")
                .and_then(Value::as_str)
                .and_then(|cursor| cursor.parse::<usize>().ok())
                .unwrap_or(0)
                .min(models.len());
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|limit| limit as usize)
                .filter(|limit| *limit > 0)
                .unwrap_or_else(|| state.model_page_size.load(Ordering::SeqCst));
            let end = (offset + limit).min(models.len());
            let next = (end < models.len()).then(|| json!(end.to_string()));
            replying(
                sink,
                id,
                json!({ "data": models[offset..end], "nextCursor": next }),
            )
            .await
        }
        Some("skills/list") => {
            let cwd = params
                .get("cwds")
                .and_then(Value::as_array)
                .and_then(|cwds| cwds.first())
                .and_then(Value::as_str)
                .unwrap_or_default();
            let skills = state.skills.lock().expect("skills").clone();
            replying(
                sink,
                id,
                json!({ "data": [{ "cwd": cwd, "skills": skills, "errors": [] }] }),
            )
            .await
        }
        Some("mcpServerStatus/list") => {
            state
                .mcp_status_params
                .lock()
                .expect("mcp status params")
                .push(params.clone());
            let result = {
                let mut pages = state.mcp_status_pages.lock().expect("mcp status pages");
                if pages.is_empty() {
                    state
                        .mcp_status_response
                        .lock()
                        .expect("mcp status response")
                        .clone()
                } else {
                    pages.pop_front().expect("checked non-empty")
                }
            };
            replying(sink, id, result).await
        }
        Some("thread/resume") => {
            state.resume_calls.fetch_add(1, Ordering::SeqCst);
            state
                .resume_params
                .lock()
                .expect("resume params")
                .push(params.clone());
            if state.silent_resume.swap(false, Ordering::SeqCst) {
                return true;
            }
            if state.reject_resume.load(Ordering::SeqCst) > 0 {
                state.reject_resume.fetch_sub(1, Ordering::SeqCst);
                return reply_error(sink, id, -32600, "thread resume failed transiently").await;
            }
            let thread_id = params.get("threadId").and_then(Value::as_str).unwrap_or("");
            let Some(thread) = find_thread(state, thread_id) else {
                return reply_error(sink, id, -32600, &format!("thread not found: {thread_id}")).await;
            };
            if !thread.has_history {
                // The spike's exact shape (ADR-0090 amendment, question 2).
                return reply_error(
                    sink,
                    id,
                    -32600,
                    &format!("no rollout found for thread id {thread_id}"),
                )
                .await;
            }
            let had_subscribers = state
                .subscribers
                .lock()
                .expect("subscribers")
                .get(thread_id)
                .is_some_and(|streams| !streams.is_empty());
            let live_turn = state
                .live_turns
                .lock()
                .expect("live turns")
                .contains_key(thread_id);
            if let Some(config) = params.get("config").filter(|config| !config.is_null()) {
                if had_subscribers || live_turn {
                    state.ignored_overrides.fetch_add(1, Ordering::SeqCst);
                } else {
                    state
                        .thread_configs
                        .lock()
                        .expect("thread configs")
                        .insert(thread_id.to_string(), config.clone());
                }
            }
            {
                let mut subscribers = state.subscribers.lock().expect("subscribers");
                let streams = subscribers.entry(thread_id.to_string()).or_default();
                // Resuming twice on one connection is the same subscription,
                // not a second stream (the spike re-resumed successfully).
                if !streams.iter().any(|(id, _)| *id == connection_id) {
                    streams.push((connection_id, outgoing.clone()));
                }
            }
            let mut result = json!({
                "approvalsReviewer": "user",
                "cwd": thread.cwd,
                "model": "gpt-5",
                "modelProvider": "openai",
                "thread": thread_json(&thread),
            });
            insert_thread_settings(&mut result, &thread);
            reply(sink, id, result).await
        }
        Some("thread/settings/update") => {
            state
                .settings_update_params
                .lock()
                .expect("settings update params")
                .push(params.clone());
            if state.silent_settings_update.swap(false, Ordering::SeqCst) {
                return true;
            }
            let without_broadcast = state
                .ack_settings_update_without_broadcast
                .swap(false, Ordering::SeqCst);
            let thread_id = params.get("threadId").and_then(Value::as_str).unwrap_or("");
            let Some(thread) = find_thread(state, thread_id) else {
                return reply_error(sink, id, -32600, &format!("thread not found: {thread_id}")).await;
            };
            let missing = {
                let mut threads = state.threads.lock().expect("scripted threads");
                match threads.iter_mut().find(|thread| thread.id == thread_id) {
                    Some(entry) => {
                        if let Some(policy) = params.get("approvalPolicy") {
                            entry.approval_policy = Some(policy.clone());
                        }
                        if let Some(policy) = params.get("sandboxPolicy") {
                            entry.sandbox = Some(policy.clone());
                        }
                        false
                    }
                    None => true,
                }
            };
            if missing {
                return reply_error(sink, id, -32600, &format!("thread not found: {thread_id}")).await;
            }
            let updated = find_thread(state, thread_id).unwrap_or(thread);
            if !without_broadcast {
                emit(
                    state,
                    thread_id,
                    "thread/settings/updated",
                    json!({
                        "threadId": thread_id,
                        "threadSettings": {
                            "approvalPolicy": updated.approval_policy,
                            "sandboxPolicy": updated.sandbox,
                            "model": updated.model.clone().unwrap_or_else(|| "gpt-5".to_string()),
                            "modelProvider": updated.model_provider.clone().unwrap_or_else(|| "openai".to_string()),
                        },
                    }),
                );
            }
            reply(sink, id, json!({})).await
        }
        Some("thread/unsubscribe") => {
            state.unsubscribe_calls.fetch_add(1, Ordering::SeqCst);
            if state.silent_unsubscribe.load(Ordering::SeqCst) > 0 {
                state.silent_unsubscribe.fetch_sub(1, Ordering::SeqCst);
                return true;
            }
            if state.reject_unsubscribe.load(Ordering::SeqCst) > 0 {
                state.reject_unsubscribe.fetch_sub(1, Ordering::SeqCst);
                return reply_error(sink, id, -32600, "thread unsubscribe failed").await;
            }
            let thread_id = params.get("threadId").and_then(Value::as_str).unwrap_or("");
            let status = {
                let mut subscribers = state.subscribers.lock().expect("subscribers");
                let streams = subscribers.entry(thread_id.to_string()).or_default();
                let before = streams.len();
                // Only this connection leaves; another subscriber's stream is
                // untouched (the spike's question 2).
                streams.retain(|(id, _)| *id != connection_id);
                if streams.len() < before {
                    "unsubscribed"
                } else {
                    "notSubscribed"
                }
            };
            reply(sink, id, json!({ "status": status })).await
        }
        Some("thread/name/set") => {
            let thread_id = params.get("threadId").and_then(Value::as_str).unwrap_or("");
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let renamed = {
                let mut threads = state.threads.lock().expect("scripted threads");
                match threads.iter_mut().find(|thread| thread.id == thread_id) {
                    Some(thread) => {
                        thread.name = Some(name.to_string());
                        true
                    }
                    None => false,
                }
            };
            if renamed {
                reply(sink, id, json!({})).await
            } else {
                reply_error(sink, id, -32600, &format!("thread not found: {thread_id}")).await
            }
        }
        _ => true,
    }
}

/// Record one client answer to a server-initiated request and broadcast the
/// resolution, modelling the real server's peer behaviour: whichever client
/// answers, every subscriber sees `serverRequest/resolved`.
fn handle_server_response(state: &State, connection_id: usize, value: &Value) {
    let id = value.get("id").cloned().unwrap_or(Value::Null);
    let result = value.get("result").cloned();
    let error = value.get("error").cloned();
    state
        .server_request_replies
        .lock()
        .expect("server request replies")
        .push(ServerRequestReply {
            connection: connection_id,
            id: id.clone(),
            result,
            error,
        });

    let request = state
        .server_requests
        .lock()
        .expect("server requests")
        .iter()
        .find(|request| request.id == id)
        .cloned();
    let Some(request) = request else {
        // A response to something this server never asked (a client bug, or a
        // second answer after the first resolved it). Recorded above; nothing
        // to broadcast.
        return;
    };
    match request.thread_id {
        Some(thread_id) => emit(
            state,
            &thread_id,
            "serverRequest/resolved",
            json!({ "threadId": thread_id, "requestId": id }),
        ),
        None => {
            let message = Message::Text(
                json!({
                    "jsonrpc": "2.0",
                    "method": "serverRequest/resolved",
                    "params": { "requestId": id },
                })
                .to_string()
                .into(),
            );
            state
                .live
                .lock()
                .expect("live connections")
                .retain(|(_, connection)| connection.send(message.clone()).is_ok());
        }
    }
}

/// Send one notification to a thread's subscribers only (the `turn/*` and
/// `item/*` shape). Never to the whole server: a broadcast would also reach a
/// connection that never subscribed.
fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn now_secs() -> i64 {
    jiff::Timestamp::now().as_second()
}

fn emit(state: &State, thread_id: &str, method: &str, params: Value) {
    record_event(state, thread_id, method, &params);
    let message = Message::Text(
        json!({ "jsonrpc": "2.0", "method": method, "params": params })
            .to_string()
            .into(),
    );
    if let Some(streams) = state.subscribers.lock().expect("subscribers").get_mut(thread_id) {
        streams.retain(|(_, stream)| stream.send(message.clone()).is_ok());
    }
}

/// Fold a server-originated notification into the thread's stored history, as
/// the real daemon persists a rollout. A later `thread/resume` then carries the
/// turn even though this connection emitted its stream before anyone
/// subscribed — and `has_history` flips exactly as the spike observed (a
/// thread with a completed turn is resumable).
fn record_event(state: &State, thread_id: &str, method: &str, params: &Value) {
    let mut threads = state.threads.lock().expect("scripted threads");
    let Some(thread) = threads.iter_mut().find(|thread| thread.id == thread_id) else {
        return;
    };
    match method {
        "turn/started" => {
            let Some(turn) = params.get("turn") else { return };
            let Some(id) = turn.get("id").and_then(Value::as_str) else {
                return;
            };
            entry(thread, id, turn);
        }
        "item/started" | "item/completed" => {
            let (Some(item), Some(turn_id)) =
                (params.get("item"), params.get("turnId").and_then(Value::as_str))
            else {
                return;
            };
            let Some(item_id) = item.get("id").and_then(Value::as_str) else {
                return;
            };
            let Some(recorded) = thread
                .turns
                .iter_mut()
                .find(|turn| turn.get("id").and_then(Value::as_str) == Some(turn_id))
            else {
                return;
            };
            let Some(items) = recorded.get_mut("items").and_then(Value::as_array_mut) else {
                return;
            };
            match items
                .iter_mut()
                .find(|existing| existing.get("id").and_then(Value::as_str) == Some(item_id))
            {
                Some(existing) => *existing = item.clone(),
                None => items.push(item.clone()),
            }
        }
        "turn/completed" => {
            let Some(turn) = params.get("turn") else { return };
            let Some(id) = turn.get("id").and_then(Value::as_str) else {
                return;
            };
            entry(thread, id, turn);
        }
        _ => {}
    }
}

/// Insert or update one stored turn. An existing turn keeps its items (a
/// completion carries only the turn's status and stamps).
fn entry(thread: &mut ScriptedThread, id: &str, turn: &Value) {
    thread.has_history = true;
    if let Some(recorded) = thread
        .turns
        .iter_mut()
        .find(|recorded| recorded.get("id").and_then(Value::as_str) == Some(id))
    {
        recorded["status"] = turn.get("status").cloned().unwrap_or(json!("inProgress"));
        recorded["completedAt"] = turn.get("completedAt").cloned().unwrap_or(Value::Null);
        recorded["error"] = turn.get("error").cloned().unwrap_or(Value::Null);
        return;
    }
    thread.turns.push(json!({
        "id": id,
        "status": turn.get("status").cloned().unwrap_or(json!("inProgress")),
        "startedAt": turn.get("startedAt").cloned().unwrap_or(Value::Null),
        "completedAt": turn.get("completedAt").cloned().unwrap_or(Value::Null),
        "error": turn.get("error").cloned().unwrap_or(Value::Null),
        "items": turn.get("items").cloned().unwrap_or(json!([])),
    }));
}

/// Persist the request's own `input` as a server-generated `userMessage` item:
/// what cola sent, as the server writes it. `opened` also emits the item's
/// `item/started`; a steer emits the completed item alone, so the text appears
/// exactly once in the transcript either way.
fn emit_user_message(state: &State, thread_id: &str, turn_id: &str, params: &Value, opened: bool) {
    let Some(text) = params.get("input").and_then(Value::as_array).and_then(|input| {
        input.iter().find_map(|part| {
            (part.get("type").and_then(Value::as_str) == Some("text"))
                .then(|| part.get("text").and_then(Value::as_str))
                .flatten()
        })
    }) else {
        return;
    };
    let item_id = format!("item-user-{}", state.next_item.fetch_add(1, Ordering::SeqCst));
    let client_id = params.get("clientUserMessageId").cloned().unwrap_or(Value::Null);
    let item = json!({
        "type": "userMessage",
        "id": item_id,
        "clientId": client_id,
        "content": [{ "type": "text", "text": text, "textElements": [] }],
    });
    if opened {
        emit(
            state,
            thread_id,
            "item/started",
            json!({
                "threadId": thread_id,
                "turnId": turn_id,
                "startedAtMs": now_secs() * 1000,
                "item": item,
            }),
        );
    }
    emit(
        state,
        thread_id,
        "item/completed",
        json!({
            "threadId": thread_id,
            "turnId": turn_id,
            "completedAtMs": now_secs() * 1000 + 1,
            "item": item,
        }),
    );
}

fn find_thread(state: &State, thread_id: &str) -> Option<ScriptedThread> {
    state
        .threads
        .lock()
        .expect("scripted threads")
        .iter()
        .find(|thread| thread.id == thread_id)
        .cloned()
}

/// The page `thread/list` answers: cwd/source filters, an opaque cursor as an
/// offset, and `nextCursor` only while another page remains.
fn list_threads(state: &State, params: &Value) -> Value {
    let cwd = params.get("cwd");
    let sources = params
        .get("sourceKinds")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let matching: Vec<ScriptedThread> = state
        .threads
        .lock()
        .expect("scripted threads")
        .iter()
        .filter(|thread| match cwd {
            Some(Value::String(path)) => thread.cwd == *path,
            Some(Value::Array(paths)) => paths
                .iter()
                .filter_map(Value::as_str)
                .any(|path| thread.cwd == path),
            _ => true,
        })
        .filter(|thread| {
            sources.is_empty()
                || sources
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|source| thread.source == source)
        })
        .cloned()
        .collect();

    let offset = params
        .get("cursor")
        .and_then(Value::as_str)
        .and_then(|cursor| cursor.parse::<usize>().ok())
        .unwrap_or(0)
        .min(matching.len());
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .map(|limit| limit as usize)
        .filter(|limit| *limit > 0)
        .unwrap_or(state.page_size);
    let end = (offset + limit).min(matching.len());
    let data: Vec<Value> = matching[offset..end].iter().map(thread_json).collect();
    let next = (end < matching.len()).then(|| json!(end.to_string()));
    json!({ "data": data, "nextCursor": next })
}

fn sandbox_policy_json(mode: &str) -> Value {
    let kind = match mode {
        "read-only" => "readOnly",
        "workspace-write" => "workspaceWrite",
        "danger-full-access" => "dangerFullAccess",
        other => return json!(other),
    };
    json!({ "type": kind })
}

fn insert_thread_settings(result: &mut Value, thread: &ScriptedThread) {
    let Some(object) = result.as_object_mut() else {
        return;
    };
    if let Some(approval) = &thread.approval_policy {
        object.insert("approvalPolicy".to_string(), approval.clone());
    }
    if let Some(sandbox) = &thread.sandbox {
        object.insert("sandbox".to_string(), sandbox.clone());
    }
}

/// One thread in the wire shape `0.166.0` defines. The full required set is
/// present so the client decodes the real contract, not a relaxed fixture.
fn thread_json(thread: &ScriptedThread) -> Value {
    let turns = match thread.read_turn_limit {
        Some(limit) => &thread.turns[..thread.turns.len().min(limit)],
        None => &thread.turns[..],
    };
    json!({
        "id": thread.id,
        "sessionId": thread.session_id,
        "name": thread.name,
        "parentThreadId": thread.parent_thread_id,
        "preview": thread.preview,
        "cwd": thread.cwd,
        "createdAt": thread.created_at,
        "updatedAt": thread.updated_at,
        "cliVersion": "0.166.0",
        "model": thread.model,
        "modelProvider": thread.model_provider,
        "ephemeral": false,
        "projectId": null,
        "source": thread.source,
        "status": thread.status.clone().unwrap_or_else(|| json!({ "type": "notLoaded" })),
        "turns": turns,
    })
}

async fn send_text<S>(
    sink: &mut futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<S>, Message>,
    text: &str,
) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    sink.send(Message::Text(text.to_string().into())).await.is_ok()
}

async fn send<S>(
    sink: &mut futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<S>, Message>,
    value: Value,
) -> std::result::Result<(), ()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    sink.send(Message::Text(value.to_string().into()))
        .await
        .map_err(|_| ())
}

async fn replying<S>(
    sink: &mut futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<S>, Message>,
    id: Value,
    result: Value,
) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    reply(sink, id, result).await
}

async fn reply<S>(
    sink: &mut futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<S>, Message>,
    id: Value,
    result: Value,
) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    send(sink, json!({ "jsonrpc": "2.0", "id": id, "result": result }))
        .await
        .is_ok()
}

async fn reply_error<S>(
    sink: &mut futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<S>, Message>,
    id: Value,
    code: i64,
    message: &str,
) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    send(
        sink,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        }),
    )
    .await
    .is_ok()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// The fit check must measure the root **plus** its suffix. `Path::join`
    /// replaces the root when the argument is absolute, so a leading `/` on the
    /// suffix would silently measure 53 bytes and pronounce every root short —
    /// the exact no-op that let a macOS `$TMPDIR` root through. This pins both
    /// sides on every unix, not only where a socket actually fails to bind.
    #[test]
    fn a_fixture_root_is_measured_with_its_socket_suffix() {
        assert!(socket_path_fits(Path::new("/tmp/colaAbCdEf")));
        // A real macOS `$TMPDIR`: `/var/folders/<xx>/<32 hex>/T/` plus ours.
        assert!(!socket_path_fits(Path::new(
            "/var/folders/2x/abcdefghijklmnopqrstuvwxyz012345/T/colaAbCdEf"
        )));
    }

    /// The helper returns a root whose deepest control socket can bind where
    /// `sun_path` is tightest (macOS), and it is a short base rather than the
    /// long `$TMPDIR` one.
    #[test]
    fn the_socket_fixture_root_is_short_enough_to_bind() {
        let root = socket_tempdir();
        assert!(socket_path_fits(root.path()), "{}", root.path().display());
        assert!(
            root.path().join(DEEPEST_FIXTURE_SOCKET).as_os_str().len() < SUN_PATH_MAX,
            "{}",
            root.path().join(DEEPEST_FIXTURE_SOCKET).display()
        );
    }

    #[test]
    fn the_socket_fixture_root_does_not_look_like_a_cola_process_path() {
        let root = socket_tempdir();
        assert!(
            !path_contains_cola(root.path()),
            "the fixture root must not look like a cola process path: {}",
            root.path().display()
        );
    }

    /// A lexical base without `cola` can still resolve into a cola-named real
    /// directory; identity reads the resolved path, so the guard must too.
    #[test]
    fn a_symlinked_fixture_base_is_checked_after_resolution() {
        let dir = fixture_tempdir_in(Path::new("/tmp")).unwrap();
        let target = dir.path().join("cola-runner");
        std::fs::create_dir(&target).unwrap();
        let link = dir.path().join("clean");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(!link.to_string_lossy().contains("cola"));
        assert!(path_contains_cola(&link));
        assert!(!path_contains_cola(dir.path()));
    }
}

/// The finder runs on every platform — the Windows suite is where it matters —
/// so it lives outside the unix-only module above, whose root helper does not
/// exist there.
#[cfg(test)]
mod finder_tests {
    use std::process::Stdio;
    use std::time::Duration;

    use tokio::process::Command;

    use super::*;

    /// The compiled proxy fixture's full executable path must never look like
    /// a cola process to the companion helper sweep (#1501).
    #[test]
    fn the_proxy_helper_path_is_not_a_cola_process_path() {
        let helper = proxy_helper();
        assert!(
            !path_contains_cola(&helper),
            "the proxy helper path must not contain `cola`: {}",
            helper.display()
        );
    }

    /// A process that appears **after** the first refresh must still be found:
    /// the reused `System` resolves the new pid's command line as a delta
    /// (`UpdateKind::OnlyIfNotSet`). Refreshing only the pids an earlier call
    /// already knew would make the finder blind to every fresh spawn — exactly
    /// the discovery the cancelled-handshake test depends on (#993).
    #[tokio::test]
    async fn a_child_spawned_after_the_first_refresh_is_found() {
        // Bound for the whole test but **never accepted**: a connect completes
        // through the listen backlog, and the relay then blocks in its
        // socket→stdout pump — a live child, which is all this test needs. An
        // accept task would race the kill below, because the child is in the
        // process table before it has dialled.
        let daemon = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a silent daemon");
        let address = daemon.local_addr().expect("address");
        let target = PathBuf::from(format!("tcp://{address}"));

        let mut finder = ProxyChildFinder::new();
        // This refresh runs before the child exists, so only a later, delta
        // refresh can ever see it.
        assert_eq!(finder.find(&target), None, "no fixture dials this target yet");

        let mut child = Command::new(proxy_helper())
            .arg("app-server")
            .arg("proxy")
            .arg("--sock")
            .arg(&target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn the relay fixture");
        let pid = child.id().expect("the fixture's pid") as i32;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            if finder.find(&target) == Some(pid) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the finder never saw the fixture spawned after its first refresh"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}
