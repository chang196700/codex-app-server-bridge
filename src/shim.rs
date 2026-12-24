//! The optional `codex-shim` executable.
//!
//! The bridge binary is copied (or linked) to `codex-shim`.  ChatGPT invokes
//! that path as if it were the Codex CLI.  Ordinary commands are delegated to
//! the real CLI. App-server stdio clients speak JSONL; the shim converts their
//! messages to/from WebSocket over proxy stdio or the managed Unix socket.

use crate::config::Settings;
use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
#[cfg(any(windows, target_os = "macos"))]
use std::io;
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio_tungstenite::tungstenite::Message;

const SHIM_NAME: &str = "codex-shim";
#[cfg(any(windows, target_os = "macos"))]
const BROWSER_SOCKET: &str = "codex-browser-use.sock";
#[cfg(any(windows, target_os = "macos"))]
const COMPUTER_SOCKET: &str = "codex-computer-use.sock";

/// Materialize the stable shim next to the bridge configuration. Unix uses a
/// symlink so replacing the bridge binary automatically updates the shim;
/// Windows refreshes a regular copy because creating symlinks commonly needs
/// an elevated privilege.
pub fn ensure_shim(user_home: &Path, config_path: &Path) -> Result<PathBuf> {
    let directory = user_home.join(".codex-app-server-bridge");
    crate::config::private_dir(&directory)
        .with_context(|| format!("create shim directory {}", directory.display()))?;
    let config_path = config_path
        .to_str()
        .context("bridge configuration path is not valid UTF-8")?;
    crate::write_atomic(
        &directory.join("shim-config-path"),
        format!("{config_path}\n").as_bytes(),
    )?;
    let target = directory.join(if cfg!(windows) {
        "codex-shim.exe"
    } else {
        "codex-shim"
    });
    let source = std::env::current_exe().context("resolve the running bridge executable")?;
    if target == source {
        bail!(
            "bridge executable path collides with codex-shim path: {}",
            target.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        match std::fs::symlink_metadata(&target) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let points_to_source = std::fs::canonicalize(&target)
                    .ok()
                    .zip(source.canonicalize().ok())
                    .is_some_and(|(left, right)| left == right);
                if !points_to_source {
                    std::fs::remove_file(&target)
                        .with_context(|| format!("replace stale shim {}", target.display()))?;
                    symlink(&source, &target)
                        .with_context(|| format!("create shim {}", target.display()))?;
                }
            }
            Ok(metadata) if metadata.is_file() => {
                std::fs::remove_file(&target)
                    .with_context(|| format!("replace stale shim {}", target.display()))?;
                symlink(&source, &target)
                    .with_context(|| format!("create shim {}", target.display()))?;
            }
            Ok(_) => bail!(
                "codex-shim path is not a regular file or symlink: {}",
                target.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                symlink(&source, &target)
                    .with_context(|| format!("create shim {}", target.display()))?;
            }
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", target.display()));
            }
        }
    }
    #[cfg(windows)]
    {
        let temporary = directory.join(format!(".codex-shim-{}.tmp", std::process::id()));
        let _ = std::fs::remove_file(&temporary);
        std::fs::copy(&source, &temporary)
            .with_context(|| format!("copy bridge executable to {}", temporary.display()))?;
        if let Err(error) = std::fs::rename(&temporary, &target) {
            let _ = std::fs::remove_file(&target);
            std::fs::rename(&temporary, &target)
                .with_context(|| format!("replace shim {} after {error}", target.display()))?;
        }
    }
    Ok(target)
}

/// Return whether this process was launched through the optional shim name.
pub fn invoked_as_shim() -> bool {
    std::env::args_os()
        .next()
        .as_deref()
        .map(Path::new)
        .and_then(|path| path.file_stem())
        .is_some_and(|name| name.eq_ignore_ascii_case(OsStr::new(SHIM_NAME)))
}

/// Dispatch a shim invocation and return the child's process exit code.
///
/// The return value is `None` for normal bridge invocations.  `main` can call
/// this before Clap parsing; doing so is important because Codex's arguments
/// are deliberately not parsed by the bridge.
pub fn dispatch_if_shim() -> Result<Option<i32>> {
    if !invoked_as_shim() {
        return Ok(None);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("create codex-shim runtime")?;
    let result = runtime.block_on(dispatch());
    runtime.shutdown_background();
    result
}

async fn dispatch() -> Result<Option<i32>> {
    let argv: Vec<OsString> = std::env::args_os().collect();
    let args = argv.iter().skip(1).cloned().collect::<Vec<_>>();
    let home = dirs::home_dir().context("cannot determine the user home for codex-shim")?;
    let config_path = config_path_from_args(&args, &home);
    let (config, raw_config) = load_config(Some(config_path.as_path()));
    let mut settings =
        Settings::from_config(config.clone().unwrap_or_default(), None, None, None, true)?;
    let real = resolve_real_codex(Some(&settings.config), &settings.user_home)?;
    settings.config.codex_path = Some(real.clone());

    if is_app_server_stdio(&args) {
        let codex_raw_config = load_raw_codex_config(&home, Some(&settings.codex_home));
        return run_app_server(&settings, raw_config.as_ref(), codex_raw_config.as_ref()).await;
    }

    let status = Command::new(&real)
        .args(args)
        .env("CODEX_CLI_PATH", &real)
        .status()
        .with_context(|| format!("launch Codex through {}", real.display()))?;
    Ok(Some(exit_code(status)))
}

fn exit_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        128 + status.signal().unwrap_or(1)
    }
    #[cfg(not(unix))]
    {
        1
    }
}

fn config_path_from_args(args: &[OsString], home: &Path) -> PathBuf {
    for (index, arg) in args.iter().enumerate() {
        if arg == "--config"
            && let Some(value) = args.get(index + 1)
        {
            let candidate = PathBuf::from(value);
            // Codex uses `--config` for a temporary `key=value` setting,
            // whereas the bridge uses it for a TOML path.  Only accept an
            // existing file here; otherwise keep using the bridge/service
            // configuration rather than trying to read `key=value`.
            if !value.to_string_lossy().contains('=') && candidate.is_file() {
                return candidate;
            }
        }
        if let Some(value) = arg
            .to_str()
            .and_then(|value| value.strip_prefix("--config="))
        {
            let candidate = PathBuf::from(value);
            if !value.contains('=') && candidate.is_file() {
                return candidate;
            }
        }
    }
    let shim_config = std::env::args_os()
        .next()
        .map(PathBuf::from)
        .and_then(|path| path.parent().map(|parent| parent.join("shim-config-path")))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| home.join(".codex-app-server-bridge/shim-config-path"));
    if let Ok(path) = std::fs::read_to_string(shim_config) {
        let path = path.trim();
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    let service_path = home.join(".codex-app-server-bridge/service.toml");
    if let Ok(text) = std::fs::read_to_string(service_path)
        && let Ok(value) = toml::from_str::<toml::Value>(&text)
        && let Some(path) = value.get("config_path").and_then(toml::Value::as_str)
    {
        return PathBuf::from(path);
    }
    home.join(".codex-app-server-bridge/config.toml")
}

fn load_config(path: Option<&Path>) -> (Option<crate::config::Config>, Option<toml::Value>) {
    let Some(path) = path else {
        return (None, None);
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return (None, None);
    };
    let Ok(raw) = toml::from_str::<toml::Value>(&text) else {
        return (None, None);
    };
    let config = raw.clone().try_into().ok();
    (config, Some(raw))
}

fn load_raw_codex_config(home: &Path, configured_home: Option<&Path>) -> Option<toml::Value> {
    let codex_home = configured_home
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("CODEX_HOME").map(PathBuf::from))
        .unwrap_or_else(|| home.join(".codex"));
    let path = codex_home.join("config.toml");
    let text = std::fs::read_to_string(path).ok()?;
    toml::from_str(&text).ok()
}

fn resolve_real_codex(config: Option<&crate::config::Config>, home: &Path) -> Result<PathBuf> {
    let shim = std::env::current_exe().ok();
    if let Some(path) = config.and_then(|config| config.codex_path.as_deref()) {
        let resolved = resolve_candidate(path)?;
        if !same_file(&resolved, shim.as_deref()) {
            return Ok(resolved);
        }
    }

    // A service installation records the resolved Codex path in the normalized
    // config.  Read that path as a fallback when the regular config was absent
    // or could not be parsed.
    if let Ok(text) = std::fs::read_to_string(home.join(".codex-app-server-bridge/service.toml"))
        && let Ok(service) = toml::from_str::<toml::Value>(&text)
        && let Some(value) = service.get("codex_path").and_then(toml::Value::as_str)
    {
        let resolved = resolve_candidate(Path::new(value))?;
        if !same_file(&resolved, shim.as_deref()) {
            return Ok(resolved);
        }
    }

    // `codex_path::resolve` may see codex-shim first in PATH.  Resolve each
    // candidate and reject that exact path before trying the next one.
    let path_directories = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|value| std::env::split_paths(&value).collect::<Vec<_>>());
    let names = if cfg!(windows) {
        ["codex.exe", "codex.cmd", "codex"].as_slice()
    } else {
        ["codex"].as_slice()
    };
    for directory in path_directories {
        for name in names {
            let candidate = directory.join(name);
            if let Ok(resolved) = resolve_candidate(&candidate)
                && !same_file(&resolved, shim.as_deref())
            {
                return Ok(resolved);
            }
        }
    }
    crate::codex_path::resolve(None, home).and_then(|path| {
        if same_file(&path, shim.as_deref()) {
            bail!("codex-shim resolved to itself; set codex_path to the real Codex executable")
        }
        Ok(path)
    })
}

fn resolve_candidate(path: &Path) -> Result<PathBuf> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let path = path
        .canonicalize()
        .with_context(|| format!("cannot resolve Codex executable {}", path.display()))?;
    let metadata = std::fs::metadata(&path)?;
    if !metadata.is_file() {
        bail!("Codex executable is not a regular file: {}", path.display())
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            bail!("Codex executable is not executable: {}", path.display())
        }
    }
    Ok(path)
}

fn same_file(left: &Path, right: Option<&Path>) -> bool {
    let Some(right) = right else { return false };
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

fn is_app_server_stdio(args: &[OsString]) -> bool {
    let Some(app_server) = app_server_subcommand(args) else {
        return false;
    };
    // `app-server proxy`, `app-server daemon ...`, and other positional
    // subcommands belong to the real CLI.  Options may appear before those
    // subcommands, so inspect the whole tail instead of only its first token.
    let mut index = app_server + 1;
    while index < args.len() {
        let Some(value) = args[index].to_str() else {
            return false;
        };
        match value {
            "--stdio" => index += 1,
            "-h" | "--help" | "-V" | "--version" => return false,
            "--listen" => {
                let Some(listen) = args.get(index + 1).and_then(|arg| arg.to_str()) else {
                    return false;
                };
                if !(listen.eq_ignore_ascii_case("stdio://") || listen == "stdio") {
                    return false;
                }
                index += 2;
            }
            value if value.starts_with("--listen=") => {
                let value = value.trim_start_matches("--listen=");
                if !(value.eq_ignore_ascii_case("stdio://") || value == "stdio") {
                    return false;
                }
                index += 1;
            }
            value if takes_option_value(value) => {
                if args.get(index + 1).is_none() {
                    return false;
                }
                index += 2;
            }
            value if value.starts_with('-') => {
                if let Some(next) = args.get(index + 1).and_then(|arg| arg.to_str())
                    && !next.starts_with('-')
                {
                    if is_app_server_tool_subcommand(next) {
                        return false;
                    }
                    index += 2;
                } else {
                    index += 1;
                }
            }
            _ => return false,
        }
    }
    true
}

fn app_server_subcommand(args: &[OsString]) -> Option<usize> {
    let mut index = 0;
    while index < args.len() {
        let value = args[index].to_str()?;
        if value == "--" {
            return None;
        }
        if !value.starts_with('-') {
            return (value == "app-server").then_some(index);
        }
        if takes_option_value(value) {
            index += 2;
        } else {
            index += 1;
        }
    }
    None
}

fn takes_option_value(value: &str) -> bool {
    matches!(
        value,
        "-c" | "--config"
            | "--profile"
            | "--cd"
            | "--add-dir"
            | "--model"
            | "--sandbox"
            | "--ask-for-approval"
            | "--color"
            | "--log-dir"
            | "--listen"
            | "--enable"
            | "--disable"
            | "--code-mode-host"
            | "--ws-auth"
    )
}

fn is_app_server_tool_subcommand(value: &str) -> bool {
    matches!(
        value,
        "proxy" | "daemon" | "generate-ts" | "generate-json-schema" | "help"
    )
}

async fn run_app_server(
    settings: &Settings,
    raw_config: Option<&toml::Value>,
    codex_raw_config: Option<&toml::Value>,
) -> Result<Option<i32>> {
    // JoinSet aborts forwarding on every exit path, including handshake errors.
    let mut forwards = tokio::task::JoinSet::<Result<()>>::new();
    #[cfg(any(windows, target_os = "macos"))]
    if settings.config.codex_app_pipes_proxy {
        if let Some(path) = std::env::var_os("CODEX_APP_TOOLS_PIPE_PATH") {
            forwards.spawn(forward_pipe(
                PathBuf::from(path),
                socket_path(&settings.user_home, BROWSER_SOCKET),
            ));
        }
        if let Some(path) = native_pipe_path(raw_config, codex_raw_config) {
            forwards.spawn(forward_pipe(
                path,
                socket_path(&settings.user_home, COMPUTER_SOCKET),
            ));
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (raw_config, codex_raw_config, &mut forwards);
        if settings.config.codex_app_pipes_proxy {
            eprintln!("codex-shim: tool-pipe forwarding is unsupported on this operating system");
        }
    }

    // `app-server proxy` forwards HTTP/WebSocket bytes, never JSONL. Complete
    // its HTTP upgrade here, then expose JSONL alone on the desktop's stdio.
    let websocket = crate::bridge::upstream(
        settings,
        &settings.config.websocket,
        Duration::from_millis(settings.config.websocket.connect_timeout_ms),
    )
    .await?;
    let (mut write, mut read) = websocket.split();
    let max_message_size = settings.config.websocket.max_message_size;
    let mut input = BufReader::new(tokio::io::stdin());
    let mut output = tokio::io::stdout();
    let outgoing = async {
        loop {
            let mut line = Vec::new();
            let mut bounded = (&mut input).take((max_message_size as u64).saturating_add(2));
            if bounded.read_until(b'\n', &mut line).await? == 0 {
                return Ok::<_, anyhow::Error>(());
            }
            if line.last() == Some(&b'\n') {
                line.pop();
            }
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.len() > max_message_size {
                bail!("JSONL request exceeds max_message_size");
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let json = compact_json(&line)?;
            write.send(Message::Text(json.into())).await?;
        }
    };
    let incoming = async {
        while let Some(message) = read.next().await {
            let message = message?;
            let json = match message {
                Message::Text(text) => compact_json(text.as_bytes())?,
                Message::Binary(_) => bail!("expected a JSON text message from app-server"),
                Message::Close(_) => break,
                // Tungstenite handles Ping/Pong; control frames never enter JSONL.
                Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => continue,
            };
            output.write_all(json.as_bytes()).await?;
            output.write_all(b"\n").await?;
            output.flush().await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let result = tokio::select! {
        result = outgoing => result,
        result = incoming => result,
    };
    let _ = tokio::time::timeout(Duration::from_secs(1), write.close()).await;
    forwards.abort_all();
    result?;
    Ok(Some(0))
}

fn compact_json(bytes: &[u8]) -> Result<String> {
    // RawValue validates JSON while retaining numeric IDs verbatim, including
    // integers beyond f64 precision. Strip only whitespace outside strings.
    serde_json::from_slice::<&serde_json::value::RawValue>(bytes)
        .context("app-server message is not valid JSON")?;
    let text = std::str::from_utf8(bytes)?;
    let mut quoted = false;
    let mut escaped = false;
    Ok(text
        .chars()
        .filter(|&character| {
            if escaped {
                escaped = false;
            } else if quoted && character == '\\' {
                escaped = true;
            } else if character == '"' {
                quoted = !quoted;
            } else if !quoted && character.is_ascii_whitespace() {
                return false;
            }
            true
        })
        .collect())
}

#[cfg(any(windows, target_os = "macos"))]
fn socket_path(home: &Path, name: &str) -> PathBuf {
    crate::tools_pipe::directory(home).join(name)
}

#[cfg(any(windows, target_os = "macos"))]
fn native_pipe_path(
    bridge_raw: Option<&toml::Value>,
    codex_raw: Option<&toml::Value>,
) -> Option<PathBuf> {
    // A Desktop process can rotate its native pipe between sessions. Prefer
    // the current process environment and use the persisted Codex config as a
    // fallback for launchers that do not inherit that variable.
    if let Some(path) = std::env::var_os("SKY_CUA_NATIVE_PIPE_DIRECTORY") {
        return Some(PathBuf::from(path));
    }
    // The value is normally configured in
    // `[mcp_servers.node_repl.env]`.  The raw TOML is used here because the
    // bridge's Config intentionally rejects Codex's unrelated tables.

    [codex_raw, bridge_raw]
        .into_iter()
        .flatten()
        .find_map(|raw| {
            raw.get("mcp_servers")
                .and_then(|value| value.get("node_repl"))
                .and_then(|value| value.get("env"))
                .and_then(|value| value.get("SKY_CUA_NATIVE_PIPE_DIRECTORY"))
                .and_then(toml::Value::as_str)
                .map(PathBuf::from)
        })
}

#[cfg(target_os = "macos")]
type Source = tokio::net::UnixStream;
#[cfg(windows)]
type Source = tokio::net::windows::named_pipe::NamedPipeClient;

#[cfg(any(windows, target_os = "macos"))]
async fn forward_pipe(source_path: PathBuf, destination_path: PathBuf) -> Result<()> {
    loop {
        let source = connect_source(&source_path).await;
        let destination = crate::socket::connect(&destination_path).await;
        match (source, destination) {
            (Ok(source), Ok(destination)) => {
                let _ = copy_bidirectional(source, destination).await;
                return Ok(());
            }
            (Err(source), Err(destination)) => {
                tracing::debug!(
                    source = %source,
                    destination = %destination,
                    "waiting for Codex app pipe endpoints"
                );
            }
            (Err(error), Ok(_)) | (Ok(_), Err(error)) => {
                tracing::debug!(%error, "waiting for Codex app pipe endpoint");
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[cfg(any(windows, target_os = "macos"))]
async fn connect_source(path: &Path) -> io::Result<Source> {
    #[cfg(unix)]
    {
        tokio::net::UnixStream::connect(path).await
    }
    #[cfg(windows)]
    {
        tokio::net::windows::named_pipe::ClientOptions::new().open(path)
    }
}

#[cfg(any(windows, target_os = "macos"))]
async fn copy_bidirectional<A, B>(left: A, right: B) -> io::Result<()>
where
    A: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    B: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut left_read, mut left_write) = tokio::io::split(left);
    let (mut right_read, mut right_write) = tokio::io::split(right);
    tokio::try_join!(
        tokio::io::copy(&mut left_read, &mut right_write),
        tokio::io::copy(&mut right_read, &mut left_write),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_vscode_stdio_but_delegate_cli_tools() {
        for (command, expected) in [
            (
                "-c features.code_mode_host=true -c features.windows_sandbox_service=true app-server --analytics-default-enabled",
                true,
            ),
            ("app-server --listen stdio://", true),
            ("app-server proxy", false),
            ("app-server daemon start", false),
            ("app-server --listen unix://", false),
            ("app-server --help", false),
        ] {
            let args: Vec<_> = command.split_whitespace().map(OsString::from).collect();
            assert_eq!(is_app_server_stdio(&args), expected, "{command}");
        }
    }

    #[test]
    fn compact_preserves_id_and_string_whitespace() {
        assert_eq!(
            compact_json(
                br#"{ "id": 9007199254740993,
        "value": "a b" }"#
            )
            .unwrap(),
            r#"{"id":9007199254740993,"value":"a b"}"#
        );
        assert!(compact_json(b"{").is_err());
    }
}
