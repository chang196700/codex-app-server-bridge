//! Bridges the pipes used by the ChatGPT desktop application to local Unix
//! sockets.  The bridge intentionally treats the streams as opaque bytes: the
//! Codex tool protocol is owned by the endpoint processes, so this layer must
//! not buffer or interpret messages.

#[cfg(any(windows, target_os = "macos"))]
use anyhow::Context;
use anyhow::Result;
#[cfg(not(any(windows, target_os = "macos")))]
use anyhow::anyhow;
use std::path::{Path, PathBuf};
#[cfg(any(windows, target_os = "macos"))]
use tokio::io::{AsyncRead, AsyncWrite};
#[cfg(windows)]
use tokio::sync::mpsc;
use tokio::{sync::watch, task::JoinHandle};

/// Name of the browser tool socket under the bridge state directory.
pub const BROWSER_SOCKET_FILE: &str = "codex-browser-use.sock";
/// Name of the computer-use socket under the bridge state directory.
#[cfg(any(windows, target_os = "macos"))]
pub const COMPUTER_SOCKET_FILE: &str = "codex-computer-use.sock";

/// Return the bridge directory containing the fixed Unix sockets.
pub fn directory(user_home: &Path) -> PathBuf {
    user_home.join(".codex-app-server-bridge")
}

/// Endpoint value to inject into `CODEX_APP_TOOLS_PIPE_PATH` for a daemon.
pub fn browser_daemon_endpoint(_user_home: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(BROWSER_PIPE_NAME)
    }
    #[cfg(not(windows))]
    {
        directory(_user_home).join(BROWSER_SOCKET_FILE)
    }
}

/// Endpoint value to inject into the node-repl configuration.
#[cfg(any(windows, target_os = "macos"))]
pub fn computer_daemon_endpoint(_user_home: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(COMPUTER_PIPE_NAME)
    }
    #[cfg(target_os = "macos")]
    {
        directory(_user_home).join(COMPUTER_SOCKET_FILE)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    unreachable!("computer daemon endpoint is only available on Windows and macOS")
}

/// The Windows pipe exposed to the Codex daemon for browser tools.
#[cfg(windows)]
pub const BROWSER_PIPE_NAME: &str = r"\\.\pipe\codex-browser-use-bridge";
/// The Windows pipe exposed to the Codex daemon for computer tools.
#[cfg(windows)]
pub const COMPUTER_PIPE_NAME: &str = r"\\.\pipe\codex-computer-use-bridge";

/// A handle to the running tool-pipe bridge.
///
/// The handle owns all accept/forward tasks.  Call [`PipeBridgeHandle::shutdown`]
/// before dropping it when deterministic socket cleanup is required.
pub struct PipeBridgeHandle {
    browser_socket_path: PathBuf,
    computer_socket_path: Option<PathBuf>,
    stop: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
}

impl std::fmt::Debug for PipeBridgeHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PipeBridgeHandle")
            .field("browser_socket_path", &self.browser_socket_path)
            .field("computer_socket_path", &self.computer_socket_path)
            .finish_non_exhaustive()
    }
}

impl PipeBridgeHandle {
    /// Ask all listeners to stop and remove sockets created by this handle.
    pub async fn shutdown(mut self) -> Result<()> {
        let _ = self.stop.send(true);
        for task in self.tasks.drain(..) {
            let _ = task.await;
        }
        remove_socket(&self.browser_socket_path);
        if let Some(path) = &self.computer_socket_path {
            remove_socket(path);
        }
        Ok(())
    }
}

impl Drop for PipeBridgeHandle {
    fn drop(&mut self) {
        // Dropping a sender wakes listeners only when their receiver observes
        // closure.  Send the explicit value here so a forgotten handle does
        // not leave a listener running forever.  Async task joining and socket
        // removal remain the responsibility of `shutdown`.
        let _ = self.stop.send(true);
    }
}

/// Start the platform's tool-pipe bridge below `state_dir`.
///
/// On Windows this creates two named-pipe listeners for the daemon and two
/// AF_UNIX listeners for the shim. Each listener pair is connected in arrival
/// order and then copied in both directions. On macOS it creates two fixed Unix
/// socket rendezvous points, one for browser use and one for computer use.
/// Other Unix platforms return an unsupported error so callers can emit the
/// appropriate warning without creating any endpoint.
#[cfg(any(windows, target_os = "macos"))]
pub async fn start(state_dir: impl Into<PathBuf>) -> Result<PipeBridgeHandle> {
    let state_dir = state_dir.into();
    crate::config::private_dir(&state_dir)
        .with_context(|| format!("create tool-pipe directory {}", state_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&state_dir)?.permissions().mode();
        if mode & 0o077 != 0 {
            anyhow::bail!(
                "tool-pipe directory {} is group/world accessible; expected mode 0700",
                state_dir.display()
            );
        }
    }

    let browser_socket_path = state_dir.join(BROWSER_SOCKET_FILE);
    remove_socket(&browser_socket_path);

    #[cfg(windows)]
    {
        let computer_socket_path = state_dir.join(COMPUTER_SOCKET_FILE);
        remove_socket(&computer_socket_path);
        let (stop, _) = watch::channel(false);
        let browser_tasks = start_windows_pair(
            BROWSER_PIPE_NAME,
            browser_socket_path.clone(),
            stop.subscribe(),
        )
        .await
        .context("start browser tool-pipe bridge")?;
        let computer_tasks = match start_windows_pair(
            COMPUTER_PIPE_NAME,
            computer_socket_path.clone(),
            stop.subscribe(),
        )
        .await
        {
            Ok(tasks) => tasks,
            Err(error) => {
                let _ = stop.send(true);
                for task in browser_tasks {
                    let _ = task.await;
                }
                remove_socket(&browser_socket_path);
                return Err(error).context("start computer-use tool-pipe bridge");
            }
        };
        let mut tasks = browser_tasks;
        tasks.extend(computer_tasks);
        Ok(PipeBridgeHandle {
            browser_socket_path,
            computer_socket_path: Some(computer_socket_path),
            stop,
            tasks,
        })
    }

    #[cfg(target_os = "macos")]
    {
        let computer_socket_path = state_dir.join(COMPUTER_SOCKET_FILE);
        remove_socket(&computer_socket_path);
        let browser_listener =
            tokio::net::UnixListener::bind(&browser_socket_path).with_context(|| {
                format!(
                    "bind browser tool-pipe socket {}",
                    browser_socket_path.display()
                )
            })?;
        let computer_listener = match tokio::net::UnixListener::bind(&computer_socket_path) {
            Ok(listener) => listener,
            Err(error) => {
                remove_socket(&browser_socket_path);
                return Err(error).with_context(|| {
                    format!(
                        "bind computer-use tool-pipe socket {}",
                        computer_socket_path.display()
                    )
                });
            }
        };
        let (stop, _) = watch::channel(false);
        let browser_task = tokio::spawn(pair_unix_clients(browser_listener, stop.subscribe()));
        let computer_task = tokio::spawn(pair_unix_clients(computer_listener, stop.subscribe()));
        Ok(PipeBridgeHandle {
            browser_socket_path,
            computer_socket_path: Some(computer_socket_path),
            stop,
            tasks: vec![browser_task, computer_task],
        })
    }
}

/// Unsupported-platform variant.  Keeping this function available on all
/// targets lets the caller share configuration and error handling code.
#[cfg(not(any(windows, target_os = "macos")))]
pub async fn start(_state_dir: impl Into<PathBuf>) -> Result<PipeBridgeHandle> {
    Err(anyhow!(
        "tool-pipe proxy is only supported on Windows and macOS"
    ))
}

fn remove_socket(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::debug!(path = %path.display(), %error, "unable to remove stale tool-pipe socket")
        }
    }
}

#[cfg(any(windows, target_os = "macos"))]
trait PipeStream: AsyncRead + AsyncWrite + Unpin + Send {}
#[cfg(any(windows, target_os = "macos"))]
impl<T> PipeStream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}
#[cfg(any(windows, target_os = "macos"))]
type BoxStream = Box<dyn PipeStream>;

#[cfg(any(windows, target_os = "macos"))]
async fn copy_pair(mut left: BoxStream, mut right: BoxStream, mut stop: watch::Receiver<bool>) {
    tokio::select! {
        _ = stop.changed() => {}
        result = tokio::io::copy_bidirectional(&mut left, &mut right) => {
            if let Err(error) = result {
                tracing::debug!(%error, "tool-pipe connection ended");
            }
        }
    }
}

/// Pair clients connected to one fixed Unix socket.  This is used by macOS,
/// where both the daemon and the shim use the same fixed socket endpoint.
#[cfg(target_os = "macos")]
async fn pair_unix_clients(listener: tokio::net::UnixListener, mut stop: watch::Receiver<bool>) {
    let mut pending: Option<BoxStream> = None;
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(value) => value,
                    Err(error) => {
                        tracing::warn!(%error, "tool-pipe Unix socket accept failed");
                        continue;
                    }
                };
                let stream: BoxStream = Box::new(stream);
                if let Some(other) = pending.take() {
                    tokio::spawn(copy_pair(other, stream, stop.clone()));
                } else {
                    pending = Some(stream);
                }
            }
        }
    }
}

#[cfg(windows)]
async fn start_windows_pair(
    pipe_name: &'static str,
    socket_path: PathBuf,
    stop: watch::Receiver<bool>,
) -> Result<Vec<JoinHandle<()>>> {
    use socket2::{Domain, Socket, Type};
    use tokio::net::TcpListener;

    // Tokio does not expose a separate AF_UNIX listener type on Windows, but
    // Winsock stream sockets are accepted by TcpListener's reactor just like
    // the connected AF_UNIX stream in `crate::socket`.
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)
        .context("create AF_UNIX tool-pipe listener")?;
    socket
        .set_nonblocking(true)
        .context("set tool-pipe listener nonblocking")?;
    let address = socket2::SockAddr::unix(&socket_path)
        .with_context(|| format!("create Unix socket address {}", socket_path.display()))?;
    socket
        .bind(&address)
        .with_context(|| format!("bind Unix socket {}", socket_path.display()))?;
    socket
        .listen(128)
        .context("listen on tool-pipe Unix socket")?;
    let listener = TcpListener::from_std(socket.into())
        .context("register tool-pipe Unix listener with Tokio")?;

    let (pipe_tx, mut pipe_rx) = mpsc::channel::<BoxStream>(32);
    let (socket_tx, mut socket_rx) = mpsc::channel::<BoxStream>(32);
    let pipe_task = tokio::spawn(accept_named_pipes(pipe_name, pipe_tx, stop.clone()));
    let socket_task = tokio::spawn(accept_windows_unix(listener, socket_tx, stop.clone()));
    let pair_task = tokio::spawn(async move {
        let mut stop = stop;
        let mut pipe = None;
        let mut socket = None;
        loop {
            if *stop.borrow() {
                break;
            }
            tokio::select! {
                biased;
                _ = stop.changed() => break,
                value = pipe_rx.recv(), if pipe.is_none() => {
                    pipe = value;
                }
                value = socket_rx.recv(), if socket.is_none() => {
                    socket = value;
                }
            }
            if let (Some(left), Some(right)) = (pipe.take(), socket.take()) {
                tokio::spawn(copy_pair(left, right, stop.clone()));
            }
            if pipe_rx.is_closed() && socket_rx.is_closed() {
                break;
            }
        }
    });
    Ok(vec![pipe_task, socket_task, pair_task])
}

#[cfg(windows)]
async fn accept_named_pipes(
    pipe_name: &'static str,
    sender: mpsc::Sender<BoxStream>,
    mut stop: watch::Receiver<bool>,
) {
    use tokio::net::windows::named_pipe::ServerOptions;
    loop {
        let server = match ServerOptions::new().create(pipe_name) {
            Ok(server) => server,
            Err(error) => {
                tracing::warn!(pipe = pipe_name, %error, "create tool-pipe named-pipe instance failed");
                break;
            }
        };
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            connected = server.connect() => {
                if let Err(error) = connected {
                    tracing::debug!(pipe = pipe_name, %error, "tool-pipe named-pipe connection failed");
                    continue;
                }
                if sender.send(Box::new(server)).await.is_err() {
                    break;
                }
            }
        }
    }
}

#[cfg(windows)]
async fn accept_windows_unix(
    listener: tokio::net::TcpListener,
    sender: mpsc::Sender<BoxStream>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(value) => value,
                    Err(error) => {
                        tracing::warn!(%error, "tool-pipe Unix socket accept failed");
                        continue;
                    }
                };
                if sender.send(Box::new(stream)).await.is_err() {
                    break;
                }
            }
        }
    }
}
