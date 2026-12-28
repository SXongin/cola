//! The loopback TCP to AF_UNIX byte bridge described in #986/#1048.
//!
//! ChatGPT Desktop on Windows and macOS accepts a `ws://` override, while the
//! managed Codex daemon serves an AF_UNIX socket. The bridge binds IPv4
//! loopback only and copies bytes verbatim; it carries no authentication, so a
//! non-loopback bind is never offered.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

pub(crate) const DEFAULT_PORT: u16 = 4500;
const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
const MAX_CONNECTIONS: usize = 32;

pub(crate) fn shared_url(port: u16) -> String {
    format!("ws://127.0.0.1:{port}")
}

/// Whether something accepts a loopback TCP connection on `port`. A short
/// connect timeout keeps status/doctor fast even when the port is firewalled.
pub(crate) fn listening(port: u16) -> bool {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&address, CONNECT_TIMEOUT).is_ok()
}

/// Run the bridge until killed. `pid_file`, when present, lets stop/repair reap
/// a bridge that outlived its supervisor.
pub(crate) fn run(socket: PathBuf, port: u16, pid_file: Option<PathBuf>) -> anyhow::Result<()> {
    let listener = bind(port)?;
    let _pid = match pid_file {
        Some(path) => Some(PidGuard::write(path)?),
        None => None,
    };
    tracing::info!(
        "companion bridge listening on 127.0.0.1:{} -> {}",
        port,
        socket.display()
    );
    serve_listener(listener, Arc::new(socket));
    Ok(())
}

/// Bind IPv4 loopback only. Port `0` asks the OS for a free port (tests).
pub(crate) fn bind(port: u16) -> io::Result<TcpListener> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port))
}

/// Accept loop, separated from [`run`] so bridge tests can use an ephemeral
/// port and a hermetic Unix listener.
pub(crate) fn serve_listener(listener: TcpListener, socket: Arc<PathBuf>) {
    let listen_port = listener
        .local_addr()
        .map(|address| address.port())
        .unwrap_or(DEFAULT_PORT);
    let active = Arc::new(AtomicUsize::new(0));
    loop {
        let (stream, peer_address) = match listener.accept() {
            Ok(accepted) => accepted,
            Err(error) => {
                tracing::warn!("companion bridge accept failed: {error}");
                continue;
            }
        };
        let reserved = active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < MAX_CONNECTIONS).then_some(current + 1)
            })
            .is_ok();
        if !reserved {
            tracing::warn!("companion bridge refusing connection: {MAX_CONNECTIONS} active connections");
            continue;
        }
        let socket = Arc::clone(&socket);
        let active = Arc::clone(&active);
        std::thread::spawn(move || {
            let _guard = ActiveConnection(active);
            if !super::platform::peer_is_current_user(listen_port, peer_address.port()) {
                tracing::debug!("companion bridge rejected a connection from another user");
                return;
            }
            if let Err(error) = proxy(stream, socket.as_path()) {
                tracing::debug!("companion bridge connection ended: {error}");
            }
        });
    }
}

struct ActiveConnection(Arc<AtomicUsize>);

impl Drop for ActiveConnection {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn proxy(tcp: TcpStream, socket: &Path) -> io::Result<()> {
    let daemon = connect_daemon(socket)?;
    let _ = tcp.set_nodelay(true);
    let tcp_read = tcp.try_clone()?;
    let daemon_read = daemon.try_clone()?;
    let forward = std::thread::spawn(move || pump(tcp_read, daemon));
    let _ = pump(daemon_read, tcp);
    let _ = forward.join();
    Ok(())
}

fn pump(mut reader: impl Read, mut writer: impl Endpoint) -> io::Result<()> {
    let mut buffer = [0u8; 16 * 1024];
    let result = loop {
        match reader.read(&mut buffer) {
            Ok(0) => break Ok(()),
            Ok(read) => {
                if let Err(error) = writer.write_all(&buffer[..read]).and_then(|_| writer.flush()) {
                    break Err(error);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => break Err(error),
        }
    };
    let _ = writer.shutdown_all();
    result
}

#[cfg(unix)]
type DaemonStream = std::os::unix::net::UnixStream;
#[cfg(windows)]
type DaemonStream = uds_windows::UnixStream;

fn connect_daemon(socket: &Path) -> io::Result<DaemonStream> {
    DaemonStream::connect(socket)
}

trait Endpoint: Write {
    /// Close both directions so the peer pump unblocks too: a half-close on a
    /// still-open TCP client would otherwise pin the connection slot forever.
    fn shutdown_all(&self) -> io::Result<()>;
}

impl Endpoint for TcpStream {
    fn shutdown_all(&self) -> io::Result<()> {
        self.shutdown(Shutdown::Both)
    }
}

impl Endpoint for DaemonStream {
    fn shutdown_all(&self) -> io::Result<()> {
        self.shutdown(Shutdown::Both)
    }
}

struct PidGuard(PathBuf);

impl PidGuard {
    fn write(path: PathBuf) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if let Some(previous) = super::state::lock_owner(&path) {
            if crate::process::alive(previous) {
                if super::platform::is_bridge_process(previous) {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("another companion bridge is already running (PID {previous})"),
                    ));
                }
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
        std::fs::write(&path, format!("{}\n", std::process::id()))?;
        Ok(Self(path))
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::time::Instant;

    #[cfg(unix)]
    fn echo_listener(path: PathBuf) -> std::thread::JoinHandle<()> {
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 64];
                if let Ok(read) = stream.read(&mut buffer) {
                    let _ = stream.write_all(&buffer[..read]);
                    let _ = stream.flush();
                }
            }
        })
    }

    #[cfg(unix)]
    #[test]
    fn bridge_copies_both_directions_over_loopback() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let echo = echo_listener(socket.clone());

        let listener = bind(0).expect("ephemeral loopback listener");
        let address = listener.local_addr().unwrap();
        assert_eq!(address.ip(), std::net::IpAddr::V4(Ipv4Addr::LOCALHOST));
        let port = address.port();
        let socket = Arc::new(socket);
        std::thread::spawn(move || serve_listener(listener, socket));

        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).expect("connect to bridge");
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        client.write_all(b"hello bridge").unwrap();
        let mut reply = [0u8; 12];
        client.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"hello bridge");
        drop(client);
        let _ = echo.join();
    }

    #[cfg(unix)]
    #[test]
    fn proxy_closes_when_the_daemon_closes_even_if_the_client_stays_open() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("daemon.sock");
        let daemon = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
        let daemon_thread = std::thread::spawn(move || {
            if let Ok((stream, _)) = daemon.accept() {
                drop(stream);
            }
        });
        let listener = bind(0).unwrap();
        let address = listener.local_addr().unwrap();
        let client = TcpStream::connect(address).unwrap();
        let (server, _) = listener.accept().unwrap();
        let socket = Arc::new(socket_path);
        let (done, finished) = std::sync::mpsc::channel();
        let proxy_thread = std::thread::spawn(move || {
            let _ = proxy(server, socket.as_path());
            let _ = done.send(());
        });
        finished
            .recv_timeout(Duration::from_secs(2))
            .expect("proxy exits when the daemon side closes while the TCP client stays open");
        daemon_thread.join().unwrap();
        proxy_thread.join().unwrap();
        drop(client);
    }

    #[test]
    fn listening_probe_distinguishes_open_and_closed_ports() {
        let listener = bind(0).expect("listener");
        let port = listener.local_addr().unwrap().port();
        assert!(listening(port));
        drop(listener);
        let deadline = Instant::now() + Duration::from_secs(2);
        while listening(port) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!listening(port), "the closed port must not probe as listening");
    }

    #[cfg(unix)]
    #[test]
    fn bridge_closes_without_retaining_the_pid_file() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("bridge.pid");
        {
            let guard = PidGuard::write(pid_file.clone()).unwrap();
            assert_eq!(
                super::super::state::lock_owner(&pid_file),
                Some(std::process::id() as i32)
            );
            drop(guard);
        }
        assert!(!pid_file.exists(), "the pid file must be removed on drop");
    }
}
