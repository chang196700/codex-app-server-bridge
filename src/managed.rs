//! Supervise one bridge-owned app-server, using Codex's native WebSocket over
//! Unix socket listener. Unlike stdio, this supports independent client sessions.

use crate::{codex_path, config, config::Settings, socket, tools_pipe};
use anyhow::{Context, Result, bail};
use fs2::FileExt;
use std::{
    fs::OpenOptions,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    sync::watch,
    task::JoinHandle,
    time::{sleep, timeout},
};

pub const SOCKET_FILE: &str = "codex-app-server-managed.sock";

pub fn socket_path(user_home: &Path) -> PathBuf {
    tools_pipe::directory(user_home).join(SOCKET_FILE)
}

pub struct Handle {
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl Handle {
    pub async fn shutdown(mut self) -> Result<()> {
        self.stop.send_replace(true);
        if let Some(task) = self.task.take() {
            task.await
                .context("managed app-server supervisor panicked")?;
        }
        Ok(())
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // Let the supervisor stop and reap the child, including early-return
        // paths during bridge startup. Do not abort it during child cleanup.
        self.stop.send_replace(true);
    }
}

pub async fn start(settings: Arc<Settings>) -> Result<Handle> {
    let directory = tools_pipe::directory(&settings.user_home);
    config::private_dir(&directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(&directory)?.permissions().mode() & 0o077 != 0 {
            bail!("managed app-server directory must have mode 0700");
        }
    }
    // The socket is fixed per home, even when separate bridge configurations
    // choose different state directories. Never start two owners for it.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join("managed.lock"))?;
    lock.try_lock_exclusive()
        .context("another bridge already manages this user's app-server")?;
    let path = socket_path(&settings.user_home);
    if matches!(
        timeout(Duration::from_secs(1), socket::connect(&path)).await,
        Ok(Ok(_))
    ) {
        bail!(
            "managed app-server socket is already in use: {}",
            path.display()
        );
    }
    let executable =
        codex_path::resolve(settings.config.codex_path.as_deref(), &settings.user_home)?;
    let child = spawn_process(&settings, &executable)?;
    let (stop, mut stopping) = watch::channel(false);
    let task = tokio::spawn(async move {
        let _lock = lock;
        let mut current = Some(child);
        let mut retry = Duration::from_secs(1);
        loop {
            if *stopping.borrow() {
                break;
            }
            if let Some(child) = current.as_mut() {
                tokio::select! {
                    biased;
                    _ = stopping.changed() => break,
                    result = child.wait() => {
                        tracing::warn!(?result, "managed Codex app-server exited; will restart");
                    }
                }
                current = None;
            }
            tokio::select! {
                biased;
                _ = stopping.changed() => break,
                _ = sleep(retry) => {}
            }
            match spawn_process(&settings, &executable) {
                Ok(child) => current = Some(child),
                Err(error) => tracing::warn!(%error, "could not restart managed app-server"),
            }
            retry = (retry * 2).min(Duration::from_secs(30));
        }
        if let Some(mut child) = current {
            stop_child(&mut child).await;
        }
    });
    Ok(Handle {
        stop,
        task: Some(task),
    })
}

pub async fn connect(user_home: &Path) -> std::io::Result<socket::Stream> {
    socket::connect(&socket_path(user_home)).await
}

async fn stop_child(child: &mut Child) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

fn spawn_process(settings: &Settings, executable: &Path) -> Result<Child> {
    config::private_dir(&settings.codex_home)
        .context("create Codex home for managed app-server")?;

    let mut command = Command::new(executable);
    if let Some(directory) = executable.parent() {
        let mut paths = vec![directory.to_path_buf()];
        if let Some(path) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&path));
        }
        command.env(
            "PATH",
            std::env::join_paths(paths).context("prepare managed app-server PATH")?,
        );
    }
    command
        .args(["app-server", "--listen"])
        .arg(format!(
            "unix://{}",
            socket_path(&settings.user_home).display()
        ))
        .env("CODEX_HOME", &settings.codex_home)
        .env("HOME", &settings.user_home)
        .env_remove("CODEX_APP_SERVER_WS_URL")
        .current_dir(&settings.user_home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    if settings.config.shim_bin {
        let shim_path =
            settings
                .user_home
                .join(".codex-app-server-bridge")
                .join(if cfg!(windows) {
                    "codex-shim.exe"
                } else {
                    "codex-shim"
                });
        command.env("CODEX_CLI_PATH", shim_path);
    }
    if settings.config.codex_app_pipes_proxy {
        if cfg!(target_os = "linux") {
            tracing::warn!(
                "codex app tool pipe proxy is unsupported on Linux; managed app-server will start without pipe overrides"
            );
        } else {
            let browser = tools_pipe::browser_daemon_endpoint(&settings.user_home);
            command.env("CODEX_APP_TOOLS_PIPE_PATH", browser);
            #[cfg(any(windows, target_os = "macos"))]
            {
                let computer = tools_pipe::computer_daemon_endpoint(&settings.user_home);
                let computer = toml::Value::String(computer.to_string_lossy().into_owned());
                let computer =
                    format!("mcp_servers.node_repl.env.SKY_CUA_NATIVE_PIPE_DIRECTORY={computer}");
                let enabled = "mcp_servers.node_repl.env.SKY_CUA_NATIVE_PIPE=\"1\"";
                command.args(["-c", enabled, "-c"]).arg(computer);
            }
        }
    }
    #[cfg(windows)]
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    tracing::info!(codex = %executable.display(), codex_home = %settings.codex_home.display(), "starting managed Codex app-server");
    command.spawn().with_context(|| {
        format!(
            "launch {} app-server --listen unix://PATH",
            executable.display()
        )
    })
}
