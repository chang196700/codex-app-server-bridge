#![cfg(unix)]

use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use std::{
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::{TcpStream, UnixListener},
    process::Command,
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, accept_async, connect_async,
    tungstenite::{Error, Message, http::StatusCode},
};

async fn echo_upstream(listener: UnixListener, offline: Arc<AtomicBool>) {
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        // Fail new handshakes only. Previously accepted streams remain usable.
        if offline.load(Ordering::Relaxed) {
            continue;
        }
        tokio::spawn(async move {
            let mut socket = accept_async(stream).await.unwrap();
            while let Some(Ok(message)) = socket.next().await {
                if message.is_close() {
                    let _ = socket.flush().await;
                    break;
                }
                socket.send(message).await.unwrap();
            }
        });
    }
}

async fn wait_ready(path: &Path, ready: bool) -> Result<String> {
    loop {
        if let Ok(bytes) = fs::read(path) {
            let status: serde_json::Value = serde_json::from_slice(&bytes)?;
            if status["ready"] == ready {
                return Ok(status["url"].as_str().context("missing bridge URL")?.into());
            }
        }
        sleep(Duration::from_millis(10)).await;
    }
}

async fn round_trip(
    socket: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
    text: &str,
) -> Result<()> {
    let message = Message::text(text.to_owned());
    socket.send(message.clone()).await?;
    assert_eq!(socket.next().await.context("connection closed")??, message);
    Ok(())
}

#[tokio::test]
async fn failed_probes_preserve_established_sessions() -> Result<()> {
    // Keep the socket path below the macOS limit even when TMPDIR is long.
    let home = tempfile::tempdir_in("/tmp")?;
    let path = home.path();
    let listener = UnixListener::bind(path.join("upstream.sock"))?;
    let offline = Arc::new(AtomicBool::new(false));
    let server = tokio::spawn(echo_upstream(listener, offline.clone()));
    let config = path.join("config.toml");
    fs::write(
        &config,
        r#"transport = "socket"
socket_path = "~/upstream.sock"
state_dir = "~/state"
poll_interval_ms = 100
"#,
    )?;
    let mut bridge = Command::new(env!("CARGO_BIN_EXE_codex-app-server-bridge"))
        .arg("--config")
        .arg(config)
        .arg("--user-home")
        .arg(path)
        .arg("run")
        .env_remove("CODEX_HOME")
        .kill_on_drop(true)
        .spawn()?;
    timeout(Duration::from_secs(15), async {
        let status = path.join("state/status.json");
        let url = wait_ready(&status, true).await?;
        let (mut existing, _) = connect_async(&url).await?;
        round_trip(&mut existing, "before outage").await?;

        offline.store(true, Ordering::Relaxed);
        wait_ready(&status, false).await?;
        assert!(matches!(
            connect_async(&url).await,
            Err(Error::Http(response)) if response.status() == StatusCode::SERVICE_UNAVAILABLE
        ));
        round_trip(&mut existing, "during outage").await?;

        offline.store(false, Ordering::Relaxed);
        wait_ready(&status, true).await?;
        let (mut fresh, _) = connect_async(&url).await?;
        round_trip(&mut fresh, "new session").await?;
        round_trip(&mut existing, "after recovery").await?;
        fs::write(
            path.join("state/stop.request"),
            bridge.id().unwrap().to_string(),
        )?;
        assert!(bridge.wait().await?.success());
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    server.abort();
    Ok(())
}
