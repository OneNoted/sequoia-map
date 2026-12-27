use std::cmp::Reverse;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use chrono::{DateTime, Datelike, Days, Months, NaiveDate, NaiveTime, Utc};
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::state::AppState;

const UNKNOWN: u32 = u32::MAX;
const AFTER_HANDOFF: Duration = Duration::from_secs(5);
const LOAD_RETRY: Duration = Duration::from_secs(10);
const TOP_UP_EVERY: Duration = Duration::from_secs(3);
const TOP_UP_LIMIT: Duration = Duration::from_secs(2);

type FactRow = (i64, i16, DateTime<Utc>, i16, i32, Option<i32>);
type TerritoryRow = (i16, String);
type GuildRow = (i32, String, String, String);
type Dictionaries = (Vec<TerritoryRow>, Vec<GuildRow>);

#[derive(Default)]
struct Columns {
    at: Vec<u32>,
    territory: Vec<u16>,
    guild: Vec<u32>,
    previous: Vec<u32>,
}

impl Columns {
    fn insert(&mut self, row: usize, at: u32, territory: u16, guild: u32, previous: u32) {
        self.at.insert(row, at);
        self.territory.insert(row, territory);
        self.guild.insert(row, guild);
        self.previous.insert(row, previous);
    }

    fn sort_by_time(&mut self) {
        fn reorder<T: Copy>(column: &mut Vec<T>, order: &[u32]) {
            *column = order.iter().map(|&row| column[row as usize]).collect();
        }
        if self.at.is_sorted() {
            return;
        }
        let mut order: Vec<u32> = (0..self.at.len() as u32).collect();
        order.sort_by_key(|&row| self.at[row as usize]);
        reorder(&mut self.at, &order);
        reorder(&mut self.territory, &order);
        reorder(&mut self.guild, &order);
        reorder(&mut self.previous, &order);
    }
}

struct Batch {
    through: (i64, i16),
    rows: Columns,
}

impl Batch {
    fn after(through: (i64, i16)) -> Self {
        Self {
            through,
            rows: Columns::default(),
        }
    }

    fn push(&mut self, (seq, ordinal, at, territory, guild, previous): FactRow) {
        self.through = (seq, ordinal);
        let row = self.rows.at.len();
        self.rows.insert(
            row,
            u32::try_from(at.timestamp()).unwrap_or(0),
            territory as u16,
            guild as u32,
            previous.map_or(UNKNOWN, |id| id as u32),
        );
    }
}

struct Identity {
    guild: u32,
    name: String,
    prefix: String,
}

struct Guild {
    uuid: String,
    shown: u32,
    newest: u32,
}

pub struct Index {
    through: (i64, i16),
    rows: Columns,
    by_territory: Vec<Vec<u32>>,
    by_guild: Vec<Vec<u32>>,
    by_taker: Vec<Vec<u32>>,
    territories: Vec<String>,
    identities: HashMap<u32, Identity>,
    guilds: Vec<Guild>,
    by_uuid: HashMap<String, u32>,
    by_name: HashMap<String, u32>,
}

impl Default for Index {
    fn default() -> Self {
        Self {
            through: (i64::MIN, i16::MIN),
            rows: Columns::default(),
            by_territory: Vec::new(),
            by_guild: Vec::new(),
            by_taker: Vec::new(),
            territories: Vec::new(),
            identities: HashMap::new(),
            guilds: Vec::new(),
            by_uuid: HashMap::new(),
            by_name: HashMap::new(),
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct Filter {
    pub territory: Option<u16>,
    pub guild: Option<u32>,
    pub against: Option<u32>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
}

enum Rows<'a> {
    All(Range<u32>),
    Listed(&'a [u32]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    at: u32,
    rank: u32,
}

impl std::fmt::Display for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:x}-{:x}", self.at, self.rank)
    }
}

impl std::str::FromStr for Cursor {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, ()> {
        let (at, rank) = text.split_once('-').ok_or(())?;
        let parse = |digits| u32::from_str_radix(digits, 16).map_err(|_| ());
        Ok(Self {
            at: parse(at)?,
            rank: parse(rank)?,
        })
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Per {
    Day,
    Month,
}

impl Per {
    fn bounds(self, at: u32) -> (u32, u32) {
        let day = moment(at).date_naive();
        let (start, end) = match self {
            Self::Day => (day, day.checked_add_days(Days::new(1))),
            Self::Month => {
                let first = day.with_day(1).unwrap_or(day);
                (first, first.checked_add_months(Months::new(1)))
            }
        };
        let seconds = |day: NaiveDate| {
            u32::try_from(day.and_time(NaiveTime::MIN).and_utc().timestamp()).unwrap_or(u32::MAX)
        };
        (seconds(start), end.map_or(u32::MAX, seconds))
    }
}

#[derive(Serialize)]
pub struct GuildView<'a> {
    uuid: Option<&'a str>,
    name: &'a str,
    prefix: &'a str,
}

#[derive(Serialize)]
struct Capture<'a> {
    at: String,
    territory: &'a str,
    guild: Option<GuildView<'a>>,
    previous: Option<GuildView<'a>>,
    held_seconds: Option<u32>,
}

#[derive(Serialize)]
struct Scope<'a> {
    guild: Option<GuildView<'a>>,
    against: Option<GuildView<'a>>,
    territory: Option<&'a str>,
}

#[derive(Serialize)]
pub struct Page<'a> {
    #[serde(flatten)]
    scope: Scope<'a>,
    total: u32,
    captures: Vec<Capture<'a>>,
    next: Option<String>,
}

#[derive(Serialize)]
struct GuildCount<'a> {
    guild: GuildView<'a>,
    captures: u32,
}

#[derive(Serialize)]
struct TerritoryCount<'a> {
    territory: &'a str,
    captures: u32,
}

#[derive(Serialize)]
struct Bucket {
    start: String,
    total: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    taken: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lost: Option<u32>,
}

#[derive(Serialize)]
pub struct Summary<'a> {
    #[serde(flatten)]
    scope: Scope<'a>,
    total: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    taken: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lost: Option<u32>,
    first_at: Option<String>,
    last_at: Option<String>,
    top_takers: Vec<GuildCount<'a>>,
    top_losers: Vec<GuildCount<'a>>,
    top_territories: Vec<TerritoryCount<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    buckets: Option<Vec<Bucket>>,
}

fn moment(at: u32) -> DateTime<Utc> {
    DateTime::from_timestamp(i64::from(at), 0).unwrap_or(DateTime::UNIX_EPOCH)
}

fn first_second(at: DateTime<Utc>) -> u32 {
    let seconds = at.timestamp() + i64::from(at.timestamp_subsec_nanos() > 0);
    u32::try_from(seconds.max(0)).unwrap_or(u32::MAX)
}

fn within<'a>(list: &'a [u32], window: &Range<u32>) -> &'a [u32] {
    let start = list.partition_point(|&row| row < window.start);
    let end = list.partition_point(|&row| row < window.end);
    &list[start..end]
}

fn count(counts: &mut [u32], id: u32) {
    if let Some(count) = counts.get_mut(id as usize) {
        *count += 1;
    }
}

fn top<'a, T>(
    counts: &[u32],
    left_out: Option<u32>,
    limit: usize,
    name: impl Fn(u32) -> &'a str,
    view: impl Fn(u32, u32) -> T,
) -> Vec<T> {
    let mut ranked: Vec<(Reverse<u32>, &str, u32)> = (0..)
        .zip(counts)
        .filter(|&(id, &count)| count > 0 && Some(id) != left_out)
        .map(|(id, &count)| (Reverse(count), name(id), id))
        .collect();
    ranked.sort_unstable();
    ranked
        .into_iter()
        .take(limit)
        .map(|(count, _, id)| view(id, count.0))
        .collect()
}

fn is_made_up(uuid: &str) -> bool {
    uuid.as_bytes().get(14) == Some(&b'5')
}

impl Index {
    fn knows(&self, batch: &Batch) -> bool {
        let ids = batch.rows.guild.iter().chain(&batch.rows.previous);
        ids.filter(|&&id| id != UNKNOWN)
            .all(|id| self.identities.contains_key(id))
            && batch.rows.territory.iter().all(|&id| {
                self.territories
                    .get(usize::from(id))
                    .is_some_and(|name| !name.is_empty())
            })
    }

    fn learn(&mut self, (territories, guilds): Dictionaries) {
        for (id, name) in territories {
            let id = usize::from(id as u16);
            if self.territories.len() <= id {
                self.territories.resize(id + 1, String::new());
            }
            self.territories[id] = name;
        }
        for (id, uuid, name, prefix) in guilds {
            let id = id as u32;
            let uuid = if is_made_up(&uuid) { "" } else { &uuid };
            let named = self.by_name.get(name.trim()).copied();
            let known = if uuid.is_empty() {
                named
            } else {
                let nameless = named.filter(|&guild| self.guilds[guild as usize].uuid.is_empty());
                self.by_uuid.get(uuid).copied().or(nameless)
            };
            let guild = known.unwrap_or_else(|| {
                self.guilds.push(Guild {
                    uuid: String::new(),
                    shown: id,
                    newest: 0,
                });
                self.guilds.len() as u32 - 1
            });
            if !uuid.is_empty() {
                self.guilds[guild as usize].uuid = uuid.to_owned();
                self.by_uuid.insert(uuid.to_owned(), guild);
            }
            self.by_name.entry(name.trim().to_owned()).or_insert(guild);
            self.identities.entry(id).or_insert(Identity {
                guild,
                name,
                prefix,
            });
        }
    }

    fn append(&mut self, mut batch: Batch) {
        for row in 0..batch.rows.at.len() {
            let at = batch.rows.at[row];
            for (column, took) in [
                (&mut batch.rows.previous, false),
                (&mut batch.rows.guild, true),
            ] {
                let id = column[row];
                let Some(identity) = self.identities.get(&id) else {
                    column[row] = UNKNOWN;
                    continue;
                };
                column[row] = identity.guild;
                let guild = &mut self.guilds[identity.guild as usize];
                if took || guild.newest == 0 {
                    guild.shown = id;
                }
                if took {
                    guild.newest = guild.newest.max(at);
                }
            }
        }
        self.through = batch.through;
        self.by_territory
            .resize_with(self.territories.len(), Vec::new);
        self.by_guild.resize_with(self.guilds.len(), Vec::new);
        self.by_taker.resize_with(self.guilds.len(), Vec::new);
        if self.rows.at.is_empty() {
            self.rows = batch.rows;
            self.rows.sort_by_time();
            self.list_all();
            return;
        }
        let mut late = false;
        let new = batch.rows;
        for row in 0..new.at.len() {
            let at = new.at[row];
            let place = self.rows.at.partition_point(|&held| held <= at);
            late |= place < self.rows.at.len();
            self.rows.insert(
                place,
                at,
                new.territory[row],
                new.guild[row],
                new.previous[row],
            );
            if !late {
                self.list(place);
            }
        }
        if late {
            self.list_all();
        }
    }

    fn list(&mut self, row: usize) {
        fn add(lists: &mut [Vec<u32>], id: usize, row: usize) {
            if let Some(rows) = lists.get_mut(id) {
                rows.push(row as u32);
            }
        }
        let (guild, previous) = (self.rows.guild[row], self.rows.previous[row]);
        let territory = usize::from(self.rows.territory[row]);
        add(&mut self.by_territory, territory, row);
        add(&mut self.by_taker, guild as usize, row);
        add(&mut self.by_guild, guild as usize, row);
        if previous != guild {
            add(&mut self.by_guild, previous as usize, row);
        }
    }

    fn list_all(&mut self) {
        let lists = |index: &mut Self, tidy: fn(&mut Vec<u32>)| {
            index.by_territory.iter_mut().for_each(tidy);
            index.by_guild.iter_mut().for_each(tidy);
            index.by_taker.iter_mut().for_each(tidy);
        };
        lists(self, Vec::clear);
        for row in 0..self.rows.at.len() {
            self.list(row);
        }
        lists(self, Vec::shrink_to_fit);
    }

    pub fn find_guild(&self, wanted: &str) -> Option<u32> {
        let same = |text: &str| text.trim().eq_ignore_ascii_case(wanted.trim());
        self.identities
            .iter()
            .filter_map(|(&id, identity)| {
                let guild = &self.guilds[identity.guild as usize];
                let current = u8::from(guild.shown == id);
                let rank = if same(&guild.uuid) {
                    4
                } else if same(&identity.name) {
                    2 + current
                } else if same(&identity.prefix) {
                    current
                } else {
                    return None;
                };
                Some((rank, guild.newest, identity.guild))
            })
            .max()
            .map(|(_, _, guild)| guild)
    }

    pub fn find_territory(&self, wanted: &str) -> Option<u16> {
        fn plain(text: &str) -> impl Iterator<Item = char> {
            text.chars()
                .map(|c| if c == '’' { '\'' } else { c })
                .flat_map(char::to_lowercase)
        }
        let id = self
            .territories
            .iter()
            .position(|name| plain(name).eq(plain(wanted)))?;
        u16::try_from(id).ok()
    }

    fn guild_view(&self, guild: u32) -> Option<GuildView<'_>> {
        let guild = self.guilds.get(guild as usize)?;
        let identity = self.identities.get(&guild.shown)?;
        Some(GuildView {
            uuid: (!guild.uuid.is_empty()).then_some(&guild.uuid),
            name: &identity.name,
            prefix: &identity.prefix,
        })
    }

    fn guild_name(&self, guild: u32) -> &str {
        self.guild_view(guild).map_or("", |view| view.name)
    }

    fn territory_name(&self, territory: u16) -> &str {
        self.territories
            .get(usize::from(territory))
            .map_or("", String::as_str)
    }

    fn scope(&self, filter: Filter) -> Scope<'_> {
        Scope {
            guild: filter.guild.and_then(|guild| self.guild_view(guild)),
            against: filter.against.and_then(|guild| self.guild_view(guild)),
            territory: filter.territory.map(|id| self.territory_name(id)),
        }
    }

    fn candidates(&self, filter: Filter) -> Rows<'_> {
        let first_from = |at| {
            let second = first_second(at);
            self.rows.at.partition_point(|&held| held < second) as u32
        };
        let start = filter.from.map_or(0, first_from);
        let end = filter.to.map_or(self.rows.at.len() as u32, first_from);
        let window = start..end.max(start);
        let territory = filter
            .territory
            .map(|id| &self.by_territory[usize::from(id)]);
        let guilds = [filter.guild, filter.against].map(|id| Some(&self.by_guild[id? as usize]));
        let lists = [territory, guilds[0], guilds[1]].into_iter().flatten();
        match lists.min_by_key(|list| list.len()) {
            None => Rows::All(window),
            Some(list) => Rows::Listed(within(list, &window)),
        }
    }

    fn hits(&self, filter: Filter, row: u32) -> bool {
        let row = row as usize;
        let (guild, previous) = (self.rows.guild[row], self.rows.previous[row]);
        filter
            .territory
            .is_none_or(|territory| territory == self.rows.territory[row])
            && filter.guild.is_none_or(|ours| {
                let rival = |other| filter.against.is_none_or(|theirs| theirs == other);
                (guild == ours && rival(previous)) || (previous == ours && rival(guild))
            })
    }

    fn held(&self, row: u32) -> Option<u32> {
        let territory = usize::from(self.rows.territory[row as usize]);
        let captures = self.by_territory.get(territory)?;
        let earlier = captures.partition_point(|&other| other < row);
        let before = captures[..earlier].last().copied()? as usize;
        let row = row as usize;
        (self.rows.guild[before] == self.rows.previous[row])
            .then(|| self.rows.at[row] - self.rows.at[before])
    }

    pub fn page(&self, filter: Filter, before: Option<Cursor>, limit: usize) -> Page<'_> {
        let end = before.map_or(u32::MAX, |cursor| {
            let second = self.rows.at.partition_point(|&held| held < cursor.at);
            (second as u32).saturating_add(cursor.rank)
        });
        let (total, mut rows): (usize, Vec<u32>) = match self.candidates(filter) {
            Rows::All(rows) => {
                let page = (rows.start..rows.end.min(end)).rev().take(limit + 1);
                (rows.len(), page.collect())
            }
            Rows::Listed(rows) => {
                let hits = |row: &&u32| self.hits(filter, **row);
                let earlier = &rows[..rows.partition_point(|&row| row < end)];
                let page = earlier.iter().rev().filter(hits).take(limit + 1);
                (rows.iter().filter(hits).count(), page.copied().collect())
            }
        };
        let more = rows.len() > limit;
        rows.truncate(limit);
        let next = rows.last().filter(|_| more).map(|&row| {
            let at = self.rows.at[row as usize];
            let second = self.rows.at.partition_point(|&held| held < at) as u32;
            let rank = row - second;
            Cursor { at, rank }.to_string()
        });
        let captures = rows
            .into_iter()
            .map(|id| {
                let row = id as usize;
                Capture {
                    at: moment(self.rows.at[row]).to_rfc3339(),
                    territory: self.territory_name(self.rows.territory[row]),
                    guild: self.guild_view(self.rows.guild[row]),
                    previous: self.guild_view(self.rows.previous[row]),
                    held_seconds: self.held(id),
                }
            })
            .collect();
        Page {
            scope: self.scope(filter),
            total: total as u32,
            captures,
            next,
        }
    }

    pub fn summary(&self, filter: Filter, limit: usize, per: Option<Per>) -> Summary<'_> {
        let ours = filter.guild.unwrap_or(UNKNOWN);
        let sides = |taken, lost| {
            let guild = filter.guild;
            (guild.map(|_| taken), guild.map(|_| lost))
        };
        let mut takers = vec![0; self.guilds.len()];
        let mut losers = vec![0; self.guilds.len()];
        let mut territories = vec![0; self.territories.len()];
        let mut span: Option<(u32, u32)> = None;
        let mut buckets: Vec<(u32, u32, u32, u32)> = Vec::new();
        let mut bucket_end = 0;
        let (mut total, mut taken, mut lost) = (0, 0, 0);
        match self.candidates(filter) {
            Rows::All(rows) => {
                let sizes = |lists: &[Vec<u32>]| -> Vec<u32> {
                    let size = |list: &Vec<u32>| within(list, &rows).len() as u32;
                    lists.iter().map(size).collect()
                };
                total = rows.len() as u32;
                territories = sizes(&self.by_territory);
                takers = sizes(&self.by_taker);
                losers = sizes(&self.by_guild);
                for (lost, taken) in losers.iter_mut().zip(&takers) {
                    *lost -= taken;
                }
                let at = &self.rows.at[rows.start as usize..rows.end as usize];
                span = at.first().copied().zip(at.last().copied());
                let mut rest = at;
                while let (Some(per), Some(&first)) = (per, rest.first()) {
                    let (start, end) = per.bounds(first);
                    let size = rest.partition_point(|&at| at < end);
                    buckets.push((start, size as u32, 0, 0));
                    rest = &rest[size..];
                }
            }
            Rows::Listed(rows) => {
                for &row in rows.iter().filter(|&&row| self.hits(filter, row)) {
                    let row = row as usize;
                    let (territory, guild, previous) = (
                        self.rows.territory[row],
                        self.rows.guild[row],
                        self.rows.previous[row],
                    );
                    let at = self.rows.at[row];
                    let (took, gave) = (u32::from(guild == ours), u32::from(previous == ours));
                    total += 1;
                    taken += took;
                    lost += gave;
                    span = Some((span.map_or(at, |(first, _)| first), at));
                    count(&mut takers, guild);
                    count(&mut losers, previous);
                    count(&mut territories, u32::from(territory));
                    if let Some(per) = per {
                        if buckets.is_empty() || at >= bucket_end {
                            let (start, end) = per.bounds(at);
                            buckets.push((start, 0, 0, 0));
                            bucket_end = end;
                        }
                        if let Some(bucket) = buckets.last_mut() {
                            bucket.1 += 1;
                            bucket.2 += took;
                            bucket.3 += gave;
                        }
                    }
                }
            }
        }
        let rank_guilds = |counts: &[u32]| {
            top(
                counts,
                filter.guild,
                limit,
                |id| self.guild_name(id),
                |id, captures| {
                    self.guild_view(id)
                        .map(|guild| GuildCount { guild, captures })
                },
            )
            .into_iter()
            .flatten()
            .collect()
        };
        let (taken, lost) = sides(taken, lost);
        Summary {
            scope: self.scope(filter),
            total,
            taken,
            lost,
            first_at: span.map(|(first, _)| moment(first).to_rfc3339()),
            last_at: span.map(|(_, last)| moment(last).to_rfc3339()),
            top_takers: rank_guilds(&takers),
            top_losers: rank_guilds(&losers),
            top_territories: top(
                &territories,
                None,
                limit,
                |id| self.territory_name(id as u16),
                |id, captures| TerritoryCount {
                    territory: self.territory_name(id as u16),
                    captures,
                },
            ),
            buckets: per.map(|_| {
                buckets
                    .into_iter()
                    .map(|(start, total, taken, lost)| {
                        let (taken, lost) = sides(taken, lost);
                        Bucket {
                            start: moment(start).to_rfc3339(),
                            total,
                            taken,
                            lost,
                        }
                    })
                    .collect()
            }),
        }
    }
}

#[derive(Default)]
pub struct Captures {
    index: RwLock<Option<Index>>,
    checked: Mutex<Option<Instant>>,
}

impl Captures {
    pub fn read<T>(&self, read: impl FnOnce(&Index) -> T) -> Option<T> {
        let index = self.index.read().unwrap_or_else(PoisonError::into_inner);
        index.as_ref().map(read)
    }

    #[cfg(test)]
    pub async fn forget_check(&self) {
        *self.checked.lock().await = None;
    }

    pub async fn extend(self: &Arc<Self>, pool: &sqlx::PgPool) -> Result<usize, sqlx::Error> {
        let through = self
            .read(|index| index.through)
            .unwrap_or(Index::default().through);
        let mut batch = Batch::after(through);
        {
            let mut rows = sqlx::query_as::<_, FactRow>(
                "SELECT stream_seq, ordinal, recorded_at, territory_id, guild_id, prev_guild_id \
                 FROM history_fact WHERE take AND (stream_seq, ordinal) > ($1, $2) \
                 ORDER BY stream_seq, ordinal",
            )
            .bind(through.0)
            .bind(through.1)
            .fetch(pool);
            while let Some(row) = rows.try_next().await? {
                batch.push(row);
            }
        }
        let added = batch.rows.at.len();
        let known = self.read(|index| index.knows(&batch)).unwrap_or(false);
        let dictionaries = if known {
            Dictionaries::default()
        } else {
            (
                sqlx::query_as("SELECT id, name FROM history_territory")
                    .fetch_all(pool)
                    .await?,
                sqlx::query_as("SELECT id, uuid, name, prefix FROM history_guild ORDER BY id")
                    .fetch_all(pool)
                    .await?,
            )
        };
        let captures = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let mut index = captures
                .index
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            let index = index.get_or_insert_default();
            if index.through == through {
                index.learn(dictionaries);
                index.append(batch);
            }
        })
        .await
        .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        Ok(added)
    }

    pub async fn top_up(self: &Arc<Self>, pool: &sqlx::PgPool) {
        let recent = |checked: &Option<Instant>| {
            checked.is_some_and(|checked| checked.elapsed() < TOP_UP_EVERY)
        };
        if self
            .checked
            .try_lock()
            .is_ok_and(|checked| recent(&checked))
        {
            return;
        }
        let (captures, pool) = (Arc::clone(self), pool.clone());
        let refresh = tokio::spawn(async move {
            let mut checked = captures.checked.lock().await;
            if recent(&checked) {
                return;
            }
            match tokio::time::timeout(TOP_UP_LIMIT, captures.extend(&pool)).await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => tracing::warn!(%error, "capture index top-up failed"),
                Err(_) => tracing::warn!("capture index top-up timed out"),
            }
            *checked = Some(Instant::now());
        });
        let _ = tokio::time::timeout(TOP_UP_LIMIT, refresh).await;
    }
}

pub async fn run(state: AppState) {
    let Some(pool) = state.db.as_ref() else {
        return;
    };
    drop(state.writer_gate.read().await);
    tokio::time::sleep(AFTER_HANDOFF).await;
    loop {
        let started = Instant::now();
        match state.captures.extend(pool).await {
            Ok(captures) => {
                let load_ms = started.elapsed().as_millis();
                tracing::info!(captures, load_ms, "capture index loaded");
                return;
            }
            Err(error) => tracing::warn!(%error, "capture index load failed"),
        }
        tokio::time::sleep(LOAD_RETRY).await;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::test_support::ts;

    const DAY: &str = "2026-05-01T";

    fn at(time: &str) -> DateTime<Utc> {
        ts(&format!("{DAY}{time}Z"))
    }

    fn dictionaries() -> Dictionaries {
        let guild = |id, uuid: &str, name: &str, prefix: &str| {
            (id, uuid.to_owned(), name.to_owned(), prefix.to_owned())
        };
        (
            vec![(1, "Ragni".into()), (2, "Durum’s Isles".into())],
            vec![
                guild(1, "u-a", "Alpha", "ALP"),
                guild(2, "u-b", "Bravo", "DUP"),
                guild(3, "u-c", "Charlie", "dup"),
                guild(4, "", "Nameless ", "NAM"),
                guild(5, "u-a", "Alpha Reborn", "ALR"),
            ],
        )
    }

    fn batch(rows: &[(i64, i16, &str, i16, i32, i32)]) -> Batch {
        let mut batch = Batch::after((i64::MIN, i16::MIN));
        for &(seq, ordinal, time, territory, guild, previous) in rows {
            batch.push((seq, ordinal, at(time), territory, guild, Some(previous)));
        }
        batch
    }

    fn index() -> Index {
        let mut index = Index::default();
        index.learn(dictionaries());
        index.append(batch(&[
            (1, 0, "01:00:00", 1, 1, 2),
            (2, 0, "02:00:00", 1, 2, 1),
            (3, 0, "02:00:00", 2, 3, 2),
            (3, 1, "02:00:00", 1, 3, 2),
            (4, 0, "03:00:00", 1, 1, 3),
            (5, 0, "04:00:00", 1, 4, 2),
        ]));
        index
    }

    fn page(index: &Index, filter: Filter, before: Option<&str>, limit: usize) -> Value {
        let before = before.map(|cursor| cursor.parse().expect("cursor"));
        serde_json::to_value(index.page(filter, before, limit)).expect("page")
    }

    fn times(page: &Value) -> Vec<&str> {
        let captures = page["captures"].as_array().expect("captures");
        captures
            .iter()
            .map(|capture| &capture["at"].as_str().expect("at")[11..19])
            .collect()
    }

    fn guild(index: &Index, name: &str) -> Option<u32> {
        Some(index.find_guild(name).expect(name))
    }

    #[test]
    fn filters_combine_and_a_pair_matches_both_directions() {
        let index = index();
        let filter = |guild, against, territory| Filter {
            guild,
            against,
            territory,
            ..Filter::default()
        };
        let (alpha, bravo) = (guild(&index, "alpha"), guild(&index, "u-B"));

        let all = page(&index, Filter::default(), None, 10);
        assert_eq!(all["total"], 6);
        assert_eq!(all["next"], Value::Null);
        let ours = page(&index, filter(alpha, None, None), None, 10);
        assert_eq!(times(&ours), ["03:00:00", "02:00:00", "01:00:00"]);
        let pair = page(&index, filter(alpha, bravo, None), None, 10);
        assert_eq!(times(&pair), ["02:00:00", "01:00:00"]);
        assert_eq!(pair, {
            let mut swapped = page(&index, filter(bravo, alpha, None), None, 10);
            let object = swapped.as_object_mut().expect("object");
            let (guild, against) = (object["guild"].take(), object["against"].take());
            object.insert("guild".into(), against);
            object.insert("against".into(), guild);
            swapped
        });
        let isles = index.find_territory("DURUM'S isles");
        assert_eq!(isles, Some(2));
        assert_eq!(
            page(&index, filter(None, None, isles), None, 10)["total"],
            1
        );
        assert_eq!(
            page(&index, filter(alpha, None, isles), None, 10)["total"],
            0
        );
        assert_eq!(
            page(&index, filter(alpha, alpha, None), None, 10)["total"],
            0
        );
    }

    #[test]
    fn the_window_includes_its_start_and_excludes_its_end() {
        let index = index();
        let total = |from: &str, to: &str| {
            let filter = Filter {
                from: Some(at(from)),
                to: Some(at(to)),
                ..Filter::default()
            };
            index.page(filter, None, 10).total
        };
        assert_eq!(total("02:00:00", "03:00:00"), 3);
        assert_eq!(total("02:00:00.5", "03:00:00.5"), 1);
        assert_eq!(total("03:00:00", "02:00:00"), 0);
    }

    #[test]
    fn a_cursor_holds_across_equal_seconds_and_new_or_late_rows() {
        let mut index = index();
        let first = page(&index, Filter::default(), None, 3);
        assert_eq!(times(&first), ["04:00:00", "03:00:00", "02:00:00"]);
        assert_eq!(first["captures"][2]["territory"], "Ragni");
        assert_eq!(first["captures"][2]["guild"]["name"], "Charlie");

        index.append(batch(&[
            (6, 0, "05:00:00", 1, 2, 4),
            (7, 0, "02:30:00", 2, 1, 3),
            (8, 0, "00:30:00", 2, 2, 1),
        ]));
        let second = page(&index, Filter::default(), first["next"].as_str(), 2);
        assert_eq!(times(&second), ["02:00:00", "02:00:00"]);
        assert_eq!(second["captures"][0]["territory"], "Durum’s Isles");
        assert_eq!(second["captures"][1]["guild"]["name"], "Bravo");
        let last = page(&index, Filter::default(), second["next"].as_str(), 3);
        assert_eq!(times(&last), ["01:00:00", "00:30:00"]);
        assert_eq!(last["next"], Value::Null);
        assert_eq!(last["total"], 9);
    }

    #[test]
    fn held_time_is_known_only_when_the_last_capture_was_the_previous_owners() {
        let index = index();
        let all = page(&index, Filter::default(), None, 10);
        let held: Vec<&Value> = (0..6)
            .map(|row| &all["captures"][row]["held_seconds"])
            .collect();
        assert_eq!(
            held,
            [
                &Value::Null,
                &json!(3600),
                &json!(0),
                &Value::Null,
                &json!(3600),
                &Value::Null
            ]
        );
        assert_eq!(
            page(&index, Filter::default(), None, 2)["captures"][1],
            all["captures"][1]
        );
    }

    #[test]
    fn a_late_row_is_filed_by_time_and_splits_the_held_time() {
        let mut index = index();
        index.append(batch(&[
            (6, 0, "02:20:00", 1, 1, 3),
            (7, 0, "02:40:00", 1, 3, 1),
        ]));
        let all = page(&index, Filter::default(), None, 10);
        assert_eq!(times(&all)[1..4], ["03:00:00", "02:40:00", "02:20:00"]);
        for capture in [1, 2, 3] {
            assert_eq!(all["captures"][capture]["held_seconds"], 1200);
        }
        assert_eq!(index.through, (7, 0));
    }

    #[test]
    fn rows_loaded_out_of_order_equal_rows_topped_up_out_of_order() {
        let rows = [
            (1, 0, "05:00:00", 1, 1, 2),
            (2, 0, "01:00:00", 2, 3, 1),
            (3, 0, "05:00:00", 2, 2, 3),
            (4, 0, "03:00:00", 1, 2, 3),
        ];
        let mut loaded = Index::default();
        loaded.learn(dictionaries());
        loaded.append(batch(&rows));
        let mut grown = Index::default();
        grown.learn(dictionaries());
        for row in rows {
            grown.append(batch(&[row]));
        }
        let all = page(&loaded, Filter::default(), None, 10);
        assert_eq!(
            times(&all),
            ["05:00:00", "05:00:00", "03:00:00", "01:00:00"]
        );
        assert_eq!(all["captures"][0]["guild"]["name"], "Bravo");
        assert_eq!(all, page(&grown, Filter::default(), None, 10));
    }

    #[test]
    fn a_renamed_guild_is_one_guild_under_its_newest_name() {
        let mut index = index();
        assert_eq!(
            index.guild_name(guild(&index, "ALP").expect("guild")),
            "Alpha"
        );
        let new = batch(&[(9, 0, "06:00:00", 1, 5, 4)]);
        assert!(index.knows(&new));
        index.append(new);

        let alpha = guild(&index, "alpha reborn");
        assert_eq!(alpha, guild(&index, "Alpha"));
        assert_eq!(alpha, guild(&index, "alr"));
        let filter = Filter {
            guild: alpha,
            ..Filter::default()
        };
        let ours = page(&index, filter, None, 10);
        assert_eq!(ours["total"], 4);
        let shown = json!({"uuid": "u-a", "name": "Alpha Reborn", "prefix": "ALR"});
        assert_eq!(ours["guild"], shown);
        assert_eq!(ours["captures"][3]["guild"], shown);
    }

    #[test]
    fn records_without_a_real_id_join_the_guild_of_that_name() {
        const MADE_UP: &str = "93bbc8a4-5623-5b74-abf9-92afcfa9d806";
        const OTHER: &str = "36110dbb-a6bc-5994-a48d-a7d0725a0fb9";
        const REAL: &str = "ee860b7c-9a1d-49cf-9f19-ab673ba0f23b";
        let row = |id, uuid: &str, name: &str| (id, uuid.to_owned(), name.to_owned(), "SEQ".into());
        let old = [row(10, MADE_UP, "Sequoia"), row(11, OTHER, "Gone")];
        let new = [
            row(12, REAL, "Sequoia"),
            row(13, "u-d", "Sequoia"),
            row(14, "", "Sequoia"),
        ];
        let rows = [
            (1, 0, "01:00:00", 1, 10, 11),
            (2, 0, "02:00:00", 1, 11, 10),
            (3, 0, "03:00:00", 1, 12, 11),
            (4, 0, "04:00:00", 1, 13, 14),
        ];
        let territories = || vec![(1, "Ragni".to_owned())];

        let mut at_once = Index::default();
        at_once.learn((territories(), [&old[..], &new[..]].concat()));
        at_once.append(batch(&rows));
        let mut later = Index::default();
        later.learn((territories(), old.to_vec()));
        later.append(batch(&rows[..2]));
        later.learn((territories(), [&old[..], &new[..]].concat()));
        later.append(batch(&rows[2..]));

        for index in [&at_once, &later] {
            let ours = Filter {
                guild: guild(index, REAL),
                ..Filter::default()
            };
            let found = page(index, ours, None, 10);
            assert_eq!(found["total"], 4);
            assert_eq!(found["guild"]["uuid"], REAL);
            assert_eq!(found["captures"][3]["guild"]["uuid"], REAL);
            assert_eq!(found["captures"][3]["previous"]["uuid"], Value::Null);
            assert_eq!(found["captures"][0]["guild"]["uuid"], "u-d");
            assert_eq!(index.find_guild(MADE_UP), None);
        }
    }

    #[test]
    fn a_shared_prefix_means_the_guild_with_the_newest_capture() {
        let mut index = index();
        let name = |index: &Index| {
            let guild = index.find_guild("Dup").expect("guild");
            index.guild_name(guild).to_owned()
        };
        index.append(batch(&[(6, 0, "05:00:00", 1, 2, 4)]));
        assert_eq!(name(&index), "Bravo");
        index.append(batch(&[(7, 0, "06:00:00", 1, 3, 2)]));
        assert_eq!(name(&index), "Charlie");
        assert_eq!(index.find_guild("nobody"), None);
        let nameless = index.find_guild("nameless").expect("guild");
        let view = serde_json::to_value(index.guild_view(nameless)).expect("view");
        assert_eq!(view["uuid"], Value::Null);
    }

    #[test]
    fn a_summary_counts_sides_rivals_and_buckets() {
        let index = index();
        let summary =
            |filter, per| serde_json::to_value(index.summary(filter, 1, per)).expect("summary");
        let bravo = Filter {
            guild: guild(&index, "bravo"),
            ..Filter::default()
        };
        let ours = summary(bravo, Some(Per::Month));
        assert_eq!(
            (&ours["total"], &ours["taken"], &ours["lost"]),
            (&json!(5), &json!(1), &json!(4))
        );
        assert_eq!(ours["top_takers"][0]["guild"]["name"], "Charlie");
        assert_eq!(ours["top_takers"][0]["captures"], 2);
        assert_eq!(ours["top_losers"][0]["guild"]["name"], "Alpha");
        assert_eq!(
            ours["top_territories"],
            json!([{"territory": "Ragni", "captures": 4}])
        );
        assert_eq!(ours["first_at"], "2026-05-01T01:00:00+00:00");
        assert_eq!(ours["last_at"], "2026-05-01T04:00:00+00:00");
        assert_eq!(
            ours["buckets"],
            json!([{"start": "2026-05-01T00:00:00+00:00", "total": 5, "taken": 1, "lost": 4}])
        );
        let all = summary(Filter::default(), None);
        assert_eq!(all["total"], 6);
        assert_eq!(all["top_takers"][0]["guild"]["name"], "Alpha");
        assert_eq!(all["top_takers"][0]["captures"], 2);
        assert_eq!(all["top_losers"][0]["guild"]["name"], "Bravo");
        assert_eq!(all["top_losers"][0]["captures"], 4);
        let days = summary(
            Filter {
                from: Some(at("02:00:00")),
                ..Filter::default()
            },
            Some(Per::Day),
        );
        assert_eq!(
            days["buckets"],
            json!([{"start": "2026-05-01T00:00:00+00:00", "total": 5}])
        );
        assert_eq!(days["first_at"], "2026-05-01T02:00:00+00:00");
        assert_eq!(all.get("taken"), None);
        assert_eq!(all.get("buckets"), None);
        let nothing = summary(
            Filter {
                to: Some(at("00:00:00")),
                ..Filter::default()
            },
            Some(Per::Day),
        );
        assert_eq!(
            (&nothing["total"], &nothing["first_at"]),
            (&json!(0), &Value::Null)
        );
        assert_eq!(nothing["buckets"], json!([]));
    }

    #[test]
    fn buckets_follow_utc_days_and_calendar_months() {
        let second = |text: &str| ts(text).timestamp() as u32;
        let leap = second("2024-02-29T23:59:59Z");
        let month = (
            second("2024-02-01T00:00:00Z"),
            second("2024-03-01T00:00:00Z"),
        );
        assert_eq!(Per::Month.bounds(leap), month);
        let day = (
            second("2024-02-29T00:00:00Z"),
            second("2024-03-01T00:00:00Z"),
        );
        assert_eq!(Per::Day.bounds(leap), day);
    }

    #[test]
    fn unknown_dictionary_ids_are_noticed() {
        let index = index();
        assert!(!index.knows(&batch(&[(9, 0, "06:00:00", 1, 9, 1)])));
        assert!(!index.knows(&batch(&[(9, 0, "06:00:00", 3, 1, 2)])));
    }
}
