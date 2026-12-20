use std::{
    fs::File,
    os::fd::AsRawFd,
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, Result};
use clippr_core::{
    ipc::{Event, Request, Response},
    paths,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{broadcast, mpsc, oneshot},
};

use crate::Message;

pub struct Socket {
    pub listener: Option<UnixListener>,
    path: PathBuf,
    _lock: File,
}
impl Socket {
    pub fn bind() -> Result<Self> {
        let path = paths::socket_path();
        std::fs::create_dir_all(path.parent().context("socket has no parent")?)?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("sock.lock"))?;
        anyhow::ensure!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
            "another clipprd holds the socket lock"
        );
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        Ok(Self {
            listener: Some(listener),
            path,
            _lock: lock,
        })
    }
}
impl Drop for Socket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub async fn serve(
    listener: UnixListener,
    tx: mpsc::Sender<Message>,
    events: broadcast::Sender<Event>,
) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            break;
        };
        let tx = tx.clone();
        let events = events.subscribe();
        tokio::spawn(async move {
            if let Err(e) = connection(stream, tx, events).await {
                tracing::debug!(error = %e, "IPC client disconnected");
            }
        });
    }
}

async fn send<W: tokio::io::AsyncWrite + Unpin>(writer: &mut W, response: &Response) -> Result<()> {
    let mut bytes = serde_json::to_vec(response)?;
    bytes.push(b'\n');
    tokio::time::timeout(Duration::from_secs(10), writer.write_all(&bytes)).await??;
    Ok(())
}

async fn connection(
    stream: UnixStream,
    tx: mpsc::Sender<Message>,
    mut events: broadcast::Receiver<Event>,
) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        let request = match serde_json::from_str::<Request>(&line) {
            Ok(req) => req,
            Err(e) => {
                send(
                    &mut writer,
                    &Response::Error {
                        message: e.to_string(),
                    },
                )
                .await?;
                continue;
            }
        };
        let subscribe = request == Request::Subscribe;
        let quit = request == Request::Quit;
        if quit {
            tracing::info!("IPC client requested recorder shutdown");
        }
        let (reply, response) = oneshot::channel();
        tx.send(Message::Request(Box::new(request), reply)).await?;
        send(&mut writer, &response.await?).await?;
        if quit {
            let _ = tx.send(Message::Shutdown("IPC quit")).await;
            return Ok(());
        }
        if subscribe {
            let mut byte = [0];
            loop {
                tokio::select! {
                    event = events.recv() => match event {
                        Ok(event) => send(&mut writer, &Response::Event { event }).await?,
                        // A slow subscriber must reconnect for a fresh status instead of
                        // retaining an unbounded backlog or silently losing saved events.
                        Err(_) => return Ok(()),
                    },
                    _ = reader.read(&mut byte) => return Ok(()),
                }
            }
        }
    }
}


