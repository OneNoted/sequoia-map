use super::*;
use handoff::{Gate, Service};
use std::io::Result;

fn offset(time: Instant) -> i64 {
    let now = Instant::now();
    if time >= now {
        (time - now).as_micros() as i64
    } else {
        -((now - time).as_micros() as i64)
    }
}

fn restore(offset: i64) -> Instant {
    let now = Instant::now();
    let delta = Duration::from_micros(offset.unsigned_abs());
    if offset >= 0 {
        now + delta
    } else {
        now - delta
    }
}

pub fn serialize<S: serde::Serializer>(
    time: &Instant,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    offset(*time).serialize(serializer)
}

pub fn deserialize<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Instant, D::Error> {
    i64::deserialize(deserializer).map(restore)
}

type Windows<T> = HashMap<String, VecDeque<T>>;

fn windows<T: Copy, U>(data: &Windows<T>, convert: fn(T) -> U) -> Windows<U> {
    data.iter()
        .map(|(key, values)| (key.clone(), values.iter().copied().map(convert).collect()))
        .collect()
}

fn deadlines<T: Copy, U>(data: &HashMap<String, T>, convert: fn(T) -> U) -> HashMap<String, U> {
    data.iter()
        .map(|(key, value)| (key.clone(), convert(*value)))
        .collect()
}

#[derive(Default, Serialize, Deserialize)]
struct Handoff {
    reporters: HashMap<String, ReporterRecord>,
    token_index: HashMap<String, String>,
    identities: HashMap<String, IdentityRecord>,
    challenges: HashMap<String, AttestationChallengeRecord>,
    pending: HashMap<String, Vec<PendingTerritoryClaim>>,
    ownership: HashMap<String, ProvisionalOwnershipClaim>,
    queue: VecDeque<ForwardJob>,
    seen: HashMap<String, i64>,
    nonces: HashMap<String, i64>,
    quarantine: HashMap<String, i64>,
    penalties: HashMap<String, u32>,
    ips: Windows<i64>,
    rates: Windows<i64>,
    grace: Option<i64>,
}

pub fn writer(url: &str) -> Result<std::fs::File> {
    let opts = url
        .parse::<sqlx_sqlite::SqliteConnectOptions>()
        .map_err(std::io::Error::other)?;
    let path = opts.get_filename().with_added_extension("writer");
    let lease = std::fs::File::options()
        .create(true)
        .append(true)
        .open(path)?;
    lease.try_lock().map_err(std::io::Error::other)?;
    Ok(lease)
}

impl AppState {
    async fn writer_mode(&self, managed: bool) -> Result<()> {
        let mut tx = self.db.begin().await.map_err(std::io::Error::other)?;
        let current: i32 = sqlx_core::query_scalar::query_scalar(
            "SELECT count(*) FROM sqlite_master WHERE type='view' AND name='raw_reports'",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(std::io::Error::other)?;
        if managed != (current != 0) {
            let sql = if managed {
                sqlx::query(CREATE_REPORTS)
                    .execute(&mut *tx)
                    .await
                    .map_err(std::io::Error::other)?;
                "ALTER TABLE raw_reports RENAME TO managed_reports;
                 CREATE VIEW raw_reports AS SELECT * FROM managed_reports;
                 CREATE TRIGGER record_report INSTEAD OF INSERT ON raw_reports BEGIN
                    INSERT INTO managed_reports(kind,reporter_id,ip_address,received_at,payload)
                    VALUES(NEW.kind,NEW.reporter_id,NEW.ip_address,NEW.received_at,NEW.payload);
                 END;
                 CREATE TRIGGER expire_report INSTEAD OF DELETE ON raw_reports BEGIN
                    DELETE FROM managed_reports WHERE id=OLD.id;
                 END;"
            } else {
                "DROP VIEW raw_reports; ALTER TABLE managed_reports RENAME TO raw_reports;"
            };
            sqlx::query(sql)
                .execute(&mut *tx)
                .await
                .map_err(std::io::Error::other)?;
        }
        tx.commit().await.map_err(std::io::Error::other)
    }
}

impl Service for AppState {
    type Lease = std::fs::File;

    async fn acquire(&self) -> Result<Self::Lease> {
        let lease = writer(&self.cfg.db_url)?;
        self.writer_mode(true).await?;
        initialize_db(&self.db, true)
            .await
            .map_err(std::io::Error::other)?;
        Ok(lease)
    }

    async fn legacy(&self) -> Result<()> {
        let _lease = writer(&self.cfg.db_url)?;
        self.writer_mode(false).await
    }

    async fn recover(&self) -> Result<()> {
        self.restore_state(Handoff::default()).await;
        bootstrap_reporters(self)
            .await
            .map_err(std::io::Error::other)
    }

    fn gate(&self) -> Gate {
        self.writer_gate.clone()
    }

    async fn save(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&Handoff {
            reporters: self.reporters.read().await.clone(),
            token_index: self.token_index.read().await.clone(),
            identities: self.identities.read().await.clone(),
            challenges: self.challenges.read().await.clone(),
            pending: self.pending_territory.read().await.clone(),
            ownership: self.provisional_ownership.read().await.clone(),
            queue: self.forward_queue.read().await.clone(),
            seen: deadlines(&*self.seen_idempotency.read().await, offset),
            nonces: deadlines(&*self.seen_signed_nonces.read().await, offset),
            quarantine: deadlines(&*self.quarantined_until.read().await, offset),
            penalties: self.malformed_penalties.read().await.clone(),
            ips: windows(&*self.ip_windows.read().await, offset),
            rates: windows(&*self.reporter_windows.read().await, offset),
            grace: self
                .session_verifier_fail_open_until
                .read()
                .await
                .map(offset),
        })?)
    }

    async fn load(&self, bytes: Vec<u8>) -> Result<()> {
        self.restore_state(serde_json::from_slice(&bytes)?).await;
        Ok(())
    }
}

impl AppState {
    async fn restore_state(&self, snapshot: Handoff) {
        *self.reporters.write().await = snapshot.reporters;
        *self.token_index.write().await = snapshot.token_index;
        *self.identities.write().await = snapshot.identities;
        *self.challenges.write().await = snapshot.challenges;
        *self.pending_territory.write().await = snapshot.pending;
        *self.provisional_ownership.write().await = snapshot.ownership;
        *self.forward_queue.write().await = snapshot.queue;
        *self.seen_idempotency.write().await = deadlines(&snapshot.seen, restore);
        *self.seen_signed_nonces.write().await = deadlines(&snapshot.nonces, restore);
        *self.quarantined_until.write().await = deadlines(&snapshot.quarantine, restore);
        *self.malformed_penalties.write().await = snapshot.penalties;
        *self.ip_windows.write().await = windows(&snapshot.ips, restore);
        *self.reporter_windows.write().await = windows(&snapshot.rates, restore);
        *self.session_verifier_fail_open_until.write().await = snapshot.grace.map(restore);
    }
}
