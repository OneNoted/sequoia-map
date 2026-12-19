use std::fs;
use std::io::{Error, ErrorKind, Result, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, OwnedRwLockWriteGuard, RwLock};
use tokio::time::{Instant, interval, timeout};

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
const COMMAND: Duration = Duration::from_secs(3);
const OFFER: Duration = Duration::from_secs(4);
const FREEZE: Duration = Duration::from_secs(8);

struct Control<S: Service> {
    service: S,
    name: String,
    offer: PathBuf,
    paused: Option<OwnedRwLockWriteGuard<()>>,
    lease: Option<S::Lease>,
    deadline: Instant,
    loaded: bool,
}

impl<S: Service> Control<S> {
    fn active(&self) -> Result<bool> {
        Ok(!Path::new(ROOT).join("staging").try_exists()?
            && fs::read_to_string(Path::new(ROOT).join("active"))? == self.name)
    }

    async fn acquire(&mut self) -> Result<()> {
        let lease = self.service.acquire().await?;
        if !self.loaded {
            self.service.recover().await?;
            self.loaded = true;
        }
        self.lease = Some(lease);
        Ok(())
    }

    async fn start(&mut self) -> Result<()> {
        if !self.active()? {
            return Err(Error::other("not the active instance"));
        }
        if self.lease.is_none() {
            self.acquire().await?;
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

    fn withdraw(&mut self) -> Result<()> {
        match fs::remove_file(&self.offer) {
            Ok(()) => (),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        if !self.active()? {
            self.lease.take();
        }
        Ok(())
    }

    async fn heal(&mut self) -> Result<()> {
        if self.paused.is_none() {
            return Ok(());
        }
        if self.lease.is_some() && Instant::now() >= self.deadline {
            self.withdraw()?;
        }
        if (self.lease.is_some() || Instant::now() >= self.deadline) && self.active()? {
            self.start().await?;
        }
        Ok(())
    }

    async fn apply(&mut self, action: &str, body: Vec<u8>) -> Result<Vec<u8>> {
        let mut reply = b"ok\n".to_vec();
        match action {
            "freeze" if self.paused.is_none() => {
                let Ok(guard) = self.service.gate().try_write_owned() else {
                    return Ok(b"busy\n".to_vec());
                };
                reply.extend(self.service.save().await?);
                self.deadline = Instant::now() + FREEZE;
                self.lease.take();
                self.paused = Some(guard);
                self.loaded = true;
                tracing::info!(instance = %self.name, "released writer");
            }
            "load" if self.paused.is_some() && self.lease.is_none() && !self.active()? => {
                self.loaded = false;
                let bootstrap = body.starts_with(b"bootstrap\n");
                self.service.load(body).await?;
                self.loaded = !bootstrap;
            }
            "take" if self.paused.is_some() && self.lease.is_none() && !self.active()? => {
                self.deadline = Instant::now() + OFFER;
                self.acquire().await?;
                let mut file = fs::File::create(&self.offer)?;
                file.write_all(self.name.as_bytes())?;
                file.sync_all()?;
            }
            "cancel" if self.paused.is_some() => self.withdraw()?,
            "start" if self.paused.is_some() => self.start().await?,
            "drain" if self.paused.is_some() => self.service.drain(true),
            "legacy" if self.paused.is_some() && !self.active()? => {
                self.loaded = false;
                self.service.legacy().await?;
            }
            "status" if self.paused.is_some() => return Ok(b"paused\n".to_vec()),
            "ping" | "status" | "start" => (),
            _ => return Err(Error::other("invalid transition")),
        }
        Ok(reply)
    }
}

async fn request<S: Service>(control: &Mutex<Control<S>>, stream: &mut UnixStream) -> Result<()> {
    let mut reader = BufReader::new(&mut *stream);
    let mut command = String::new();
    reader.read_line(&mut command).await?;
    let mut body = Vec::new();
    reader.read_to_end(&mut body).await?;
    let reply = control.lock().await.apply(command.trim(), body).await?;
    stream.write_all(&reply).await
}

pub async fn listen(service: impl Service) -> Result<()> {
    let Ok(name) = std::env::var("MAP_INSTANCE") else {
        return Ok(());
    };
    let root = Path::new(ROOT);
    let path = root.join(format!("{name}.sock"));
    let _ = fs::remove_file(&path);
    let listener = UnixListener::bind(path)?;
    let mut control = Control {
        paused: Some(service.gate().write_owned().await),
        service,
        offer: root.join(format!("{name}.ready")),
        name,
        lease: None,
        deadline: Instant::now(),
        loaded: false,
    };
    control.withdraw()?;
    if control.active()? {
        control.start().await?;
    }
    let control = Arc::new(Mutex::new(control));
    let watchdog = control.clone();
    tokio::spawn(async move {
        let mut tick = interval(Duration::from_millis(100));
        loop {
            tick.tick().await;
            let mut state = watchdog.lock().await;
            match timeout(COMMAND, state.heal()).await {
                Ok(Ok(())) => (),
                Ok(Err(error)) => tracing::warn!(%error, "retrying writer recovery"),
                Err(_) => tracing::warn!("writer recovery timed out"),
            }
        }
    });
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            match timeout(COMMAND, request(&control, &mut stream)).await {
                Ok(Ok(())) => continue,
                Ok(Err(error)) => tracing::error!(%error, "map handoff failed"),
                Err(_) => tracing::error!("map handoff timed out"),
            }
            let _ = stream.try_write(b"failed\n");
        }
    });
    Ok(())
}
