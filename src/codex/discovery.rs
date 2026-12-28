//! Daemon discovery under the shared `CODEX_HOME` (spec #860, ticket #877).
//!
//! Codex's peer surface is `codex app-server`, and the supported configuration
//! is the user's own client attached to the **app-server daemon** (ADR-0090
//! decision 3): the daemon owns the thread store, and every client — the TUI,
//! the desktop/mobile apps, cola — attaches to it. This module is the read side
//! of that configuration:
//!
//! - the control socket is `$CODEX_HOME/app-server-control/app-server-control.sock`,
//!   so a relocated `CODEX_HOME` moves it with the rest of Codex's state. On
//!   Unix it is normally a **symlink** into `/tmp/codex-daemon-<uid>/<hash>`; on
//!   Windows the path **is** the socket, an AF_UNIX reparse point that must fit
//!   the platform's 108-byte address. Either way the path is used verbatim and
//!   the OS follows a link at connect time (never canonicalised, never required
//!   to be a symlink or a regular file);
//! - the binary that must be probed for the schema is the one the **daemon
//!   runs**, which is not the `codex` on `PATH`: the daemon's management CLI
//!   reports `managedCodexPath` (`codex app-server daemon version`), and the
//!   daemon package path under `CODEX_HOME` is the fallback;
//! - a local client running with `--no-daemon` keeps its app-server **in
//!   process**, so it shares nothing; that state is reported, never mirrored.
//!
//! Nothing here starts, stops, yields or reaps a daemon except
//! [`start`] — which runs Codex's own `daemon start` and nothing else. cola
//! keeps no pid of it and never signals it (ADR-0090 decision 3).

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

use super::error::{CodexError, Result};
use super::installation::{self, CliSource, DesktopInstallation};
use super::preconditions::Preconditions;

/// The daemon's control directory, relative to `CODEX_HOME`.
pub(crate) const CONTROL_DIR: &str = "app-server-control";

/// The control socket's file name inside [`CONTROL_DIR`]. On Unix it is a
/// symlink into the daemon's runtime directory; on Windows it is the socket
/// itself.
pub(crate) const CONTROL_SOCKET: &str = "app-server-control.sock";

/// The longest control-socket path an AF_UNIX address can carry on Windows,
/// **including** the terminating NUL.
///
/// Windows binds the socket at the published path itself, so there is no short
/// `/tmp/codex-daemon-<uid>/<hash>` runtime directory to move it to: a long
/// `CODEX_HOME` overflows `sun_path` and a dial would fail with
/// `ENAMETOOLONG`. The budget is enforced before anything is spawned.
#[cfg(windows)]
pub(crate) const WINDOWS_SOCKET_PATH_LIMIT: usize = 108;

/// Where a managed daemon package installs its own binary, relative to
/// `CODEX_HOME`. Used when the management CLI cannot report `managedCodexPath`.
pub(crate) const MANAGED_BINARY: &str = "packages/app-server-daemon/current/bin/codex";

/// How long the management CLI gets to report the daemon's state.
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);

/// How long one control-socket liveness probe may take before the daemon is
/// presumed gone. A hung connect must not stall the proxy watcher, so the probe
/// runs on the blocking pool under this budget; an unanswered connect is not
/// evidence of life.
pub(crate) const CONTROL_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// How long `daemon start` gets to return. The command daemonizes and returns
/// promptly; a bound keeps a wedged CLI from holding an attach pass forever.
const START_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a freshly started daemon gets before its control socket must exist.
const SOCKET_READY_TIMEOUT: Duration = Duration::from_secs(20);

/// How often the readiness loop re-reads the socket path.
const SOCKET_READY_STEP: Duration = Duration::from_millis(100);

/// How often the Windows readiness loop asks the management CLI whether a
/// daemon answers, when the socket identity did not change. The creation time
/// now defeats a re-created object with a reused index, but the identity is
/// metadata, not proof that a server answers, so the CLI report stays a second
/// signal.
#[cfg(windows)]
const WINDOWS_READY_PROBE_STEP: Duration = Duration::from_secs(1);

/// Everything discovery needs to know about the machine, passed explicitly so a
/// test never has to mutate the process environment.
///
/// `home` is the shared `CODEX_HOME`; the *same* value is passed to every
/// management command as `CODEX_HOME`, so a relocated home reaches the CLI even
/// when this process's environment says otherwise.
#[derive(Debug, Clone)]
pub(crate) struct Environment {
    pub(crate) home: PathBuf,
    /// The `codex` CLI used for `app-server daemon …`. Discovery does not
    /// require an absolute path: a bare `codex` is resolved through `PATH` like
    /// the user's own shell would.
    pub(crate) cli: PathBuf,
    pub(crate) version_timeout: Duration,
    pub(crate) start_timeout: Duration,
    pub(crate) socket_ready_timeout: Duration,
    /// The Desktop application and its bundled Codex runtime, detected once by
    /// [`Environment::from_env`]. Tests inject fixtures without touching the host.
    pub(crate) desktop: DesktopInstallation,
}

impl Environment {
    /// Resolve `CODEX_HOME` and the CLI from the process environment.
    pub(crate) fn from_env() -> Result<Self> {
        let home = resolve_home(
            std::env::var_os("CODEX_HOME").map(PathBuf::from),
            dirs::home_dir(),
        )?;
        Ok(Self::at_home(home).with_desktop(installation::detect_desktop()))
    }

    /// Build from an already-resolved home without reading the process
    /// environment, so callers and tests can inject a Codex home explicitly.
    pub(crate) fn at_home(home: PathBuf) -> Self {
        Self {
            home,
            cli: PathBuf::from("codex"),
            version_timeout: VERSION_TIMEOUT,
            start_timeout: START_TIMEOUT,
            socket_ready_timeout: SOCKET_READY_TIMEOUT,
            desktop: DesktopInstallation::default(),
        }
    }

    /// Replace the detected Desktop installation (test seam and explicit
    /// callers that already probed it).
    pub(crate) fn with_desktop(mut self, desktop: DesktopInstallation) -> Self {
        self.desktop = desktop;
        self
    }

    /// The daemon's control socket under this home.
    pub(crate) fn socket(&self) -> PathBuf {
        self.home.join(CONTROL_DIR).join(CONTROL_SOCKET)
    }

    /// Enforce the platform's control-socket path budget **before** a dial.
    ///
    /// Only Windows binds the socket at the published path; elsewhere the path
    /// is a link into a short runtime directory, so this is a no-op. A caller
    /// that is about to spawn anything (ticket #949/#952's proxy) checks here
    /// first, so a long `CODEX_HOME` is a named precondition failure rather
    /// than a failed connect.
    pub(crate) fn check_socket_budget(&self) -> Result<()> {
        check_socket_budget(&self.socket())
    }

    /// The managed daemon binary a standard install keeps under this home.
    ///
    /// [`MANAGED_BINARY`] is the platform-neutral suffix; Windows only runs
    /// PE executables, so the managed package's binary is `codex.exe` there.
    /// Resolving the extensionless path would name a file `Command` cannot
    /// start.
    fn package_binary(&self) -> PathBuf {
        let path = self.home.join(MANAGED_BINARY);
        #[cfg(windows)]
        {
            return path.with_extension("exe");
        }
        #[cfg(not(windows))]
        {
            path
        }
    }
}

/// Resolve the shared `CODEX_HOME`: `$CODEX_HOME` when set and non-empty,
/// otherwise `~/.codex`. A relative value is refused — Codex itself requires an
/// absolute path, and silently resolving one against cola's cwd would attach to
/// a different store than the user's client reads.
fn resolve_home(from_env: Option<PathBuf>, home_dir: Option<PathBuf>) -> Result<PathBuf> {
    let configured = from_env.filter(|path| !path.as_os_str().is_empty());
    let home = configured
        .or_else(|| home_dir.map(|home| home.join(".codex")))
        .ok_or_else(|| {
            CodexError::CodexHome(
                "neither `CODEX_HOME` nor the user's home directory is set, so there is no Codex \
                 state directory to discover"
                    .to_string(),
            )
        })?;
    if !home.is_absolute() {
        return Err(CodexError::CodexHome(format!(
            "`{}` is not an absolute path; Codex requires an absolute `CODEX_HOME`",
            home.display()
        )));
    }
    Ok(home)
}

/// The identity of the control socket on disk, used to notice that a daemon was
/// replaced under the same path.
///
/// Unix reads the target's `(device, inode)` from `std::fs::metadata`, which
/// **follows** the published symlink: the identity belongs to the socket the
/// link names, not to the link itself. A restart re-links the path into a fresh
/// runtime directory, so the identity changes.
///
/// Windows has no link to follow — the published path *is* the socket — and
/// reads the same file object's `(volume serial number, file index, creation
/// time)`. The first two are what Microsoft documents as reusable after the
/// last handle closes; the creation timestamp is added so a re-created object
/// cannot compare equal merely because NTFS reused its index. [`start`] still
/// accepts a successful `daemon version` report on Windows as a second signal,
/// because the identity is metadata about the object, not proof the server
/// answers.
///
/// A build with neither (an unsupported platform) is a named failure, not a
/// panic and not a silent "absent".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SocketIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(windows)]
    volume_serial_number: u32,
    #[cfg(windows)]
    file_index: u64,
    /// The file object's creation time (`FILETIME`), which a reused
    /// volume/index pair does not reproduce after a delete and recreate.
    #[cfg(windows)]
    creation_time: Option<u64>,
}

/// A control path that exists but cannot be used, as the adapter's named error.
/// One constructor keeps the message shape the same on every platform.
fn unusable_socket(path: &Path, detail: impl std::fmt::Display) -> CodexError {
    CodexError::DaemonSocket {
        socket: path.display().to_string(),
        detail: detail.to_string(),
    }
}

/// Read the control socket's identity, following a link in the path. `Ok(None)`
/// means no socket is there (a dangling link counts as absent — the daemon is
/// gone); an existing path that cannot be used is a named error, never a silent
/// absence.
pub(crate) fn socket_identity(path: &Path) -> Result<Option<SocketIdentity>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};

        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(unusable_socket(path, error)),
        };
        if !metadata.file_type().is_socket() {
            return Err(unusable_socket(
                path,
                "the path exists but is not a unix domain socket",
            ));
        }
        Ok(Some(SocketIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        }))
    }
    #[cfg(windows)]
    {
        windows_socket_identity(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(unusable_socket(
            path,
            format!(
                "this platform ({}) has no unix-domain socket identity",
                std::env::consts::OS
            ),
        ))
    }
}

/// Whether a real connect to the control socket succeeds — a **liveness check
/// on the app-server daemon**, not a second transport.
///
/// The adapter's RPC transport is the proxy child (`codex app-server proxy`),
/// which owns the traffic; this probe only asks whether a listener is still
/// there and drops the stream immediately. It is separate because a daemon
/// killed without unlinking its socket leaves the same path and file identity
/// behind, so metadata alone cannot tell a live daemon from a stale socket. The
/// probe runs on the blocking pool under [`CONTROL_PROBE_TIMEOUT`]; a failed or
/// timed-out connect means the daemon is gone.
pub(crate) async fn control_socket_accepts(path: &Path) -> bool {
    let path = path.to_path_buf();
    let connect = tokio::task::spawn_blocking(move || connect_control_socket(&path));
    matches!(
        tokio::time::timeout(CONTROL_PROBE_TIMEOUT, connect).await,
        Ok(Ok(Ok(())))
    )
}

#[cfg(unix)]
fn connect_control_socket(path: &Path) -> std::io::Result<()> {
    let stream = std::os::unix::net::UnixStream::connect(path)?;
    drop(stream);
    Ok(())
}

#[cfg(windows)]
fn connect_control_socket(path: &Path) -> std::io::Result<()> {
    // Stable Rust cannot reach an AF_UNIX socket on Windows; `uds_windows`
    // exposes the same blocking connect and is used only for this probe.
    let stream = uds_windows::UnixStream::connect(path)?;
    drop(stream);
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn connect_control_socket(_path: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "this platform has no unix-domain sockets",
    ))
}

/// `FILE_FLAG_BACKUP_SEMANTICS` also opens directories; with
/// `FILE_FLAG_OPEN_REPARSE_POINT` it opens a reparse point itself.
#[cfg(windows)]
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// The Windows identity: the volume serial number, file index and creation
/// time of the object the published path names.
///
/// `std::os::windows::fs::MetadataExt`'s `volume_serial_number` and
/// `file_index` accessors are still nightly-only (`windows_by_handle`, Rust
/// issue #63010), so this reads the same `BY_HANDLE_FILE_INFORMATION` fields
/// through `winapi-util`'s safe wrapper. `creation_time` closes the documented
/// index-reuse hole: a replacement cannot inherit the retired object's
/// timestamp. The handle is opened exactly as `std::fs::metadata` opens one:
/// attributes only, so no read permission is required.
///
/// Windows exposes no stable "is an AF_UNIX socket" predicate (the socket is an
/// NTFS reparse point whose tag belongs to `afunix.sys`), so a regular file at
/// the path is identified too; the dial is the proof that it is a socket. A
/// directory is rejected because it cannot be one.
#[cfg(windows)]
fn windows_socket_identity(path: &Path) -> Result<Option<SocketIdentity>> {
    windows_socket_identity_with(path, |flags| open_path(path, flags))
}

/// The identity composition, over an injectable opener.
///
/// Factored so a test can make the first open fail and prove the reparse-point
/// fallback is what produces the identity. Stable `std` cannot bind an AF_UNIX
/// socket on Windows, so this is the closest the suite can get to the object a
/// real daemon creates.
///
/// The metadata read and the open are two separate syscalls, so a daemon that
/// removes or re-creates the control object between them makes the open fail
/// `NotFound`. That gap is the same absence `metadata` would have reported a
/// moment later, so it returns `Ok(None)`; every other open error stays a
/// named failure.
#[cfg(windows)]
fn windows_socket_identity_with(
    path: &Path,
    mut open: impl FnMut(u32) -> std::io::Result<std::fs::File>,
) -> Result<Option<SocketIdentity>> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(unusable_socket(path, error)),
    };
    if metadata.is_dir() {
        return Err(unusable_socket(
            path,
            "the path exists but is a directory, not a unix domain socket",
        ));
    }

    let file = match open_attribute_handle_with(&mut open) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(unusable_socket(path, error)),
    };
    let info = winapi_util::file::information(&file).map_err(|error| unusable_socket(path, error))?;
    Ok(Some(SocketIdentity {
        volume_serial_number: info.volume_serial_number() as u32,
        file_index: info.file_index(),
        creation_time: info.creation_time(),
    }))
}

/// Open the object at `path` for its metadata only.
#[cfg(windows)]
fn open_path(path: &Path, flags: u32) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;

    std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(flags)
        .open(path)
}

/// Try the plain attributes-only open, then the reparse-point form.
///
/// This mirrors `std`'s own `stat`: the AF_UNIX socket file is an NTFS reparse
/// point, and opening it without `FILE_FLAG_OPEN_REPARSE_POINT` can fail with
/// `ERROR_CANT_ACCESS_FILE`. Any plain-open error is retried as a reparse point
/// — the retry is the last attempt, and the socket file is the object that
/// matters here. Factored over the opener so both the retry and the composition
/// are testable without a real socket.
#[cfg(windows)]
fn open_attribute_handle_with(
    open: &mut impl FnMut(u32) -> std::io::Result<std::fs::File>,
) -> std::io::Result<std::fs::File> {
    match open(FILE_FLAG_BACKUP_SEMANTICS) {
        Ok(file) => Ok(file),
        Err(_) => open(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT),
    }
}

/// The path Winsock actually receives on Windows.
///
/// Upstream's Windows bind (`codex-uds`' `validate_private_socket_path`)
/// canonicalises the socket **directory's parent** — resolving ancestor
/// junctions — then joins the unchanged directory and socket names. The
/// published spelling can therefore understate the AF_UNIX address, so the
/// budget and the doctor row measure the same canonical form.
///
/// A path component that does not exist yet (a fresh `CODEX_HOME`) cannot be
/// canonicalised directly; the nearest existing ancestor is resolved and the
/// missing components are appended, which is what the daemon will see once it
/// creates them. A path with no parent/name (a filesystem root) is returned
/// unchanged.
#[cfg(any(windows, test))]
pub(crate) fn measured_socket_path(socket: &Path) -> PathBuf {
    let Some(directory) = socket.parent() else {
        return socket.to_path_buf();
    };
    let Some(home) = directory.parent() else {
        return socket.to_path_buf();
    };
    let (Some(directory_name), Some(socket_name)) = (directory.file_name(), socket.file_name()) else {
        return socket.to_path_buf();
    };
    match canonicalize_existing_prefix(home) {
        Some(canonical) => canonical.join(directory_name).join(socket_name),
        None => socket.to_path_buf(),
    }
}

/// Canonicalise `path`, walking up to the nearest existing ancestor when the
/// leaf does not exist yet.
#[cfg(any(windows, test))]
fn canonicalize_existing_prefix(path: &Path) -> Option<PathBuf> {
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        match std::fs::canonicalize(current) {
            Ok(canonical) => {
                let mut measured = crate::paths::plain_path(canonical);
                for component in missing.iter().rev() {
                    measured.push(component);
                }
                return Some(measured);
            }
            Err(_) => {
                missing.push(current.file_name()?.to_os_string());
                current = current.parent()?;
            }
        }
    }
}

/// Check a resolved control-socket path against an AF_UNIX address budget.
///
/// The path is first mapped to the canonical form upstream binds (see
/// [`measured_socket_path`]). It must be UTF-8 and shorter than `limit` bytes;
/// the terminating NUL is included in `limit` (the kernel copies the path
/// verbatim, then the NUL-terminated string must fit `sun_path`). Pure enough
/// to pin the boundary and the non-UTF-8 arm on any platform.
#[cfg(any(windows, test))]
pub(crate) fn socket_path_budget(socket: &Path, limit: usize) -> Result<()> {
    let measured = measured_socket_path(socket);
    let Some(text) = measured.to_str() else {
        return Err(unusable_socket(
            &measured,
            "the path is not valid UTF-8, which a unix-socket address requires",
        ));
    };
    let length = text.len();
    if length >= limit {
        return Err(CodexError::ControlSocketPathTooLong {
            path: measured.display().to_string(),
            length,
            limit,
        });
    }
    Ok(())
}

/// Enforce the Windows `sun_path` budget before a dial.
///
/// Windows stores the path in `sun_path` verbatim, so the path plus its NUL
/// terminator must fit [`WINDOWS_SOCKET_PATH_LIMIT`]. Enforced before anything
/// is spawned, so a long `CODEX_HOME` is a named precondition failure rather
/// than a failed connect.
#[cfg(windows)]
pub(crate) fn check_socket_budget(socket: &Path) -> Result<()> {
    socket_path_budget(socket, WINDOWS_SOCKET_PATH_LIMIT)
}

/// A no-op on Unix. Spec #948's upstream facts (measured against `codex-cli`
/// 0.166.0) say the managed daemon publishes the control endpoint as a symlink
/// into a short runtime directory (`/tmp/codex-daemon-<uid>/<hash>`) on Unix,
/// so the path passed here is not the address the kernel stores. Windows is the
/// only platform that binds at the published path, and it is checked above.
#[cfg(not(windows))]
pub(crate) fn check_socket_budget(_socket: &Path) -> Result<()> {
    Ok(())
}

/// The JSON report of `codex app-server daemon version` (and `daemon start`),
/// field for field as Codex prints it. Only the daemon's actual binary and
/// versions are load-bearing here; the rest is evidence for `cola doctor`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DaemonInfo {
    #[serde(default)]
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) backend: Option<String>,
    /// The binary the running daemon executes. This — not the `codex` on
    /// `PATH` — is what the schema probe must ask (spec #860 ticket #876's
    /// finding: a 0.165 CLI cannot vouch for a 0.166 daemon).
    #[serde(default)]
    pub(crate) managed_codex_path: Option<PathBuf>,
    #[serde(default)]
    pub(crate) managed_codex_version: Option<String>,
    #[serde(default)]
    pub(crate) socket_path: Option<PathBuf>,
    #[serde(default)]
    pub(crate) cli_version: Option<String>,
    #[serde(default)]
    pub(crate) app_server_version: Option<String>,
}

/// A running daemon.
#[derive(Debug, Clone)]
pub(crate) struct Daemon {
    /// The control socket the daemon serves, as the path under `CODEX_HOME`.
    pub(crate) socket: PathBuf,
    /// The binary the daemon actually runs, for the schema probe.
    pub(crate) managed_binary: PathBuf,
    /// The management CLI's report, when it could produce one.
    // Read by `cola doctor` (#883); discovery keeps it decoded today.
    #[allow(dead_code)]
    pub(crate) info: Option<DaemonInfo>,
}

/// What discovery found. Absence is a state, not an error: `start_server =
/// "never"` treats it as the steady state, and `auto` is the one policy that may
/// start a daemon from here.
#[derive(Debug, Clone)]
pub(crate) enum DaemonState {
    Running(Daemon),
    /// No daemon: no socket at the path, or the path is not dialable. The
    /// evidence is for the log and `cola doctor`.
    Absent {
        // Read by `cola doctor` (#883).
        #[allow(dead_code)]
        evidence: String,
    },
}

impl DaemonState {
    pub(crate) fn daemon(&self) -> Option<&Daemon> {
        match self {
            Self::Running(daemon) => Some(daemon),
            Self::Absent { .. } => None,
        }
    }
}

/// A local Codex client whose app-server lives in its own process, so it shares
/// no thread with the daemon (ADR-0090 decision 3). Reported, never mirrored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EmbeddedClient {
    pub(crate) pid: i32,
    pub(crate) binary: String,
    /// Why this process is read as an embedded-server client.
    pub(crate) evidence: &'static str,
}

/// A local Codex TUI proven to share the daemon: it holds a live unix-socket
/// connection to the daemon's control socket.
///
/// This is the positive half of ADR-0090 decision 3's diagnosis: the user's own
/// client is attached to the one runtime cola mirrors. An argv match is not
/// proof — a TUI started before the control symlink was re-pointed still names
/// the path while remaining connected to the old daemon — so [`prove_attachments`]
/// settles it from the platform's own evidence (Linux open descriptors, macOS
/// `lsof` peer addresses) where the OS exposes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AttachedClient {
    pub(crate) pid: i32,
    pub(crate) binary: String,
    /// The endpoint spelling the process was launched with (or the daemon's
    /// control socket for an implicit attachment), for the report.
    pub(crate) endpoint: String,
    pub(crate) detail: String,
}

/// A local Codex TUI whose sharing the available evidence cannot settle.
///
/// A TUI launched with neither `--remote` nor `--no-daemon` normally attaches to
/// the shared daemon — but one started **before** the daemon appeared fell back
/// to its own embedded server and stays there. The process's argv cannot tell
/// the two apart. Where the platform exposes socket evidence — Linux open
/// descriptors, macOS `lsof` peer addresses — [`prove_attachments`] upgrades a
/// live connection to [`AttachedClient`]; where that evidence is unavailable
/// (Windows has none) the state stays **unverified**, never assumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnverifiedClient {
    pub(crate) pid: i32,
    pub(crate) binary: String,
    /// The `--remote` endpoint the client named, when it named one.
    pub(crate) endpoint: Option<String>,
    pub(crate) detail: String,
    /// The process's start time from `/proc/<pid>/stat` field 22, captured by
    /// the same scan that read its argv. The descriptor proof re-checks it
    /// before and after reading `/proc/<pid>/fd`, so a reused pid cannot lend
    /// another process's sockets to this client. `None` where the platform
    /// exposes no equivalent.
    pub(crate) start_time: Option<u64>,
}

/// A local Codex TUI pointed at an endpoint that is not the discovered daemon
/// (or at no reachable daemon at all). It cannot share this daemon's threads.
///
/// Deliberately not "embedded": a remote WebSocket is equally unmatched, and
/// calling it embedded would claim evidence the process table does not have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnreachableClient {
    pub(crate) pid: i32,
    pub(crate) binary: String,
    pub(crate) endpoint: String,
    pub(crate) detail: String,
}

/// The local Codex clients one process-table scan observed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LocalClients {
    /// Clients proven to run their own app-server.
    pub(crate) embedded: Vec<EmbeddedClient>,
    /// Clients proven to hold a live connection to the discovered daemon.
    pub(crate) attached: Vec<AttachedClient>,
    /// Clients whose sharing the available evidence cannot settle.
    pub(crate) unverified: Vec<UnverifiedClient>,
    /// Clients pointed at another (or no) endpoint.
    pub(crate) unreachable: Vec<UnreachableClient>,
}

/// A running daemon together with the control socket identity the **same**
/// discovery pass read for it.
///
/// The two are one fact and must stay paired: the managed binary to probe
/// belongs to the daemon behind that socket. Probing daemon B's binary while
/// dialling the socket a *later* read points at (daemon C) checks C's server
/// against B's schema — `AutoProbe` then refuses a healthy server with a
/// version mismatch, or worse, vouches for one build with another's surface.
/// Every pairing here therefore comes from one `discover` pass.
#[derive(Debug, Clone)]
pub(crate) struct DiscoveredDaemon {
    pub(crate) daemon: Daemon,
    pub(crate) identity: SocketIdentity,
}

/// One discovery pass.
#[derive(Debug, Clone)]
pub(crate) struct Discovery {
    pub(crate) daemon: DaemonState,
    /// The socket's on-disk identity when one exists; a later pass compares it
    /// to notice a replaced daemon.
    pub(crate) socket: Option<SocketIdentity>,
    /// Local Codex clients, in pid order.
    pub(crate) clients: LocalClients,
}

impl Discovery {
    /// The running daemon and the socket identity this pass observed for it, as
    /// one pair (see [`DiscoveredDaemon`]).
    ///
    /// `None` when no daemon runs. A `Running` state always carries the identity
    /// that gated it, so the pair cannot be half-built.
    pub(crate) fn running(&self) -> Option<DiscoveredDaemon> {
        match &self.daemon {
            DaemonState::Running(daemon) => self.socket.map(|identity| DiscoveredDaemon {
                daemon: daemon.clone(),
                identity,
            }),
            DaemonState::Absent { .. } => None,
        }
    }
}

/// One discovery pass, reduced to the running daemon pair.
pub(crate) async fn discover_daemon(environment: &Environment) -> Result<Option<DiscoveredDaemon>> {
    Ok(discover(environment).await?.running())
}

/// Discover the daemon under `environment.home`.
///
/// The socket's existence is the ground truth for "a daemon is there": the
/// management CLI is then asked which binary it runs, and a CLI that cannot
/// answer does not make a serving socket disappear (the package path is the
/// fallback). An unsupported platform or an undialable path is a named error.
pub(crate) async fn discover(environment: &Environment) -> Result<Discovery> {
    environment.check_socket_budget()?;
    let socket = environment.socket();
    let identity = socket_identity(&socket)?;
    let daemon = match identity {
        None => DaemonState::Absent {
            evidence: format!("no control socket at {}", socket.display()),
        },
        Some(_) => {
            let info = match daemon_version(environment).await {
                Ok(info) => Some(info),
                Err(error) => {
                    // The socket is still the evidence that a daemon serves;
                    // the report only names its binary. Degrade to the package
                    // fallback and keep the reason at debug level — the poll
                    // loop re-runs this every few seconds, and a wrong fallback
                    // makes the probe refuse loudly rather than silently.
                    tracing::debug!(
                        "codex daemon control socket {} exists, but its version report failed: {}",
                        socket.display(),
                        error
                    );
                    None
                }
            };
            DaemonState::Running(Daemon {
                socket,
                managed_binary: managed_binary(environment, info.as_ref()),
                info,
            })
        }
    };
    let running = daemon.daemon();
    let clients = local_clients(running.map(|daemon| daemon.socket.as_path()));
    Ok(Discovery {
        daemon,
        socket: identity,
        clients,
    })
}

/// The binary to probe: the one the daemon reports it runs, the managed package
/// under `CODEX_HOME`, the CLI the environment resolves, or the Desktop-bundled
/// runtime when no standalone CLI exists. The probe itself refuses a binary
/// whose version does not match the server's, so a wrong last resort fails
/// loudly rather than vouching for the daemon.
fn managed_binary(environment: &Environment, info: Option<&DaemonInfo>) -> PathBuf {
    if let Some(path) = info
        .and_then(|info| info.managed_codex_path.clone())
        .filter(|path| !path.as_os_str().is_empty())
    {
        return path;
    }
    let package = environment.package_binary();
    if crate::update::is_executable_file(&package) {
        return package;
    }
    if let Some(cli) = which_client(&environment.cli) {
        return cli;
    }
    if let Some(bundle) = environment
        .desktop
        .bundled_usable()
        .filter(|path| crate::update::is_executable_file(path))
    {
        return bundle.to_path_buf();
    }
    environment.cli.clone()
}

/// One step of the proxy-binary search, kept in order for the failure report.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProxyBinaryAttempt {
    kind: CliSource,
    /// What was tried, e.g. "`codex app-server daemon version` managedCodexPath".
    source: String,
    /// The path this step named, when it named one.
    candidate: Option<PathBuf>,
    /// Why there is no candidate at all (the command failed, the report named
    /// no path, or `PATH` carries no `codex`).
    absent: Option<String>,
}

/// Resolve the binary cola spawns as `codex app-server proxy`.
///
/// Order, first executable wins:
///
/// 1. the `managedCodexPath` from the daemon's own version report;
/// 2. the managed package binary under `CODEX_HOME` ([`MANAGED_BINARY`]);
/// 3. the configured CLI ([`Environment::cli`], `codex` by default), resolved
///    through `PATH` exactly as a spawn would;
/// 4. the Codex runtime bundled inside ChatGPT Desktop, when no standalone
///    CLI is installed (#1459).
///
/// `info` is the report from the discovery pass that paired the daemon with
/// its socket, so this reuses [`daemon_version`]'s parsing instead of asking
/// the CLI a second time. A daemon that did not report (a silent management
/// CLI) degrades to the package path and then `PATH`, exactly like
/// [`managed_binary`].
///
/// The Windows socket budget is enforced **here**, before anything is spawned,
/// so a long `CODEX_HOME` is a named precondition failure rather than a proxy
/// child that cannot dial.
pub(crate) fn resolve_proxy_binary(environment: &Environment, info: Option<&DaemonInfo>) -> Result<PathBuf> {
    environment.check_socket_budget()?;
    select_proxy_binary(&proxy_binary_attempts(
        environment,
        info,
        cli_proxy_step(environment),
    ))
}

/// The CLI the same policy selects, with its source, for status/doctor. Unlike
/// [`resolve_proxy_binary`] this never fails or enforces the socket budget.
pub(crate) fn selected_cli(
    environment: &Environment,
    info: Option<&DaemonInfo>,
) -> Option<(CliSource, PathBuf)> {
    let attempts = proxy_binary_attempts(environment, info, cli_proxy_step(environment));
    attempts.into_iter().find_map(|attempt| {
        let path = attempt.candidate?;
        crate::update::is_executable_file(&path).then_some((attempt.kind, path))
    })
}

/// Build the ordered attempts. Split from the selection so the failure report
/// is one formatting decision.
fn proxy_binary_attempts(
    environment: &Environment,
    info: Option<&DaemonInfo>,
    cli: ProxyBinaryAttempt,
) -> Vec<ProxyBinaryAttempt> {
    let reported = info
        .and_then(|info| info.managed_codex_path.clone())
        .filter(|path| !path.as_os_str().is_empty());
    let managed = ProxyBinaryAttempt {
        kind: CliSource::DaemonManaged,
        source: format!(
            "`{} app-server daemon version` managedCodexPath",
            environment.cli.display()
        ),
        candidate: reported,
        absent: Some(match info {
            Some(_) => "the report named no managedCodexPath".to_string(),
            None => "this discovery pass had no daemon version report".to_string(),
        }),
    };
    let package = ProxyBinaryAttempt {
        kind: CliSource::CompanionManaged,
        source: format!("managed package `{}`", environment.package_binary().display()),
        candidate: Some(environment.package_binary()),
        absent: None,
    };
    vec![managed, package, cli, desktop_proxy_step(environment)]
}

fn desktop_proxy_step(environment: &Environment) -> ProxyBinaryAttempt {
    let desktop = &environment.desktop;
    if !desktop.installed {
        return ProxyBinaryAttempt {
            kind: CliSource::DesktopBundle,
            source: "ChatGPT Desktop bundled Codex runtime".to_string(),
            candidate: None,
            absent: Some(
                desktop
                    .query_error
                    .clone()
                    .map(|error| format!("ChatGPT Desktop install query failed: {error}"))
                    .unwrap_or_else(|| "ChatGPT Desktop is not installed".to_string()),
            ),
        };
    }
    if let Some(path) = desktop.bundled_usable() {
        return ProxyBinaryAttempt {
            kind: CliSource::DesktopBundle,
            source: format!("ChatGPT Desktop bundled Codex runtime `{}`", path.display()),
            candidate: Some(path.to_path_buf()),
            absent: None,
        };
    }
    let named = desktop
        .bundled_path
        .as_ref()
        .map(|path| format!(" `{}`", path.display()))
        .unwrap_or_default();
    ProxyBinaryAttempt {
        kind: CliSource::DesktopBundle,
        source: format!("ChatGPT Desktop bundled Codex runtime{named}"),
        candidate: None,
        absent: Some(
            desktop
                .runtime_error
                .clone()
                .unwrap_or_else(|| "bundled runtime unavailable".to_string()),
        ),
    }
}

/// The third step: the configured CLI, resolved exactly as a spawn would.
///
/// An explicit path is checked as given; a bare name is looked up on `PATH`
/// (Windows resolves `codex.exe`). The label says which of the two it was, so
/// the failure points at the right place.
fn cli_proxy_step(environment: &Environment) -> ProxyBinaryAttempt {
    let cli = &environment.cli;
    let explicit = cli.components().count() > 1 || cli.is_absolute();
    ProxyBinaryAttempt {
        kind: CliSource::Cli,
        source: if explicit {
            format!("configured CLI `{}`", cli.display())
        } else {
            format!("`{}` on PATH", cli.display())
        },
        candidate: which_client(cli),
        absent: Some(if explicit {
            "not an executable file".to_string()
        } else {
            "not found".to_string()
        }),
    }
}

/// Choose the first executable candidate, or one error naming every step.
fn select_proxy_binary(attempts: &[ProxyBinaryAttempt]) -> Result<PathBuf> {
    for attempt in attempts {
        if let Some(path) = &attempt.candidate
            && crate::update::is_executable_file(path)
        {
            return Ok(path.clone());
        }
    }
    let tried = attempts
        .iter()
        .map(|attempt| match &attempt.candidate {
            // Every executable candidate was returned above. Say which
            // fault this one is: a missing file and a present-but-unrunnable
            // one need different fixes.
            Some(path) => format!(
                "{} `{}` ({})",
                attempt.source,
                path.display(),
                if path.exists() {
                    "not executable"
                } else {
                    "missing"
                }
            ),
            None => format!(
                "{} ({})",
                attempt.source,
                attempt.absent.as_deref().unwrap_or("unavailable")
            ),
        })
        .collect::<Vec<_>>()
        .join("; ");
    Err(CodexError::ProxyBinary { tried })
}

/// The CLI used for `app-server daemon …`: the configured/`PATH` CLI, then the
/// Desktop-bundled runtime, then the managed package. A machine with none of
/// them gets one named diagnosis instead of a bare spawn failure.
fn management_cli(environment: &Environment) -> Result<PathBuf> {
    if let Some(path) = which_client(&environment.cli) {
        return Ok(path);
    }
    if let Some(path) = environment
        .desktop
        .bundled_usable()
        .filter(|path| crate::update::is_executable_file(path))
    {
        return Ok(path.to_path_buf());
    }
    let package = environment.package_binary();
    if crate::update::is_executable_file(&package) {
        return Ok(package);
    }
    Err(CodexError::Daemon(missing_runtime_message(environment)))
}

fn missing_runtime_message(environment: &Environment) -> String {
    let profile = installation::profile_for(environment);
    let mut parts = vec![format!(
        "no usable Codex runtime was found (installation profile: {})",
        profile.as_str()
    )];
    if !installation::cli_installed(environment) {
        parts.push(format!(
            "no `{}` CLI was found on PATH",
            environment.cli.display()
        ));
    }
    if environment.desktop.installed {
        if let Some(error) = &environment.desktop.runtime_error {
            parts.push(format!(
                "ChatGPT Desktop is installed, but its bundled runtime is unusable: {error}"
            ));
        }
    } else if let Some(error) = &environment.desktop.query_error {
        parts.push(format!(
            "ChatGPT Desktop installation could not be queried: {error}"
        ));
    } else {
        parts.push("ChatGPT Desktop is not installed".to_string());
    }
    parts.push(
        "install the Codex CLI and put it on PATH, or repair the ChatGPT Desktop installation".to_string(),
    );
    parts.join("; ")
}

/// Ask the management CLI what the daemon runs.
async fn daemon_version(environment: &Environment) -> Result<DaemonInfo> {
    let cli = management_cli(environment)?;
    let output = run_cli(
        &cli,
        environment,
        &["app-server", "daemon", "version"],
        environment.version_timeout,
        true,
    )
    .await?;
    if !output.status.success() {
        return Err(CodexError::Daemon(format!(
            "`{} app-server daemon version` exited with {}: {}",
            cli.display(),
            output.status,
            first_line(&output.stderr)
        )));
    }
    parse_info(&output.stdout)
}

fn parse_info(stdout: &[u8]) -> Result<DaemonInfo> {
    let text = String::from_utf8_lossy(stdout);
    serde_json::from_str(text.trim()).map_err(|error| {
        CodexError::Daemon(format!(
            "`app-server daemon version` printed no daemon report: {error} (output: {:?})",
            first_line(stdout)
        ))
    })
}

/// One readiness tick's decision, factored from the I/O so every arm is
/// testable on any platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartTick {
    /// The path names a different object than the pass snapshotted.
    ReadyByIdentity,
    /// The path exists, a management probe is due, and the deadline has not
    /// passed: ask the daemon itself (Windows only).
    Probe,
    /// Nothing to do yet; sleep for one step.
    Wait,
    /// The readiness bound is spent. This outranks a due probe: a probe must
    /// never run past the deadline.
    Expired,
}

/// Decide one tick.
///
/// An identity change is success even at the deadline (it proves the start
/// happened); expiry is checked **before** probing so a due probe cannot run
/// past the bound; a probe is never due without a socket to ask.
fn start_tick(identity_changed: bool, socket_present: bool, probe_due: bool, expired: bool) -> StartTick {
    if identity_changed {
        StartTick::ReadyByIdentity
    } else if expired {
        StartTick::Expired
    } else if !socket_present {
        StartTick::Wait
    } else if probe_due {
        StartTick::Probe
    } else {
        StartTick::Wait
    }
}

/// Whether the management report says a daemon is actually running. A zero
/// exit is not enough: `daemon version` also prints non-running states.
///
/// Upstream 0.166's report carries `"status":"running"` when the daemon serves
/// (spec #948's measured facts); this accepts only that value.
#[cfg(any(windows, test))]
fn daemon_reports_running(info: &DaemonInfo) -> bool {
    info.status == "running"
}

/// Start the daemon through Codex's own management command and return the
/// daemon that is serving afterwards, paired with its socket identity.
///
/// This is the only place cola causes a daemon to exist, and it does so by
/// running the CLI's documented command — never by spawning the server itself,
/// writing a pid record, or holding a handle it could signal. A timeout that
/// drops the CLI's child does **not** kill it: cola does not reap what it does
/// not own.
///
/// A cold start is recognised by the control socket's identity *changing*: a
/// daemon that crashed can leave its Unix socket path behind, and treating that
/// corpse as the new daemon would report a dead server as started. On Unix
/// Codex re-links the path into a fresh runtime directory, so a successful cold
/// start always produces a new identity.
///
/// Windows stores the socket at the published path. Its identity includes the
/// creation time, so a re-created object differs even when NTFS reuses the
/// volume/index pair; the Windows loop still accepts a successful `daemon
/// version` report as a second start signal, because a corpse behind the path
/// cannot answer it.
///
/// The command is idempotent, though, and the identity can change *before* it
/// runs (a replacement appearing while a failed dial was being decided): then
/// the command starts nothing and no identity changes. A daemon already serving
/// is the outcome we asked for, so that case returns the discovered daemon
/// instead of a timeout — the caller's attach still proves it answers.
pub(crate) async fn start(environment: &Environment) -> Result<DiscoveredDaemon> {
    environment.check_socket_budget()?;
    // Windows daemon preconditions, before the launcher runs (ticket #952): an
    // elevated or unreadable token, a job-restricted launcher, or an unusable
    // control path makes `daemon start` fail silently at the TUI level, so the
    // command is not attempted at all. `start_after_preflight` holds the guard
    // so a platform-neutral test can prove deleting it fails.
    #[cfg(windows)]
    let preconditions = Some(super::preconditions::probe(Some(environment)));
    #[cfg(not(windows))]
    let preconditions: Option<Preconditions> = None;
    start_after_preflight(environment, preconditions).await
}

/// The start body after the platform's preconditions were probed.
///
/// Kept separate from [`start`] so the refusal is exercised on every platform,
/// not only where the Win32 probe compiles: a test passes a blocked
/// [`Preconditions`] and asserts the launcher never runs.
async fn start_after_preflight(
    environment: &Environment,
    preconditions: Option<Preconditions>,
) -> Result<DiscoveredDaemon> {
    if let Some(refusal) = preconditions.as_ref().and_then(Preconditions::start_refusal) {
        return Err(refusal);
    }
    let socket = environment.socket();
    // A socket path left behind by a crashed daemon is not a fresh one: the
    // launcher must produce a **new** socket (Codex re-links the path into a new
    // runtime directory), or the readiness check would pass on the corpse.
    let before = socket_identity(&socket)?;
    let cli = management_cli(environment)?;
    let output = run_cli(
        &cli,
        environment,
        &["app-server", "daemon", "start"],
        environment.start_timeout,
        false,
    )
    .await?;
    if !output.status.success() {
        return Err(CodexError::Daemon(format!(
            "`{} app-server daemon start` exited with {}: {}",
            cli.display(),
            output.status,
            first_line(&output.stderr)
        )));
    }
    let deadline = tokio::time::Instant::now() + environment.socket_ready_timeout;
    #[cfg(windows)]
    let mut next_version_probe = tokio::time::Instant::now() + WINDOWS_READY_PROBE_STEP;
    loop {
        let now = tokio::time::Instant::now();
        let identity = socket_identity(&socket)?;
        let identity_changed = identity.is_some() && identity != before;
        let socket_present = identity.is_some();
        #[cfg(windows)]
        let probe_due = now >= next_version_probe;
        #[cfg(not(windows))]
        let probe_due = false;
        match start_tick(identity_changed, socket_present, probe_due, now >= deadline) {
            StartTick::ReadyByIdentity => return discovered_after_start(environment, &cli).await,
            // Windows: the identity now includes the creation time, but ask
            // the daemon itself as the second signal. The probe is bounded by
            // the time left before the deadline, and only runs when the path
            // exists — a start that never produced a socket must not spawn the
            // CLI at all.
            StartTick::Probe => {
                #[cfg(windows)]
                {
                    let remaining = deadline.saturating_duration_since(now);
                    let budget = remaining.min(environment.version_timeout);
                    if let Ok(Ok(info)) = tokio::time::timeout(budget, daemon_version(environment)).await
                        && daemon_reports_running(&info)
                        && let Some(identity) = identity
                    {
                        return Ok(DiscoveredDaemon {
                            daemon: Daemon {
                                socket: socket.clone(),
                                managed_binary: managed_binary(environment, Some(&info)),
                                info: Some(info),
                            },
                            identity,
                        });
                    }
                    next_version_probe = tokio::time::Instant::now() + WINDOWS_READY_PROBE_STEP;
                }
            }
            StartTick::Expired => {
                // `daemon start` is **idempotent**: a daemon that appeared
                // between our snapshot and the command (a replacement racing
                // the failed dial) makes the command a no-op, so no identity
                // changes. A daemon already serving is what we asked for —
                // return it rather than a timeout for a start that had nothing
                // to do. The caller's attach still proves the daemon answers; a
                // corpse behind a stale path fails there, never as "attached".
                if let Some(daemon) = discover_daemon(environment).await? {
                    return Ok(daemon);
                }
                return Err(CodexError::Daemon(format!(
                    "`{} app-server daemon start` reported success, but {} did not appear (or was \
                     not replaced) within {:?}",
                    cli.display(),
                    socket.display(),
                    environment.socket_ready_timeout
                )));
            }
            StartTick::Wait => {}
        }
        tokio::time::sleep(SOCKET_READY_STEP).await;
    }
}

/// The daemon a successful start produced (a changed identity), as one pair.
async fn discovered_after_start(environment: &Environment, cli: &Path) -> Result<DiscoveredDaemon> {
    discover_daemon(environment).await?.ok_or_else(|| {
        CodexError::Daemon(format!(
            "`{} app-server daemon start` reported success, but the control socket at {} is not \
             discoverable",
            cli.display(),
            environment.socket().display()
        ))
    })
}

/// Run one management command with `CODEX_HOME` pinned to the environment's
/// home, stdin closed, and a bound.
///
/// `kill_on_drop` is **false** for the launcher: `daemon start` is Codex's own
/// launcher, never the daemon, but cola still reaps nothing it did not start.
/// It is **true** for `daemon version`, which the Windows readiness probe calls
/// repeatedly; a child that wedges past the timeout would otherwise accumulate
/// for the life of the start.
async fn run_cli(
    cli: &Path,
    environment: &Environment,
    arguments: &[&str],
    timeout: Duration,
    kill_on_drop: bool,
) -> Result<std::process::Output> {
    let mut command = tokio::process::Command::new(cli);
    command
        .args(arguments)
        .env("CODEX_HOME", &environment.home)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(kill_on_drop);
    #[cfg(windows)]
    {
        command.creation_flags(crate::windows_flags::CREATE_NO_WINDOW);
    }
    match tokio::time::timeout(timeout, command.output()).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(error)) => Err(CodexError::Daemon(format!(
            "run `{} {}`: {error}",
            cli.display(),
            arguments.join(" ")
        ))),
        Err(_) => Err(CodexError::Daemon(format!(
            "`{} {}` did not return within {timeout:?}",
            cli.display(),
            arguments.join(" ")
        ))),
    }
}

/// The first non-empty line of a command's stderr, flattened for one log line.
fn first_line(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("no diagnostic output")
        .to_string()
}

/// Read the process table once for local Codex clients.
///
/// Thin I/O: the decisions are [`observe_client`], unit-tested on their own. The
/// table is read with sysinfo so this works on every platform (there is no
/// `/proc` on macOS or Windows).
///
/// `daemon` is the discovered control socket when a daemon is running. It is
/// what proves a `--remote` client shares this daemon; `None` means no daemon,
/// so a TUI with no `--remote` fell back to its own embedded server.
pub(crate) fn local_clients(daemon: Option<&Path>) -> LocalClients {
    let Ok(mut system) = System::new() else {
        return LocalClients::default();
    };
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .without_tasks()
            .with_cmd(UpdateKind::Always),
    );
    let mut found = LocalClients::default();
    for process in system.processes().values() {
        let arguments: Vec<String> = process
            .cmd()
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        let pid = process.pid().as_u32() as i32;
        // Bracket the argv read with the start-time read: if the pid was
        // reused while sysinfo was reading it, the two reads disagree and the
        // client stays unverified instead of borrowing the new process's
        // identity.
        let before = process_start_time(pid);
        let observation = observe_client(pid, &process.name().to_string_lossy(), &arguments, daemon);
        let after = process_start_time(pid);
        let start_time = if before == after { before } else { None };
        match observation {
            Some(Observation::Embedded(client)) => found.embedded.push(client),
            Some(Observation::Unverified(mut client)) => {
                client.start_time = start_time;
                found.unverified.push(client);
            }
            Some(Observation::Unreachable(client)) => found.unreachable.push(client),
            None => {}
        }
    }
    // sysinfo enumerates in a randomized order; a report that changes shape
    // between two identical scans would be noise.
    found.embedded.sort_by_key(|client| client.pid);
    found.unverified.sort_by_key(|client| client.pid);
    found.unreachable.sort_by_key(|client| client.pid);
    found
}

/// The subcommands that are not the interactive TUI. A TUI is `codex`, `codex
/// <prompt>`, `codex resume …` or `codex fork …`; the rest either need the
/// shared daemon themselves (`agents`) or never start an app-server.
const NON_TUI_COMMANDS: &[&str] = &[
    "app-server",
    "exec",
    "e",
    "exec-server",
    "review",
    "agents",
    "login",
    "logout",
    "mcp",
    "plugin",
    "remote-control",
    "completion",
    "update",
    "doctor",
    "sandbox",
    "debug",
    "apply",
    "a",
    "queue",
    "archive",
    "delete",
    "migrate-rollouts",
    "unarchive",
    "cloud",
    "features",
    "help",
];

/// Options whose value is the next argv token. Used to find the subcommand
/// without mistaking a `-c model="x"` value for one.
const OPTIONS_WITH_VALUES: &[&str] = &[
    "--remote",
    "--remote-auth-token-env",
    "-c",
    "--config",
    "-m",
    "--model",
    "-p",
    "--profile",
    "-s",
    "--sandbox",
    "-C",
    "--cd",
    "-a",
    "--ask-for-approval",
    "-i",
    "--image",
    "--local-provider",
    "--enable",
    "--disable",
    "--code-mode-host",
];

/// Whether a process's argv is the interactive Codex TUI.
fn tui_invocation(arguments: &[String]) -> bool {
    let mut tokens = arguments.iter().skip(1);
    while let Some(token) = tokens.next() {
        if OPTIONS_WITH_VALUES.contains(&token.as_str()) {
            tokens.next();
            continue;
        }
        if token.starts_with('-') {
            continue;
        }
        return !NON_TUI_COMMANDS.contains(&token.as_str());
    }
    // No positional token at all: `codex` or `codex --model x` — the TUI.
    true
}

/// What a Codex TUI process proves about where its app-server lives.
#[derive(Debug, PartialEq, Eq)]
enum Observation {
    Embedded(EmbeddedClient),
    Unverified(UnverifiedClient),
    Unreachable(UnreachableClient),
}

/// Read one process as a local Codex TUI.
///
/// `--no-daemon` is the documented, decisive opt-out (`Run without the shared
/// background server`), and Codex only accepts it on the TUI, so that process
/// is **embedded**. A TUI with no daemon running and no `--remote` endpoint has
/// nowhere else to attach and is embedded too. A `--remote` TUI is
/// **unverified** when its endpoint names the discovered control socket (argv
/// is intent, not a live connection; [`prove_attachments`] settles it) and
/// **unreachable** when it names another endpoint or no daemon is running. With
/// a daemon present, a TUI's argv without `--remote` does **not** prove it
/// joined it — one started before the daemon appeared stays on its private
/// server — so it too is reported as unverified, never assumed to share.
fn observe_client(
    pid: i32,
    process_name: &str,
    arguments: &[String],
    daemon: Option<&Path>,
) -> Option<Observation> {
    // Compare the executable's stem, case-insensitively: on Windows sysinfo
    // reports both the process name and argv[0] as `codex.exe`, so an exact
    // `"codex"` match found no client at all and the unverified warning was
    // never reached.
    let is_codex_client = arguments
        .first()
        .and_then(|binary| Path::new(binary).file_stem())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("codex"))
        || Path::new(process_name)
            .file_stem()
            .is_some_and(|stem| stem.eq_ignore_ascii_case("codex"));
    if !is_codex_client || !tui_invocation(arguments) {
        return None;
    }
    let binary = arguments.first().cloned().unwrap_or_else(|| "codex".to_string());
    if arguments.iter().any(|argument| argument == "--no-daemon") {
        return Some(Observation::Embedded(EmbeddedClient {
            pid,
            binary,
            evidence: "runs with `--no-daemon`, so its app-server is in-process",
        }));
    }
    if let Some(endpoint) = remote_endpoint(arguments) {
        if daemon.is_some_and(|socket| endpoint_matches(&endpoint, socket)) {
            // The argv names this daemon, not proof of a live connection: a
            // TUI started before the control symlink was re-pointed still
            // names the path while attached to the old daemon.
            return Some(Observation::Unverified(UnverifiedClient {
                pid,
                binary,
                endpoint: Some(endpoint),
                detail: "its `--remote` names the daemon, but argv is not proof of a live \
                         connection"
                    .to_string(),
                start_time: None,
            }));
        }
        let detail = match daemon {
            Some(socket) => format!(
                "points at `{endpoint}`, not the discovered daemon at {}",
                socket.display()
            ),
            None => format!("points at `{endpoint}`, and no shared daemon is running"),
        };
        return Some(Observation::Unreachable(UnreachableClient {
            pid,
            binary,
            endpoint,
            detail,
        }));
    }
    if daemon.is_none() {
        return Some(Observation::Embedded(EmbeddedClient {
            pid,
            binary,
            evidence: "no daemon is running, so the TUI fell back to an embedded app-server",
        }));
    }
    Some(Observation::Unverified(UnverifiedClient {
        pid,
        binary,
        endpoint: None,
        detail: "names no `--remote`; whether it shares the daemon cannot be established from \
                 argv"
            .to_string(),
        start_time: None,
    }))
}

/// The endpoint a TUI's `--remote` names, in either `--remote <value>` or
/// `--remote=<value>` form.
fn remote_endpoint(arguments: &[String]) -> Option<String> {
    let mut tokens = arguments.iter().skip(1);
    while let Some(token) = tokens.next() {
        if token == "--remote" {
            return tokens.next().cloned();
        }
        if let Some(endpoint) = token.strip_prefix("--remote=") {
            return Some(endpoint.to_string());
        }
    }
    None
}

/// Whether a `--remote` endpoint names `daemon`. Only a unix endpoint can be
/// compared with the daemon's control socket; a `ws://` remote is somebody
/// else's listener as far as a process scan can tell, so it is never claimed.
fn endpoint_matches(endpoint: &str, daemon: &Path) -> bool {
    let Some(remote) = endpoint
        .strip_prefix("unix://")
        .or_else(|| endpoint.strip_prefix("unix:"))
        .map(Path::new)
    else {
        return false;
    };
    match (std::fs::canonicalize(remote), std::fs::canonicalize(daemon)) {
        (Ok(remote), Ok(daemon)) => remote == daemon,
        _ => remote == daemon,
    }
}

/// How long `ss` gets to report the kernel's established unix-socket table.
#[cfg(target_os = "linux")]
const SS_TIMEOUT: Duration = Duration::from_secs(2);

/// How long one `lsof` query gets to answer.
#[cfg(any(target_os = "macos", all(test, unix)))]
const LSOF_TIMEOUT: Duration = Duration::from_secs(2);

/// A platform probe's outcome with a human-readable reason, not the crate's
/// [`Result`] alias: a missing `lsof` is report evidence, never a `CodexError`.
#[cfg(any(target_os = "macos", test))]
type ProbeResult<T> = std::result::Result<T, String>;

/// Upgrade local clients to **attached** only when the platform's prover saw a
/// live connection to `daemon` (ADR-0090 decision 3, ticket #883, spec #948's
/// per-platform proof rule).
///
/// This is the one entry point; what can be proved differs by platform, and a
/// prover that cannot produce evidence never promotes argv:
///
/// - **Linux** — `/proc/<pid>/fd/*` exposes each open socket's inode, and
///   `ss -x -e` pairs it with the socket at the other end. A client is attached
///   when one of its sockets' peer inode is the daemon control socket's inode.
///   Where `/proc`, `ss`, or the descriptor table is unavailable (including a
///   `ss` that exits non-zero), the client stays unverified.
/// - **macOS** — one `lsof -U` scan finds the daemon's sockets by their
///   control-path NAME, and `lsof -U -a -p <pid>` reports each candidate
///   client's NAME and DEVICE address. A client is attached when one of its
///   peer addresses (`->0x<addr>`) is a kernel address of one of the daemon's
///   sockets bound to its control path (`0x<addr>`). A missing `lsof`, a
///   non-zero exit, a timeout, or no pairing leaves the client unverified.
/// - **Windows (and every other platform)** — cola has no prover there. The
///   argv may name the daemon, but nothing can promote it, so the client stays
///   unverified and its detail says the attachment is not hard-proven. Argv
///   alone is never `Attached`.
pub(crate) async fn prove_attachments(clients: &mut LocalClients, daemon: &Path) {
    #[cfg(target_os = "linux")]
    prove_linux(clients, daemon).await;
    #[cfg(target_os = "macos")]
    prove_macos(clients, daemon).await;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    prove_unsupported(clients, daemon).await;
}

/// Build the attached report for one proven client.
///
/// The endpoint is the client's `--remote` spelling, or the daemon's control
/// socket for an implicit attachment.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn attached_client(client: UnverifiedClient, daemon: &Path, detail: String) -> AttachedClient {
    AttachedClient {
        pid: client.pid,
        binary: client.binary,
        endpoint: client
            .endpoint
            .unwrap_or_else(|| format!("unix://{}", daemon.display())),
        detail,
    }
}

/// Publish one prover pass: both lists sorted by pid and assigned together.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn finish(
    clients: &mut LocalClients,
    mut attached: Vec<AttachedClient>,
    mut unverified: Vec<UnverifiedClient>,
) {
    attached.sort_by_key(|client| client.pid);
    unverified.sort_by_key(|client| client.pid);
    clients.attached = attached;
    clients.unverified = unverified;
}

/// The Linux prover: open socket inodes plus `ss -x -e` peer inodes.
///
/// It proves a client holds a live connection to **this** daemon, not merely
/// that its argv names the path: if the control-socket symlink is re-pointed
/// after the client connected, the old connection no longer matches the new
/// inode and the client stays unverified.
#[cfg(target_os = "linux")]
async fn prove_linux(clients: &mut LocalClients, daemon: &Path) {
    use std::os::unix::fs::MetadataExt;

    let Ok(metadata) = std::fs::metadata(daemon) else {
        return;
    };
    let daemon_inode = metadata.ino();
    let Some(peers) = established_unix_peers().await else {
        return;
    };
    let mut attached = Vec::new();
    let mut unverified = Vec::new();
    for client in std::mem::take(&mut clients.unverified) {
        // Pin the PID: the scan that read the argv and this proof are two
        // separate `/proc` reads, and the id may be reused between them.
        if client.start_time.is_none() || process_start_time(client.pid) != client.start_time {
            unverified.push(client);
            continue;
        }
        let socket_inodes = process_socket_inodes(client.pid);
        if process_start_time(client.pid) != client.start_time {
            unverified.push(client);
            continue;
        }
        if socket_inodes.is_empty() || !peer_matches(&socket_inodes, &peers, daemon_inode) {
            unverified.push(client);
            continue;
        }
        attached.push(attached_client(
            client,
            daemon,
            format!(
                "holds a live unix-socket connection to the daemon at {}",
                daemon.display()
            ),
        ));
    }
    finish(clients, attached, unverified);
}

/// The evidence the macOS prover collected, or why `lsof` could not produce it.
///
/// Kept separate from the `lsof` invocation so the classification — match,
/// no match, missing tool, failure, timeout — is testable on every platform.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug)]
struct LsofEvidence {
    /// The daemon's socket kernel addresses, or why they could not be read.
    daemon: ProbeResult<Vec<String>>,
    /// Each candidate client pid and its peer addresses, or why they could not
    /// be read.
    clients: Vec<(i32, ProbeResult<Vec<String>>)>,
}

/// The macOS prover: pair a client's peer kernel address with the daemon's
/// socket address through `lsof`.
///
/// This proves a live unix-socket connection to the daemon behind `daemon`
/// (following the control symlink to the socket the daemon actually bound).
/// It cannot pin a reused pid the way Linux's start time does; `lsof` describes
/// the process currently holding the id.
#[cfg(target_os = "macos")]
async fn prove_macos(clients: &mut LocalClients, daemon: &Path) {
    if clients.unverified.is_empty() {
        return;
    }
    let evidence = collect_lsof_evidence(&clients.unverified, daemon, &LsofProgram::System).await;
    apply_lsof_evidence(clients, daemon, evidence);
}

/// One `lsof` invocation and the command that produced it.
///
/// The command is the actual argv, so an error cannot drift from what ran.
#[cfg(any(target_os = "macos", all(test, unix)))]
#[derive(Debug)]
struct LsofRun {
    command: String,
    output: std::process::Output,
}

/// Where the macOS prover finds `lsof`.
#[cfg(any(target_os = "macos", all(test, unix)))]
#[derive(Debug)]
enum LsofProgram {
    /// The platform's usual locations, tried in order.
    #[cfg(target_os = "macos")]
    System,
    /// One explicit executable, used by tests.
    #[cfg(test)]
    Explicit(PathBuf),
}

/// Why one `lsof` invocation produced no usable answer.
#[cfg(any(target_os = "macos", all(test, unix)))]
#[derive(Debug)]
enum LsofRunError {
    Missing { command: String, error: std::io::Error },
    Failed { command: String, error: std::io::Error },
    TimedOut { command: String, timeout: Duration },
}

#[cfg(any(target_os = "macos", all(test, unix)))]
impl std::fmt::Display for LsofRunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing { command, error } => {
                write!(f, "{command} is not installed ({error})")
            }
            Self::Failed { command, error } => write!(f, "{command} could not run: {error}"),
            Self::TimedOut { command, timeout } => {
                write!(f, "{command} did not answer within {timeout:?}")
            }
        }
    }
}

/// Run one `lsof`, bounded by `timeout`.
///
/// `kill_on_drop(true)` is part of the contract: a timeout drops this future,
/// and the child must die with it rather than keep running an answer nobody
/// reads. The caller gets the real command in the error.
#[cfg(any(target_os = "macos", all(test, unix)))]
async fn run_lsof_with(
    program: &Path,
    arguments: &[&str],
    timeout: Duration,
) -> std::result::Result<LsofRun, LsofRunError> {
    let mut rendered = format!("`{}`", program.display());
    for argument in arguments {
        rendered.push(' ');
        rendered.push_str(argument);
    }
    let mut command = tokio::process::Command::new(program);
    command.args(arguments).kill_on_drop(true);
    #[cfg(test)]
    if let Some(parent) = program.parent().filter(|parent| parent.is_dir()) {
        // A test fixture can be a shell script, and another test may leave the
        // process cwd deleted; run it from its own directory so `/bin/sh` can
        // start without a getcwd failure.
        command.current_dir(parent);
    }
    let attempt = tokio::time::timeout(timeout, command.output()).await;
    match attempt {
        Ok(Ok(output)) => Ok(LsofRun {
            command: rendered,
            output,
        }),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => Err(LsofRunError::Missing {
            command: rendered,
            error,
        }),
        Ok(Err(error)) => Err(LsofRunError::Failed {
            command: rendered,
            error,
        }),
        Err(_) => Err(LsofRunError::TimedOut {
            command: rendered,
            timeout,
        }),
    }
}

/// Run `lsof` through the configured program.
///
/// Production tries the platform's usual locations in order; tests pass one
/// explicit executable. A missing binary is not fatal: every candidate is
/// tried and each miss becomes a named reason.
#[cfg(any(target_os = "macos", all(test, unix)))]
async fn run_lsof(program: &LsofProgram, arguments: &[&str]) -> ProbeResult<LsofRun> {
    match program {
        #[cfg(target_os = "macos")]
        LsofProgram::System => {
            run_lsof_candidates(&["lsof", "/usr/sbin/lsof", "/usr/bin/lsof"], arguments).await
        }
        #[cfg(test)]
        LsofProgram::Explicit(program) => run_lsof_with(program, arguments, LSOF_TIMEOUT)
            .await
            .map_err(|error| error.to_string()),
    }
}

/// Try each candidate program in order, keeping every miss as a named reason.
///
/// A missing binary is not fatal: the aggregate names each candidate and why
/// it could not run, instead of repeating a bare `io::Error`.
#[cfg(any(target_os = "macos", all(test, unix)))]
async fn run_lsof_candidates(candidates: &[&str], arguments: &[&str]) -> ProbeResult<LsofRun> {
    let mut missing = Vec::new();
    for candidate in candidates {
        match run_lsof_with(Path::new(candidate), arguments, LSOF_TIMEOUT).await {
            Ok(run) => return Ok(run),
            Err(error @ LsofRunError::Missing { .. }) => missing.push(error.to_string()),
            Err(error) => return Err(error.to_string()),
        }
    }
    Err(format!("`lsof` is unavailable ({})", missing.join("; ")))
}

/// Run the `lsof` queries the macOS prover needs, keeping each failure as a
/// reason for the report rather than turning it into an error.
///
/// The daemon read happens first; when it fails (or finds no bound socket)
/// there is nothing a client scan could match, so no per-client `lsof` runs.
/// Otherwise each candidate costs one bounded `lsof`; this is a `doctor`/`status`
/// path, not the poll loop, and the process table has few Codex clients.
#[cfg(any(target_os = "macos", all(test, unix)))]
async fn collect_lsof_evidence(
    clients: &[UnverifiedClient],
    daemon: &Path,
    lsof: &LsofProgram,
) -> LsofEvidence {
    let daemon_addresses = daemon_socket_addresses(daemon, lsof).await;
    match &daemon_addresses {
        Ok(addresses) if !addresses.is_empty() => {}
        _ => {
            return LsofEvidence {
                daemon: daemon_addresses,
                clients: Vec::new(),
            };
        }
    }
    let mut evidence = Vec::with_capacity(clients.len());
    for client in clients {
        evidence.push((
            client.pid,
            lsof_unix_sockets(client.pid, lsof)
                .await
                .map(|output| lsof_peer_addresses(&output)),
        ));
    }
    LsofEvidence {
        daemon: daemon_addresses,
        clients: evidence,
    }
}

/// The kernel address(es) of the daemon's sockets bound to its control path,
/// from one scan of the unix-socket table.
///
/// `daemon` is normally a symlink into the daemon's runtime directory, so the
/// row match accepts the published path, its canonical form and the symlink's
/// literal target (the verbatim bind spelling). The scan is the only way to
/// name a daemon cola does not own — cola deliberately keeps no daemon pid
/// (ADR-0090 decision 3).
///
/// The path **selection** query (`lsof -t -U -a -- <path>`) matched nothing on
/// macOS even for a socket lsof itself reported in its table, so the daemon is
/// found by scanning `lsof -U` and matching rows instead. That also removes the
/// per-spelling process query and leaves one bounded invocation.
///
/// A connected client's `->0x<addr>` names the peer it connected to. On Darwin
/// that is the *accepted* socket's kernel address, not the listener's, so the
/// accepted sockets bound to the control path are collected too: both inherit
/// the listener's path and both are evidence of this daemon.
#[cfg(any(target_os = "macos", all(test, unix)))]
async fn daemon_socket_addresses(daemon: &Path, lsof: &LsofProgram) -> ProbeResult<Vec<String>> {
    let spellings = daemon_socket_spellings(daemon);
    let run = run_lsof(lsof, &["-U"]).await?;
    let output = decode_lsof(&run)?.unwrap_or_default();
    Ok(lsof_daemon_addresses(&output, &spellings))
}

/// The control path's published, canonical, and literal-link-target spellings.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn daemon_socket_spellings(daemon: &Path) -> Vec<String> {
    let raw = daemon.to_string_lossy().into_owned();
    let target = std::fs::canonicalize(daemon)
        .unwrap_or_else(|_| daemon.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let mut spellings = vec![raw.clone()];
    if target != raw {
        spellings.push(target);
    }
    if let Some(bound) = literal_link_target(daemon) {
        let bound = bound.to_string_lossy().into_owned();
        if !spellings.contains(&bound) {
            spellings.push(bound);
        }
    }
    spellings
}

/// The literal target a symlink stores, with a relative target resolved
/// against the link's parent. **Not** canonicalised: lsof binds and reports
/// this spelling, so it is one of the spellings a control-path row may carry.
#[cfg(any(target_os = "macos", test))]
fn literal_link_target(path: &Path) -> Option<PathBuf> {
    let target = std::fs::read_link(path).ok()?;
    if target.is_absolute() {
        Some(target)
    } else {
        Some(path.parent()?.join(target))
    }
}

/// One candidate client's `lsof -U -a -p <pid>` output.
///
/// Exit 1 with no stdout and no stderr means the process holds no unix socket;
/// that is an empty output (reported as "no peer addresses"), not a failure.
#[cfg(any(target_os = "macos", all(test, unix)))]
async fn lsof_unix_sockets(pid: i32, lsof: &LsofProgram) -> ProbeResult<String> {
    let pid = pid.to_string();
    let run = run_lsof(lsof, &["-U", "-a", "-p", &pid]).await?;
    interpret_lsof_unix_sockets(&run)
}

/// Decode one `lsof -U -a -p <pid>` run.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn interpret_lsof_unix_sockets(run: &LsofRun) -> ProbeResult<String> {
    Ok(decode_lsof(run)?.unwrap_or_default())
}

/// The common success/exit-1/failure skeleton: `Some(stdout)` on success,
/// `None` for a clean no-match, and the named failure otherwise.
///
/// A clean no-match is exit 1 with no stdout **and no stderr**; any stderr
/// diagnostic is a failure (see [`no_lsof_match`]).
#[cfg(any(target_os = "macos", all(test, unix)))]
fn decode_lsof(run: &LsofRun) -> ProbeResult<Option<String>> {
    if run.output.status.success() {
        return Ok(Some(String::from_utf8_lossy(&run.output.stdout).into_owned()));
    }
    if no_lsof_match(run) {
        return Ok(None);
    }
    Err(lsof_failure(run))
}

/// Whether `lsof` reported a clean "nothing matched": exit 1 with no stdout
/// and no stderr.
///
/// Any stderr diagnostic turns exit 1 into a failure, deliberately: lsof can
/// warn when a scan is denied or broken, and a genuine no-match is silent. A
/// future reader must not widen this to "exit 1 regardless of stderr".
#[cfg(any(target_os = "macos", all(test, unix)))]
fn no_lsof_match(run: &LsofRun) -> bool {
    run.output.status.code() == Some(1)
        && String::from_utf8_lossy(&run.output.stdout).trim().is_empty()
        && String::from_utf8_lossy(&run.output.stderr).trim().is_empty()
}

/// The named failure for a completed `lsof` run whose status is not success.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn lsof_failure(run: &LsofRun) -> String {
    format!(
        "{} exited with {}: {}",
        run.command,
        run.output.status,
        first_line(&run.output.stderr)
    )
}

/// Classify the collected `lsof` evidence: promote only a client whose peer
/// address is one of the daemon's socket addresses; everything else stays
/// unverified with the specific reason in `detail`.
#[cfg(any(target_os = "macos", test))]
fn apply_lsof_evidence(clients: &mut LocalClients, daemon: &Path, evidence: LsofEvidence) {
    let unverified = std::mem::take(&mut clients.unverified);
    let daemon_addresses = match evidence.daemon {
        Ok(addresses) if !addresses.is_empty() => addresses,
        Ok(_) => {
            mark_unproven(
                clients,
                unverified,
                &format!(
                    "`lsof` found no unix socket bound to the daemon path at {}",
                    daemon.display()
                ),
            );
            return;
        }
        Err(reason) => {
            mark_unproven(
                clients,
                unverified,
                &format!("`lsof` could not report the daemon's socket address: {reason}"),
            );
            return;
        }
    };
    let mut attached = Vec::new();
    let mut still_unverified = Vec::new();
    for mut client in unverified {
        let peers = evidence
            .clients
            .iter()
            .find(|(pid, _)| *pid == client.pid)
            .map(|(_, peers)| peers);
        match peers {
            Some(Ok(peers)) if peers.iter().any(|peer| daemon_addresses.contains(peer)) => {
                let peer = peers
                    .iter()
                    .find(|peer| daemon_addresses.contains(peer))
                    .cloned()
                    .unwrap_or_default();
                attached.push(attached_client(
                    client,
                    daemon,
                    format!(
                        "holds a live unix-socket connection to the daemon at {} (peer {peer})",
                        daemon.display()
                    ),
                ));
            }
            Some(Ok(peers)) => {
                let listed = if peers.is_empty() {
                    "none".to_string()
                } else {
                    peers.join(", ")
                };
                client.detail = format!(
                    "`lsof` shows no live connection to the daemon at {} (client peer addresses: \
                     {listed})",
                    daemon.display()
                );
                still_unverified.push(client);
            }
            Some(Err(reason)) => {
                client.detail = format!("attachment is not hard-proven: {reason}");
                still_unverified.push(client);
            }
            None => {
                client.detail = "attachment is not hard-proven: `lsof` produced no evidence for \
                                 this process"
                    .to_string();
                still_unverified.push(client);
            }
        }
    }
    finish(clients, attached, still_unverified);
}

/// Leave every candidate unverified with `reason` in its detail.
#[cfg(any(target_os = "macos", test))]
fn mark_unproven(clients: &mut LocalClients, mut unverified: Vec<UnverifiedClient>, reason: &str) {
    for client in &mut unverified {
        client.detail = format!("attachment is not hard-proven: {reason}");
    }
    finish(clients, Vec::new(), unverified);
}

/// One `lsof` row parsed as a unix socket.
///
/// The header is `COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME`, but
/// macOS omits the `NODE` value for unix sockets: the reference row is
/// `mysqld 829 user 21u unix 0x1c2b10907d83adad 0t0 /tmp/mysql.sock`, which is
/// eight tokens and leaves the NAME at index 7. Linux keeps the numeric NODE,
/// so its NAME is at index 8. The optional NODE is recognised by its digits, so
/// both layouts parse (the old fixed index 8 skipped every macOS row).
#[cfg(any(target_os = "macos", test))]
struct LsofUnixRow {
    /// The DEVICE column's kernel address, normalised.
    device: String,
    /// The NAME column: a path, a bare `0x<addr>`, or a `local->peer` pair.
    name: String,
}

#[cfg(any(target_os = "macos", test))]
fn lsof_unix_row(line: &str) -> Option<LsofUnixRow> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    if tokens.len() < 7 || tokens[4] != "unix" {
        return None;
    }
    // The PID must be numeric, but only control-path rows are collected, so
    // the value itself is not needed.
    tokens[1].parse::<i32>().ok()?;
    let device = normalized_unix_address(tokens[5])?;
    let mut name_start = 7;
    if tokens
        .get(7)
        .is_some_and(|token| !token.is_empty() && token.chars().all(|ch| ch.is_ascii_digit()))
    {
        // The NODE column is present (Linux); NAME follows it.
        name_start = 8;
    }
    let name = tokens
        .get(name_start..)
        .map(|tokens| tokens.join(" "))
        .unwrap_or_default();
    Some(LsofUnixRow { device, name })
}

/// Split a NAME into its local and peer parts at the first `->`.
///
/// macOS prints a bound listener as its path, a connected socket as
/// `->0x<peer>`, and (depending on the kernel's address) `path->0x<peer>` or
/// `0x<local>->0x<peer>`. The right side is always the peer; the left is the
/// local path or address when present.
#[cfg(any(target_os = "macos", test))]
fn split_lsof_name(name: &str) -> (&str, Option<&str>) {
    match name.split_once("->") {
        Some((local, peer)) => (local.trim(), Some(peer.trim())),
        None => (name.trim(), None),
    }
}

/// The pure half of the macOS report: the peer addresses on `lsof` rows,
/// normalised, deduplicated and sorted for comparison.
///
/// Only the right side of a NAME's `->` is a peer. The DEVICE column's `0x…`, a
/// socket path, and a bound socket's local address must never be read as one.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn lsof_peer_addresses(output: &str) -> Vec<String> {
    let mut peers = Vec::new();
    for line in output.lines() {
        let Some(row) = lsof_unix_row(line) else {
            continue;
        };
        if let Some(peer) = split_lsof_name(&row.name).1.and_then(normalized_unix_address) {
            peers.push(peer);
        }
    }
    peers.sort();
    peers.dedup();
    peers
}

/// The daemon's socket addresses (DEVICE) from rows that prove it is the
/// control-path daemon.
///
/// Only the control path's rows count: the listener and its accepted stream
/// sockets inherit it, and their DEVICE is the address a client's `->0x<addr>`
/// names. A bare `0x<addr>` listener is deliberately **not** evidence — a
/// daemon helper can own one that no client ever connected to, so promoting its
/// address would mark a client attached to an unrelated socket.
///
/// A row for another path belongs to someone else and contributes no address.
///
/// `spellings` are the published, canonical and literal-target spellings of the
/// control path. The normal match is string equality; only when that fails is
/// the row's NAME canonicalised once, on the doctor/status path, to bridge a
/// verbatim bind spelling.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn lsof_daemon_addresses(output: &str, spellings: &[String]) -> Vec<String> {
    output
        .lines()
        .filter_map(lsof_unix_row)
        .filter(|row| is_daemon_path(split_lsof_name(&row.name).0, spellings))
        .map(|row| row.device)
        .collect()
}

/// Whether `name` is one of the control path's spellings.
///
/// lsof prints the **verbatim bind spelling**, which need match neither the
/// published control symlink nor `canonicalize(raw)`: a daemon bound through a
/// symlinked directory, or macOS's `/tmp` → `/private/tmp`, produces a third
/// spelling. The exact comparisons are free; only when they fail is the row's
/// NAME canonicalised once to bridge the bind spelling. This is the
/// doctor/status path, where a stat per non-matching path row is acceptable.
#[cfg(any(target_os = "macos", test))]
fn is_daemon_path(name: &str, spellings: &[String]) -> bool {
    if name.is_empty() {
        return false;
    }
    if spellings.iter().any(|spelling| spelling == name) {
        return true;
    }
    std::fs::canonicalize(name).is_ok_and(|resolved| {
        let resolved = resolved.to_string_lossy();
        spellings.iter().any(|spelling| spelling == resolved.as_ref())
    })
}

/// Normalise `0x<hex>` to a lowercase, unpadded spelling so two renderings of
/// the same kernel address compare equal.
#[cfg(any(target_os = "macos", test))]
fn normalized_unix_address(token: &str) -> Option<String> {
    let value = u64::from_str_radix(token.strip_prefix("0x")?, 16).ok()?;
    Some(format!("0x{value:x}"))
}

/// No prover exists outside Linux and macOS. The process identity is visible,
/// but cola has no descriptor or peer-address evidence to promote it, so the
/// attachment stays not hard-proven. A client with no `--remote` endpoint is
/// described by its process identity alone: its argv does not name the daemon,
/// so the unverified detail must not say it does.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
async fn prove_unsupported(clients: &mut LocalClients, daemon: &Path) {
    let platform = std::env::consts::OS;
    for client in &mut clients.unverified {
        let evidence = match &client.endpoint {
            Some(endpoint) => format!(
                "argv names {endpoint}, and {platform} exposes the process identity for the \
                 daemon at {}",
                daemon.display()
            ),
            None => format!(
                "{platform} exposes the process identity, but argv names no `--remote` endpoint \
                 for the daemon at {}",
                daemon.display()
            ),
        };
        client.detail = format!(
            "{evidence}, but cola has no socket descriptor or peer-address prover there: the \
             attachment is not hard-proven"
        );
    }
}

/// The kernel's established unix-socket pairs as `(filesystem inode, peer
/// socket inode)`.
///
/// `ss -x -e` is the only portable way to learn a socket's **peer**: the
/// descriptor target (`socket:[inode]`) and `/proc/net/unix` carry no peer
/// information. A missing `ss` is not an error — it downgrades the diagnosis to
/// unverified.
#[cfg(target_os = "linux")]
async fn established_unix_peers() -> Option<Vec<(u64, u64)>> {
    for program in ["ss", "/usr/sbin/ss", "/usr/bin/ss", "/sbin/ss"] {
        let output = tokio::time::timeout(
            SS_TIMEOUT,
            tokio::process::Command::new(program)
                .args(["-x", "-e"])
                .kill_on_drop(true)
                .output(),
        )
        .await;
        if let Ok(Ok(output)) = output
            && output.status.success()
        {
            return Some(parse_established_unix_peers(&String::from_utf8_lossy(
                &output.stdout,
            )));
        }
    }
    None
}

/// Parse the `u_str ESTAB … <-> ino:<fs-inode> dev:<…>` rows of `ss -x -e`.
///
/// The `-e` suffix is fixed, so the fields are read from the right: the peer
/// inode is the last numeric before `<->`, and the local socket's filesystem
/// inode follows `ino:`. This survives a path containing spaces, which the
/// space-separated middle of the line does not.
#[cfg(target_os = "linux")]
fn parse_established_unix_peers(text: &str) -> Vec<(u64, u64)> {
    let mut peers = Vec::new();
    for line in text.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.len() < 8 || tokens[0] != "u_str" || tokens[1] != "ESTAB" {
            continue;
        }
        let Some(arrow) = tokens.get(tokens.len().saturating_sub(3)) else {
            continue;
        };
        if *arrow != "<->" {
            continue;
        }
        let Some(filesystem_inode) = tokens
            .get(tokens.len().saturating_sub(2))
            .and_then(|token| token.strip_prefix("ino:"))
            .and_then(|inode| inode.parse::<u64>().ok())
        else {
            continue;
        };
        let Some(peer) = tokens
            .get(tokens.len().saturating_sub(4))
            .and_then(|inode| inode.parse::<u64>().ok())
        else {
            continue;
        };
        peers.push((filesystem_inode, peer));
    }
    peers
}

/// The process's start time (`/proc/<pid>/stat` field 22, in clock ticks since
/// boot), read from the same process table the argv came from.
///
/// The `comm` field is parenthesised and may contain spaces, so the fields are
/// counted after the **last** `)`; `starttime` is field 22, i.e. the 20th
/// whitespace-separated token after the command name.
#[cfg(target_os = "linux")]
fn process_start_time(pid: i32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()
}

/// No portable start-time source outside Linux; the descriptor proof is a
/// Linux-only path, so this is only reached by the scan's shared struct.
#[cfg(not(target_os = "linux"))]
fn process_start_time(_pid: i32) -> Option<u64> {
    None
}

/// The socket inodes a process holds open, from `/proc/<pid>/fd`.
#[cfg(target_os = "linux")]
fn process_socket_inodes(pid: i32) -> Vec<u64> {
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return Vec::new();
    };
    let mut inodes = Vec::new();
    for entry in entries.flatten() {
        let Ok(target) = std::fs::read_link(entry.path()) else {
            continue;
        };
        let Some(target) = target.to_str() else {
            continue;
        };
        let Some(rest) = target.strip_prefix("socket:[") else {
            continue;
        };
        let Some(inode) = rest.strip_suffix(']').and_then(|inode| inode.parse().ok()) else {
            continue;
        };
        inodes.push(inode);
    }
    inodes
}

/// Whether any of the process's sockets is the peer of a socket bound at
/// `daemon_inode`.
#[cfg(target_os = "linux")]
fn peer_matches(socket_inodes: &[u64], peers: &[(u64, u64)], daemon_inode: u64) -> bool {
    socket_inodes.iter().any(|inode| {
        peers
            .iter()
            .any(|(filesystem_inode, peer)| *filesystem_inode == daemon_inode && peer == inode)
    })
}

/// Resolve the Codex client binary the way a spawn would: an absolute or
/// explicit path is checked as given, a bare name is looked up on `PATH`.
/// Windows resolves executables by extension, so only `codex.exe` counts there.
pub(crate) fn which_client(cli: &Path) -> Option<PathBuf> {
    let explicit = cli.components().count() > 1 || cli.is_absolute();
    if explicit {
        return crate::update::is_executable_file(cli).then(|| cli.to_path_buf());
    }
    let name = cli.to_string_lossy();
    for directory in std::env::split_paths(&std::env::var_os("PATH")?) {
        #[cfg(windows)]
        let candidate = directory.join(format!("{name}.exe"));
        #[cfg(not(windows))]
        let candidate = directory.join(name.as_ref());
        if crate::update::is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    /// One unverified candidate, as a process scan would have produced it.
    fn candidate(pid: i32) -> UnverifiedClient {
        UnverifiedClient {
            pid,
            binary: "codex".into(),
            endpoint: None,
            detail: "argv".into(),
            start_time: process_start_time(pid),
        }
    }

    /// A scan result holding one unverified candidate.
    fn unverified_client(pid: i32, endpoint: Option<String>, detail: &str) -> LocalClients {
        let mut client = candidate(pid);
        client.endpoint = endpoint;
        client.detail = detail.into();
        LocalClients {
            unverified: vec![client],
            ..LocalClients::default()
        }
    }

    /// A fake `lsof` executable, plus the guard that keeps it on disk.
    #[cfg(unix)]
    fn fake_lsof(script: &str) -> (tempfile::TempDir, PathBuf) {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().expect("temp root");
        let path = root.path().join("lsof");
        std::fs::write(&path, script).expect("write fake lsof");
        let mut permissions = std::fs::metadata(&path)
            .expect("fake lsof metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).expect("chmod fake lsof");
        (root, path)
    }

    /// Whether `kill -0` still finds `pid` (a zombie counts until reaped).
    #[cfg(unix)]
    fn process_exists(pid: u32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// The pure resolver is where `CODEX_HOME` is honoured: the variable wins
    /// over the home directory, and the socket follows it. The roots are built
    /// from the platform's own temp directory, so the assertion is portable:
    /// only the *appended* shape (`app-server-control/app-server-control.sock`,
    /// the managed-binary package path) is what this pins.
    #[test]
    fn codex_home_follows_the_variable() {
        let configured = std::env::temp_dir().join("codex-home");
        let environment = Environment {
            home: resolve_home(Some(configured.clone()), Some(std::env::temp_dir()))
                .expect("an absolute CODEX_HOME resolves"),
            cli: PathBuf::from("codex"),
            version_timeout: VERSION_TIMEOUT,
            start_timeout: START_TIMEOUT,
            socket_ready_timeout: SOCKET_READY_TIMEOUT,
            desktop: DesktopInstallation::default(),
        };
        assert_eq!(
            environment.home, configured,
            "the variable wins over the home directory, unchanged"
        );
        assert_eq!(
            environment.socket(),
            configured.join(CONTROL_DIR).join(CONTROL_SOCKET)
        );
        assert_eq!(
            environment.home.join(MANAGED_BINARY),
            configured.join(MANAGED_BINARY)
        );
    }

    #[test]
    fn an_absent_or_empty_variable_falls_back_to_the_default_home() {
        let user_home = std::env::temp_dir();
        let fallback = resolve_home(None, Some(user_home.clone())).expect("default home");
        assert_eq!(fallback, user_home.join(".codex"));
        assert_eq!(
            resolve_home(Some(PathBuf::new()), Some(user_home.clone())).expect("empty means unset"),
            user_home.join(".codex")
        );
        // The POSIX literal is pinned where it is meaningful; Windows builds the
        // same shape from its own absolute root above.
        #[cfg(unix)]
        assert_eq!(
            resolve_home(None, Some(PathBuf::from("/home/user"))).expect("default home"),
            Path::new("/home/user/.codex")
        );
        let error = resolve_home(None, None).expect_err("no home is a named failure");
        assert!(error.to_string().contains("CODEX_HOME"), "{error}");
    }

    /// A relative `CODEX_HOME` is refused by name: resolving it against cola's
    /// cwd would attach to a different store than the user's client.
    #[test]
    fn a_relative_codex_home_is_refused() {
        let error = resolve_home(Some(PathBuf::from(".codex")), Some(PathBuf::from("/home/u")))
            .expect_err("a relative home is refused");
        assert!(matches!(error, CodexError::CodexHome(_)), "{error}");
        assert!(error.to_string().contains("absolute"), "{error}");
    }

    /// The liveness probe follows a real listener, not a filesystem entry: a
    /// bound socket accepts a probe, a surviving path does not, and a missing
    /// path does not. The stale path exists but has nothing listening behind
    /// it — a metadata-only check would call it alive, so only a real connect
    /// passes this. The end-to-end SIGKILL case (a stale socket file left by a
    /// killed daemon) is the transport suite's.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_live_control_socket_accepts_and_a_stale_path_does_not() {
        let root = tempfile::tempdir().expect("temp root");
        let live = root.path().join("live.sock");
        let listener = std::os::unix::net::UnixListener::bind(&live).expect("bind a listener");
        assert!(
            control_socket_accepts(&live).await,
            "a bound listener accepts the probe"
        );
        drop(listener);

        let stale = root.path().join("stale.sock");
        std::fs::write(&stale, b"").expect("create a path with no listener");
        assert!(
            !control_socket_accepts(&stale).await,
            "an existing path with no listener is not proof of life"
        );
        assert!(
            !control_socket_accepts(&root.path().join("missing.sock")).await,
            "a missing path refuses the probe"
        );
    }

    /// The daemon's own report shape, as `codex app-server daemon version`
    /// prints it on a machine whose daemon and CLI are both the pinned 0.166.
    #[test]
    fn the_daemon_report_parses_the_running_binary() {
        let info = parse_info(
            br#"{"status":"running","backend":"pid","managedCodexPath":"/home/u/.codex/packages/app-server-daemon/current/bin/codex","managedCodexVersion":"0.166.0","socketPath":"/home/u/.codex/app-server-control/app-server-control.sock","cliVersion":"0.166.0","appServerVersion":"0.166.0"}"#,
        )
        .expect("the report parses");
        assert_eq!(info.status, "running");
        assert_eq!(
            info.managed_codex_path.as_deref(),
            Some(Path::new(
                "/home/u/.codex/packages/app-server-daemon/current/bin/codex"
            ))
        );
        assert_eq!(info.app_server_version.as_deref(), Some("0.166.0"));
        assert_eq!(info.cli_version.as_deref(), Some("0.166.0"));
        assert!(parse_info(b"not json").is_err());
    }

    #[test]
    fn the_probe_binary_uses_the_desktop_bundle_when_the_version_report_fails() {
        let root = tempfile::tempdir().expect("tempdir");
        let bundled = root.path().join("bundle").join("codex");
        std::fs::create_dir_all(bundled.parent().expect("bundle dir")).expect("bundle dir");
        write_executable(&bundled);
        let environment = proxy_test_environment(root.path()).with_desktop(DesktopInstallation {
            installed: true,
            bundled_path: Some(bundled.clone()),
            bundled_binary: Some(bundled.clone()),
            bundled_version: Some("0.179.0".to_string()),
            ..DesktopInstallation::default()
        });
        let environment = Environment {
            cli: root.path().join("missing-codex"),
            ..environment
        };
        let stale_package = environment.package_binary();
        std::fs::create_dir_all(&stale_package).expect("non-file stale package path");
        assert_eq!(managed_binary(&environment, None), bundled);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discovery_keeps_the_desktop_bundle_for_probing_when_the_version_query_fails() {
        let root = crate::codex::test_server::socket_tempdir();
        let environment = test_environment(&root.path().join("codex-home"));
        let control = environment.socket();
        std::fs::create_dir_all(control.parent().expect("control dir")).expect("control dir");
        let daemon_socket = root.path().join("daemon.sock");
        std::fs::create_dir_all(daemon_socket.parent().expect("dir")).expect("dir");
        let _listener = std::os::unix::net::UnixListener::bind(&daemon_socket).expect("bind daemon socket");
        std::os::unix::fs::symlink(&daemon_socket, &control).expect("symlink control socket");
        let bundled = root.path().join("bundle-codex");
        std::fs::write(&bundled, b"#!/bin/sh\nexit 1\n").expect("write failing bundle");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bundled, std::fs::Permissions::from_mode(0o755))
                .expect("make bundle executable");
        }
        let environment = Environment {
            cli: root.path().join("missing-codex"),
            ..environment
        }
        .with_desktop(DesktopInstallation {
            installed: true,
            bundled_path: Some(bundled.clone()),
            bundled_binary: Some(bundled.clone()),
            bundled_version: Some("0.179.0".to_string()),
            ..DesktopInstallation::default()
        });

        let found = discover(&environment)
            .await
            .expect("discovery survives a failed report");
        let daemon = found.daemon.daemon().expect("the socket still proves a daemon");
        assert!(
            daemon.info.is_none(),
            "the failed version report degrades to None"
        );
        assert_eq!(
            daemon.managed_binary, bundled,
            "the schema probe must still ask the usable Desktop runtime"
        );
        assert!(environment.socket().exists());
    }

    /// The binary the daemon runs is preferred over anything else; without a
    /// report, the managed package path is the fallback and the CLI on `PATH`
    /// the last resort.
    #[test]
    fn the_probe_binary_follows_the_daemon_not_the_path_cli() {
        let home = tempfile::tempdir().expect("tempdir");
        let environment = Environment {
            home: home.path().to_path_buf(),
            cli: PathBuf::from("/usr/bin/codex"),
            version_timeout: VERSION_TIMEOUT,
            start_timeout: START_TIMEOUT,
            socket_ready_timeout: SOCKET_READY_TIMEOUT,
            desktop: DesktopInstallation::default(),
        };
        let reported = DaemonInfo {
            managed_codex_path: Some(PathBuf::from("/managed/codex")),
            ..DaemonInfo::default()
        };
        assert_eq!(
            managed_binary(&environment, Some(&reported)),
            Path::new("/managed/codex")
        );
        assert_eq!(managed_binary(&environment, None), Path::new("/usr/bin/codex"));

        let package = environment.package_binary();
        std::fs::create_dir_all(package.parent().expect("package parent")).expect("package dir");
        write_executable(&package);
        assert_eq!(managed_binary(&environment, None), package);
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_socket_is_absent_and_a_dangling_link_counts_as_gone() {
        let directory = tempfile::tempdir().expect("tempdir");
        let socket = directory.path().join("app-server-control.sock");
        assert_eq!(socket_identity(&socket).expect("missing is not an error"), None);

        std::os::unix::fs::symlink(directory.path().join("gone"), &socket).expect("dangling link");
        assert_eq!(socket_identity(&socket).expect("a dangling link is absent"), None);
    }

    /// A path that exists but is not a socket is a named failure: silently
    /// calling it absent would hide a misconfiguration.
    #[cfg(unix)]
    #[test]
    fn a_regular_file_at_the_control_path_is_a_named_failure() {
        let directory = tempfile::tempdir().expect("tempdir");
        let socket = directory.path().join("app-server-control.sock");
        std::fs::write(&socket, "").expect("regular file");
        let error = socket_identity(&socket).expect_err("not a socket");
        assert!(matches!(error, CodexError::DaemonSocket { .. }), "{error}");
    }

    /// `std::fs::metadata` follows the published path: the identity belongs to
    /// the socket the symlink names, never to the link itself. That is what
    /// makes a re-pointed link read as a replacement instead of the same
    /// daemon.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_control_path_identifies_its_target() {
        use std::os::unix::net::UnixListener;

        let root = crate::codex::test_server::socket_tempdir();
        let target = root.path().join("daemon.sock");
        let _listener = UnixListener::bind(&target).expect("bind the target socket");
        let link = root.path().join("app-server-control.sock");
        std::os::unix::fs::symlink(&target, &link).expect("symlink the socket");

        let through_link = socket_identity(&link)
            .expect("identity")
            .expect("a symlinked socket has an identity");
        let target_identity = socket_identity(&target)
            .expect("identity")
            .expect("the target is a socket");
        assert_eq!(
            through_link, target_identity,
            "the identity is the link's target, not the link"
        );

        // The exact replacement a dial must refuse to attach through.
        let other = root.path().join("daemon-1.sock");
        let _other_listener = UnixListener::bind(&other).expect("bind the other socket");
        std::fs::remove_file(&link).expect("remove the old link");
        std::os::unix::fs::symlink(&other, &link).expect("re-point the link");
        assert_ne!(
            socket_identity(&link)
                .expect("identity")
                .expect("the replacement is a socket"),
            through_link,
            "a re-pointed link names a different object"
        );
    }

    /// An identity describes the file object, not its name: renaming the
    /// socket on disk must not read as a daemon replacement.
    #[cfg(unix)]
    #[test]
    fn a_unix_socket_identity_survives_a_rename() {
        use std::os::unix::net::UnixListener;

        let root = crate::codex::test_server::socket_tempdir();
        let original = root.path().join("socket");
        let _listener = UnixListener::bind(&original).expect("bind the socket");
        let before = socket_identity(&original).expect("identity").expect("a socket");

        let renamed = root.path().join("renamed");
        std::fs::rename(&original, &renamed).expect("rename the socket");
        assert_eq!(
            socket_identity(&renamed)
                .expect("identity")
                .expect("the renamed socket"),
            before
        );
    }

    /// macOS resolves `/tmp` to `/private/tmp`. The advertised path is never
    /// canonicalised, and the identity is the file's own `(device, inode)`, so
    /// a symlinked temp root changes neither. The test builds that shape under
    /// a temp directory instead of depending on the host actually having
    /// `/private/tmp`.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_temp_root_changes_neither_the_advertised_path_nor_the_identity() {
        use std::os::unix::net::UnixListener;

        let root = crate::codex::test_server::socket_tempdir();
        let real = root.path().join("private");
        let linked = root.path().join("tmp");
        std::fs::create_dir_all(&real).expect("real root");
        std::os::unix::fs::symlink(&real, &linked).expect("symlink the temp root");

        let home = linked.join("codex-home");
        let environment = Environment {
            // Route the symlinked home through the resolver the daemon uses, so
            // this exercises the code where canonicalisation could sneak in.
            home: resolve_home(Some(home.clone()), Some(real.clone())).expect("an absolute home"),
            cli: PathBuf::from("codex"),
            version_timeout: VERSION_TIMEOUT,
            start_timeout: START_TIMEOUT,
            socket_ready_timeout: SOCKET_READY_TIMEOUT,
            desktop: DesktopInstallation::default(),
        };
        // The caller sees the path it configured, not the resolved target.
        assert_eq!(
            environment.socket(),
            linked.join("codex-home").join(CONTROL_DIR).join(CONTROL_SOCKET)
        );
        assert_eq!(environment.home, linked.join("codex-home"));

        let control = environment.socket();
        let real_control = real.join("codex-home").join(CONTROL_DIR).join(CONTROL_SOCKET);
        std::fs::create_dir_all(control.parent().expect("control dir")).expect("control dir");
        let _listener = UnixListener::bind(&real_control).expect("bind the real socket");
        assert_eq!(
            socket_identity(&control)
                .expect("identity")
                .expect("the socket through the link"),
            socket_identity(&real_control)
                .expect("identity")
                .expect("the real socket"),
        );
    }

    /// The budget is `sun_path` **including** the NUL: 107 bytes fit, 108 do
    /// not. The check is limit-parameterised so the primary platform pins the
    /// boundary even though only Windows uses it in production.
    #[test]
    fn the_socket_path_budget_is_the_sun_path_limit() {
        let fits = "x".repeat(107);
        assert!(socket_path_budget(Path::new(&fits), 108).is_ok());

        for length in [108, 109] {
            let too_long = "x".repeat(length);
            let path = Path::new(&too_long);
            let error = socket_path_budget(path, 108).expect_err("over budget");
            let message = error.to_string();
            let CodexError::ControlSocketPathTooLong {
                path: reported,
                length: reported_length,
                limit,
            } = &error
            else {
                panic!("expected a named budget error, got {error}");
            };
            assert_eq!(*limit, 108);
            assert_eq!(*reported_length, length);
            assert_eq!(*reported, path.display().to_string());
            assert!(message.contains(&limit.to_string()), "{message}");
            assert!(message.contains("CODEX_HOME"), "{message}");
        }
    }

    /// A Windows socket address cannot carry arbitrary bytes, so a non-UTF-8
    /// path is a named failure rather than a length check on a lossy string.
    /// Pinned on Unix, where such an `OsString` is constructible.
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_socket_path_is_a_named_failure() {
        use std::os::unix::ffi::OsStringExt;

        let path = PathBuf::from(std::ffi::OsString::from_vec(vec![b'/', 0xff]));
        let error = socket_path_budget(&path, 108).expect_err("not UTF-8");
        assert!(matches!(error, CodexError::DaemonSocket { .. }), "{error}");
        assert!(error.to_string().contains("UTF-8"), "{error}");
    }

    /// The Windows readiness branch is pure, so every arm is pinned here.
    #[test]
    fn the_readiness_tick_orders_identity_expiry_and_probe() {
        use StartTick::*;

        // A changed identity is success, even at the deadline.
        assert_eq!(start_tick(true, true, true, true), ReadyByIdentity);
        // Expiry outranks a due probe: no probe may run past the bound.
        assert_eq!(start_tick(false, true, true, true), Expired);
        assert_eq!(start_tick(false, false, false, true), Expired);
        // A probe is due only when the path exists and the deadline is ahead.
        assert_eq!(start_tick(false, true, true, false), Probe);
        assert_eq!(start_tick(false, true, false, false), Wait);
        // No socket means no probe, however due the schedule says it is.
        assert_eq!(start_tick(false, false, true, false), Wait);
        assert_eq!(start_tick(false, false, false, false), Wait);
    }

    /// A probe accepts only the upstream `running` state, not just a zero exit.
    #[test]
    fn only_a_running_daemon_report_accepts_the_probe() {
        let running = DaemonInfo {
            status: "running".to_string(),
            ..DaemonInfo::default()
        };
        assert!(daemon_reports_running(&running));
        for status in ["starting", "stopped", ""] {
            let info = DaemonInfo {
                status: status.to_string(),
                ..DaemonInfo::default()
            };
            assert!(!daemon_reports_running(&info), "{status:?}");
        }
    }

    /// The Windows constant is the platform's documented `sun_path` size; pin
    /// it so the boundary tests cannot drift from production.
    #[cfg(windows)]
    #[test]
    fn the_windows_sun_path_limit_is_108_bytes() {
        assert_eq!(WINDOWS_SOCKET_PATH_LIMIT, 108);
    }

    /// The Windows identity is the same `(volume serial number, file index,
    /// creation time)` triple for a file under two names; a rename is not a
    /// replacement.
    #[cfg(windows)]
    #[test]
    fn a_windows_file_identity_survives_a_rename() {
        let directory = tempfile::tempdir().expect("tempdir");
        let original = directory.path().join("socket");
        std::fs::write(&original, b"").expect("write the file");
        let before = socket_identity(&original).expect("identity").expect("a file");

        let renamed = directory.path().join("renamed");
        std::fs::rename(&original, &renamed).expect("rename the file");
        assert_eq!(
            socket_identity(&renamed)
                .expect("identity")
                .expect("the renamed file"),
            before
        );
    }

    /// On Windows the published path is the socket itself, so a replacement is
    /// a different object at the same name. The old file is **renamed aside**
    /// rather than deleted first, so it still occupies its MFT record and the
    /// new file cannot reuse the old index. The creation time now guards the
    /// reuse case too; the constructed test below pins that field directly.
    #[cfg(windows)]
    #[test]
    fn a_windows_replacement_is_a_different_identity() {
        let directory = tempfile::tempdir().expect("tempdir");
        let socket = directory.path().join("app-server-control.sock");
        assert_eq!(socket_identity(&socket).expect("absence is not an error"), None);

        std::fs::write(&socket, b"").expect("create the control path");
        let first = socket_identity(&socket).expect("identity").expect("a file");
        let retired = directory.path().join("retired.sock");
        std::fs::rename(&socket, &retired).expect("retire the old object");
        assert_eq!(
            socket_identity(&retired)
                .expect("identity")
                .expect("the retired object"),
            first,
            "a rename keeps the identity"
        );

        std::fs::write(&socket, b"").expect("create the replacement");
        let second = socket_identity(&socket).expect("identity").expect("a file");
        assert_ne!(first, second, "a re-created path is a replacement");
    }

    /// A delete-and-recreate at the same path is a replacement, not the old
    /// object. The creation time makes this hold even if NTFS reuses the
    /// volume/index pair.
    #[cfg(windows)]
    #[test]
    fn a_windows_recreated_file_differs_from_the_retired_one() {
        let directory = tempfile::tempdir().expect("tempdir");
        let socket = directory.path().join("app-server-control.sock");
        std::fs::write(&socket, b"").expect("create the control path");
        let first = socket_identity(&socket).expect("identity").expect("a file");
        std::fs::remove_file(&socket).expect("remove the retired object");
        // Move past a coarse creation-time tick so the fixture cannot make the
        // two objects look identical for a reason unrelated to the field.
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&socket, b"").expect("create the replacement");
        let second = socket_identity(&socket).expect("identity").expect("a file");
        assert_ne!(
            first, second,
            "a re-created file must differ even when the index is reused"
        );
    }

    /// The creation time is part of equality: two objects with the same
    /// volume/index pair but different creation times are different daemons.
    #[cfg(windows)]
    #[test]
    fn a_windows_identity_includes_the_creation_time() {
        let first = SocketIdentity {
            volume_serial_number: 7,
            file_index: 9,
            creation_time: Some(100),
        };
        let recreated = SocketIdentity {
            creation_time: Some(200),
            ..first
        };
        assert_ne!(
            first, recreated,
            "a reused index must not hide a different creation time"
        );
    }

    /// A directory cannot be a unix socket. This is the one type distinction
    /// Windows can make without a nightly-only socket predicate.
    #[cfg(windows)]
    #[test]
    fn a_directory_at_the_windows_control_path_is_a_named_failure() {
        let directory = tempfile::tempdir().expect("tempdir");
        let socket = directory.path().join("app-server-control.sock");
        std::fs::create_dir(&socket).expect("create the directory");
        let error = socket_identity(&socket).expect_err("a directory is not a socket");
        assert!(matches!(error, CodexError::DaemonSocket { .. }), "{error}");
    }

    /// The reparse-point retry is the path a real AF_UNIX socket takes. Stable
    /// `std` cannot bind one on Windows, so the retry is pinned through its
    /// opener: a plain-open failure must retry with
    /// `FILE_FLAG_OPEN_REPARSE_POINT`, and a success must not.
    #[cfg(windows)]
    #[test]
    fn the_reparse_point_fallback_runs_only_when_the_plain_open_fails() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("object");
        std::fs::write(&path, b"").expect("write the file");

        let mut flags = Vec::new();
        let file = open_attribute_handle_with(&mut |flag| {
            flags.push(flag);
            if flags.len() == 1 {
                // ERROR_CANT_ACCESS_FILE, the error `std`'s own `stat` retries.
                Err(std::io::Error::from_raw_os_error(0x780))
            } else {
                std::fs::File::open(&path)
            }
        })
        .expect("the fallback opens the object");
        drop(file);
        assert_eq!(
            flags,
            vec![
                FILE_FLAG_BACKUP_SEMANTICS,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ]
        );

        let mut attempts = 0;
        let _file = open_attribute_handle_with(&mut |_| {
            attempts += 1;
            std::fs::File::open(&path)
        })
        .expect("the plain open succeeds");
        assert_eq!(attempts, 1, "a successful plain open is not retried");
    }

    /// The full identity composition, not just the opener: a first-open failure
    /// must still produce the same identity through the reparse-point fallback.
    /// Deleting the fallback from `windows_socket_identity_with` fails here.
    #[cfg(windows)]
    #[test]
    fn the_windows_identity_is_read_through_the_reparse_fallback() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("object");
        std::fs::write(&path, b"").expect("write the file");
        let expected = socket_identity(&path).expect("identity").expect("the file");

        let mut flags = Vec::new();
        let identity = windows_socket_identity_with(&path, |flag| {
            flags.push(flag);
            if flags.len() == 1 {
                Err(std::io::Error::from_raw_os_error(0x780))
            } else {
                open_path(&path, flag)
            }
        })
        .expect("identity")
        .expect("a file");
        assert_eq!(identity, expected);
        assert_eq!(
            flags.len(),
            2,
            "the plain open failed, so the identity came from the fallback"
        );
    }

    /// The metadata read and the open are two syscalls. A daemon that removes
    /// the control object in that gap makes the open return `NotFound`; that is
    /// the absence `socket_identity` promises as `Ok(None)`, not a hard error.
    #[cfg(windows)]
    #[test]
    fn a_windows_object_that_vanishes_between_metadata_and_open_is_absent() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("object");
        std::fs::write(&path, b"").expect("write the file");

        let identity =
            windows_socket_identity_with(&path, |_| Err(std::io::Error::from(std::io::ErrorKind::NotFound)))
                .expect("absence is not an error");
        assert_eq!(identity, None);
    }

    /// Windows is a supported discovery platform now: an existing control
    /// object yields a running daemon (a silent management report degrades to
    /// the package fallback), never a platform refusal.
    #[cfg(windows)]
    #[tokio::test]
    async fn discovery_reads_a_windows_control_path_instead_of_refusing_the_platform() {
        let directory = tempfile::tempdir().expect("tempdir");
        let environment = Environment {
            home: directory.path().join("codex-home"),
            cli: PathBuf::from("this-codex-does-not-exist"),
            version_timeout: VERSION_TIMEOUT,
            start_timeout: START_TIMEOUT,
            socket_ready_timeout: SOCKET_READY_TIMEOUT,
            desktop: DesktopInstallation::default(),
        };
        let socket = environment.socket();
        std::fs::create_dir_all(socket.parent().expect("control dir")).expect("control dir");
        std::fs::write(&socket, b"").expect("create the control path");

        let found = discover(&environment).await.expect("Windows is supported");
        assert!(found.daemon.daemon().is_some(), "the path is a daemon");
        assert!(found.socket.is_some(), "the path has an identity");
    }

    /// A path over the Windows `sun_path` budget fails by name, with the
    /// resolved path and the instruction to shorten `CODEX_HOME`.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_codex_home_over_the_socket_budget_is_a_named_failure() {
        let home = std::env::temp_dir().join("x".repeat(80));
        let environment = Environment {
            home,
            cli: PathBuf::from("this-codex-must-never-be-spawned"),
            version_timeout: VERSION_TIMEOUT,
            start_timeout: START_TIMEOUT,
            socket_ready_timeout: SOCKET_READY_TIMEOUT,
            desktop: DesktopInstallation::default(),
        };
        let socket = environment.socket();
        let measured = measured_socket_path(&socket);
        assert!(
            measured.to_str().expect("a UTF-8 path").len() >= WINDOWS_SOCKET_PATH_LIMIT,
            "the fixture must overflow the budget"
        );

        let error = discover(&environment).await.expect_err("over budget");
        let message = error.to_string();
        let CodexError::ControlSocketPathTooLong { path, length, limit } = &error else {
            panic!("expected a named path-budget error, got {error}");
        };
        assert_eq!(*limit, WINDOWS_SOCKET_PATH_LIMIT);
        assert!(message.contains(&limit.to_string()), "{message}");
        assert!(
            message.contains(&measured.display().to_string()),
            "the measured path is in the message: {message}"
        );
        assert!(
            message.contains("CODEX_HOME"),
            "the instruction names the setting: {message}"
        );
        assert_eq!(*length, measured.to_str().expect("a UTF-8 path").len());
        assert_eq!(*path, measured.display().to_string());
    }

    /// `start` is where "before anything is spawned" is the actual guarantee.
    /// The control path exists (a regular file, Windows's lax identity shape),
    /// so a budget check moved after `run_cli` would surface the failing spawn
    /// instead of the budget error; the configured CLI deliberately does not
    /// exist.
    #[cfg(windows)]
    #[tokio::test]
    async fn start_rejects_an_over_budget_home_before_spawning_the_launcher() {
        let home = std::env::temp_dir().join("y".repeat(80));
        let environment = Environment {
            home,
            cli: PathBuf::from("this-codex-must-never-be-spawned"),
            version_timeout: VERSION_TIMEOUT,
            start_timeout: START_TIMEOUT,
            socket_ready_timeout: SOCKET_READY_TIMEOUT,
            desktop: DesktopInstallation::default(),
        };
        let socket = environment.socket();
        assert!(
            socket.as_os_str().len() >= WINDOWS_SOCKET_PATH_LIMIT,
            "the fixture must overflow the budget"
        );
        std::fs::create_dir_all(socket.parent().expect("control dir")).expect("control dir");
        std::fs::write(&socket, b"").expect("create the control path");

        let error = start(&environment).await.expect_err("over budget");
        assert!(
            matches!(error, CodexError::ControlSocketPathTooLong { .. }),
            "{error}"
        );
    }

    /// The `start` refusal is load-bearing: delete the guard and this fake
    /// launcher runs. The guard lives in the platform-neutral body so the test
    /// runs on Linux too, where the Win32 probe itself does not compile.
    #[cfg(unix)]
    #[tokio::test]
    async fn start_refuses_a_blocked_precondition_before_running_the_launcher() {
        use crate::codex::preconditions::{Breakaway, Elevation, Preconditions, SocketBudget};

        let root = crate::codex::test_server::socket_tempdir();
        let environment = test_environment(&root.path().join("codex-home"));
        std::fs::create_dir_all(environment.socket().parent().expect("control dir")).expect("control dir");
        let marker = root.path().join("launcher-ran");
        let cli = root.path().join("cli");
        std::fs::write(&cli, format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()))
            .expect("write a fake launcher");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755))
                .expect("make the fake launcher executable");
        }
        let environment = Environment { cli, ..environment };
        let socket = environment.socket();
        let socket_text = socket.to_str().expect("a UTF-8 path").len();
        let preconditions = Preconditions {
            elevation: Elevation::Elevated,
            breakaway: Breakaway::Allowed,
            socket: SocketBudget::Fits {
                path: socket.display().to_string(),
                length: socket_text,
                limit: 108,
            },
        };

        let error = start_after_preflight(&environment, Some(preconditions))
            .await
            .expect_err("the blocked token refuses the start");
        assert!(matches!(error, CodexError::WindowsPrecondition(_)), "{error}");
        assert!(!marker.exists(), "the launcher must never run");

        // The guard is what made that true: without preconditions the same
        // environment reaches the launcher (which leaves no socket, so the
        // start then fails by name).
        let error = start_after_preflight(&environment, None)
            .await
            .expect_err("the launcher leaves no socket");
        assert!(marker.exists(), "the launcher runs without the guard");
        assert!(!matches!(error, CodexError::WindowsPrecondition(_)));
    }

    /// The budget measures the canonical path upstream binds, not the
    /// published spelling.
    #[cfg(unix)]
    #[test]
    fn the_budget_measures_the_canonical_socket_path() {
        let root = crate::codex::test_server::socket_tempdir();
        let real_home = root.path().join("real-home");
        std::fs::create_dir_all(real_home.join(CONTROL_DIR)).expect("control dir");
        let link_home = root.path().join("link-home");
        std::os::unix::fs::symlink(&real_home, &link_home).expect("home symlink");
        let published = link_home.join(CONTROL_DIR).join(CONTROL_SOCKET);

        let measured = measured_socket_path(&published);
        let expected = crate::paths::canonical_or_plain(&real_home)
            .join(CONTROL_DIR)
            .join(CONTROL_SOCKET);
        assert_eq!(measured, expected);
        assert_ne!(measured, published);
        socket_path_budget(&published, 108).expect("the canonical path fits");
    }

    /// A home that does not exist yet is measured from its nearest existing
    /// ancestor, so a fresh `CODEX_HOME` is still measured rather than skipped.
    #[cfg(unix)]
    #[test]
    fn an_uncreated_home_is_measured_from_its_existing_ancestor() {
        let root = crate::codex::test_server::socket_tempdir();
        let home = root.path().join("not-created");
        let socket = home.join(CONTROL_DIR).join(CONTROL_SOCKET);
        let measured = measured_socket_path(&socket);
        let expected = crate::paths::canonical_or_plain(root.path())
            .join("not-created")
            .join(CONTROL_DIR)
            .join(CONTROL_SOCKET);
        assert_eq!(measured, expected);
    }

    /// The explicit opt-out is the decisive signal, on a TUI only.
    #[test]
    fn a_no_daemon_tui_is_an_embedded_client() {
        let daemon = Path::new("/tmp/codex-daemon.sock");
        let Some(Observation::Embedded(client)) =
            observe_client(42, "codex", &args("codex --no-daemon"), Some(daemon))
        else {
            panic!("--no-daemon is embedded even with a daemon running");
        };
        assert_eq!(client.pid, 42);
        assert!(client.evidence.contains("--no-daemon"), "{}", client.evidence);

        // A prompt is still the TUI.
        assert!(embedded(7, &args("codex --no-daemon fix the tests"), None));
        // Options before the flag do not hide it.
        assert!(embedded(7, &args("codex -m gpt-5 --no-daemon"), None));
    }

    /// One convenience predicate over [`observe_client`] for the cases whose
    /// outcome is "embedded, or not reported at all".
    fn embedded(pid: i32, arguments: &[String], daemon: Option<&Path>) -> bool {
        matches!(
            observe_client(pid, "codex", arguments, daemon),
            Some(Observation::Embedded(_))
        )
    }

    /// A non-TUI subcommand never starts an embedded TUI server, even when the
    /// flag is misapplied or the daemon is down.
    #[test]
    fn a_codex_subcommand_is_not_a_tui() {
        for line in [
            "codex app-server --listen unix:///tmp/x.sock",
            "codex exec do the thing",
            "codex doctor",
            "codex agents",
            "codex mcp list",
        ] {
            assert!(
                observe_client(7, "codex", &args(line), None).is_none(),
                "{line} is not a TUI"
            );
        }
    }

    /// With no daemon, a TUI has nowhere to attach and fell back to embedded —
    /// unless it names a remote server.
    #[test]
    fn a_tui_without_a_daemon_fell_back_to_embedded() {
        let Some(Observation::Embedded(client)) = observe_client(9, "codex", &args("codex"), None) else {
            panic!("no daemon means the TUI fell back to an embedded app-server");
        };
        assert_eq!(client.pid, 9);
        assert!(client.evidence.contains("embedded"), "{}", client.evidence);
        // A remote endpoint is not embedded: it names a server, even when the
        // endpoint is not this daemon (a ws listener cannot be compared from
        // the process table). It is an unreachable remote, not an embedded one.
        let Some(Observation::Unreachable(remote)) =
            observe_client(9, "codex", &args("codex --remote ws://host:1"), None)
        else {
            panic!("a remote client is not an embedded one");
        };
        assert_eq!(remote.endpoint, "ws://host:1");
        assert!(remote.detail.contains("no shared daemon"), "{}", remote.detail);
    }

    /// The transition the scan cannot settle: a daemon exists, and a TUI names
    /// no `--remote`. It may be attached (the supported configuration) or it may
    /// have started embedded before the daemon appeared and stayed there. That
    /// is **unverified**, not sharing-and-not-embedded: reporting nothing would
    /// be the silent assumption ADR-0090 decision 3 rejects.
    #[test]
    fn a_tui_with_a_daemon_is_unverified_not_assumed_sharing() {
        let daemon = Path::new("/tmp/codex-daemon.sock");
        let Some(Observation::Unverified(client)) = observe_client(9, "codex", &args("codex"), Some(daemon))
        else {
            panic!("a daemon-present TUI is recorded, not assumed to share");
        };
        assert_eq!(client.pid, 9);
        assert!(!embedded(9, &args("codex"), Some(daemon)));

        // `--no-daemon` stays decisive even with a daemon running. A `--remote`
        // that names another listener is an unreachable remote, never embedded.
        assert!(embedded(9, &args("codex --no-daemon"), Some(daemon)));
        let Some(Observation::Unreachable(remote)) =
            observe_client(9, "codex", &args("codex --remote ws://host:1"), Some(daemon))
        else {
            panic!("a remote naming another listener is not embedded");
        };
        assert!(
            remote.detail.contains("not the discovered daemon"),
            "{}",
            remote.detail
        );
    }

    /// An argv match names the daemon but is **not** proof of a live
    /// connection (a TUI started before the control symlink moved still names
    /// the path). It is unverified until [`prove_attachments`] settles it; a
    /// `--remote` that names another socket is an unreachable remote.
    #[test]
    fn a_remote_tui_naming_the_daemon_is_unverified_until_proven() {
        let daemon = Path::new("/tmp/codex-daemon-0/app-server-control.sock");
        let Some(Observation::Unverified(client)) = observe_client(
            11,
            "codex",
            &args("codex --remote unix:///tmp/codex-daemon-0/app-server-control.sock"),
            Some(daemon),
        ) else {
            panic!("an argv match is unverified, not proven attached");
        };
        assert_eq!(client.pid, 11);
        assert_eq!(
            client.endpoint.as_deref(),
            Some("unix:///tmp/codex-daemon-0/app-server-control.sock")
        );
        assert!(client.detail.contains("not proof"), "{}", client.detail);

        let Some(Observation::Unreachable(other)) = observe_client(
            11,
            "codex",
            &args("codex --remote unix:///tmp/other/app-server-control.sock"),
            Some(daemon),
        ) else {
            panic!("another server is not this daemon");
        };
        assert!(
            other.detail.contains("not the discovered daemon"),
            "{}",
            other.detail
        );

        assert!(
            matches!(
                observe_client(
                    11,
                    "codex",
                    &args("codex --remote=unix:///tmp/codex-daemon-0/app-server-control.sock"),
                    Some(daemon)
                ),
                Some(Observation::Unverified(_))
            ),
            "the --remote=<value> spelling names the same endpoint"
        );
    }

    /// The `ss -x -e` parser reads the fixed suffix from the right, so a path
    /// containing spaces and the unrelated rows do not confuse it.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_unix_peer_parser_reads_the_fixed_suffix() {
        let text = "\n\
             u_str ESTAB 0 0 /tmp/a path/daemon.sock 28465257 * 28465256 <-> ino:1077950 dev:0/71\n\
             u_str LISTEN 0 4096 /tmp/daemon.sock 28465255 * 0 <-> ino:1077950 dev:0/71\n\
             u_str ESTAB 0 0 * 5944 * 1765 -->\n";
        assert_eq!(parse_established_unix_peers(text), vec![(1_077_950, 28_465_256)]);
    }

    /// Replacement: a client connected to the **old** socket is not proven
    /// attached to the new one, even when argv still names the path.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_connection_to_the_old_socket_does_not_prove_the_new_daemon() {
        let client_sockets = [28_465_256];
        let old_peers = [(1_077_950, 28_465_256)];
        assert!(peer_matches(&client_sockets, &old_peers, 1_077_950));
        assert!(
            !peer_matches(&client_sockets, &old_peers, 1_077_951),
            "a re-pointed symlink has a different inode and must not match"
        );
    }

    /// End to end over `/proc` and `ss`, where both are available: the test
    /// process holds a live connection, and the proof upgrades it; pointing at
    /// a different listener does not.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_live_descriptor_connection_is_proven_and_a_replaced_one_is_not() {
        use std::os::unix::net::UnixListener;

        let root = crate::codex::test_server::socket_tempdir();
        let old = root.path().join("old.sock");
        let new = root.path().join("new.sock");
        let control = root.path().join("app-server-control.sock");
        let old_listener = UnixListener::bind(&old).expect("bind old");
        let _new_listener = UnixListener::bind(&new).expect("bind new");
        std::os::unix::fs::symlink(&old, &control).expect("symlink to old");
        // The TUI names the control path and connects through it.
        let _client = std::os::unix::net::UnixStream::connect(&control).expect("connect old");
        let _accepted = old_listener.accept().expect("accept old");

        let pid = std::process::id() as i32;
        let endpoint = format!("unix://{}", control.display());
        let mut clients = LocalClients {
            unverified: vec![UnverifiedClient {
                pid,
                binary: "codex".into(),
                endpoint: Some(endpoint.clone()),
                detail: "argv".into(),
                start_time: process_start_time(pid),
            }],
            ..LocalClients::default()
        };
        // A missing `ss` is the documented degraded path: nothing is promoted.
        if established_unix_peers().await.is_none() {
            eprintln!("skipping descriptor proof: `ss` is unavailable");
            return;
        }
        prove_attachments(&mut clients, &control).await;
        assert_eq!(clients.attached.len(), 1, "the live connection is proven");
        assert_eq!(clients.attached[0].pid, pid);

        // The operator re-points the control symlink at a new daemon. The TUI's
        // argv still names the same path, but its live socket belongs to the
        // old daemon, so it must not be reported attached to the new one.
        std::fs::remove_file(&control).expect("remove the old link");
        std::os::unix::fs::symlink(&new, &control).expect("symlink to new");
        let mut clients = LocalClients {
            unverified: vec![UnverifiedClient {
                pid,
                binary: "codex".into(),
                endpoint: Some(endpoint.clone()),
                detail: "argv".into(),
                start_time: process_start_time(pid),
            }],
            ..LocalClients::default()
        };
        prove_attachments(&mut clients, &control).await;
        assert!(
            clients.attached.is_empty(),
            "the old connection is not the replacement daemon"
        );
        assert_eq!(clients.unverified.len(), 1);

        // A reused PID: the connection is real, but the start time captured
        // with the argv belongs to the old process, so the descriptors must
        // not be trusted for this one.
        let mut clients = LocalClients {
            unverified: vec![UnverifiedClient {
                pid,
                binary: "codex".into(),
                endpoint: Some(endpoint),
                detail: "argv".into(),
                start_time: Some(0),
            }],
            ..LocalClients::default()
        };
        prove_attachments(&mut clients, &control).await;
        assert!(
            clients.attached.is_empty(),
            "a mismatched start time means the pid may be reused"
        );
        assert_eq!(clients.unverified.len(), 1);
    }

    /// The macOS parser reads the NAME peer arrow for the client and the
    /// DEVICE address of sockets bound to the daemon path for the daemon. A
    /// different path's DEVICE, a bare unnamed listener and the peer arrow are
    /// never daemon addresses, and both renderings of the same address
    /// normalise.
    #[test]
    fn lsof_peer_and_daemon_addresses_come_from_their_own_columns() {
        let output = "\
COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME
codex 42 me 10u unix 0x00000000000000aa 0t0 123 ->0x00000000000000bb
codex 42 me 11u unix 0x00000000000000BB 0t0 124 /tmp/control.sock
codex 42 me 12u unix 0x00000000000000cc 0t0 125 /tmp/control.sock
codex 42 me 13u unix 0x00000000000000dd 0t0 126 /tmp/other.sock
codex 42 me 14u unix 0x00000000000000ee 0t0 127 0x00000000000000FF
codex 42 me 15u unix 0x00000000000000ff 0t0 128 0x00000000000000ab->0x00000000000000cd
codex 42 me 16u unix 0x0000000000000012 0t0 129 0x00000000000000ab ->0x00000000000000cd
";
        assert_eq!(
            lsof_peer_addresses(output),
            vec!["0xbb", "0xcd"],
            "the right side of every `local->peer` pair is a peer"
        );
        assert_eq!(
            lsof_daemon_addresses(output, &["/tmp/control.sock".to_string()]),
            vec!["0xbb", "0xcc"],
            "only the control path's rows count; the bare `0xee` listener does not"
        );
    }

    /// macOS `lsof -U` omits the `NODE` value on unix-socket rows, so the row
    /// is `COMMAND PID USER FD TYPE DEVICE SIZE/OFF NAME` — eight tokens, not
    /// the nine the old fixed-index parser required. This is the observed
    /// reference shape (`mysqld 829 … unix 0x… 0t0 /tmp/mysql.sock`); both the
    /// peer arrow and a `path->peer` pair must be read as the peer, and the
    /// local path rows must still yield the daemon's DEVICE.
    #[test]
    fn macos_unix_rows_without_a_node_column_are_parsed() {
        let output = "\
COMMAND PID USER FD TYPE DEVICE SIZE/OFF NAME
mysqld 829 me 21u unix 0x1c2b10907d83adad 0t0 /tmp/mysql.sock
codex 42 me 10u unix 0x00000000000000aa 0t0 ->0x00000000000000bb
codex 42 me 11u unix 0x00000000000000cc 0t0 /tmp/control.sock
codex 42 me 12u unix 0x00000000000000dd 0t0 /tmp/control.sock->0x00000000000000ee
codex 42 me 13u unix 0x0000000000000012 0t0 0x00000000000000ab->0x00000000000000cd
";
        assert_eq!(
            lsof_peer_addresses(output),
            vec!["0xbb", "0xcd", "0xee"],
            "the right of every arrow is a peer, however the local part renders"
        );
        assert_eq!(
            lsof_daemon_addresses(output, &["/tmp/control.sock".to_string()]),
            vec!["0xcc", "0xdd"]
        );
    }

    /// A bare `0x<addr>` listener is never evidence, even on the daemon's own
    /// pid: a helper can own one that no client connected to, so promoting it
    /// would mark a client attached to an unrelated socket. Only the
    /// control-path row counts.
    #[test]
    fn a_bare_unnamed_listener_is_not_a_daemon_address() {
        let output = "\
COMMAND PID USER FD TYPE DEVICE SIZE/OFF NAME
codex 42 me 10u unix 0x00000000000000aa 0t0 /tmp/control.sock
codex 42 me 11u unix 0x00000000000000bb 0t0 0x00000000000000bb
other 99 me 12u unix 0x00000000000000cc 0t0 0x00000000000000cc
";
        assert_eq!(
            lsof_daemon_addresses(output, &["/tmp/control.sock".to_string()]),
            vec!["0xaa"],
            "a helper listener on the daemon's pid must not be promoted"
        );
    }

    /// lsof prints the **verbatim bind spelling**, which can differ from both
    /// the published control symlink (`raw`) and `canonicalize(raw)` (`target`)
    /// when the socket was bound through a symlinked directory. The row must
    /// still contribute its DEVICE address; this is the production shape the
    /// two-spelling comparison missed.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_daemon_path_matches_the_bind_spelling() {
        let root = tempfile::tempdir().expect("temp root");
        let real = root.path().join("real");
        std::fs::create_dir(&real).expect("real dir");
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlinked dir");
        let bind = link.join("control.sock");
        std::fs::write(&bind, b"").expect("bind stand-in");
        let published = root.path().join("app-server-control.sock");
        std::os::unix::fs::symlink(&bind, &published).expect("published symlink");

        let raw = published.to_string_lossy().into_owned();
        let target = std::fs::canonicalize(&published)
            .expect("canonical published path")
            .to_string_lossy()
            .into_owned();
        let bound = bind.to_string_lossy().into_owned();
        assert_ne!(raw, target);
        assert_ne!(raw, bound);
        assert_ne!(target, bound, "the bind spelling is its own third string");

        let spellings = vec![raw.clone(), target.clone(), bound.clone()];
        assert!(is_daemon_path(&raw, &spellings));
        assert!(is_daemon_path(&target, &spellings));
        assert!(
            is_daemon_path(&bound, &spellings),
            "the verbatim bind spelling must bridge to the physical path"
        );
        assert!(!is_daemon_path("/tmp/another.sock", &spellings));

        let output = format!(
            "COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME\n\
             codex 42 me 11u unix 0x00000000000000aa 0t0 1 {raw}\n\
             codex 42 me 12u unix 0x00000000000000bb 0t0 2 {bound}\n\
             codex 42 me 13u unix 0x00000000000000cc 0t0 3 {target}\n\
             codex 42 me 14u unix 0x00000000000000dd 0t0 4 /tmp/another.sock\n"
        );
        assert_eq!(
            lsof_daemon_addresses(&output, &spellings),
            vec!["0xaa", "0xbb", "0xcc"]
        );
    }

    /// The full-scan row match must include the literal symlink target, not
    /// only the published path and its canonical form: a daemon that bound
    /// through a symlinked directory is selected by that third spelling alone.
    /// The fake `lsof` prints a macOS-shaped row (no `NODE` column) named with
    /// the bind spelling, so this fails unless the collector both scans `-U`
    /// and includes the literal target among its spellings.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_full_scan_matches_the_literal_symlink_target() {
        let root = tempfile::tempdir().expect("temp root");
        let real = root.path().join("real");
        std::fs::create_dir(&real).expect("real dir");
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlinked dir");
        let bind = link.join("control.sock");
        std::fs::write(&bind, b"").expect("bind stand-in");
        let published = root.path().join("app-server-control.sock");
        std::os::unix::fs::symlink(&bind, &published).expect("published symlink");

        assert_eq!(literal_link_target(&published), Some(bind.clone()));
        assert_eq!(literal_link_target(&real), None, "a directory is not a link");

        let bind_string = bind.to_string_lossy().into_owned();
        let script = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"-U\" ]; then\n\
               echo 'COMMAND PID USER FD TYPE DEVICE SIZE/OFF NAME'\n\
               echo 'codex 42 me 11u unix 0x00000000000000bb 0t0 {}'\n\
               echo 'codex 43 me 12u unix 0x00000000000000cc 0t0 /tmp/another.sock'\n\
               exit 0\n\
             fi\n\
             exit 1\n",
            crate::codex::test_server::shell_single_quote(&bind_string)
        );
        let (_root, program) = fake_lsof(&script);
        let lsof = LsofProgram::Explicit(program);
        let addresses = daemon_socket_addresses(&published, &lsof)
            .await
            .expect("the bind spelling selects the daemon pid");
        assert_eq!(addresses, vec!["0xbb"]);
    }

    /// `lsof` exits 1 when nothing matches, but a diagnostic on stderr is a
    /// failure, not a match. Exit 1 with no output at all is a clean no-match.
    #[cfg(unix)]
    #[tokio::test]
    async fn lsof_exit_one_without_output_is_no_match() {
        let (_root, program) = fake_lsof("#!/bin/sh\nexit 1\n");
        let lsof = LsofProgram::Explicit(program);
        let addresses = daemon_socket_addresses(Path::new("/tmp/no-daemon"), &lsof)
            .await
            .expect("a clean exit 1 is no match");
        assert!(addresses.is_empty());
        let output = lsof_unix_sockets(9, &lsof)
            .await
            .expect("a process with no unix socket is not a failure");
        assert!(output.is_empty());
        assert!(lsof_peer_addresses(&output).is_empty());
    }

    /// A client that holds no unix socket is reported as having no peer
    /// addresses, not as an `lsof` exit-1 failure.
    #[test]
    fn a_client_with_no_unix_socket_reports_no_peer_addresses() {
        let daemon = Path::new("/tmp/codex-daemon-0/app-server-control.sock");
        let mut clients = unverified_client(9, Some(format!("unix://{}", daemon.display())), "argv");
        apply_lsof_evidence(
            &mut clients,
            daemon,
            LsofEvidence {
                daemon: Ok(vec!["0xbb".into()]),
                clients: vec![(9, Ok(Vec::new()))],
            },
        );
        assert!(clients.attached.is_empty());
        assert!(
            clients.unverified[0]
                .detail
                .contains("client peer addresses: none"),
            "{}",
            clients.unverified[0].detail
        );
    }

    /// Exit 1 that prints a diagnostic is a named failure carrying it.
    #[cfg(unix)]
    #[tokio::test]
    async fn lsof_exit_one_with_stderr_is_a_named_failure() {
        let (_root, program) = fake_lsof("#!/bin/sh\necho 'permission denied' >&2\nexit 1\n");
        let lsof = LsofProgram::Explicit(program.clone());
        let error = daemon_socket_addresses(Path::new("/tmp/no-daemon"), &lsof)
            .await
            .expect_err("stderr makes exit 1 a failure");
        assert!(error.contains("permission denied"), "{error}");
        assert!(
            error.contains(&program.display().to_string()),
            "the error names the real command: {error}"
        );
        let error = lsof_unix_sockets(9, &lsof)
            .await
            .expect_err("stderr makes exit 1 a failure");
        assert!(error.contains("permission denied"), "{error}");
    }

    /// A missing executable is a named reason, not a silent no-match.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_missing_lsof_is_a_named_reason() {
        let root = tempfile::tempdir().expect("temp root");
        let missing = root.path().join("missing-lsof");
        let error = run_lsof_with(&missing, &["-U"], Duration::from_millis(100))
            .await
            .expect_err("a missing program is an error");
        assert!(matches!(error, LsofRunError::Missing { .. }), "{error:?}");
        assert!(error.to_string().contains("is not installed"), "{error}");
    }

    /// The system fallback names every candidate it tried, not a repeated bare
    /// `io::Error`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_missing_lsof_fallback_names_every_candidate() {
        let root = tempfile::tempdir().expect("temp root");
        let first = root.path().join("lsof-first");
        let second = root.path().join("lsof-second");
        let error = run_lsof_candidates(
            &[
                first.to_str().expect("utf8 first"),
                second.to_str().expect("utf8 second"),
            ],
            &["-U"],
        )
        .await
        .expect_err("no candidate exists");
        assert!(error.contains(&first.display().to_string()), "{error}");
        assert!(error.contains(&second.display().to_string()), "{error}");
        assert!(error.contains("is not installed"), "{error}");
    }

    /// A wedged `lsof` is bounded and killed with the dropped future; the
    /// error says so and the child is gone.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_timed_out_lsof_is_killed() {
        let pid_root = tempfile::tempdir().expect("pid root");
        let pid_file = pid_root.path().join("pid");
        let script = format!(
            "#!/bin/sh\necho $$ > {}\nexec sleep 30\n",
            crate::codex::test_server::shell_single_quote(&pid_file.display().to_string())
        );
        let (_root, program) = fake_lsof(&script);
        let error = run_lsof_with(&program, &[], Duration::from_secs(1))
            .await
            .expect_err("a sleeping lsof must time out");
        assert!(matches!(error, LsofRunError::TimedOut { .. }), "{error:?}");
        assert!(error.to_string().contains("did not answer"), "{error}");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !pid_file.exists() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(pid_file.exists(), "the fake lsof never wrote its pid");
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("pid file")
            .trim()
            .parse()
            .expect("pid");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while process_exists(pid) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!process_exists(pid), "lsof child {pid} survived the timeout");
    }

    /// Once the daemon read fails there is nothing a client scan could match,
    /// so `collect_lsof_evidence` never runs the per-pid queries.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_daemon_lsof_failure_skips_every_client_scan() {
        let calls_root = tempfile::tempdir().expect("calls root");
        let calls = calls_root.path().join("calls");
        let script = format!(
            "#!/bin/sh\necho \"$@\" >> {}\nif [ \"$1\" = \"-U\" ]; then echo 'permission denied' >&2; exit 2; fi\nexit 1\n",
            crate::codex::test_server::shell_single_quote(&calls.display().to_string())
        );
        let (_root, program) = fake_lsof(&script);
        let lsof = LsofProgram::Explicit(program);
        let evidence = collect_lsof_evidence(
            &[candidate(11), candidate(12)],
            Path::new("/tmp/cola-missing-daemon.sock"),
            &lsof,
        )
        .await;
        assert!(evidence.daemon.is_err(), "{:?}", evidence.daemon);
        assert!(evidence.clients.is_empty());
        let log = std::fs::read_to_string(&calls).expect("call log");
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 1, "only the daemon scan ran: {log}");
        assert_eq!(lines[0], "-U", "{log}");
    }

    /// An empty daemon read is also a short-circuit: no client scan can match
    /// it, so `collect_lsof_evidence` returns before any per-pid query.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_empty_daemon_read_skips_every_client_scan() {
        let calls_root = tempfile::tempdir().expect("calls root");
        let calls = calls_root.path().join("calls");
        let script = format!(
            "#!/bin/sh\necho \"$@\" >> {}\nexit 1\n",
            crate::codex::test_server::shell_single_quote(&calls.display().to_string())
        );
        let (_root, program) = fake_lsof(&script);
        let lsof = LsofProgram::Explicit(program);
        let missing = calls_root.path().join("no-daemon.sock");
        let evidence = collect_lsof_evidence(&[candidate(11)], &missing, &lsof).await;
        match &evidence.daemon {
            Ok(addresses) => assert!(addresses.is_empty(), "{addresses:?}"),
            Err(error) => panic!("a clean exit 1 is no match: {error}"),
        }
        assert!(evidence.clients.is_empty());
        let log = std::fs::read_to_string(&calls).expect("call log");
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 1, "only the daemon scan ran: {log}");
        assert_eq!(lines[0], "-U", "{log}");
    }

    /// The positive macOS case: a client's peer address is one of the daemon's
    /// socket addresses, so the client is promoted with the evidence named.
    #[test]
    fn a_matching_lsof_peer_address_promotes_the_client() {
        let daemon = Path::new("/tmp/codex-daemon-0/app-server-control.sock");
        let mut clients = unverified_client(9, Some(format!("unix://{}", daemon.display())), "argv");
        apply_lsof_evidence(
            &mut clients,
            daemon,
            LsofEvidence {
                daemon: Ok(vec!["0xbb".into()]),
                clients: vec![(9, Ok(vec!["0xaa".into(), "0xbb".into()]))],
            },
        );
        assert_eq!(clients.attached.len(), 1);
        assert_eq!(clients.attached[0].pid, 9);
        assert_eq!(
            clients.attached[0].endpoint,
            format!("unix://{}", daemon.display())
        );
        assert!(
            clients.attached[0].detail.contains("live unix-socket connection"),
            "{}",
            clients.attached[0].detail
        );
        assert!(clients.attached[0].detail.contains("0xbb"));
        assert!(clients.unverified.is_empty());
    }

    /// The acceptance case argv cannot settle: a `--remote` that names the
    /// daemon, with no matching peer address, stays **unverified**. No path
    /// through the prover turns argv into `Attached`.
    #[test]
    fn an_argv_match_without_a_paired_address_stays_unverified() {
        let daemon = Path::new("/tmp/codex-daemon-0/app-server-control.sock");
        let Some(Observation::Unverified(client)) = observe_client(
            11,
            "codex",
            &args("codex --remote unix:///tmp/codex-daemon-0/app-server-control.sock"),
            Some(daemon),
        ) else {
            panic!("an argv match is unverified, not proven attached");
        };
        let mut clients = LocalClients {
            unverified: vec![client],
            ..LocalClients::default()
        };
        apply_lsof_evidence(
            &mut clients,
            daemon,
            LsofEvidence {
                daemon: Ok(vec!["0xaa".into()]),
                clients: vec![(11, Ok(vec!["0xbb".into()]))],
            },
        );
        assert!(clients.attached.is_empty(), "argv is never proof");
        assert_eq!(clients.unverified.len(), 1);
        assert!(
            clients.unverified[0].detail.contains("no live connection"),
            "{}",
            clients.unverified[0].detail
        );
    }

    /// A missing, failing or timed-out `lsof` is a **reason in the detail**,
    /// not an error and not a promotion: the client stays unverified and
    /// `cola doctor` can still render a warning.
    #[test]
    fn lsof_missing_or_failing_leaves_the_client_unverified_with_the_reason() {
        let daemon = Path::new("/tmp/codex-daemon-0/app-server-control.sock");
        for reason in [
            "`lsof` is unavailable (`lsof` is not installed)",
            "`lsof -U -a -p 9` exited with exit status: 1: permission denied",
            "`lsof -U -a -p 9` did not answer within 2s",
        ] {
            let mut clients = unverified_client(9, Some(format!("unix://{}", daemon.display())), "argv");
            apply_lsof_evidence(
                &mut clients,
                daemon,
                LsofEvidence {
                    daemon: Err(reason.to_string()),
                    clients: Vec::new(),
                },
            );
            assert!(clients.attached.is_empty(), "{reason}");
            assert_eq!(clients.unverified.len(), 1, "{reason}");
            assert!(
                clients.unverified[0].detail.contains(reason),
                "{}",
                clients.unverified[0].detail
            );
            assert!(
                clients.unverified[0].detail.contains("not hard-proven"),
                "{}",
                clients.unverified[0].detail
            );
        }
    }

    /// A failure on one client's scan only affects that client; a daemon with
    /// no discoverable listener proves nothing for anyone.
    #[test]
    fn lsof_scoping_failures_never_promote_anyone() {
        let daemon = Path::new("/tmp/codex-daemon-0/app-server-control.sock");
        let mut clients = unverified_client(9, Some(format!("unix://{}", daemon.display())), "argv");
        apply_lsof_evidence(
            &mut clients,
            daemon,
            LsofEvidence {
                daemon: Ok(vec!["0xbb".into()]),
                clients: vec![(9, Err("`lsof` is unavailable".into()))],
            },
        );
        assert!(clients.attached.is_empty());
        assert!(
            clients.unverified[0].detail.contains("`lsof` is unavailable"),
            "{}",
            clients.unverified[0].detail
        );

        let mut clients = unverified_client(9, Some(format!("unix://{}", daemon.display())), "argv");
        apply_lsof_evidence(
            &mut clients,
            daemon,
            LsofEvidence {
                daemon: Ok(Vec::new()),
                clients: Vec::new(),
            },
        );
        assert!(clients.attached.is_empty());
        assert!(
            clients.unverified[0]
                .detail
                .contains("found no unix socket bound to the daemon path"),
            "{}",
            clients.unverified[0].detail
        );
    }

    /// The same real scan on every platform: a listener this process owns but
    /// has never connected to proves nothing. Linux reads descriptors, macOS
    /// `lsof`, and Windows has no prover — all three keep the argv-only client
    /// unverified.
    #[tokio::test]
    async fn a_remote_match_without_a_connection_stays_unverified() {
        #[cfg(unix)]
        let (daemon, _listener) = {
            let root = crate::codex::test_server::socket_tempdir();
            let daemon = root.path().join("app-server-control.sock");
            let listener = std::os::unix::net::UnixListener::bind(&daemon).expect("bind the daemon socket");
            (daemon, listener)
        };
        #[cfg(not(unix))]
        let daemon = std::env::temp_dir().join("cola-app-server-control.sock");
        let pid = std::process::id() as i32;
        let mut clients = unverified_client(
            pid,
            Some(format!("unix://{}", daemon.display())),
            "its `--remote` names the daemon, but argv is not proof of a live connection",
        );
        prove_attachments(&mut clients, &daemon).await;
        assert!(
            clients.attached.is_empty(),
            "argv alone must never be Attached: {:?}",
            clients.attached
        );
        assert_eq!(clients.unverified.len(), 1);
        assert!(!clients.unverified[0].detail.is_empty());
    }

    /// Windows has no prover: argv is never promoted, and the detail says the
    /// attachment is not hard-proven instead of pretending to have evidence.
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_never_promotes_argv_to_attached() {
        let daemon = Path::new(r"C:\codex-home\app-server-control\app-server-control.sock");
        let mut clients = unverified_client(9, Some(format!("unix://{}", daemon.display())), "argv");
        prove_attachments(&mut clients, &daemon).await;
        assert!(clients.attached.is_empty());
        assert_eq!(clients.unverified.len(), 1);
        assert!(
            clients.unverified[0].detail.contains("not hard-proven"),
            "{}",
            clients.unverified[0].detail
        );
        assert!(
            clients.unverified[0]
                .detail
                .contains("exposes the process identity"),
            "{}",
            clients.unverified[0].detail
        );
        assert!(
            clients.unverified[0]
                .detail
                .contains("no socket descriptor or peer-address prover"),
            "{}",
            clients.unverified[0].detail
        );
    }

    /// A client whose argv names no `--remote` endpoint is not described as
    /// naming the daemon: only its process identity is available (ticket #954
    /// review).
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_does_not_claim_an_implicit_client_names_the_daemon() {
        let daemon = Path::new(r"C:\codex-home\app-server-control\app-server-control.sock");
        let mut clients = unverified_client(9, None, "no --remote");
        prove_attachments(&mut clients, &daemon).await;
        assert!(clients.attached.is_empty());
        assert_eq!(clients.unverified.len(), 1);
        let detail = &clients.unverified[0].detail;
        assert!(detail.contains("names no `--remote` endpoint"), "{detail}");
        assert!(
            !detail.contains("argv names the daemon"),
            "the scoped detail must not claim argv names the daemon: {detail}"
        );
        assert!(detail.contains("not hard-proven"), "{detail}");
    }

    /// Run one `lsof` and render its argv, status and raw output for a failed
    /// live test's captured log. Test-only: no timeout and no `LsofProgram`,
    /// because the point is to see exactly what the macOS runner printed.
    #[cfg(target_os = "macos")]
    fn lsof_diagnostic(arguments: &[&str]) -> String {
        match std::process::Command::new("lsof").args(arguments).output() {
            Ok(output) => format!(
                "`lsof {}` => {}\nstdout:\n{}\nstderr:\n{}",
                arguments.join(" "),
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            ),
            Err(error) => format!("`lsof {}` could not run: {error}", arguments.join(" ")),
        }
    }

    /// The macOS end-to-end proof (CI only; the Linux suite compiles it out):
    /// the socket is bound through a symlinked directory, so lsof reports the
    /// verbatim bind spelling while cola passes the published symlink — the
    /// production shape. A live connection this process holds is paired
    /// through `lsof`; the same daemon with no connection is not promoted.
    ///
    /// If this fails, the captured stdout carries the published path, its
    /// `read_link` and canonical targets, the pid, every `lsof -t -U -a --`
    /// spelling query and the raw `lsof -U` tables, so the next macOS run
    /// shows the actual row shape instead of only "found no unix socket".
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_live_lsof_connection_is_proven_and_no_connection_is_not() {
        use std::os::unix::net::{UnixListener, UnixStream};

        let root = crate::codex::test_server::socket_tempdir();
        let real = root.path().join("real");
        std::fs::create_dir(&real).expect("real dir");
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlinked dir");
        let bound = link.join("connected.sock");
        let listener = UnixListener::bind(&bound).expect("bind connected");
        let published = root.path().join("app-server-control.sock");
        std::os::unix::fs::symlink(&bound, &published).expect("published symlink");
        let client = UnixStream::connect(&published).expect("connect connected");
        let accepted = listener.accept().expect("accept connected");
        let pid = std::process::id() as i32;

        let read_link = std::fs::read_link(&published);
        let canonical = std::fs::canonicalize(&published);
        let mut diagnostics = format!(
            "live lsof diagnostics:\n  published: {}\n  read_link: {read_link:?}\n  \
             canonical: {canonical:?}\n  pid: {pid}\n",
            published.display()
        );
        let mut spellings = vec![published.to_string_lossy().into_owned()];
        if let Ok(target) = &canonical {
            let target = target.to_string_lossy().into_owned();
            if !spellings.contains(&target) {
                spellings.push(target);
            }
        }
        if let Some(bound) = literal_link_target(&published) {
            let bound = bound.to_string_lossy().into_owned();
            if !spellings.contains(&bound) {
                spellings.push(bound);
            }
        }
        for spelling in &spellings {
            diagnostics.push_str(&lsof_diagnostic(&["-t", "-U", "-a", "--", spelling]));
            diagnostics.push('\n');
        }
        let pid_text = pid.to_string();
        diagnostics.push_str(&lsof_diagnostic(&["-U"]));
        diagnostics.push('\n');
        diagnostics.push_str(&lsof_diagnostic(&["-U", "-a", "-p", &pid_text]));
        eprintln!("{diagnostics}");

        let mut clients = unverified_client(pid, Some(format!("unix://{}", published.display())), "argv");
        prove_attachments(&mut clients, &published).await;
        assert_eq!(
            clients.attached.len(),
            1,
            "the live lsof peer is proven through the bind spelling: {:?}\n{diagnostics}",
            clients.unverified
        );
        assert_eq!(clients.attached[0].pid, pid);
        assert!(clients.unverified.is_empty());

        drop(client);
        drop(accepted);
        let mut clients = unverified_client(pid, Some(format!("unix://{}", published.display())), "argv");
        prove_attachments(&mut clients, &published).await;
        assert!(
            clients.attached.is_empty(),
            "no connection means no proof: {:?}",
            clients.attached
        );
        assert_eq!(clients.unverified.len(), 1);
        assert!(!clients.unverified[0].detail.is_empty());
        drop(listener);
    }

    /// The start-time pin reads a real process and refuses a missing one.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_process_start_time_pins_the_pid() {
        let own = process_start_time(std::process::id() as i32).expect("own start time");
        assert!(own > 0);
        assert_eq!(
            process_start_time(i32::MAX - 1),
            None,
            "a missing process has no start time"
        );
    }

    /// An unexpected `ss` table (the format is not ours, or the tool changed)
    /// proves nothing: every client stays unverified rather than guessed.
    #[cfg(target_os = "linux")]
    #[test]
    fn unexpected_ss_output_proves_nothing() {
        let peers = parse_established_unix_peers(
            "u_str ESTAB 0 0 not-the-expected-suffix\n\
             some other tool output entirely\n",
        );
        assert!(peers.is_empty(), "{peers:?}");
        assert!(!peer_matches(&[28_465_256], &peers, 1_077_950));
    }

    #[test]
    fn a_process_that_is_not_codex_is_never_reported() {
        assert!(observe_client(9, "node", &args("node server.js --no-daemon"), None).is_none());
        assert!(
            observe_client(
                9,
                "not-codex",
                &args("/opt/other/bin/not-codex --no-daemon"),
                None
            )
            .is_none()
        );
    }

    /// Windows sysinfo reports both the process name and argv[0] as
    /// `codex.exe`. Both are observed here, not a hand-built candidate: before
    /// the stem comparison the scan found no local client at all, so the
    /// unverified warning `cola doctor` promises never ran.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_windows_codex_exe_is_observed_as_a_local_client() {
        let daemon = Path::new(r"C:\Users\runner\.codex\app-server-control\app-server-control.sock");
        let arguments = vec![r"C:\tools\codex.exe".to_string()];
        let Some(Observation::Unverified(client)) = observe_client(77, "codex.exe", &arguments, Some(daemon))
        else {
            panic!("codex.exe must be observed as a local Codex client");
        };

        // The process name alone is enough when argv[0] is unavailable.
        assert!(matches!(
            observe_client(78, "CODEX.EXE", &[], Some(daemon)),
            Some(Observation::Unverified(_))
        ));

        let mut clients = LocalClients {
            unverified: vec![client],
            ..LocalClients::default()
        };
        prove_unsupported(&mut clients, daemon).await;
        assert_eq!(clients.unverified.len(), 1);
        assert!(
            clients.unverified[0].detail.contains("not hard-proven"),
            "Windows never hard-proves its attachment: {}",
            clients.unverified[0].detail
        );
    }

    /// A relocated `CODEX_HOME` is honoured end to end: the socket is read from
    /// the variable, a **symlinked** socket is accepted, the CLI is told the
    /// same home, and the daemon's own binary (not the CLI on `PATH`) is what
    /// the probe will ask.
    #[cfg(unix)]
    #[tokio::test]
    async fn discovery_honours_a_relocated_home_and_a_symlinked_socket() {
        use crate::codex::test_server::FakeCodex;

        let root = crate::codex::test_server::socket_tempdir();
        let home = root.path().join("relocated-codex-home");
        let environment = test_environment(&home);
        let control = environment.socket();

        // The daemon serves a real unix socket somewhere outside the home; the
        // control path is a symlink to it, exactly like `/tmp/codex-daemon-0/<hash>`.
        std::fs::create_dir_all(control.parent().expect("control dir")).expect("control dir");
        let daemon_socket = root.path().join("daemon-0").join("app-server-control");
        std::fs::create_dir_all(daemon_socket.parent().expect("daemon dir")).expect("daemon dir");
        let _listener =
            std::os::unix::net::UnixListener::bind(&daemon_socket).expect("bind the daemon socket");
        std::os::unix::fs::symlink(&daemon_socket, &control).expect("symlink the control socket");

        let managed = root.path().join("managed-codex");
        let cli = FakeCodex::write(root.path(), &control, Some(&daemon_socket), None, &managed);
        let environment = Environment {
            cli: cli.binary.clone(),
            ..environment
        };

        let found = discover(&environment).await.expect("discovery");
        let daemon = found.daemon.daemon().expect("a running daemon");
        assert_eq!(daemon.socket, control);
        assert_eq!(
            daemon.managed_binary, managed,
            "the probe must get the binary the daemon runs"
        );
        assert_eq!(
            daemon
                .info
                .as_ref()
                .and_then(|info| info.app_server_version.as_deref()),
            Some("0.166.0")
        );
        assert!(
            found.socket.is_some(),
            "a symlinked socket has an identity to compare later"
        );
        let invocations = cli.invocations();
        assert_eq!(invocations.len(), 1, "{invocations:?}");
        assert!(
            invocations[0].starts_with(&format!("CODEX_HOME={}", home.display())),
            "the relocated home must reach the CLI: {invocations:?}"
        );
    }

    /// Absence is read from the filesystem alone: no CLI runs, so a
    /// `start_server = "never"` pass cannot even accidentally start anything.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_absent_daemon_is_a_state_and_runs_no_command() {
        use crate::codex::test_server::FakeCodex;

        let root = tempfile::tempdir().expect("tempdir");
        let environment = test_environment(&root.path().join("codex-home"));
        let cli = FakeCodex::write(
            root.path(),
            &environment.socket(),
            Some(&root.path().join("unused.sock")),
            None,
            &root.path().join("managed-codex"),
        );
        let environment = Environment {
            cli: cli.binary.clone(),
            ..environment
        };

        let found = discover(&environment).await.expect("discovery");
        let DaemonState::Absent { evidence } = &found.daemon else {
            panic!("expected an absent daemon, got {:?}", found.daemon);
        };
        assert!(evidence.contains("app-server-control.sock"), "{evidence}");
        assert!(found.socket.is_none());
        assert!(
            cli.invocations().is_empty(),
            "discovery must not run the CLI to learn a socket is missing"
        );
    }

    /// `daemon start` is Codex's own command: it runs once, wait for the socket
    /// it links, and a launcher that reports success without one fails by name.
    #[cfg(unix)]
    #[tokio::test]
    async fn start_waits_for_the_control_socket_and_names_a_launcher_that_leaves_none() {
        use crate::codex::test_server::FakeCodex;

        let root = crate::codex::test_server::socket_tempdir();
        let environment = test_environment(&root.path().join("codex-home"));
        std::fs::create_dir_all(environment.socket().parent().expect("control dir")).expect("control dir");
        let daemon_socket = root.path().join("daemon.sock");
        let _listener =
            std::os::unix::net::UnixListener::bind(&daemon_socket).expect("bind the daemon socket");
        let cli = FakeCodex::write(
            root.path(),
            &environment.socket(),
            Some(&daemon_socket),
            None,
            &root.path().join("managed-codex"),
        );
        let environment = Environment {
            cli: cli.binary.clone(),
            ..environment
        };

        start(&environment).await.expect("start links the socket");
        assert_eq!(cli.starts(), 1);
        assert!(
            socket_identity(&environment.socket())
                .expect("identity")
                .is_some()
        );

        // A different home whose launcher leaves nothing behind: the wait is
        // bounded and the failure names the missing socket.
        let empty_home = root.path().join("empty-home");
        let empty_socket = empty_home.join(CONTROL_DIR).join(CONTROL_SOCKET);
        let second_cli = root.path().join("cli-2");
        std::fs::create_dir_all(&second_cli).expect("second cli dir");
        let cli = FakeCodex::write(
            &second_cli,
            &empty_socket,
            None,
            None,
            &root.path().join("managed-codex"),
        );
        let empty = Environment {
            home: empty_home,
            cli: cli.binary.clone(),
            socket_ready_timeout: Duration::from_millis(200),
            ..environment
        };
        let error = start(&empty).await.expect_err("no socket is a named failure");
        assert!(error.to_string().contains("did not appear"), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn start_runs_the_desktop_bundled_runtime_without_a_path_cli() {
        use crate::codex::test_server::FakeCodex;

        let root = crate::codex::test_server::socket_tempdir();
        let environment = test_environment(&root.path().join("codex-home"));
        std::fs::create_dir_all(environment.socket().parent().expect("control dir")).expect("control dir");
        let daemon_socket = root.path().join("daemon.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&daemon_socket).expect("bind daemon socket");
        let managed = root.path().join("managed-codex");
        let bundle = FakeCodex::write(
            root.path(),
            &environment.socket(),
            Some(&daemon_socket),
            None,
            &managed,
        );
        let environment = Environment {
            cli: root.path().join("missing-codex"),
            ..environment
        }
        .with_desktop(DesktopInstallation {
            installed: true,
            bundled_path: Some(bundle.binary.clone()),
            bundled_binary: Some(bundle.binary.clone()),
            bundled_version: Some("0.166.0".to_string()),
            ..DesktopInstallation::default()
        });

        start(&environment)
            .await
            .expect("the Desktop bundle starts the daemon");
        assert_eq!(bundle.starts(), 1);
    }

    /// `daemon start` is idempotent: a daemon that appeared between the
    /// snapshot and the command (a replacement racing a failed dial) makes it a
    /// no-op, so no identity changes. That must return the serving daemon, not
    /// a timeout for a start that had nothing to do.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_idempotent_start_returns_the_daemon_already_serving() {
        use crate::codex::test_server::FakeCodex;

        let root = crate::codex::test_server::socket_tempdir();
        let environment = test_environment(&root.path().join("codex-home"));
        let control = environment.socket();
        std::fs::create_dir_all(control.parent().expect("control dir")).expect("control dir");
        // A daemon already serves, and the path already names it: the launcher's
        // `start` is a no-op (the fake CLI written without a link target).
        let daemon_socket = root.path().join("daemon.sock");
        std::fs::create_dir_all(daemon_socket.parent().expect("dir")).expect("dir");
        let _listener =
            std::os::unix::net::UnixListener::bind(&daemon_socket).expect("bind the daemon socket");
        std::os::unix::fs::symlink(&daemon_socket, &control).expect("symlink the control socket");
        let managed = root.path().join("managed-codex");
        let cli = FakeCodex::write(root.path(), &control, None, None, &managed);
        let environment = Environment {
            cli: cli.binary.clone(),
            socket_ready_timeout: Duration::from_millis(200),
            ..environment
        };

        let started = start(&environment)
            .await
            .expect("an idempotent start returns the daemon already serving");
        assert_eq!(started.daemon.socket, control);
        assert_eq!(started.daemon.managed_binary, managed);
        assert_eq!(
            socket_identity(&control).expect("identity"),
            Some(started.identity),
            "the returned identity is the one the same pass read"
        );
        assert_eq!(cli.starts(), 1, "the launcher was asked exactly once");
    }

    /// The first executable candidate wins: the daemon's reported
    /// `managedCodexPath` outranks the package and `PATH`, even when both of
    /// those are executable.
    #[test]
    fn the_proxy_binary_prefers_the_daemons_reported_path() {
        let root = tempfile::tempdir().expect("tempdir");
        let environment = proxy_test_environment(root.path());
        let managed = root.path().join("managed-codex");
        let package = environment.package_binary();
        let on_path = root.path().join("path-codex");
        for path in [&managed, &package, &on_path] {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("candidate dir");
            }
            write_executable(path);
        }
        let info = DaemonInfo {
            managed_codex_path: Some(managed.clone()),
            ..DaemonInfo::default()
        };

        let attempts = proxy_binary_attempts(&environment, Some(&info), cli_attempt(Some(on_path)));
        assert_eq!(
            select_proxy_binary(&attempts).expect("the reported binary"),
            managed
        );
    }

    /// With no daemon report the managed package is the next step, exactly the
    /// schema probe's fallback, and it outranks `PATH`.
    #[test]
    fn the_proxy_binary_falls_back_to_the_managed_package() {
        let root = tempfile::tempdir().expect("tempdir");
        let environment = proxy_test_environment(root.path());
        let package = environment.package_binary();
        std::fs::create_dir_all(package.parent().expect("package dir")).expect("package dir");
        write_executable(&package);
        let on_path = root.path().join("path-codex");
        write_executable(&on_path);

        let attempts = proxy_binary_attempts(&environment, None, cli_attempt(Some(on_path)));
        assert_eq!(
            select_proxy_binary(&attempts).expect("the package binary"),
            package
        );
    }

    /// No executable at any step is **one** error naming all three paths, not a
    /// bare spawn failure: the operator sees which binary was looked for where.
    #[test]
    fn a_missing_proxy_binary_names_every_step_in_one_error() {
        let root = tempfile::tempdir().expect("tempdir");
        let environment = proxy_test_environment(root.path());
        // The daemon reports a path that is gone; the managed package was
        // never installed; `PATH` has no codex (injected, so the assertion
        // does not depend on the host or on a Windows path budget).
        let managed = root.path().join("no-such-managed-codex");
        let info = DaemonInfo {
            managed_codex_path: Some(managed.clone()),
            ..DaemonInfo::default()
        };
        let package = environment.package_binary();
        let attempts = proxy_binary_attempts(&environment, Some(&info), cli_attempt(None));
        let error = select_proxy_binary(&attempts).expect_err("nothing executable");
        let CodexError::ProxyBinary { tried } = error else {
            panic!("expected the named proxy-binary error, got {error}");
        };
        assert!(
            tried.contains(&managed.display().to_string()),
            "names the managed path: {tried}"
        );
        assert!(
            tried.contains(&package.display().to_string()),
            "names the package path: {tried}"
        );
        assert!(
            tried.contains("`codex` on PATH (not found)"),
            "names the CLI step: {tried}"
        );
        assert_eq!(
            tried.matches("(missing)").count(),
            2,
            "a path that does not exist is reported as missing: {tried}"
        );
        assert!(
            tried.contains("managedCodexPath") && tried.contains("managed package"),
            "names every step: {tried}"
        );
        assert_eq!(
            tried.matches("; ").count(),
            3,
            "one error lists all four steps: {tried}"
        );
        assert!(
            tried.contains("ChatGPT Desktop") && tried.contains("not installed"),
            "names the Desktop runtime step: {tried}"
        );
    }

    /// A candidate that exists but cannot be executed is skipped, and the
    /// failure names it as such — "present" is not "spawnable".
    #[test]
    fn a_non_executable_proxy_candidate_is_named_not_taken() {
        let root = tempfile::tempdir().expect("tempdir");
        let environment = proxy_test_environment(root.path());
        // A directory is never a spawnable binary on any platform.
        let managed = root.path().join("managed-codex");
        std::fs::create_dir_all(&managed).expect("managed directory");
        let package = environment.package_binary();
        std::fs::create_dir_all(&package).expect("package directory");
        let info = DaemonInfo {
            managed_codex_path: Some(managed.clone()),
            ..DaemonInfo::default()
        };

        let attempts = proxy_binary_attempts(&environment, Some(&info), cli_attempt(None));
        let error = select_proxy_binary(&attempts).expect_err("nothing spawnable");
        let CodexError::ProxyBinary { tried } = error else {
            panic!("expected the named proxy-binary error, got {error}");
        };
        assert!(
            tried.contains(&managed.display().to_string()) && tried.contains(&package.display().to_string()),
            "names the unusable candidates: {tried}"
        );
        assert_eq!(
            tried.matches("(not executable)").count(),
            2,
            "each present-but-unusable candidate is called out: {tried}"
        );
    }

    #[test]
    fn a_desktop_only_machine_selects_the_bundled_runtime_last() {
        let root = tempfile::tempdir().expect("tempdir");
        let bundled = root
            .path()
            .join("ChatGPT")
            .join("app")
            .join("resources")
            .join("codex");
        std::fs::create_dir_all(bundled.parent().expect("bundle dir")).expect("bundle dir");
        write_executable(&bundled);
        let environment = proxy_test_environment(root.path()).with_desktop(DesktopInstallation {
            installed: true,
            package_version: Some("26.1215.22330.0".to_string()),
            bundled_path: Some(bundled.clone()),
            bundled_binary: Some(bundled.clone()),
            bundled_version: Some("0.179.0".to_string()),
            ..DesktopInstallation::default()
        });
        let environment = Environment {
            cli: root.path().join("missing-codex"),
            ..environment
        };

        assert!(
            !installation::cli_installed(&environment),
            "no standalone codex exists in this fixture"
        );
        let selected = selected_cli(&environment, None).expect("bundled runtime selected");
        assert_eq!(selected.0, CliSource::DesktopBundle);
        assert_eq!(selected.1, bundled);
        let attempts = proxy_binary_attempts(&environment, None, cli_attempt(None));
        assert_eq!(
            select_proxy_binary(&attempts).expect("bundled proxy binary"),
            bundled
        );
    }

    #[test]
    fn a_cli_only_machine_selects_the_path_cli_without_a_desktop_bundle() {
        let root = tempfile::tempdir().expect("tempdir");
        let cli = root.path().join("path-codex");
        write_executable(&cli);
        let environment = proxy_test_environment(root.path());
        let environment = Environment {
            cli: cli.clone(),
            ..environment
        };

        assert!(installation::cli_installed(&environment));
        assert_eq!(
            installation::profile_for(&environment),
            installation::InstallationProfile::CliOnly
        );
        let selected = selected_cli(&environment, None).expect("CLI selected");
        assert_eq!(selected.0, CliSource::Cli);
        assert_eq!(selected.1, cli);
        let attempts = proxy_binary_attempts(&environment, None, cli_proxy_step(&environment));
        assert_eq!(attempts.len(), 4);
        assert_eq!(attempts[3].kind, CliSource::DesktopBundle);
        assert!(attempts[3].candidate.is_none());
        assert_eq!(
            attempts[3].absent.as_deref(),
            Some("ChatGPT Desktop is not installed")
        );
    }

    #[test]
    fn a_dual_install_prefers_the_path_cli_and_keeps_the_bundle_reported() {
        let root = tempfile::tempdir().expect("tempdir");
        let bundled = root
            .path()
            .join("ChatGPT")
            .join("app")
            .join("resources")
            .join("codex");
        std::fs::create_dir_all(bundled.parent().expect("bundle dir")).expect("bundle dir");
        write_executable(&bundled);
        let cli = root.path().join("path-codex");
        write_executable(&cli);
        let environment = proxy_test_environment(root.path()).with_desktop(DesktopInstallation {
            installed: true,
            bundled_path: Some(bundled.clone()),
            bundled_binary: Some(bundled.clone()),
            bundled_version: Some("0.179.0".to_string()),
            ..DesktopInstallation::default()
        });
        let environment = Environment {
            cli: cli.clone(),
            ..environment
        };

        assert!(installation::cli_installed(&environment));
        let selected = selected_cli(&environment, None).expect("CLI selected");
        assert_eq!(selected.0, CliSource::Cli);
        assert_eq!(selected.1, cli);
        let attempts = proxy_binary_attempts(&environment, None, cli_proxy_step(&environment));
        assert_eq!(attempts.len(), 4);
        assert_eq!(
            attempts[3].kind,
            CliSource::DesktopBundle,
            "the Desktop bundle remains reported without being selected"
        );
        assert_eq!(attempts[3].candidate.as_deref(), Some(bundled.as_path()));
    }

    #[test]
    fn a_desktop_with_an_unusable_bundle_explains_why_it_cannot_render_a_proxy() {
        let root = tempfile::tempdir().expect("tempdir");
        let expected = root
            .path()
            .join("ChatGPT")
            .join("app")
            .join("resources")
            .join("codex");
        let environment = proxy_test_environment(root.path()).with_desktop(DesktopInstallation {
            installed: true,
            bundled_path: Some(expected.clone()),
            runtime_error: Some(format!(
                "Desktop bundled Codex runtime at `{}` could not run `--version`",
                expected.display()
            )),
            ..DesktopInstallation::default()
        });
        let attempts = proxy_binary_attempts(&environment, None, cli_attempt(None));
        let error = select_proxy_binary(&attempts).expect_err("no runtime is selected");
        let CodexError::ProxyBinary { tried } = error else {
            panic!("expected proxy-binary error, got {error}");
        };
        assert!(
            tried.contains("ChatGPT Desktop bundled Codex runtime")
                && tried.contains("could not run")
                && tried.contains(&expected.display().to_string()),
            "the Desktop step names the exact missing/unusable bundle: {tried}"
        );
    }

    #[test]
    fn management_cli_prefers_the_bundle_then_the_managed_package() {
        let root = tempfile::tempdir().expect("tempdir");
        let bundled = root.path().join("bundle").join("codex");
        std::fs::create_dir_all(bundled.parent().expect("bundle dir")).expect("bundle dir");
        write_executable(&bundled);
        let environment = proxy_test_environment(root.path()).with_desktop(DesktopInstallation {
            installed: true,
            bundled_path: Some(bundled.clone()),
            bundled_binary: Some(bundled.clone()),
            bundled_version: Some("0.179.0".to_string()),
            ..DesktopInstallation::default()
        });
        let environment = Environment {
            cli: root.path().join("missing-codex"),
            ..environment
        };
        assert_eq!(management_cli(&environment).expect("bundle"), bundled);

        let package = environment.package_binary();
        std::fs::create_dir_all(package.parent().expect("package dir")).expect("package dir");
        write_executable(&package);
        let without_bundle = environment.with_desktop(DesktopInstallation {
            installed: true,
            bundled_path: Some(bundled.clone()),
            runtime_error: Some("bundle unavailable".to_string()),
            ..DesktopInstallation::default()
        });
        assert_eq!(
            management_cli(&without_bundle).expect("managed package fallback"),
            package
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_version_runs_the_desktop_bundled_runtime() {
        use crate::codex::test_server::FakeCodex;

        let root = tempfile::tempdir().expect("tempdir");
        let environment = test_environment(&root.path().join("codex-home"));
        let control = environment.socket();
        std::fs::create_dir_all(control.parent().expect("control dir")).expect("control dir");
        std::fs::write(&control, b"").expect("control path exists");
        let managed = root.path().join("managed-codex");
        let cli = FakeCodex::write(root.path(), &control, None, None, &managed);
        let environment = Environment {
            cli: root.path().join("missing-codex"),
            ..environment
        }
        .with_desktop(DesktopInstallation {
            installed: true,
            bundled_path: Some(cli.binary.clone()),
            bundled_binary: Some(cli.binary.clone()),
            bundled_version: Some("0.166.0".to_string()),
            ..DesktopInstallation::default()
        });

        let info = daemon_version(&environment)
            .await
            .expect("the desktop bundle answers daemon version");
        assert_eq!(info.app_server_version.as_deref(), Some("0.166.0"));
        assert_eq!(cli.invocations().len(), 1);
    }

    #[test]
    fn neither_installed_explains_both_missing_runtimes_without_spawning() {
        let root = tempfile::tempdir().expect("tempdir");
        let environment = proxy_test_environment(root.path());
        let environment = Environment {
            cli: root.path().join("missing-codex"),
            ..environment
        };
        let error = management_cli(&environment).expect_err("nothing to run");
        let message = error.to_string();
        assert!(message.contains("installation profile: none"), "{message}");
        assert!(message.contains("ChatGPT Desktop is not installed"), "{message}");
        assert!(message.contains("CLI was found on PATH"), "{message}");
    }

    /// Windows only runs PE executables, so the managed package candidate must
    /// name `codex.exe`; the extensionless [`MANAGED_BINARY`] would pass the
    /// executable predicate but fail `Command::spawn`.
    #[cfg(windows)]
    #[test]
    fn the_managed_package_binary_is_a_windows_executable() {
        let environment = test_environment(Path::new("C:\\codex-home"));
        let package = environment.package_binary();
        assert!(
            package.to_string_lossy().ends_with("codex.exe"),
            "the package binary names a Windows executable: {}",
            package.display()
        );
        assert_eq!(
            package,
            Path::new("C:\\codex-home")
                .join(MANAGED_BINARY)
                .with_extension("exe")
        );
    }

    /// Resolution checks the platform's socket budget **before** any spawn:
    /// a long `CODEX_HOME` is a named precondition failure, not a proxy child
    /// that cannot dial.
    #[cfg(windows)]
    #[test]
    fn proxy_resolution_enforces_the_socket_budget_first() {
        let environment = Environment {
            home: PathBuf::from("C:\\").join("a".repeat(200)),
            ..test_environment(Path::new("unused"))
        };
        let error = resolve_proxy_binary(&environment, None).expect_err("over the sun_path budget");
        assert!(
            matches!(error, CodexError::ControlSocketPathTooLong { .. }),
            "the budget fails by name before a search: {error}"
        );
    }

    /// The one test `Environment`: a relocated home under `root`.
    fn test_environment(home: &Path) -> Environment {
        Environment {
            home: home.to_path_buf(),
            cli: PathBuf::from("codex"),
            version_timeout: Duration::from_secs(5),
            start_timeout: Duration::from_secs(5),
            socket_ready_timeout: Duration::from_millis(500),
            desktop: DesktopInstallation::default(),
        }
    }

    fn proxy_test_environment(root: &Path) -> Environment {
        test_environment(&root.join("codex-home"))
    }

    /// A stand-in for the third (configured CLI / `PATH`) attempt, so the
    /// selection tests never depend on the host's `codex`.
    fn cli_attempt(candidate: Option<PathBuf>) -> ProxyBinaryAttempt {
        ProxyBinaryAttempt {
            kind: CliSource::Cli,
            source: "`codex` on PATH".to_string(),
            candidate,
            absent: Some("not found".to_string()),
        }
    }

    fn write_executable(path: &Path) {
        std::fs::write(path, b"#!/bin/sh\nexit 0\n").expect("write a fake binary");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
                .expect("make it executable");
        }
    }
    #[test]
    fn profiles_cover_the_four_installation_topologies() {
        assert_eq!(
            installation::InstallationProfile::from_installed(true, false),
            installation::InstallationProfile::DesktopOnly
        );
        assert_eq!(
            installation::InstallationProfile::from_installed(false, true),
            installation::InstallationProfile::CliOnly
        );
        assert_eq!(
            installation::InstallationProfile::from_installed(true, true),
            installation::InstallationProfile::Both
        );
        assert_eq!(
            installation::InstallationProfile::from_installed(false, false),
            installation::InstallationProfile::None
        );
    }

    #[test]
    fn desktop_scope_marks_desktop_capable_and_unknown_profiles() {
        assert!(installation::InstallationProfile::DesktopOnly.uses_desktop());
        assert!(installation::InstallationProfile::Both.uses_desktop());
        assert!(installation::InstallationProfile::Unknown.uses_desktop());
        assert!(!installation::InstallationProfile::CliOnly.uses_desktop());
        assert!(!installation::InstallationProfile::None.uses_desktop());
    }

    #[test]
    fn appx_query_parses_version_and_location() {
        let parsed = installation::parse_appx_query(
            "VERSION=26.1215.22330.0\r\nLOCATION=C:\\Program Files\\WindowsApps\\OpenAI.Codex_26\r\n",
        );
        assert_eq!(parsed.package_version.as_deref(), Some("26.1215.22330.0"));
        assert_eq!(
            parsed.install_location.as_deref(),
            Some(Path::new(r"C:\Program Files\WindowsApps\OpenAI.Codex_26"))
        );
        assert_eq!(
            installation::parse_appx_query(""),
            installation::DesktopPackageQuery::default()
        );
    }

    #[test]
    fn missing_bundled_runtime_is_named_for_an_installed_desktop() {
        let installation = installation::assess_installed_desktop(
            Some("26.1215.22330.0".to_string()),
            PathBuf::from(r"C:\Apps"),
            PathBuf::from(r"C:\Apps\app\resources\codex.exe"),
            |_| false,
            |_| None,
        );
        assert!(installation.installed);
        assert!(installation.bundled_binary.is_none());
        let error = installation.runtime_error.expect("runtime error");
        assert!(error.contains(r"C:\Apps\app\resources\codex.exe"), "{error}");
        assert!(error.contains("missing"), "{error}");
    }

    #[test]
    fn an_unrunnable_bundled_runtime_is_reported_without_selecting_it() {
        let installation = installation::assess_installed_desktop(
            None,
            PathBuf::from("/apps/ChatGPT.app"),
            PathBuf::from("/apps/ChatGPT.app/Contents/Resources/codex"),
            |_| true,
            |_| None,
        );
        assert!(installation.bundled_binary.is_none());
        let error = installation.runtime_error.expect("runtime error");
        assert!(error.contains("could not run"), "{error}");
        assert!(error.contains("Contents/Resources/codex"), "{error}");
    }

    #[test]
    fn a_usable_bundled_runtime_records_its_version() {
        let installation = installation::assess_installed_desktop(
            None,
            PathBuf::from("/apps/ChatGPT.app"),
            PathBuf::from("/apps/ChatGPT.app/Contents/Resources/codex"),
            |_| true,
            |_| Some("0.179.0".to_string()),
        );
        assert_eq!(installation.bundled_version.as_deref(), Some("0.179.0"));
        assert_eq!(
            installation.bundled_usable(),
            Some(Path::new("/apps/ChatGPT.app/Contents/Resources/codex"))
        );
        assert!(installation.runtime_error.is_none());
    }

    #[test]
    fn macos_bundled_candidates_cover_new_and_legacy_layouts() {
        let location = PathBuf::from("/apps/ChatGPT.app");
        let resources = location.join("Contents").join("Resources");
        assert_eq!(
            installation::macos_bundled_candidates(&location),
            vec![
                resources
                    .join("codex-cli")
                    .join("CodexCLI.app")
                    .join("Contents")
                    .join("MacOS")
                    .join("codex"),
                resources.join("codex-cli").join("bin").join("codex"),
                resources.join("codex"),
            ]
        );
    }

    #[test]
    fn macos_bundled_runtime_uses_any_current_or_legacy_layout() {
        let location = PathBuf::from("/apps/ChatGPT.app");
        let candidates = installation::macos_bundled_candidates(&location);
        for (index, version) in [(0, "0.180.0-alpha.5.1"), (1, "0.180.0"), (2, "0.166.0")] {
            let expected = candidates[index].clone();
            let installation = installation::assess_macos_installed_desktop(
                location.clone(),
                |path| path == expected.as_path(),
                |path| (path == expected.as_path()).then(|| version.to_string()),
            );
            assert_eq!(installation.bundled_path.as_deref(), Some(expected.as_path()));
            assert_eq!(installation.bundled_binary.as_deref(), Some(expected.as_path()));
            assert_eq!(installation.bundled_version.as_deref(), Some(version));
            assert!(installation.runtime_error.is_none());
        }
    }

    #[test]
    fn macos_bundled_runtime_skips_an_unrunnable_candidate_for_the_next_one() {
        let location = PathBuf::from("/apps/ChatGPT.app");
        let candidates = installation::macos_bundled_candidates(&location);
        let broken = candidates[0].clone();
        let fallback = candidates[2].clone();
        let installation = installation::assess_macos_installed_desktop(
            location,
            |path| path == broken.as_path() || path == fallback.as_path(),
            |path| (path == fallback.as_path()).then(|| "0.166.0".to_string()),
        );
        assert_eq!(installation.bundled_binary.as_deref(), Some(fallback.as_path()));
        assert_eq!(installation.bundled_version.as_deref(), Some("0.166.0"));
        assert!(installation.runtime_error.is_none());
    }

    #[test]
    fn macos_bundled_runtime_missing_names_every_supported_layout() {
        let location = PathBuf::from("/apps/ChatGPT.app");
        let candidates = installation::macos_bundled_candidates(&location);
        let installation = installation::assess_macos_installed_desktop(location, |_| false, |_| None);
        assert_eq!(
            installation.bundled_path.as_deref(),
            Some(candidates[0].as_path())
        );
        assert!(installation.bundled_binary.is_none());
        let error = installation.runtime_error.expect("runtime error");
        assert!(error.contains("missing"), "{error}");
        for candidate in &candidates {
            assert!(error.contains(&candidate.display().to_string()), "{error}");
        }
    }

    #[test]
    fn macos_bundled_runtime_mixed_failure_names_every_supported_layout() {
        let location = PathBuf::from("/apps/ChatGPT.app");
        let candidates = installation::macos_bundled_candidates(&location);
        let broken = candidates[0].clone();
        let installation =
            installation::assess_macos_installed_desktop(location, |path| path == broken.as_path(), |_| None);
        assert_eq!(installation.bundled_path.as_deref(), Some(broken.as_path()));
        assert!(installation.bundled_binary.is_none());
        let error = installation.runtime_error.expect("runtime error");
        assert!(error.contains("could not run"), "{error}");
        assert!(error.contains("missing"), "{error}");
        for candidate in &candidates {
            assert!(error.contains(&candidate.display().to_string()), "{error}");
        }
    }

    #[test]
    fn macos_desktop_probe_wires_the_supported_candidate_layouts() {
        let system_location = PathBuf::from("/Applications/ChatGPT.app");
        let home_location = PathBuf::from("/Users/demo/Applications/ChatGPT.app");
        let candidates = installation::macos_bundled_candidates(&home_location);
        let expected = candidates[1].clone();
        let installation = installation::probe_macos_desktop_at(
            vec![system_location, home_location.clone()],
            |path| path == home_location.as_path(),
            |path| path == expected.as_path(),
            |path| (path == expected.as_path()).then(|| "0.180.0".to_string()),
        );
        assert_eq!(
            installation.install_location.as_deref(),
            Some(home_location.as_path())
        );
        assert_eq!(installation.bundled_binary.as_deref(), Some(expected.as_path()));
        assert_eq!(installation.bundled_version.as_deref(), Some("0.180.0"));
        assert!(installation.runtime_error.is_none());
    }

    #[test]
    fn cli_version_output_is_normalised_to_the_version_token() {
        assert_eq!(
            installation::parse_version_output(b"codex-cli 0.179.0\n").as_deref(),
            Some("0.179.0")
        );
        assert_eq!(
            installation::parse_version_output(b"codex-cli 0.150.0-alpha.8\r\n").as_deref(),
            Some("0.150.0-alpha.8")
        );
        assert_eq!(installation::parse_version_output(b""), None);
        assert_eq!(installation::parse_version_output(b"no version here"), None);
        assert_eq!(
            installation::parse_version_output(b"codex 2026.12"),
            None,
            "a two-component date is not a semver version"
        );
    }
    #[test]
    fn top_level_doctor_fallback_uses_the_desktop_bundle_without_path_cli() {
        let root = tempfile::tempdir().expect("tempdir");
        let bundled = root.path().join("bundle-codex");
        write_executable(&bundled);
        let desktop = DesktopInstallation {
            installed: true,
            bundled_path: Some(bundled.clone()),
            bundled_binary: Some(bundled.clone()),
            bundled_version: Some("0.179.0".to_string()),
            ..DesktopInstallation::default()
        };
        let check = crate::preflight::codex_installation_check_fallback_with(&desktop, None);
        assert_eq!(check.status, crate::status::CheckStatus::Pass, "{}", check.detail);
        assert!(check.detail.contains("Desktop-only"), "{}", check.detail);
        assert!(check.detail.contains("desktop-bundle"), "{}", check.detail);
        assert!(
            check.detail.contains(&bundled.display().to_string()),
            "{}",
            check.detail
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn top_level_installation_check_names_the_daemon_reported_cli() {
        use crate::codex::test_server::FakeCodex;

        let root = crate::codex::test_server::socket_tempdir();
        let environment = test_environment(&root.path().join("codex-home"));
        let control = environment.socket();
        std::fs::create_dir_all(control.parent().expect("control dir")).expect("control dir");
        let daemon_socket = root.path().join("daemon.sock");
        std::fs::create_dir_all(daemon_socket.parent().expect("dir")).expect("dir");
        let _listener = std::os::unix::net::UnixListener::bind(&daemon_socket).expect("bind daemon socket");
        std::os::unix::fs::symlink(&daemon_socket, &control).expect("symlink control socket");
        let managed = root.path().join("managed-codex");
        write_executable(&managed);
        let cli = FakeCodex::write(root.path(), &control, Some(&daemon_socket), None, &managed);
        let path_cli = cli.binary.clone();
        let environment = Environment {
            cli: path_cli.clone(),
            ..environment
        };

        let check = crate::preflight::codex_installation_check_for(&environment).await;
        assert!(check.detail.contains("daemon-managed"), "{}", check.detail);
        assert!(
            check.detail.contains(&managed.display().to_string()),
            "{}",
            check.detail
        );
        assert!(
            !check.detail.contains(&path_cli.display().to_string()),
            "the daemon-reported binary outranks PATH: {}",
            check.detail
        );
        assert_eq!(
            cli.starts(),
            0,
            "installation inspection only reads daemon version"
        );
    }

    #[test]
    fn installation_check_covers_every_profile_branch() {
        use crate::codex::installation::{
            InstallationCheckFacts, InstallationProfile, SelectedCliReport, installation_check,
        };

        let selected = SelectedCliReport {
            source: "cli".to_string(),
            path: "/usr/bin/codex".to_string(),
            version: Some("0.179.0".to_string()),
        };
        let facts = |profile, runtime_error, query_error, selected| InstallationCheckFacts {
            profile,
            desktop_supported: true,
            runtime_error,
            query_error,
            bundle_path: Some("/bundle/codex"),
            bundle_version: Some("0.179.0"),
            selected,
        };

        let check = installation_check(&facts(
            InstallationProfile::CliOnly,
            None,
            Some("appx query failed"),
            Some(&selected),
        ));
        assert!(
            check.detail.contains("无法确认 ChatGPT Desktop"),
            "{}",
            check.detail
        );
        let check = installation_check(&facts(InstallationProfile::CliOnly, None, None, None));
        assert!(
            check.detail.contains("未找到可执行的 Codex CLI"),
            "{}",
            check.detail
        );
        let check = installation_check(&facts(
            InstallationProfile::Both,
            Some("bundle missing"),
            None,
            Some(&selected),
        ));
        assert!(check.detail.contains("不会静默切换"), "{}", check.detail);
        let check = installation_check(&facts(
            InstallationProfile::Both,
            None,
            Some("query failed"),
            Some(&selected),
        ));
        assert!(check.detail.contains("无法复核"), "{}", check.detail);
        let check = installation_check(&facts(InstallationProfile::Both, None, None, None));
        assert!(check.detail.contains("Both：未找到"), "{}", check.detail);
        let check = installation_check(&facts(InstallationProfile::DesktopOnly, None, None, None));
        assert!(check.detail.contains("未找到可执行的"), "{}", check.detail);
        let check = installation_check(&facts(
            InstallationProfile::None,
            None,
            Some("query failed"),
            None,
        ));
        assert!(
            check.detail.contains("无法确认 ChatGPT Desktop"),
            "{}",
            check.detail
        );
        let check = installation_check(&facts(
            InstallationProfile::DesktopOnly,
            Some("bundle missing"),
            None,
            Some(&selected),
        ));
        assert!(
            check.detail.contains("当前使用已选中的 runtime"),
            "{}",
            check.detail
        );
        let check = installation_check(&facts(
            InstallationProfile::DesktopOnly,
            Some("bundle missing"),
            None,
            None,
        ));
        assert!(check.detail.contains("bundle missing"), "{}", check.detail);
        let check = installation_check(&facts(
            InstallationProfile::Unknown,
            None,
            Some("appx timed out"),
            Some(&selected),
        ));
        assert!(
            check.detail.contains("无法确认 ChatGPT Desktop"),
            "{}",
            check.detail
        );
        let check = installation_check(&facts(
            InstallationProfile::Unknown,
            None,
            Some("appx timed out"),
            None,
        ));
        assert!(check.detail.contains("Appx"), "{}", check.detail);
    }

    mod computer_use_fixture {
        use super::*;
        use crate::codex::computer_use::{
            ComputerUsePlatform, HelperMode, InstructionSource, ProviderDiscovery, ProviderSource,
            UnavailableKind, build_plan, discover,
        };
        use crate::codex::installation::DesktopInstallation;

        fn write_helper(runtime: &Path) -> PathBuf {
            let helper = crate::codex::computer_use_host::helper_path(runtime);
            write(&helper, "helper-fixture");
            write(
                &runtime.join("bin/node_modules/@oai/sky/package.json"),
                &format!(
                    r#"{{"version":"{}"}}"#,
                    crate::codex::computer_use_host::SUPPORTED_HELPER_VERSION
                ),
            );
            helper
        }

        fn write(path: &Path, body: &str) {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("fixture dir");
            }
            std::fs::write(path, body).expect("fixture file");
        }

        fn package(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
            let location = root.join("WindowsApps/OpenAI.Codex_26.1215.5372.0");
            let resources = location.join("app/resources");
            let runtime = resources.join("cua_node");
            write(&runtime.join("bin/node_repl.exe"), "fixture");
            write(&runtime.join("bin/node.exe"), "fixture");
            write(
                &runtime.join("manifest.json"),
                r#"{"version":"0aae13209fef2fdd"}"#,
            );
            write(&resources.join("codex.exe"), "fixture");
            write(
                &resources.join("plugins/openai-bundled/plugins/unified-computer-use/plugin.json"),
                r#"{"version":"26.1215.41732"}"#,
            );
            (location, runtime, resources.join("codex.exe"))
        }

        fn desktop(location: PathBuf, bundle: &Path) -> DesktopInstallation {
            DesktopInstallation {
                installed: true,
                package_version: Some("26.1215.5372.0".to_string()),
                install_location: Some(location),
                bundled_path: Some(bundle.to_path_buf()),
                bundled_binary: Some(bundle.to_path_buf()),
                bundled_version: Some("0.179.0".to_string()),
                ..DesktopInstallation::default()
            }
        }

        enum CacheNodeEnv<'a> {
            Default,
            Set(&'a Path),
            Omit,
        }

        fn cache(home: &Path) -> (PathBuf, PathBuf) {
            cache_entry(home, None, CacheNodeEnv::Default)
        }

        fn cache_with_command(home: &Path, command: Option<&Path>) -> (PathBuf, PathBuf) {
            cache_entry(home, command, CacheNodeEnv::Default)
        }

        fn cache_entry(
            home: &Path,
            command: Option<&Path>,
            node_env: CacheNodeEnv<'_>,
        ) -> (PathBuf, PathBuf) {
            let runtime = home.join("desktop-runtime").join("cua_node");
            write(&runtime.join("bin/node_repl.exe"), "fixture");
            write(&runtime.join("bin/node.exe"), "fixture");
            write(
                &runtime.join("manifest.json"),
                r#"{"version":"0aae13209fef2fdd"}"#,
            );
            let entry = home.join("plugins/cache/openai-bundled/unified-computer-use/26.1215.41732");
            let command = command
                .map(Path::to_path_buf)
                .unwrap_or_else(|| runtime.join("bin/node_repl.exe"));
            let mut env = serde_json::json!({
                "NODE_REPL_NODE_MODULE_DIRS": "/desktop/poison/node_modules",
                "NODE_REPL_TOOL_OVERRIDES": "{\"cua\":\"override\"}",
                "CUA_REPL_INSTRUCTIONS": "Use CUA instructions",
                "CUA_REPL_APP_CONFIRMATION": "Confirm app access",
                "SKY_CUA_NATIVE_PIPE": "\\\\.\\pipe\\desktop",
                "SKY_CUA_NATIVE_PIPE_1": "\\\\.\\pipe\\desktop2",
                "sky_cua_native_pipe": "\\\\.\\pipe\\lower",
                "BROWSER_USE_ACCESS_TOKEN": "secret",
                "browser_use_access_instruction": "mixed forbidden instruction",
                "Browser_Use_Access_Token": "mixed secret",
                "BROWSER_USE_PROFILE": "desktop",
                "ARTIFACT_SESSION": "artifact",
                "Artifact_Session_Instruction": "mixed artifact instruction",
                "CODEX_CLI_PATH": "/bogus/codex.exe"
            });
            match node_env {
                CacheNodeEnv::Default => {
                    env["NODE_REPL_NODE_PATH"] =
                        serde_json::json!(runtime.join("bin/node.exe").display().to_string());
                }
                CacheNodeEnv::Set(path) => {
                    env["NODE_REPL_NODE_PATH"] = serde_json::json!(path.display().to_string());
                }
                CacheNodeEnv::Omit => {}
            }
            let mcp = serde_json::json!({
                "mcpServers": {
                    "cua_repl": {
                        "command": command.display().to_string(),
                        "args": ["--require-browser-access"],
                        "instructions": "Server-level CUA instructions",
                        "env": env
                    }
                }
            });
            let mcp_path = entry.join(".mcp.json");
            write(&mcp_path, &mcp.to_string());
            (runtime, mcp_path)
        }

        fn available(discovery: ProviderDiscovery) -> crate::codex::computer_use::ComputerUseProvider {
            match discovery {
                ProviderDiscovery::Available(provider) => *provider,
                other => panic!("expected an available provider, got {other:?}"),
            }
        }

        fn set_cache_cli_path(mcp_path: &Path, cli_path: &Path) {
            let mut value: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(mcp_path).expect("read cache .mcp.json"))
                    .expect("parse cache .mcp.json");
            value["mcpServers"]["cua_repl"]["env"]["CODEX_CLI_PATH"] =
                serde_json::json!(cli_path.display().to_string());
            write(mcp_path, &value.to_string());
        }

        fn set_cache_env(mcp_path: &Path, key: &str, value: &str) {
            let mut mcp: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(mcp_path).expect("read cache .mcp.json"))
                    .expect("parse cache .mcp.json");
            mcp["mcpServers"]["cua_repl"]["env"][key] = serde_json::json!(value);
            write(mcp_path, &mcp.to_string());
        }

        #[test]
        fn computer_use_discovery_rejects_cache_cli_path_without_desktop_bundle() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (_runtime, cache_entry) = cache(&home);
            let foreign = home.join("foreign/codex.exe");
            write(&foreign, "fixture");
            set_cache_cli_path(&cache_entry, &foreign);
            let desktop = DesktopInstallation::default();

            let ProviderDiscovery::Unavailable(error) =
                discover(ComputerUsePlatform::Windows, &home, &desktop)
            else {
                panic!("an existing cache CODEX_CLI_PATH must not replace a missing Desktop bundle");
            };
            assert_eq!(error.kind, UnavailableKind::CacheBundleMissing);
            let expected = PathBuf::from("app/resources").join("codex.exe");
            assert_eq!(error.path, expected);
            let rendered = error.to_string();
            assert!(rendered.contains("cache-bundle-missing"), "{rendered}");
            assert!(rendered.contains(&expected.display().to_string()), "{rendered}");
            assert!(
                !rendered.contains(&foreign.display().to_string()),
                "the foreign cache path must not be named as an expected bundle: {rendered}"
            );
        }

        #[test]
        fn computer_use_discovery_package_fallback_ignores_existing_cache_cli_path() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (_cache_runtime, cache_entry) = cache(&home);
            let foreign = home.join("foreign/codex.exe");
            write(&foreign, "fixture");
            set_cache_cli_path(&cache_entry, &foreign);
            let (location, runtime, bundle) = package(root.path());
            let expected_bundle = bundle.clone();
            let desktop = desktop(location, &bundle);

            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));

            assert_eq!(provider.source, ProviderSource::DesktopPackage);
            assert_eq!(provider.codex_bundle, expected_bundle);
            let plan = build_plan(&provider, &home);
            assert_eq!(
                plan.env.get("CODEX_CLI_PATH").map(String::as_str),
                Some(expected_bundle.display().to_string().as_str())
            );
            assert_ne!(
                plan.env.get("CODEX_CLI_PATH").map(String::as_str),
                Some(foreign.display().to_string().as_str())
            );
            assert_eq!(
                plan.command,
                runtime.join("bin/node_repl.exe").display().to_string()
            );
        }

        #[test]
        fn computer_use_discovery_cache_uses_desktop_install_location_bundle() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (runtime, cache_entry) = cache(&home);
            let foreign = home.join("foreign/codex.exe");
            write(&foreign, "fixture");
            set_cache_cli_path(&cache_entry, &foreign);
            let (location, _package_runtime, bundle) = package(root.path());
            let plugin_template = location
                .join("app/resources")
                .join("plugins/openai-bundled/plugins/unified-computer-use");
            std::fs::remove_file(plugin_template.join("plugin.json")).expect("remove metadata");
            let desktop = DesktopInstallation {
                installed: true,
                package_version: Some("26.1215.5372.0".to_string()),
                install_location: Some(location),
                bundled_path: None,
                bundled_binary: None,
                bundled_version: Some("0.179.0".to_string()),
                ..DesktopInstallation::default()
            };

            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));

            assert_eq!(provider.source, ProviderSource::DesktopCache);
            assert_eq!(provider.runtime_root, runtime);
            assert_eq!(provider.codex_bundle, bundle);
            let plan = build_plan(&provider, &home);
            assert_eq!(
                plan.env.get("CODEX_CLI_PATH").map(String::as_str),
                Some(bundle.display().to_string().as_str())
            );
            assert_ne!(
                plan.env.get("CODEX_CLI_PATH").map(String::as_str),
                Some(foreign.display().to_string().as_str())
            );
        }

        #[test]
        fn computer_use_discovery_prefers_the_installed_package_and_reports_versions() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (location, runtime, bundle) = package(root.path());
            let expected_bundle = bundle.clone();
            let desktop = desktop(location, &bundle);
            let (cache_runtime, cache_entry) = cache(&home);

            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));

            assert_eq!(provider.source, ProviderSource::DesktopPackage);
            assert_eq!(provider.runtime_root, runtime);
            assert_ne!(provider.runtime_root, cache_runtime);
            assert_eq!(provider.node_repl, runtime.join("bin/node_repl.exe"));
            assert_eq!(provider.codex_bundle, expected_bundle);
            assert_eq!(provider.runtime_version.as_deref(), Some("0aae13209fef2fdd"));
            assert_eq!(provider.bundle_version.as_deref(), Some("0.179.0"));
            assert_eq!(provider.plugin_version.as_deref(), Some("26.1215.41732"));
            assert_eq!(provider.instructions, InstructionSource::DesktopCache);
            assert_eq!(provider.cache_entry, Some(cache_entry));
            assert_eq!(
                provider
                    .model_env
                    .get("NODE_REPL_TOOL_OVERRIDES")
                    .map(String::as_str),
                Some("{\"cua\":\"override\"}")
            );
            assert_eq!(
                provider
                    .model_env
                    .get("CUA_REPL_INSTRUCTIONS")
                    .map(String::as_str),
                Some("Use CUA instructions")
            );
            assert_eq!(
                provider
                    .model_env
                    .get("CUA_REPL_APP_CONFIRMATION")
                    .map(String::as_str),
                Some("Confirm app access")
            );
            assert_eq!(
                provider.model_fields.get("instructions").map(String::as_str),
                Some("Server-level CUA instructions")
            );
            assert!(!provider.model_env.contains_key("SKY_CUA_NATIVE_PIPE"));
            let plan = build_plan(&provider, &home);
            assert_eq!(plan.instructions, InstructionSource::DesktopCache);
            assert_eq!(
                plan.command,
                runtime.join("bin/node_repl.exe").display().to_string()
            );
            assert_eq!(
                plan.env.get("CUA_REPL_INSTRUCTIONS").map(String::as_str),
                Some("Use CUA instructions")
            );
            assert_eq!(
                plan.config()["mcp_servers"]["cua_repl"]["instructions"],
                "Server-level CUA instructions"
            );
        }

        #[test]
        fn computer_use_discovery_marks_package_only_minimal_without_matching_cache() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (location, runtime, bundle) = package(root.path());
            let desktop = desktop(location, &bundle);

            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));

            assert_eq!(provider.source, ProviderSource::DesktopPackage);
            assert_eq!(provider.runtime_root, runtime);
            assert_eq!(provider.instructions, InstructionSource::PackageOnlyMinimal);
            assert_eq!(provider.cache_entry, None);
            assert!(provider.model_env.is_empty());
            assert!(provider.model_fields.is_empty());
        }

        #[test]
        fn computer_use_discovery_rejects_wrong_existing_cache_command_with_package_fallback() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (location, runtime, bundle) = package(root.path());
            let desktop = desktop(location, &bundle);
            let wrong = home.join("desktop-runtime/cua_node/bin/node.exe");
            let (_cache_runtime, _cache_entry) = cache_with_command(&home, Some(&wrong));

            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));

            assert_eq!(provider.source, ProviderSource::DesktopPackage);
            assert_eq!(provider.runtime_root, runtime);
            assert_eq!(provider.node_repl, runtime.join("bin/node_repl.exe"));
            assert_eq!(provider.instructions, InstructionSource::PackageOnlyMinimal);
            assert_eq!(provider.cache_entry, None);
            assert!(provider.model_env.is_empty());
            assert!(provider.model_fields.is_empty());
            let plan = build_plan(&provider, &home);
            assert_eq!(
                plan.command,
                runtime.join("bin/node_repl.exe").display().to_string()
            );
            assert_ne!(plan.command, wrong.display().to_string());
        }

        #[test]
        fn computer_use_discovery_names_invalid_cache_command_when_package_unavailable() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let wrong = home.join("desktop-runtime/cua_node/bin/node.exe");
            let (_cache_runtime, _cache_entry) = cache_with_command(&home, Some(&wrong));
            let desktop = DesktopInstallation::default();

            let ProviderDiscovery::Unavailable(error) =
                discover(ComputerUsePlatform::Windows, &home, &desktop)
            else {
                panic!("an existing-but-wrong cache command must be unavailable");
            };
            assert_eq!(error.kind, UnavailableKind::CacheEntryInvalid);
            assert_eq!(error.path, wrong);
            let rendered = error.to_string();
            assert!(rendered.contains("cache-entry-invalid"), "{rendered}");
            assert!(rendered.contains(&wrong.display().to_string()), "{rendered}");
        }

        #[test]
        fn computer_use_discovery_rejects_wrong_cache_node_with_package_fallback() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (location, runtime, bundle) = package(root.path());
            let desktop = desktop(location, &bundle);
            let wrong = home.join("cmd.exe");
            write(&wrong, "fixture");
            let (_cache_runtime, _cache_entry) = cache_entry(&home, None, CacheNodeEnv::Set(&wrong));

            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));

            assert_eq!(provider.source, ProviderSource::DesktopPackage);
            assert_eq!(provider.runtime_root, runtime);
            assert_eq!(provider.node, runtime.join("bin/node.exe"));
            assert_eq!(provider.instructions, InstructionSource::PackageOnlyMinimal);
            assert_eq!(provider.cache_entry, None);
            assert!(provider.model_env.is_empty());
            let plan = build_plan(&provider, &home);
            assert_eq!(
                plan.env.get("NODE_REPL_NODE_PATH").map(String::as_str),
                Some(runtime.join("bin/node.exe").display().to_string().as_str())
            );
            assert_ne!(
                plan.env.get("NODE_REPL_NODE_PATH").map(String::as_str),
                Some(wrong.display().to_string().as_str())
            );
            assert_eq!(
                plan.command,
                runtime.join("bin/node_repl.exe").display().to_string()
            );
        }

        #[test]
        fn computer_use_discovery_names_wrong_cache_node_when_package_unavailable() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let wrong = home.join("cmd.exe");
            write(&wrong, "fixture");
            let (_cache_runtime, _cache_entry) = cache_entry(&home, None, CacheNodeEnv::Set(&wrong));
            let desktop = DesktopInstallation::default();

            let ProviderDiscovery::Unavailable(error) =
                discover(ComputerUsePlatform::Windows, &home, &desktop)
            else {
                panic!("an existing-but-wrong cache node must be unavailable");
            };
            assert_eq!(error.kind, UnavailableKind::CacheEntryInvalid);
            assert_eq!(error.path, wrong);
            let rendered = error.to_string();
            assert!(rendered.contains("cache-entry-invalid"), "{rendered}");
            assert!(rendered.contains(&wrong.display().to_string()), "{rendered}");
        }

        #[test]
        fn computer_use_discovery_accepts_expected_cache_command_when_package_unavailable() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (runtime, cache_entry) = cache(&home);
            let location = root.path().join("WindowsApps/OpenAI.Codex_26.1215.5372.0");
            let bundle = location.join("app/resources/codex.exe");
            write(&bundle, "fixture");
            let desktop = desktop(location, &bundle);

            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));

            assert_eq!(provider.source, ProviderSource::DesktopCache);
            assert_eq!(provider.runtime_root, runtime);
            assert_eq!(provider.node_repl, runtime.join("bin/node_repl.exe"));
            assert_eq!(provider.node, runtime.join("bin/node.exe"));
            assert_eq!(provider.cache_entry, Some(cache_entry));
            assert_eq!(provider.instructions, InstructionSource::DesktopCache);
            let plan = build_plan(&provider, &home);
            assert_eq!(
                plan.command,
                runtime.join("bin/node_repl.exe").display().to_string()
            );
            assert_eq!(
                plan.env.get("NODE_REPL_NODE_PATH").map(String::as_str),
                Some(
                    runtime
                        .join("bin")
                        .join("node.exe")
                        .display()
                        .to_string()
                        .as_str()
                )
            );
        }

        #[test]
        fn computer_use_discovery_accepts_root_cache_node_layout() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let runtime = home.join("desktop-runtime").join("cua_node");
            let root_node = runtime.join("node.exe");
            let (_runtime, _cache_entry) = cache_entry(&home, None, CacheNodeEnv::Set(&root_node));
            std::fs::remove_file(runtime.join("bin/node.exe")).expect("remove bin node");
            write(&root_node, "fixture");
            let location = root.path().join("WindowsApps/OpenAI.Codex_26.1215.5372.0");
            let bundle = location.join("app/resources/codex.exe");
            write(&bundle, "fixture");
            let desktop = desktop(location, &bundle);

            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));

            assert_eq!(provider.source, ProviderSource::DesktopCache);
            assert_eq!(provider.node, root_node);
        }

        #[test]
        fn computer_use_discovery_names_missing_cache_node_env_target() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (runtime, _cache_entry) = cache(&home);
            let expected = runtime.join("bin").join("node.exe");
            std::fs::remove_file(&expected).expect("remove runtime node");
            let desktop = DesktopInstallation::default();

            let ProviderDiscovery::Unavailable(error) =
                discover(ComputerUsePlatform::Windows, &home, &desktop)
            else {
                panic!("a missing runtime node must be unavailable");
            };
            assert_eq!(error.kind, UnavailableKind::CacheNodeMissing);
            assert_eq!(error.path, expected);
            let rendered = error.to_string();
            assert!(rendered.contains("cache-node-missing"), "{rendered}");
            assert!(rendered.contains(&expected.display().to_string()), "{rendered}");
        }

        #[test]
        fn computer_use_discovery_falls_back_to_resolve_node_when_cache_node_env_absent() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (runtime, _cache_entry) = cache_entry(&home, None, CacheNodeEnv::Omit);
            let location = root.path().join("WindowsApps/OpenAI.Codex_26.1215.5372.0");
            let bundle = location.join("app/resources/codex.exe");
            write(&bundle, "fixture");
            let desktop = desktop(location, &bundle);

            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));

            assert_eq!(provider.source, ProviderSource::DesktopCache);
            assert_eq!(provider.node, runtime.join("bin/node.exe"));
        }

        #[test]
        fn computer_use_discovery_names_missing_cache_node_when_env_absent() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (runtime, _cache_entry) = cache_entry(&home, None, CacheNodeEnv::Omit);
            std::fs::remove_file(runtime.join("bin/node.exe")).expect("remove runtime node");
            let desktop = DesktopInstallation::default();

            let ProviderDiscovery::Unavailable(error) =
                discover(ComputerUsePlatform::Windows, &home, &desktop)
            else {
                panic!("a missing runtime node must be unavailable");
            };
            assert_eq!(error.kind, UnavailableKind::CacheNodeMissing);
            assert_eq!(error.path, runtime.join("bin/node.exe"));
        }

        #[test]
        fn computer_use_discovery_falls_back_to_matching_cache_with_rich_instructions() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (runtime, cache_entry) = cache(&home);
            let location = root.path().join("WindowsApps/OpenAI.Codex_26.1215.5372.0");
            let bundle = location.join("app/resources/codex.exe");
            write(&bundle, "fixture");
            let desktop = desktop(location, &bundle);

            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));

            assert_eq!(provider.source, ProviderSource::DesktopCache);
            assert_eq!(provider.runtime_root, runtime);
            assert_eq!(provider.node_repl, runtime.join("bin/node_repl.exe"));
            assert_eq!(provider.node, runtime.join("bin/node.exe"));
            assert_eq!(provider.codex_bundle, bundle);
            assert_eq!(provider.cache_entry, Some(cache_entry));
            assert_eq!(provider.instructions, InstructionSource::DesktopCache);
            assert_eq!(
                provider
                    .model_env
                    .get("NODE_REPL_TOOL_OVERRIDES")
                    .map(String::as_str),
                Some("{\"cua\":\"override\"}")
            );
            assert_eq!(
                provider
                    .model_env
                    .get("CUA_REPL_INSTRUCTIONS")
                    .map(String::as_str),
                Some("Use CUA instructions")
            );
            assert_eq!(
                provider.model_fields.get("instructions").map(String::as_str),
                Some("Server-level CUA instructions")
            );
            assert!(!provider.model_env.contains_key("SKY_CUA_NATIVE_PIPE"));
            assert!(!provider.model_env.contains_key("BROWSER_USE_ACCESS_TOKEN"));
            for mixed in [
                "sky_cua_native_pipe",
                "browser_use_access_instruction",
                "Browser_Use_Access_Token",
                "Artifact_Session_Instruction",
            ] {
                assert!(
                    !provider.model_env.contains_key(mixed),
                    "mixed-case forbidden env {mixed} leaked into model_env: {:?}",
                    provider.model_env
                );
                assert!(crate::codex::computer_use::is_forbidden_env_key(mixed));
            }
        }

        #[test]
        fn computer_use_discovery_names_missing_package_plugin_template_path() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (location, _runtime, bundle) = package(root.path());
            let plugin_template = location
                .join("app/resources")
                .join("plugins/openai-bundled/plugins/unified-computer-use");
            std::fs::remove_dir_all(&plugin_template).expect("remove plugin template");
            let desktop = desktop(location, &bundle);

            let ProviderDiscovery::Unavailable(error) =
                discover(ComputerUsePlatform::Windows, &home, &desktop)
            else {
                panic!("a missing package plugin template must be unavailable");
            };
            assert_eq!(error.kind, UnavailableKind::PackagePluginMissing);
            assert_eq!(error.path, plugin_template);
            let rendered = error.to_string();
            assert!(rendered.contains("package-plugin-missing"), "{rendered}");
            assert!(
                rendered.contains(&plugin_template.display().to_string()),
                "{rendered}"
            );
        }

        #[test]
        fn computer_use_discovery_names_missing_package_plugin_metadata_path() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (location, _runtime, bundle) = package(root.path());
            let plugin_template = location
                .join("app/resources")
                .join("plugins/openai-bundled/plugins/unified-computer-use");
            std::fs::remove_file(plugin_template.join("plugin.json")).expect("remove metadata");
            let desktop = desktop(location, &bundle);

            let ProviderDiscovery::Unavailable(error) =
                discover(ComputerUsePlatform::Windows, &home, &desktop)
            else {
                panic!("a package plugin template without metadata must be unavailable");
            };
            assert_eq!(error.kind, UnavailableKind::PackagePluginMetadataMissing);
            assert_eq!(error.path, plugin_template);
            let rendered = error.to_string();
            assert!(rendered.contains("package-plugin-metadata-missing"), "{rendered}");
            assert!(
                rendered.contains(&plugin_template.display().to_string()),
                "{rendered}"
            );
        }

        #[test]
        fn computer_use_discovery_falls_back_to_cache_when_package_plugin_metadata_missing() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (runtime, cache_entry) = cache(&home);
            let (location, _package_runtime, bundle) = package(root.path());
            let plugin_template = location
                .join("app/resources")
                .join("plugins/openai-bundled/plugins/unified-computer-use");
            std::fs::remove_file(plugin_template.join("plugin.json")).expect("remove metadata");
            let desktop = desktop(location, &bundle);

            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));

            assert_eq!(provider.source, ProviderSource::DesktopCache);
            assert_eq!(provider.runtime_root, runtime);
            assert_eq!(provider.node_repl, runtime.join("bin/node_repl.exe"));
            assert_eq!(provider.codex_bundle, bundle);
            assert_eq!(provider.cache_entry, Some(cache_entry));
            assert_eq!(provider.instructions, InstructionSource::DesktopCache);
        }

        #[test]
        fn computer_use_discovery_names_missing_runtime_path() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let location = root.path().join("WindowsApps/OpenAI.Codex_26.1215.5372.0");
            let bundle = location.join("app/resources").join("codex.exe");
            write(&bundle, "fixture");
            let desktop = desktop(location.clone(), &bundle);
            let expected = location.join("app/resources").join("cua_node");

            let ProviderDiscovery::Unavailable(error) =
                discover(ComputerUsePlatform::Windows, &home, &desktop)
            else {
                panic!("a missing package runtime must be unavailable");
            };
            assert_eq!(error.kind, UnavailableKind::PackageRuntimeMissing);
            assert_eq!(error.path, expected);
            let rendered = error.to_string();
            assert!(rendered.contains("package-runtime-missing"), "{rendered}");
            assert!(rendered.contains(&expected.display().to_string()), "{rendered}");
        }

        #[test]
        fn computer_use_discovery_names_missing_bundle_path() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let location = root.path().join("WindowsApps/OpenAI.Codex_26.1215.5372.0");
            let runtime = location.join("app/resources").join("cua_node");
            write(&runtime.join("bin/node_repl.exe"), "fixture");
            write(&runtime.join("bin/node.exe"), "fixture");
            let bundle = location.join("app/resources").join("codex.exe");
            let desktop = desktop(location, &bundle);

            let ProviderDiscovery::Unavailable(error) =
                discover(ComputerUsePlatform::Windows, &home, &desktop)
            else {
                panic!("a missing package bundle must be unavailable");
            };
            assert_eq!(error.kind, UnavailableKind::PackageBundleMissing);
            assert_eq!(error.path, bundle);
            let rendered = error.to_string();
            assert!(rendered.contains("package-bundle-missing"), "{rendered}");
            assert!(rendered.contains(&bundle.display().to_string()), "{rendered}");
        }

        #[test]
        fn computer_use_discovery_names_missing_node_repl_executable() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let location = root.path().join("WindowsApps/OpenAI.Codex_26.1215.5372.0");
            let runtime = location.join("app/resources").join("cua_node");
            std::fs::create_dir_all(runtime.join("bin")).expect("runtime dir");
            let bundle = location.join("app/resources").join("codex.exe");
            write(&bundle, "fixture");
            let desktop = desktop(location, &bundle);
            let expected = runtime.join("bin/node_repl.exe");

            let ProviderDiscovery::Unavailable(error) =
                discover(ComputerUsePlatform::Windows, &home, &desktop)
            else {
                panic!("a missing node_repl executable must be unavailable");
            };
            assert_eq!(error.kind, UnavailableKind::PackageNodeReplMissing);
            assert_eq!(error.path, expected);
            assert!(error.to_string().contains(&expected.display().to_string()));
        }

        #[test]
        fn computer_use_discovery_reports_unsupported_on_non_windows_without_error() {
            let discovery = discover(
                ComputerUsePlatform::Unsupported,
                Path::new("/nonexistent-cola-home"),
                &DesktopInstallation::default(),
            );
            let ProviderDiscovery::Unsupported { reason } = discovery else {
                panic!("non-Windows must be unsupported, got {discovery:?}");
            };
            assert!(reason.contains("Windows"), "{reason}");
        }

        #[test]
        fn computer_use_plan_builder_round_trips_a_minimal_package_plan() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (location, runtime, bundle) = package(root.path());
            let desktop = desktop(location, &bundle);
            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));

            let plan = build_plan(&provider, &home);
            let node_repl = runtime.join("bin/node_repl.exe");
            let node = runtime.join("bin/node.exe");
            let node_text = node.display().to_string();
            let module_dir_text = runtime.join("bin").join("node_modules").display().to_string();
            let home_text = home.display().to_string();
            let bundle_text = bundle.display().to_string();
            assert_eq!(plan.command, node_repl.display().to_string());
            assert_eq!(plan.args, vec!["--require-browser-access", "--disable-sandbox"]);
            assert_eq!(plan.helper_mode, HelperMode::LegacyDisableSandbox);
            assert!(plan.helper_pipe.is_none());
            assert!(provider.helper_command.is_none());
            assert_eq!(plan.instructions, InstructionSource::PackageOnlyMinimal);
            assert_eq!(
                plan.env.get("NODE_REPL_NODE_PATH").map(String::as_str),
                Some(node_text.as_str())
            );
            assert_eq!(
                plan.env.get("NODE_REPL_NODE_MODULE_DIRS").map(String::as_str),
                Some(module_dir_text.as_str())
            );
            assert_eq!(
                plan.env.get("NODE_REPL_TRUSTED_CODE_PATHS").map(String::as_str),
                Some(module_dir_text.as_str())
            );
            assert_eq!(
                plan.env.get("NODE_REPL_TRUSTED_SERVICES").map(String::as_str),
                Some(r#"{"sky":"@oai/sky/service"}"#)
            );
            assert_eq!(
                plan.env.get("NODE_REPL_JS_BANNER").map(String::as_str),
                Some(r#"await import("@oai/cua/tinyskyAlt");"#)
            );
            assert_eq!(
                plan.env.get("CUA_REPL_ENABLED_SURFACES").map(String::as_str),
                Some("computer")
            );
            assert!(
                plan.env
                    .get("NODE_REPL_UNTRUSTED_ENV_ALLOWLIST")
                    .is_some_and(|value| value.contains("CUA_REPL_ENABLED_SURFACES"))
            );
            assert_eq!(
                plan.env.get("NODE_REPL_LAZY_TRUSTED_WORKER").map(String::as_str),
                Some("0")
            );
            assert_eq!(
                plan.env.get("CODEX_HOME").map(String::as_str),
                Some(home_text.as_str())
            );
            assert_eq!(
                plan.env.get("CODEX_CLI_PATH").map(String::as_str),
                Some(bundle_text.as_str())
            );
            let config = plan.config();
            let top = config.as_object().expect("config object");
            assert_eq!(top.len(), 1);
            assert!(top.contains_key("mcp_servers"));
            assert_eq!(
                config["mcp_servers"]["cua_repl"]["command"],
                serde_json::json!(node_repl.display().to_string())
            );
            assert_eq!(
                config["mcp_servers"]["cua_repl"]["args"],
                serde_json::json!(["--require-browser-access", "--disable-sandbox"])
            );
            let rendered = config.to_string();
            for forbidden in [
                "SKY_CUA_NATIVE_PIPE",
                "BROWSER_USE_ACCESS_",
                "artifact_session",
                "features.",
                "codex_app",
            ] {
                assert!(
                    !rendered.contains(forbidden),
                    "plan config must not carry {forbidden}: {rendered}"
                );
            }
            let servers = config["mcp_servers"].as_object().expect("mcp_servers object");
            assert_eq!(
                servers.keys().map(String::as_str).collect::<Vec<_>>(),
                ["cua_repl"]
            );
            let server = servers["cua_repl"].as_object().expect("cua_repl object");
            for forbidden in ["artifact_session", "node_repl", "codex_app"] {
                assert!(
                    !server.contains_key(forbidden),
                    "plan config must not carry server override {forbidden}: {rendered}"
                );
            }
        }

        #[test]
        fn computer_use_helper_host_plan_keeps_node_repl_sandbox_enabled() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (location, runtime, bundle) = package(root.path());
            let helper = write_helper(&runtime);
            let (_cache_runtime, _cache_entry) = cache(&home);
            let desktop = desktop(location, &bundle);
            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));

            assert_eq!(provider.helper_command.as_deref(), Some(helper.as_path()));
            let plan = build_plan(&provider, &home);
            assert_eq!(plan.helper_mode, HelperMode::HelperHost);
            assert_eq!(plan.args, vec!["--require-browser-access"]);
            assert_eq!(plan.env.get("SKY_CUA_NATIVE_PIPE").map(String::as_str), Some("1"));
            let pipe = plan
                .env
                .get("SKY_CUA_NATIVE_PIPE_DIRECTORY")
                .expect("helper-host plan names cola's pipe");
            assert!(
                pipe.starts_with(r"\\.\pipe\cola-cua-helper-"),
                "plan must use cola's deterministic pipe: {pipe}"
            );
            assert_ne!(
                pipe, r"\\.\pipe\desktop",
                "Desktop's private per-launch pipe must never be copied"
            );
            assert_eq!(plan.helper_pipe.as_deref(), Some(pipe.as_str()));
            assert_eq!(
                plan.config()["mcp_servers"]["cua_repl"]["args"],
                serde_json::json!(["--require-browser-access"])
            );
            assert!(!plan.config().to_string().contains("--disable-sandbox"));
        }

        #[test]
        fn computer_use_helper_host_falls_back_when_the_helper_package_version_differs() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (location, runtime, bundle) = package(root.path());
            let helper = write_helper(&runtime);
            write(
                &runtime.join("bin/node_modules/@oai/sky/package.json"),
                r#"{"version":"0.9.0"}"#,
            );
            let desktop = desktop(location, &bundle);
            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));

            assert!(helper.is_file(), "the helper path itself still exists");
            assert!(
                provider.helper_command.is_none(),
                "an unprobed helper package version must not select helper-host mode"
            );
            let plan = build_plan(&provider, &home);
            assert_eq!(plan.helper_mode, HelperMode::LegacyDisableSandbox);
            assert_eq!(plan.args, vec!["--require-browser-access", "--disable-sandbox"]);
            assert!(!plan.env.contains_key("SKY_CUA_NATIVE_PIPE"));
        }

        #[test]
        fn computer_use_cache_provider_also_detects_the_helper_executable() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (runtime, _cache_entry) = cache(&home);
            let helper = write_helper(&runtime);
            let location = root.path().join("WindowsApps/OpenAI.Codex_26.1215.5372.0");
            let bundle = location.join("app/resources/codex.exe");
            write(&bundle, "fixture");
            let desktop = desktop(location, &bundle);

            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));

            assert_eq!(provider.source, ProviderSource::DesktopCache);
            assert_eq!(provider.helper_command.as_deref(), Some(helper.as_path()));
        }

        #[test]
        fn computer_use_plan_builder_keeps_cache_model_fields_and_sanitizes_private_env() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (runtime, _cache_entry) = cache(&home);
            let location = root.path().join("WindowsApps/OpenAI.Codex_26.1215.5372.0");
            let bundle = location.join("app/resources/codex.exe");
            write(&bundle, "fixture");
            let desktop = desktop(location, &bundle);
            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));

            let plan = build_plan(&provider, &home);
            let module_dir_text = runtime.join("bin").join("node_modules").display().to_string();
            let bundle_text = bundle.display().to_string();
            assert_eq!(plan.instructions, InstructionSource::DesktopCache);
            assert_eq!(
                plan.env.get("NODE_REPL_TOOL_OVERRIDES").map(String::as_str),
                Some("{\"cua\":\"override\"}")
            );
            assert_eq!(
                plan.env.get("CUA_REPL_INSTRUCTIONS").map(String::as_str),
                Some("Use CUA instructions")
            );
            assert_eq!(
                plan.env.get("CUA_REPL_APP_CONFIRMATION").map(String::as_str),
                Some("Confirm app access")
            );
            assert_eq!(
                plan.env.get("NODE_REPL_NODE_MODULE_DIRS").map(String::as_str),
                Some(module_dir_text.as_str()),
                "required env must not be poisoned by the cache's Desktop paths"
            );
            assert_eq!(
                plan.env.get("CODEX_CLI_PATH").map(String::as_str),
                Some(bundle_text.as_str()),
                "CODEX_CLI_PATH is the resolved bundle, not the cache's value"
            );
            for forbidden in [
                "SKY_CUA_NATIVE_PIPE",
                "SKY_CUA_NATIVE_PIPE_1",
                "sky_cua_native_pipe",
                "BROWSER_USE_ACCESS_TOKEN",
                "browser_use_access_instruction",
                "Browser_Use_Access_Token",
                "BROWSER_USE_PROFILE",
                "ARTIFACT_SESSION",
                "Artifact_Session_Instruction",
            ] {
                assert!(
                    !plan.env.contains_key(forbidden),
                    "forbidden env {forbidden} leaked: {:?}",
                    plan.env
                );
            }
            for key in plan.env.keys() {
                assert!(
                    !crate::codex::computer_use::is_forbidden_env_key(key),
                    "forbidden env key leaked: {key}"
                );
            }
            assert!(
                plan.env
                    .values()
                    .all(|value| !value.contains("mixed forbidden instruction")
                        && !value.contains("mixed secret")
                        && !value.contains("mixed artifact instruction")),
                "mixed-case forbidden env values leaked: {:?}",
                plan.env
            );
            let config = plan.config();
            assert_eq!(
                config["mcp_servers"]["cua_repl"]["instructions"],
                "Server-level CUA instructions"
            );
            let rendered = config.to_string();
            for forbidden in [
                "SKY_CUA_NATIVE_PIPE",
                "BROWSER_USE_ACCESS_",
                "artifact_session",
                "features.",
                "codex_app",
            ] {
                assert!(
                    !rendered.contains(forbidden),
                    "plan config must not carry {forbidden}: {rendered}"
                );
            }
            for forbidden in [
                "\"artifact_session\"",
                "\"features.",
                "\"node_repl\"",
                "\"codex_app\"",
            ] {
                assert!(
                    !rendered.contains(forbidden),
                    "plan config must not carry key {forbidden}: {rendered}"
                );
            }
        }

        #[test]
        fn computer_use_discovery_rejects_cache_with_mismatched_plugin_version() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (location, runtime, bundle) = package(root.path());
            let desktop = desktop(location, &bundle);
            let (_cache_runtime, _cache_entry) = cache(&home);
            let cache_base = home.join("plugins/cache/openai-bundled/unified-computer-use");
            std::fs::rename(cache_base.join("26.1215.41732"), cache_base.join("26.1215.99999"))
                .expect("rename cache plugin version");

            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));

            assert_eq!(provider.source, ProviderSource::DesktopPackage);
            assert_eq!(provider.runtime_root, runtime);
            assert_eq!(provider.plugin_version.as_deref(), Some("26.1215.41732"));
            assert_eq!(provider.instructions, InstructionSource::PackageOnlyMinimal);
            assert_eq!(provider.cache_entry, None);
            assert!(provider.model_env.is_empty());
            assert!(provider.model_fields.is_empty());
            let plan = build_plan(&provider, &home);
            assert_eq!(plan.instructions, InstructionSource::PackageOnlyMinimal);
            let rendered = plan.config().to_string();
            assert!(!rendered.contains("Use CUA instructions"), "{rendered}");
            assert!(!rendered.contains("Server-level CUA instructions"), "{rendered}");
            assert!(!rendered.contains("override"), "{rendered}");
        }

        #[test]
        fn computer_use_discovery_rejects_cache_with_mismatched_runtime_version() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (location, runtime, bundle) = package(root.path());
            let desktop = desktop(location, &bundle);
            let (cache_runtime, _cache_entry) = cache(&home);
            write(
                &cache_runtime.join("manifest.json"),
                r#"{"version":"different-runtime"}"#,
            );

            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));

            assert_eq!(provider.source, ProviderSource::DesktopPackage);
            assert_eq!(provider.runtime_root, runtime);
            assert_eq!(provider.runtime_version.as_deref(), Some("0aae13209fef2fdd"));
            assert_eq!(provider.plugin_version.as_deref(), Some("26.1215.41732"));
            assert_eq!(provider.instructions, InstructionSource::PackageOnlyMinimal);
            assert_eq!(provider.cache_entry, None);
            assert!(provider.model_env.is_empty());
            assert!(provider.model_fields.is_empty());
            let plan = build_plan(&provider, &home);
            let rendered = plan.config().to_string();
            assert!(!rendered.contains("Use CUA instructions"), "{rendered}");
            assert!(!rendered.contains("Server-level CUA instructions"), "{rendered}");
        }

        #[test]
        fn computer_use_discovery_keeps_cache_fallback_when_package_unavailable() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (runtime, cache_entry) = cache(&home);
            let cache_base = home.join("plugins/cache/openai-bundled/unified-computer-use");
            let entry = cache_base.join("99.0.0");
            std::fs::rename(cache_base.join("26.1215.41732"), &entry).expect("rename cache plugin version");
            let moved_cache_entry = entry.join(".mcp.json");
            assert_ne!(moved_cache_entry, cache_entry);
            let location = root.path().join("WindowsApps/OpenAI.Codex_26.1215.5372.0");
            let bundle = location.join("app/resources/codex.exe");
            write(&bundle, "fixture");
            let desktop = desktop(location, &bundle);

            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));

            assert_eq!(provider.source, ProviderSource::DesktopCache);
            assert_eq!(provider.runtime_root, runtime);
            assert_eq!(provider.cache_entry, Some(moved_cache_entry));
            assert_eq!(provider.instructions, InstructionSource::DesktopCache);
            assert_eq!(
                provider
                    .model_env
                    .get("CUA_REPL_INSTRUCTIONS")
                    .map(String::as_str),
                Some("Use CUA instructions")
            );
        }

        #[test]
        fn computer_use_discovery_sanitizes_tool_overrides_json() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (location, _runtime, bundle) = package(root.path());
            let desktop = desktop(location, &bundle);
            let (_cache_runtime, cache_entry) = cache(&home);
            let raw = serde_json::json!({
                "cua": "keep-cua",
                "artifact_session": {"secret": "leak-artifact"},
                "ARTIFACT_SESSION.id": "leak-artifact-dotted",
                "features": {"flag": "leak-features"},
                "Features.Experimental": "leak-features-dotted",
                "node_repl": {"pipe": "leak-node-repl"},
                "Node_Repl.window": "leak-node-repl-dotted",
                "codex_app": {"token": "leak-codex-app"},
                "Codex_App.fetch": "leak-codex-app-dotted",
                "nested": {
                    "keep": "keep-nested",
                    "artifact_session": "leak-nested-artifact",
                    "deep": {
                        "FEATURES.deep": "leak-nested-features",
                        "node_repl": "leak-nested-node-repl",
                        "codex_app": {"x": "leak-nested-codex-app"},
                        "harmless": "keep-deep"
                    },
                    "list": [
                        {"keep": "keep-array", "features.x": "leak-array-features"},
                        {"artifact_session": "leak-array-artifact"}
                    ]
                }
            })
            .to_string();
            set_cache_env(&cache_entry, "NODE_REPL_TOOL_OVERRIDES", &raw);

            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));
            assert_eq!(provider.instructions, InstructionSource::DesktopCache);
            assert_eq!(provider.source, ProviderSource::DesktopPackage);
            let model_overrides = provider
                .model_env
                .get("NODE_REPL_TOOL_OVERRIDES")
                .expect("sanitized overrides in model_env");
            for sentinel in [
                "leak-artifact",
                "leak-features",
                "leak-node-repl",
                "leak-codex-app",
            ] {
                assert!(
                    !model_overrides.contains(sentinel),
                    "model_env leaked {sentinel}: {model_overrides}"
                );
            }
            for harmless in ["keep-cua", "keep-nested", "keep-deep", "keep-array"] {
                assert!(
                    model_overrides.contains(harmless),
                    "model_env dropped harmless {harmless}: {model_overrides}"
                );
            }
            let model_lower = model_overrides.to_ascii_lowercase();
            for forbidden in ["artifact_session", "features", "node_repl", "codex_app"] {
                assert!(
                    !model_lower.contains(forbidden),
                    "model_env retained forbidden key {forbidden}: {model_overrides}"
                );
            }

            let plan = build_plan(&provider, &home);
            let plan_overrides = plan
                .env
                .get("NODE_REPL_TOOL_OVERRIDES")
                .expect("sanitized overrides copied into plan.env");
            assert_eq!(plan_overrides, model_overrides);
            let plan_lower = plan_overrides.to_ascii_lowercase();
            for forbidden in ["artifact_session", "features", "node_repl", "codex_app"] {
                assert!(
                    !plan_lower.contains(forbidden),
                    "plan.env retained forbidden key {forbidden}: {plan_overrides}"
                );
            }
            let rendered = plan.config().to_string();
            for forbidden in [
                "leak-artifact",
                "leak-features",
                "leak-node-repl",
                "leak-codex-app",
            ] {
                assert!(
                    !rendered.contains(forbidden),
                    "plan config leaked {forbidden}: {rendered}"
                );
            }
            for harmless in ["keep-cua", "keep-nested", "keep-deep", "keep-array"] {
                assert!(
                    rendered.contains(harmless),
                    "plan config dropped harmless {harmless}: {rendered}"
                );
            }
        }

        #[test]
        fn computer_use_discovery_omits_invalid_or_empty_tool_overrides() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (location, _runtime, bundle) = package(root.path());
            let desktop = desktop(location, &bundle);
            let (_cache_runtime, cache_entry) = cache(&home);
            for raw in [
                "{not json",
                "plain text",
                "\"scalar\"",
                "42",
                "{}",
                "[]",
                r#"{"features":{"x":1}}"#,
                r#"{"ARTIFACT_SESSION":"drop"}"#,
                r#"{"outer":{"Node_Repl":1}}"#,
                r#"[{"features.x":1}]"#,
            ] {
                set_cache_env(&cache_entry, "NODE_REPL_TOOL_OVERRIDES", raw);
                let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));
                assert_eq!(provider.instructions, InstructionSource::DesktopCache);
                assert!(
                    !provider.model_env.contains_key("NODE_REPL_TOOL_OVERRIDES"),
                    "model_env must omit overrides for {raw}: {:?}",
                    provider.model_env
                );
                let plan = build_plan(&provider, &home);
                assert!(
                    !plan.env.contains_key("NODE_REPL_TOOL_OVERRIDES"),
                    "plan.env must omit overrides for {raw}: {:?}",
                    plan.env
                );
                let rendered = plan.config().to_string();
                assert!(
                    !rendered.contains("NODE_REPL_TOOL_OVERRIDES"),
                    "plan config must omit overrides for {raw}: {rendered}"
                );
            }
        }

        #[test]
        fn computer_use_plan_builder_defensively_sanitizes_tool_overrides() {
            let root = tempfile::tempdir().expect("tempdir");
            let home = root.path().join("home");
            let (location, _runtime, bundle) = package(root.path());
            let desktop = desktop(location, &bundle);
            let (_cache_runtime, _cache_entry) = cache(&home);
            let provider = available(discover(ComputerUsePlatform::Windows, &home, &desktop));
            assert_eq!(provider.source, ProviderSource::DesktopPackage);

            let mut provider = provider;
            provider.model_env.insert(
                "NODE_REPL_TOOL_OVERRIDES".to_string(),
                serde_json::json!({
                    "harmless": "keep-defensive",
                    "Artifact_Session": {"x": "leak-defensive-artifact"},
                    "nested": {
                        "FEATURES.x": "leak-defensive-features",
                        "Codex_App": "leak-defensive-codex-app",
                        "Node_Repl.deep": "leak-defensive-node-repl",
                        "keep": "keep-defensive-nested"
                    }
                })
                .to_string(),
            );
            let plan = build_plan(&provider, &home);
            let value = plan
                .env
                .get("NODE_REPL_TOOL_OVERRIDES")
                .expect("defensively sanitized value");
            assert!(value.contains("keep-defensive"), "{value}");
            assert!(value.contains("keep-defensive-nested"), "{value}");
            for forbidden in [
                "leak-defensive-artifact",
                "leak-defensive-features",
                "leak-defensive-codex-app",
                "leak-defensive-node-repl",
            ] {
                assert!(!value.contains(forbidden), "leaked {forbidden}: {value}");
            }
            let lower = value.to_ascii_lowercase();
            for token in ["artifact_session", "features", "node_repl", "codex_app"] {
                assert!(!lower.contains(token), "leaked key {token}: {value}");
            }

            provider
                .model_env
                .insert("NODE_REPL_TOOL_OVERRIDES".to_string(), "{broken".to_string());
            let plan = build_plan(&provider, &home);
            assert!(!plan.env.contains_key("NODE_REPL_TOOL_OVERRIDES"));

            provider.model_env.insert(
                "NODE_REPL_TOOL_OVERRIDES".to_string(),
                r#"{"features.x":1}"#.to_string(),
            );
            let plan = build_plan(&provider, &home);
            assert!(!plan.env.contains_key("NODE_REPL_TOOL_OVERRIDES"));

            provider
                .model_env
                .insert("NODE_REPL_TOOL_OVERRIDES".to_string(), "[]".to_string());
            let plan = build_plan(&provider, &home);
            assert!(!plan.env.contains_key("NODE_REPL_TOOL_OVERRIDES"));
        }
    }
}
