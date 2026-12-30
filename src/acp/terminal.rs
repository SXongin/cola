//! ACP host terminals (ADR-0147 decision 4, ticket #1592): child processes
//! spawned without a shell, bounded output, and kill/release lifecycle.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};

use super::safe_fs::VerifiedDir;

/// Output retained when the agent does not set `outputByteLimit`.
const DEFAULT_OUTPUT_LIMIT_BYTES: usize = 1024 * 1024;
/// Upper bound on retained terminal output, even for an extreme agent limit.
pub(crate) const MAX_OUTPUT_LIMIT_BYTES: usize = 16 * 1024 * 1024;
/// How long a killed child gets to be reaped before the caller stops waiting.
const KILL_REAP_TIMEOUT: Duration = Duration::from_secs(2);
/// Bounded wait for the output pipe readers to see EOF after exit.
const READER_DRAIN_TIMEOUT: Duration = Duration::from_millis(400);
const REAP_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TerminalExit {
    pub(crate) exit_code: Option<u32>,
    pub(crate) signal: Option<String>,
}

impl TerminalExit {
    fn from_status(status: std::process::ExitStatus) -> Self {
        if let Some(code) = status.code() {
            return Self {
                exit_code: u32::try_from(code).ok(),
                signal: None,
            };
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(signal) = status.signal() {
                return Self {
                    exit_code: None,
                    signal: Some(signal_name(signal)),
                };
            }
        }
        Self {
            exit_code: None,
            signal: None,
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        json!({
            "exitCode": self.exit_code,
            "signal": self.signal,
        })
    }
}

#[cfg(unix)]
fn signal_name(signal: i32) -> String {
    match signal {
        1 => "SIGHUP".to_string(),
        2 => "SIGINT".to_string(),
        3 => "SIGQUIT".to_string(),
        6 => "SIGABRT".to_string(),
        9 => "SIGKILL".to_string(),
        13 => "SIGPIPE".to_string(),
        14 => "SIGALRM".to_string(),
        15 => "SIGTERM".to_string(),
        other => format!("SIG{other}"),
    }
}

pub(crate) struct TerminalCreate {
    pub(crate) owner: String,
    pub(crate) anchor: std::path::PathBuf,
    pub(crate) command: String,
    pub(crate) args: Vec<String>,
    pub(crate) env: Vec<(String, String)>,
    pub(crate) cwd: std::path::PathBuf,
    pub(crate) output_byte_limit: Option<u64>,
}

struct OutputState {
    /// Complete UTF-8 bytes retained for output (at most `limit` bytes).
    bytes: Vec<u8>,
    /// An incomplete trailing multi-byte UTF-8 character carried to the next
    /// read chunk (at most three bytes).
    pending: Vec<u8>,
    truncated: bool,
}

struct TerminalEntry {
    owner: String,
    child: Mutex<Option<Child>>,
    /// Process/group id captured at spawn (on Unix the child is its own group).
    group_pid: Option<u32>,
    /// Whether the process group/tree has not yet been signalled; cleared on
    /// the first kill so a later release cannot signal a reused group id.
    group_active: std::sync::atomic::AtomicBool,
    output: Mutex<OutputState>,
    limit: usize,
    exit: Mutex<Option<TerminalExit>>,
    exit_notify: tokio::sync::Notify,
    readers_remaining: AtomicUsize,
    readers_notify: tokio::sync::Notify,
}

impl TerminalEntry {
    fn append_output(&self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        let mut state = self.output.lock().expect("acp terminal output");
        if self.limit == 0 {
            state.truncated = true;
            state.bytes.clear();
            state.pending.clear();
            return;
        }
        // Keep only complete UTF-8 characters and carry an incomplete
        // multi-byte tail to the next read, so a byte limit never strands a
        // lone continuation byte or emits U+FFFD for a split character.
        let mut data = std::mem::take(&mut state.pending);
        data.extend_from_slice(chunk);
        let mut rest = &data[..];
        while !rest.is_empty() {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    state.bytes.extend_from_slice(valid.as_bytes());
                    break;
                }
                Err(error) => {
                    let valid_len = error.valid_up_to();
                    let invalid_len = error.error_len();
                    if valid_len > 0 {
                        state.bytes.extend_from_slice(&rest[..valid_len]);
                    }
                    rest = &rest[valid_len..];
                    if rest.is_empty() {
                        break;
                    }
                    match invalid_len {
                        Some(invalid_len) => {
                            state.bytes.extend_from_slice("\u{FFFD}".as_bytes());
                            rest = &rest[invalid_len..];
                        }
                        None => {
                            state.pending.extend_from_slice(rest);
                            break;
                        }
                    }
                }
            }
        }
        if state.bytes.len() > self.limit {
            state.truncated = true;
            // ACP truncates from the beginning of the output to stay within
            // the limit: retain the byte tail, starting at a character boundary.
            let mut start = state.bytes.len() - self.limit;
            let text = std::str::from_utf8(&state.bytes).expect("terminal output buffer stays valid UTF-8");
            while start < text.len() && !text.is_char_boundary(start) {
                start += 1;
            }
            state.bytes.drain(..start);
        }
    }

    fn output_snapshot(&self) -> (String, bool) {
        let state = self.output.lock().expect("acp terminal output");
        (neutralize_output(&state.bytes), state.truncated)
    }

    fn exit_status(&self) -> Option<TerminalExit> {
        self.exit.lock().expect("acp terminal exit").clone()
    }

    fn set_exit(&self, exit: TerminalExit) {
        let mut slot = self.exit.lock().expect("acp terminal exit");
        if slot.is_none() {
            *slot = Some(exit);
            drop(slot);
            self.exit_notify.notify_waiters();
        }
    }

    async fn wait_exit(&self) -> TerminalExit {
        loop {
            let notified = self.exit_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(exit) = self.exit_status() {
                return exit;
            }
            notified.await;
        }
    }

    async fn wait_readers(&self) {
        loop {
            let notified = self.readers_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.readers_remaining.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }

    fn reader_finished(&self) {
        if self.readers_remaining.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.readers_notify.notify_waiters();
        }
    }

    fn kill_now(&self) {
        let root_exited =
            self.exit_status().is_some() || self.child.lock().expect("acp terminal child").is_none();
        if self.group_active.swap(false, Ordering::SeqCst) {
            #[cfg(unix)]
            {
                let _ = root_exited;
                signal_group(self.group_pid, rustix::process::Signal::KILL);
            }
            #[cfg(windows)]
            if let Some(pid) = self.group_pid {
                super::transport::kill_process_tree(pid, root_exited);
            }
            #[cfg(not(any(windows, unix)))]
            let _ = root_exited;
        }
        if let Some(child) = self.child.lock().expect("acp terminal child").as_mut() {
            let _ = child.start_kill();
        }
    }

    fn take_child(&self) -> Option<Child> {
        self.child.lock().expect("acp terminal child").take()
    }
}

#[cfg(unix)]
fn signal_group(pgid: Option<u32>, signal: rustix::process::Signal) {
    let Some(pgid) = pgid.filter(|pid| *pid > 1) else {
        return;
    };
    let Ok(pid) = i32::try_from(pgid) else {
        return;
    };
    let Some(group) = rustix::process::Pid::from_raw(pid) else {
        return;
    };
    let alive = match rustix::process::test_kill_process_group(group) {
        Ok(()) => true,
        Err(error) => error != rustix::io::Errno::SRCH,
    };
    if !alive {
        return;
    }
    if let Err(error) = rustix::process::kill_process_group(group, signal)
        && error != rustix::io::Errno::SRCH
    {
        tracing::warn!("ACP terminal process group {pgid} signal failed: {error}");
    }
}

pub(crate) fn effective_output_limit(limit: Option<u64>) -> usize {
    limit
        .map(|limit| {
            usize::try_from(limit)
                .unwrap_or(usize::MAX)
                .min(MAX_OUTPUT_LIMIT_BYTES)
        })
        .unwrap_or(DEFAULT_OUTPUT_LIMIT_BYTES)
}

struct RetainedTerminal {
    owner: String,
    output: String,
    truncated: bool,
}

const MAX_RETAINED_TERMINALS: usize = 64;

struct TerminalLedger {
    entries: HashMap<String, Arc<TerminalEntry>>,
    /// The last output of released terminals, so a tool call that embedded a
    /// terminal keeps showing what it printed after the agent releases the id.
    retained: HashMap<String, RetainedTerminal>,
    retained_order: std::collections::VecDeque<String>,
    closed: bool,
}

/// All terminals owned by one ACP agent process generation.
pub(crate) struct HostTerminals {
    generation: u64,
    entries: Mutex<TerminalLedger>,
    next_id: AtomicU64,
}

impl HostTerminals {
    pub(crate) fn new(generation: u64) -> Self {
        Self {
            generation,
            entries: Mutex::new(TerminalLedger {
                entries: HashMap::new(),
                retained: HashMap::new(),
                retained_order: std::collections::VecDeque::new(),
                closed: false,
            }),
            next_id: AtomicU64::new(0),
        }
    }

    pub(crate) fn spawn(&self, create: TerminalCreate) -> Result<String, String> {
        if create.command.trim().is_empty() {
            return Err("terminal command is empty".to_string());
        }
        let limit = effective_output_limit(create.output_byte_limit);
        let dir = VerifiedDir::open(&create.anchor, &create.cwd)
            .map_err(|error| format!("terminal cwd `{}`: {error}", create.cwd.display()))?;
        let mut command = Command::new(&create.command);
        command.args(&create.args);
        command.envs(create.env);
        dir.configure_command(&mut command)?;
        command.stdin(Stdio::null());
        command.stdout(Stdio::piped());
        command.stderr(Stdio::piped());
        command.kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        // Check the closed flag, spawn the child and register it under the
        // same lock shutdown uses, so no child can slip between the sweep and
        // its exit.
        let mut ledger = self.entries.lock().expect("acp terminals");
        if ledger.closed {
            return Err("ACP host terminals are shutting down".to_string());
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("could not start `{}`: {error}", create.command))?;
        let group_pid = child.id();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "terminal stdout pipe missing".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "terminal stderr pipe missing".to_string())?;
        let entry = Arc::new(TerminalEntry {
            owner: create.owner.clone(),
            child: Mutex::new(Some(child)),
            group_pid,
            group_active: std::sync::atomic::AtomicBool::new(true),
            output: Mutex::new(OutputState {
                bytes: Vec::new(),
                pending: Vec::new(),
                truncated: false,
            }),
            limit,
            exit: Mutex::new(None),
            exit_notify: tokio::sync::Notify::new(),
            readers_remaining: AtomicUsize::new(2),
            readers_notify: tokio::sync::Notify::new(),
        });
        tokio::spawn(read_terminal_pipe(stdout, Arc::clone(&entry)));
        tokio::spawn(read_terminal_pipe(stderr, Arc::clone(&entry)));
        tokio::spawn(reap_terminal(Arc::clone(&entry)));
        let number = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let id = format!("acp-terminal-{}-{number}", self.generation);
        ledger.entries.insert(id.clone(), entry);
        Ok(id)
    }

    fn owned_entry(&self, id: &str, owner: &str) -> Result<Arc<TerminalEntry>, String> {
        let ledger = self.entries.lock().expect("acp terminals");
        let entry = ledger
            .entries
            .get(id)
            .ok_or_else(|| format!("unknown terminal id `{id}`"))?;
        if entry.owner != owner {
            return Err(format!("unknown terminal id `{id}`"));
        }
        Ok(Arc::clone(entry))
    }

    pub(crate) async fn output(&self, id: &str, owner: &str) -> Result<Value, String> {
        let entry = self.owned_entry(id, owner)?;
        let (output, truncated) = entry.output_snapshot();
        let mut result = json!({
            "output": output,
            "truncated": truncated,
        });
        if let Some(exit) = entry.exit_status() {
            result["exitStatus"] = exit.to_json();
        }
        Ok(result)
    }

    /// The live (or retained released) output for a tool call's embedded
    /// terminal; `None` when this generation never owned `id` for `owner`.
    pub(crate) fn snapshot(&self, id: &str, owner: &str) -> Option<(String, bool)> {
        let ledger = self.entries.lock().expect("acp terminals");
        if let Some(entry) = ledger.entries.get(id)
            && entry.owner == owner
        {
            return Some(entry.output_snapshot());
        }
        ledger
            .retained
            .get(id)
            .filter(|retained| retained.owner == owner)
            .map(|retained| (retained.output.clone(), retained.truncated))
    }

    pub(crate) async fn wait_for_exit(&self, id: &str, owner: &str) -> Result<Value, String> {
        let entry = self.owned_entry(id, owner)?;
        let exit = entry.wait_exit().await;
        let _ = tokio::time::timeout(READER_DRAIN_TIMEOUT, entry.wait_readers()).await;
        Ok(exit.to_json())
    }

    pub(crate) async fn kill(&self, id: &str, owner: &str) -> Result<Value, String> {
        let entry = self.owned_entry(id, owner)?;
        terminate_entry(&entry).await;
        let _ = tokio::time::timeout(READER_DRAIN_TIMEOUT, entry.wait_readers()).await;
        Ok(json!({}))
    }

    pub(crate) async fn release(&self, id: &str, owner: &str) -> Result<Value, String> {
        let entry = {
            let mut ledger = self.entries.lock().expect("acp terminals");
            let entry = ledger
                .entries
                .get(id)
                .ok_or_else(|| format!("unknown terminal id `{id}`"))?;
            if entry.owner != owner {
                return Err(format!("unknown terminal id `{id}`"));
            }
            ledger
                .entries
                .remove(id)
                .ok_or_else(|| format!("unknown terminal id `{id}`"))?
        };
        terminate_entry(&entry).await;
        let _ = tokio::time::timeout(READER_DRAIN_TIMEOUT, entry.wait_readers()).await;
        let (output, truncated) = entry.output_snapshot();
        let mut ledger = self.entries.lock().expect("acp terminals");
        ledger.retained.insert(
            id.to_string(),
            RetainedTerminal {
                owner: owner.to_string(),
                output,
                truncated,
            },
        );
        ledger.retained_order.push_back(id.to_string());
        while ledger.retained_order.len() > MAX_RETAINED_TERMINALS {
            if let Some(evicted) = ledger.retained_order.pop_front() {
                ledger.retained.remove(&evicted);
            }
        }
        Ok(json!({}))
    }

    pub(crate) async fn shutdown_all(&self) {
        // Cancellation-safe: entries stay in the map until their termination
        // completes, so an aborted cleanup leaves the rest retryable.
        loop {
            let next = {
                let mut ledger = self.entries.lock().expect("acp terminals");
                ledger.closed = true;
                ledger
                    .entries
                    .iter()
                    .next()
                    .map(|(id, entry)| (id.clone(), Arc::clone(entry)))
            };
            let Some((id, entry)) = next else {
                return;
            };
            terminate_entry(&entry).await;
            let mut ledger = self.entries.lock().expect("acp terminals");
            if ledger
                .entries
                .get(&id)
                .is_some_and(|current| Arc::ptr_eq(current, &entry))
            {
                ledger.entries.remove(&id);
            }
        }
    }
}

async fn terminate_entry(entry: &Arc<TerminalEntry>) {
    // Always clean the process tree/group, even when the group leader already
    // exited, so background descendants do not survive release/shutdown.
    entry.kill_now();
    if entry.exit_status().is_none() {
        let _ = tokio::time::timeout(KILL_REAP_TIMEOUT, entry.wait_exit()).await;
    }
    if let Some(mut child) = entry.take_child() {
        // Unix observers use waitid(WNOWAIT) so the group leader stays
        // unreaped and its pid/pgid cannot be reused before this signal.
        if entry.exit_status().is_none() {
            let _ = child.start_kill();
        }
        if let Ok(Ok(status)) = tokio::time::timeout(KILL_REAP_TIMEOUT, child.wait()).await {
            entry.set_exit(TerminalExit::from_status(status));
        }
    }
}

async fn read_terminal_pipe<R: AsyncRead + Unpin>(mut reader: R, entry: Arc<TerminalEntry>) {
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => entry.append_output(&buffer[..read]),
        }
    }
    entry.reader_finished();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn terminal_exit_from_waitid(status: &rustix::process::WaitIdStatus) -> TerminalExit {
    if let Some(code) = status.exit_status() {
        return TerminalExit {
            exit_code: u32::try_from(code).ok(),
            signal: None,
        };
    }
    if let Some(signal) = status.terminating_signal() {
        return TerminalExit {
            exit_code: None,
            signal: Some(signal_name(signal)),
        };
    }
    TerminalExit {
        exit_code: None,
        signal: None,
    }
}

/// Observe the group leader's exit without reaping it, keeping its pid/pgid
/// reserved until release/shutdown has finished signalling the group.
#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn reap_terminal(entry: Arc<TerminalEntry>) {
    let Some(pid) = entry.group_pid.and_then(|pid| i32::try_from(pid).ok()) else {
        return;
    };
    let Some(pid) = rustix::process::Pid::from_raw(pid) else {
        return;
    };
    loop {
        match rustix::process::waitid(
            rustix::process::WaitId::Pid(pid),
            rustix::process::WaitIdOptions::EXITED
                | rustix::process::WaitIdOptions::NOHANG
                | rustix::process::WaitIdOptions::NOWAIT,
        ) {
            Ok(Some(status)) => {
                entry.set_exit(terminal_exit_from_waitid(&status));
                break;
            }
            Ok(None) => {}
            Err(_) => {
                entry.set_exit(TerminalExit {
                    exit_code: None,
                    signal: None,
                });
                break;
            }
        }
        tokio::time::sleep(REAP_POLL_INTERVAL).await;
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
async fn reap_terminal(entry: Arc<TerminalEntry>) {
    loop {
        let status = {
            let mut slot = entry.child.lock().expect("acp terminal child");
            match slot.as_mut() {
                Some(child) => match child.try_wait() {
                    Ok(Some(status)) => {
                        *slot = None;
                        Some(Some(status))
                    }
                    Ok(None) => Some(None),
                    Err(_) => {
                        *slot = None;
                        None
                    }
                },
                None => break,
            }
        };
        match status {
            Some(Some(status)) => {
                entry.set_exit(TerminalExit::from_status(status));
                // Without waitid(WNOWAIT) the leader is now reaped, so its
                // pid/pgid may be reused: never signal the saved group later.
                #[cfg(unix)]
                entry.group_active.store(false, Ordering::SeqCst);
                break;
            }
            Some(None) => {}
            None => {
                entry.set_exit(TerminalExit {
                    exit_code: None,
                    signal: None,
                });
                break;
            }
        }
        tokio::time::sleep(REAP_POLL_INTERVAL).await;
    }
}

/// Neutralize terminal control sequences over the full output while keeping
/// line breaks, so an escape payload cannot leak after a newline.
fn neutralize_output(bytes: &[u8]) -> String {
    crate::feishu::card::terminal::strip_ansi_and_control_keeping_newlines(
        &crate::feishu::card::terminal::decode_log_bytes(bytes),
    )
}
