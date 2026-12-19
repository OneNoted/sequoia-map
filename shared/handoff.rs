use std::io::{Error, Result};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{OwnedRwLockWriteGuard, RwLock};

pub type Gate = Arc<RwLock<()>>;

pub trait Service: Send + Sync + 'static {
    type Lease: Send;
    fn gate(&self) -> Gate;
    fn acquire(&self) -> impl Future<Output = Result<Self::Lease>> + Send;
    fn recover(&self) -> impl Future<Output = Result<()>> + Send;
    fn legacy(&self) -> impl Future<Output = Result<()>> + Send;
    fn save(&self) -> impl Future<Output = Result<Vec<u8>>> + Send;
    fn load(&self, bytes: Vec<u8>) -> impl Future<Output = Result<()>> + Send;
    fn drain(&self, _draining: bool) {}
}

const ROOT: &str = "/run/map";

struct Control<S: Service> {
    service: S,
    name: String,
    paused: Option<OwnedRwLockWriteGuard<()>>,
    lease: Option<S::Lease>,
    loaded: bool,
}

impl<S: Service> Control<S> {
    fn active(&self) -> Result<bool> {
        Ok(!Path::new(ROOT).join("staging").exists()
            && std::fs::read_to_string(Path::new(ROOT).join("active"))? == self.name)
    }

    async fn take(&mut self) -> Result<()> {
        let lease = self.service.acquire().await?;
        if !self.loaded {
            self.service.recover().await?;
        }
        self.lease = Some(lease);
        Ok(())
    }

    async fn start(&mut self) -> Result<()> {
        if !self.active()? {
            return Err(Error::other("not the active instance"));
        }
        if self.lease.is_none() {
            self.take().await?;
            if !self.active()? {
                self.lease.take();
                return Err(Error::other("ownership changed"));
            }
        }
        self.service.drain(false);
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
                self.lease.take();
                self.paused = Some(guard);
                self.loaded = true;
                tracing::info!(instance = %self.name, "released writer");
            }
            "load" if self.paused.is_some() => {
                let mut bytes = Vec::new();
                reader.read_to_end(&mut bytes).await?;
                self.loaded = false;
                let bootstrap = bytes.starts_with(b"bootstrap\n");
                self.service.load(bytes).await?;
                self.loaded = !bootstrap;
            }
            "take" if self.paused.is_some() && self.lease.is_none() => self.take().await?,
            "cancel" if self.paused.is_some() => {
                self.lease.take();
            }
            "cancel" => reply = b"live".to_vec(),
            "recover" if self.paused.is_some() => {
                self.loaded = false;
                self.start().await?;
            }
            "start" if self.paused.is_some() => self.start().await?,
            "drain" if self.paused.is_some() => self.service.drain(true),
            "legacy" if self.paused.is_some() && !self.active()? => self.service.legacy().await?,
            "status" if self.paused.is_some() => return stream.write_all(b"paused\n").await,
            "ping" | "status" | "start" => (),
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
        lease: None,
        loaded: false,
    };
    if control.active()? {
        control.start().await?;
    }
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.expect("map control socket");
            match tokio::time::timeout(Duration::from_secs(3), control.request(&mut stream)).await {
                Ok(Ok(())) => continue,
                Ok(Err(error)) => tracing::error!(%error, "map handoff failed"),
                Err(_) => tracing::error!("map handoff timed out"),
            }
            let _ = stream.try_write(b"failed\n");
        }
    });
    Ok(())
}
