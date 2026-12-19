use std::fs::File;
use std::io::{Error, Result};
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{OwnedRwLockWriteGuard, RwLock};

pub type Gate = Arc<RwLock<()>>;

pub trait Service: Send + Sync + 'static {
    fn gate(&self) -> Gate;
    fn save(&self) -> impl Future<Output = Result<Vec<u8>>> + Send;
    fn load(&self, bytes: Vec<u8>) -> impl Future<Output = Result<()>> + Send;
    fn drain(&self) {}
}

const ROOT: &str = "/run/map";

struct Control<S> {
    service: S,
    name: String,
    paused: Option<OwnedRwLockWriteGuard<()>>,
    lease: File,
}

impl<S: Service> Control<S> {
    fn start(&mut self) -> Result<()> {
        if std::fs::read_to_string(Path::new(ROOT).join("active"))? != self.name {
            return Err(Error::other("not the active instance"));
        }
        self.lease.try_lock().map_err(Error::other)?;
        self.paused.take();
        tracing::info!(instance = %self.name, "acquired writer");
        Ok(())
    }

    async fn request(&mut self, stream: &mut UnixStream) -> Result<()> {
        let mut reader = BufReader::new(&mut *stream);
        let mut command = String::new();
        reader.read_line(&mut command).await?;
        let mut reply = Vec::new();
        match command.trim() {
            "freeze" if self.paused.is_none() => {
                let Ok(guard) = self.service.gate().try_write_owned() else {
                    return stream.write_all(b"busy\n").await;
                };
                reply = self.service.save().await?;
                self.lease.unlock()?;
                self.paused = Some(guard);
                tracing::info!(instance = %self.name, "released writer");
            }
            "load" if self.paused.is_some() => {
                let mut bytes = Vec::new();
                reader.read_to_end(&mut bytes).await?;
                self.service.load(bytes).await?;
            }
            "start" if self.paused.is_some() => self.start()?,
            "drain" if self.paused.is_some() => self.service.drain(),
            "ping" | "start" => (),
            _ => return Err(Error::other("invalid transition")),
        }
        stream.write_all(b"ok\n").await?;
        stream.write_all(&reply).await
    }
}

pub async fn listen(service: impl Service) -> Result<()> {
    let Ok(name) = std::env::var("MAP_INSTANCE") else {
        return Ok(());
    };
    let root = Path::new(ROOT);
    let path = root.join(format!("{name}.sock"));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(path)?;
    let mut control = Control {
        paused: Some(service.gate().write_owned().await),
        service,
        name,
        lease: File::options()
            .create(true)
            .append(true)
            .open(root.join("writer"))?,
    };
    if std::fs::read_to_string(root.join("active"))? == control.name {
        control.start()?;
    }
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.expect("map control socket");
            if let Err(error) = control.request(&mut stream).await {
                tracing::error!(%error, "map handoff failed");
                let _ = stream.write_all(b"failed\n").await;
            }
        }
    });
    Ok(())
}
