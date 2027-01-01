use std::cmp::Reverse;
use std::collections::HashMap;
use std::io;
use std::ops::Range;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use chrono::{DateTime, Datelike, Days, Months, NaiveDate, NaiveTime, Utc};
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::state::AppState;
use storage::{List, Row, Store};

mod storage;

const UNKNOWN: u32 = u32::MAX;
const AFTER_START: Duration = Duration::from_secs(5);
const LOAD_RETRY: Duration = Duration::from_secs(300);
const TOP_UP_EVERY: Duration = Duration::from_secs(3);
const TOP_UP_LIMIT: Duration = Duration::from_secs(2);

type FactRow = (i64, i16, DateTime<Utc>, i16, i32, Option<i32>);
type TerritoryRow = (i16, String);
type GuildRow = (i32, String, String, String);
type Dictionaries = (Vec<TerritoryRow>, Vec<GuildRow>);

const LOAD_BATCH: usize = 8192;
const START: (i64, i16) = (i64::MIN, i16::MIN);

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
    store: Store,
    all: List,
    pruned: bool,
    last: Option<(u32, u32)>,
    by_territory: Vec<List>,
    by_guild: Vec<List>,
    territories: Vec<String>,
    identities: HashMap<u32, Identity>,
    guilds: Vec<Guild>,
    by_uuid: HashMap<String, u32>,
    by_name: HashMap<String, u32>,
}

impl Default for Index {
    fn default() -> Self {
        Self {
            through: START,
            store: Store::default(),
            all: List::default(),
            pruned: false,
            last: None,
            by_territory: Vec::new(),
            by_guild: Vec::new(),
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
    if ranked.len() > limit {
        ranked.select_nth_unstable(limit);
        ranked.truncate(limit);
    }
    ranked.sort_unstable();
    ranked
        .into_iter()
        .map(|(count, _, id)| view(id, count.0))
        .collect()
}

fn is_made_up(uuid: &str) -> bool {
    uuid.as_bytes().get(14) == Some(&b'5')
}

impl Index {
    fn knows(&self, batch: &[FactRow]) -> bool {
        batch.iter().all(|&(_, _, _, territory, guild, previous)| {
            self.identities.contains_key(&(guild as u32))
                && previous.is_none_or(|id| self.identities.contains_key(&(id as u32)))
                && self
                    .territories
                    .get(territory as u16 as usize)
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
        self.by_territory
            .resize_with(self.territories.len(), List::default);
        self.by_guild.resize_with(self.guilds.len(), List::default);
    }

    fn append(&mut self, batch: Vec<FactRow>) -> io::Result<()> {
        if batch.len() > (u32::MAX - self.all.len) as usize {
            return Err(io::Error::other("capture index capacity exceeded"));
        }
        for (seq, ordinal, time, territory, id, previous_id) in batch {
            let at = u32::try_from(time.timestamp()).unwrap_or(0);
            let rank = match self.last {
                Some((last, rank)) if at == last => rank + 1,
                Some((last, _)) if at < last => {
                    self.all.before(&self.store, (at, u32::MAX), UNKNOWN)?.0
                        - self.all.before(&self.store, (at, 0), UNKNOWN)?.0
                }
                _ => 0,
            };
            let lookup = |id: i32| {
                self.identities
                    .get(&(id as u32))
                    .map_or(UNKNOWN, |i| i.guild)
            };
            let guild = lookup(id);
            let previous = previous_id.map_or(UNKNOWN, lookup);
            let territory = u32::from(territory as u16);
            let row = Row {
                at,
                rank,
                territory,
                guild,
                previous,
            };
            let all = self.all.prepare(&mut self.store, row, UNKNOWN)?;
            let region = self.by_territory.get_mut(territory as usize);
            let region = region
                .map(|list| list.prepare(&mut self.store, row, UNKNOWN))
                .transpose()?;
            let sides = [Some(guild), (previous != guild).then_some(previous)];
            let splits = sides.map(|side| {
                let Some(side) = side else { return Ok(None) };
                self.by_guild
                    .get_mut(side as usize)
                    .map(|list| list.prepare(&mut self.store, row, side))
                    .transpose()
            });
            let [won, lost] = splits;
            let (won, lost) = (won?, lost?);
            self.all.insert(&mut self.store, row, UNKNOWN, all);
            if let Some(split) = region {
                self.by_territory[territory as usize].insert(&mut self.store, row, UNKNOWN, split);
            }
            for (side, split) in [(guild, won), (previous, lost)] {
                if let Some(split) = split {
                    self.by_guild[side as usize].insert(&mut self.store, row, side, split);
                }
            }
            if let Some(g) = self.guilds.get_mut(previous as usize)
                && g.newest == 0
                && let Some(previous_id) = previous_id
            {
                g.shown = previous_id as u32;
            }
            if let Some(g) = self.guilds.get_mut(guild as usize) {
                g.shown = id as u32;
                g.newest = g.newest.max(at);
            }
            self.last = self.last.max(Some((at, rank)));
            self.through = (seq, ordinal);
        }
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        self.all.finish(&mut self.store)?;
        for list in self.by_territory.iter_mut().chain(&mut self.by_guild) {
            list.finish(&mut self.store)?;
        }
        Ok(())
    }

    fn expire(&mut self, cutoff: u32) {
        let before = self.all.len;
        self.all.expire(&mut self.store, cutoff, false);
        self.pruned |= self.all.len < before;
        for list in &mut self.by_territory {
            list.expire(&mut self.store, cutoff, true);
        }
        for list in &mut self.by_guild {
            list.expire(&mut self.store, cutoff, false);
        }
    }

    pub fn find_guild(&self, wanted: &str) -> Option<u32> {
        let same = |text: &str| text.trim().eq_ignore_ascii_case(wanted.trim());
        self.identities
            .iter()
            .filter_map(|(&id, identity)| {
                let guild = self.guilds.get(identity.guild as usize)?;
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

    fn candidates(&self, filter: Filter) -> &List {
        let territory = filter
            .territory
            .and_then(|id| self.by_territory.get(usize::from(id)));
        let guilds = [filter.guild, filter.against].map(|id| self.by_guild.get(id? as usize));
        [territory, guilds[0], guilds[1]]
            .into_iter()
            .flatten()
            .min_by_key(|list| list.len)
            .unwrap_or(&self.all)
    }

    fn window(&self, list: &List, filter: Filter, id: u32) -> io::Result<(Range<u32>, u32)> {
        let before = |time| list.before(&self.store, (first_second(time), 0), id);
        let (start, taken) = filter.from.map_or(Ok((0, 0)), before)?;
        let (end, wins) = filter.to.map_or(Ok((list.len, list.taken)), before)?;
        Ok((start..end.max(start), wins.saturating_sub(taken)))
    }

    fn hits(filter: Filter, row: Row) -> bool {
        filter
            .territory
            .is_none_or(|id| u32::from(id) == row.territory)
            && filter.guild.is_none_or(|ours| {
                let rival = |other| filter.against.is_none_or(|theirs| theirs == other);
                (row.guild == ours && rival(row.previous))
                    || (row.previous == ours && rival(row.guild))
            })
    }

    fn held(&self, row: Row) -> io::Result<Option<u32>> {
        let Some(list) = self.by_territory.get(row.territory as usize) else {
            return Ok(None);
        };
        Ok(list
            .predecessor(&self.store, row)?
            .filter(|prior| prior.guild == row.previous)
            .and_then(|prior| row.at.checked_sub(prior.at)))
    }

    pub fn page(
        &self,
        filter: Filter,
        before: Option<Cursor>,
        limit: usize,
    ) -> io::Result<Page<'_>> {
        let list = self.candidates(filter);
        let (window, _) = self.window(list, filter, UNKNOWN)?;
        let mut end = window.end;
        if let Some(cursor) = before {
            let first = self.all.before(&self.store, (cursor.at, 0), UNKNOWN)?.0;
            let pos = first.saturating_add(cursor.rank);
            if pos < self.all.len {
                let row = self.all.get(&self.store, pos)?;
                end = end.min(list.before(&self.store, (row.at, row.rank), UNKNOWN)?.0);
            }
        }
        let mut rows = std::collections::VecDeque::with_capacity(limit + 1);
        let mut total = 0;
        if filter.against.is_some() || (filter.territory.is_some() && filter.guild.is_some()) {
            self.visit_filtered(list, window, filter, |pos, row| {
                total += 1;
                if pos < end {
                    if rows.len() > limit {
                        rows.pop_front();
                    }
                    rows.push_back(row);
                }
            })?;
        } else {
            total = window.len() as u32;
            let end = end.max(window.start);
            let start = window.start.max(end.saturating_sub(limit as u32 + 1));
            list.visit(&self.store, start..end, |chunk| rows.extend(chunk))?;
        }
        let next = if rows.len() > limit {
            rows.pop_front();
            rows.front().map(|r| {
                Cursor {
                    at: r.at,
                    rank: r.rank,
                }
                .to_string()
            })
        } else {
            None
        };
        let captures = rows
            .into_iter()
            .rev()
            .map(|row| {
                Ok(Capture {
                    at: moment(row.at).to_rfc3339(),
                    territory: self.territory_name(row.territory as u16),
                    guild: self.guild_view(row.guild),
                    previous: self.guild_view(row.previous),
                    held_seconds: self.held(row)?,
                })
            })
            .collect::<io::Result<_>>()?;
        Ok(Page {
            scope: self.scope(filter),
            total,
            captures,
            next,
        })
    }

    fn visit_filtered(
        &self,
        list: &List,
        window: Range<u32>,
        filter: Filter,
        mut visit: impl FnMut(u32, Row),
    ) -> io::Result<()> {
        let mut pos = window.start;
        list.visit(&self.store, window, |chunk| {
            for &row in chunk {
                if Self::hits(filter, row) {
                    visit(pos, row);
                }
                pos += 1;
            }
        })
    }

    pub fn summary(
        &self,
        filter: Filter,
        limit: usize,
        per: Option<Per>,
    ) -> io::Result<Summary<'_>> {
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
        let list = self.candidates(filter);
        let (window, _) = self.window(list, filter, UNKNOWN)?;
        if filter.guild.is_none() && filter.territory.is_none() {
            total = window.len() as u32;
            if total > 0 {
                let bounds = Filter {
                    from: filter.from.filter(|_| self.pruned || window.start != 0),
                    to: filter.to.filter(|_| window.end != self.all.len),
                    ..filter
                };
                if (bounds.from.is_some() || bounds.to.is_some())
                    && window.len().div_ceil(storage::BLOCK) < territories.len() + takers.len()
                {
                    self.all.visit(&self.store, window.clone(), |rows| {
                        for row in rows {
                            count(&mut territories, row.territory);
                            count(&mut takers, row.guild);
                            if row.guild != row.previous {
                                count(&mut losers, row.previous);
                            }
                        }
                    })?;
                } else {
                    for (id, list) in self.by_territory.iter().enumerate() {
                        territories[id] = self.window(list, bounds, UNKNOWN)?.0.len() as u32;
                    }
                    for (id, list) in self.by_guild.iter().enumerate() {
                        let (rows, wins) = self.window(list, bounds, id as u32)?;
                        takers[id] = wins;
                        losers[id] = (rows.len() as u32)
                            .checked_sub(wins)
                            .ok_or_else(|| io::Error::other("invalid capture side count"))?;
                    }
                }
                let first = self.all.get(&self.store, window.start)?.at;
                let last = self.all.get(&self.store, window.end - 1)?.at;
                span = Some((first, last));
                if let Some(per) = per {
                    let mut pos = window.start;
                    while pos < window.end {
                        let at = self.all.get(&self.store, pos)?.at;
                        let (start, end) = per.bounds(at);
                        let next = if end > at {
                            self.all
                                .before(&self.store, (end, 0), UNKNOWN)?
                                .0
                                .min(window.end)
                        } else {
                            window.end
                        };
                        buckets.push((start, next - pos, 0, 0));
                        pos = next;
                    }
                }
            }
        } else {
            self.visit_filtered(list, window, filter, |_, row| {
                let Row {
                    territory,
                    guild,
                    previous,
                    at,
                    ..
                } = row;
                let (took, gave) = (u32::from(guild == ours), u32::from(previous == ours));
                total += 1;
                taken += took;
                lost += gave;
                span = Some((span.map_or(at, |(first, _)| first), at));
                count(&mut takers, guild);
                count(&mut losers, previous);
                count(&mut territories, territory);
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
            })?;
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
        Ok(Summary {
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
        })
    }
}

async fn dictionaries(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> Result<Dictionaries, sqlx::Error> {
    Ok((
        sqlx::query_as("SELECT id, name FROM history_territory")
            .fetch_all(&mut **tx)
            .await?,
        sqlx::query_as("SELECT id, uuid, name, prefix FROM history_guild ORDER BY id")
            .fetch_all(&mut **tx)
            .await?,
    ))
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

    pub fn cutoff() -> Option<DateTime<Utc>> {
        let age = chrono::TimeDelta::try_days(crate::config::territory_history_retention_days())?;
        Utc::now().checked_sub_signed(age)
    }

    pub fn available(&self) -> bool {
        self.read(|_| ()).is_some()
    }

    pub async fn ready(&self) -> bool {
        if self.available() {
            return true;
        }
        let _refresh = self.checked.lock().await;
        self.available()
    }

    pub fn invalidate(&self) {
        self.index
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }

    #[cfg(test)]
    pub fn fail_next_write(&self) {
        let mut index = self.index.write().unwrap();
        let store = &mut index.as_mut().unwrap().store;
        store.fail_writes = true;
    }

    #[cfg(test)]
    pub async fn forget_check(&self) {
        *self.checked.lock().await = None;
    }

    pub async fn extend(self: &Arc<Self>, pool: &sqlx::PgPool) -> Result<usize, sqlx::Error> {
        let current = self.read(|index| index.through);
        let mut tx = pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        let facts = |(seq, ordinal): (i64, i16), limit: Option<i64>| {
            sqlx::query_as::<_, FactRow>(
                "SELECT stream_seq, ordinal, recorded_at, territory_id, guild_id, prev_guild_id \
                 FROM history_fact WHERE take AND (stream_seq, ordinal) > ($1, $2) \
                 ORDER BY stream_seq, ordinal LIMIT $3",
            )
            .bind(seq)
            .bind(ordinal)
            .bind(limit)
        };
        let Some(mut through) = current else {
            let names = dictionaries(&mut tx).await?;
            let (send, mut receive) = tokio::sync::mpsc::channel(1);
            let worker = tokio::task::spawn_blocking(move || {
                let mut index = Index::default();
                index.learn(names);
                while let Some(rows) = receive.blocking_recv() {
                    index.append(rows)?;
                }
                index.finish()?;
                Ok::<_, io::Error>(index)
            });
            {
                let mut batches = facts(START, None).fetch(&mut *tx).try_chunks(LOAD_BATCH);
                while let Some(rows) = batches.try_next().await.map_err(|error| error.1)? {
                    if send.send(rows).await.is_err() {
                        break;
                    }
                }
            }
            drop(send);
            let index = worker.await.map_err(io::Error::other)??;
            tx.commit().await?;
            let added = index.all.len as usize;
            self.index
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert(index);
            return Ok(added);
        };
        let mut added = 0;
        let mut updating: Option<Index> = None;
        loop {
            let rows = facts(through, Some(LOAD_BATCH as i64))
                .fetch_all(&mut *tx)
                .await?;
            let Some(&(seq, ordinal, ..)) = rows.last() else {
                break;
            };
            let count = rows.len();
            let known = match &updating {
                Some(index) => index.knows(&rows),
                None => self.read(|index| index.knows(&rows)) == Some(true),
            };
            let extra = if known {
                Dictionaries::default()
            } else {
                dictionaries(&mut tx).await?
            };
            let mut index = match updating.take() {
                Some(index) => index,
                None => {
                    let mut current = self.index.write().unwrap_or_else(PoisonError::into_inner);
                    let Some(index) = current.take_if(|index| index.through == through) else {
                        return Ok(0);
                    };
                    index
                }
            };
            updating = Some(
                tokio::task::spawn_blocking(move || {
                    index.learn(extra);
                    index.append(rows)?;
                    Ok::<_, io::Error>(index)
                })
                .await
                .map_err(io::Error::other)??,
            );
            through = (seq, ordinal);
            added += count;
            if count < LOAD_BATCH {
                break;
            }
        }
        tx.commit().await?;
        if let Some(index) = updating {
            self.index
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .replace(index);
        }
        Ok(added)
    }

    pub async fn load(self: &Arc<Self>, pool: &sqlx::PgPool) {
        let started = Instant::now();
        match self.extend(pool).await {
            Ok(captures) => {
                *self.checked.lock().await = Some(Instant::now());
                let load_ms = started.elapsed().as_millis();
                tracing::info!(captures, load_ms, "capture index loaded");
            }
            Err(error) => tracing::warn!(%error, "capture index load failed"),
        }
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
            if recent(&checked) || !captures.available() {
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
    tokio::time::sleep(AFTER_START).await;
    loop {
        if !state.captures.ready().await {
            state.captures.load(pool).await;
        }
        tokio::time::sleep(LOAD_RETRY).await;
        if let Some(cutoff) = Captures::cutoff()
            && let Some(index) = state
                .captures
                .index
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .as_mut()
        {
            index.expire(first_second(cutoff));
        }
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

    fn batch(rows: &[(i64, i16, &str, i16, i32, i32)]) -> Vec<FactRow> {
        let mut batch = Vec::new();
        for &(seq, ordinal, time, territory, guild, previous) in rows {
            batch.push((seq, ordinal, at(time), territory, guild, Some(previous)));
        }
        batch
    }

    fn index() -> Index {
        let mut index = Index::default();
        index.learn(dictionaries());
        index
            .append(batch(&[
                (1, 0, "01:00:00", 1, 1, 2),
                (2, 0, "02:00:00", 1, 2, 1),
                (3, 0, "02:00:00", 2, 3, 2),
                (3, 1, "02:00:00", 1, 3, 2),
                (4, 0, "03:00:00", 1, 1, 3),
                (5, 0, "04:00:00", 1, 4, 2),
            ]))
            .unwrap();
        index
    }

    fn page(index: &Index, filter: Filter, before: Option<&str>, limit: usize) -> Value {
        let before = before.map(|cursor| cursor.parse().expect("cursor"));
        serde_json::to_value(index.page(filter, before, limit).unwrap()).expect("page")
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
    fn expired_blocks_can_be_reused_without_changing_cursors_sides_or_holds() {
        let mut index = Index::default();
        index.learn(dictionaries());
        let start = at("00:00:00");
        let facts = |n: i64| {
            (
                n,
                0,
                start + chrono::TimeDelta::seconds(n),
                1,
                1 + (n % 2) as i32,
                Some(2 - (n % 2) as i32),
            )
        };
        index.append((0..1024).map(facts).collect()).unwrap();
        index.finish().unwrap();
        let from = start + chrono::TimeDelta::seconds(768);
        let filter = Filter {
            from: Some(from),
            ..Filter::default()
        };
        let before = page(&index, filter, None, 300);
        let first = page(&index, filter, None, 3);
        let next = first["next"].as_str();
        let second = page(&index, filter, next, 3);
        let summary = |index: &Index| {
            serde_json::to_value(index.summary(filter, 2, Some(Per::Day)).unwrap()).unwrap()
        };
        let expected = summary(&index);
        index.expire(first_second(from));
        assert_eq!(index.all.len, 256);
        assert_eq!(page(&index, filter, None, 300), before);
        assert_eq!(page(&index, filter, next, 3), second);
        assert_eq!(summary(&index), expected);
        index.append((1024..1536).map(facts).collect()).unwrap();
        assert_eq!(index.summary(filter, 2, None).unwrap().total, 768);
    }

    #[test]
    fn cursor_older_than_the_new_window_returns_an_empty_page() {
        let mut index = index();
        for sealed in [false, true] {
            if sealed {
                index.finish().unwrap();
            }
            let first = page(&index, Filter::default(), None, 3);
            let filter = Filter {
                from: Some(at("02:00:01")),
                ..Filter::default()
            };
            let rest = page(&index, filter, first["next"].as_str(), 3);
            assert_eq!(rest["captures"], json!([]));
            assert_eq!(rest["total"], 2);
            assert!(rest["next"].is_null());
        }
    }

    #[test]
    fn known_scopes_without_any_captures_have_empty_pages_and_summaries() {
        let mut index = Index::default();
        index.learn(dictionaries());
        index.finish().unwrap();
        for filter in [
            Filter {
                territory: index.find_territory("Ragni"),
                ..Filter::default()
            },
            Filter {
                guild: guild(&index, "Bravo"),
                ..Filter::default()
            },
        ] {
            assert_eq!(index.page(filter, None, 3).unwrap().total, 0);
            assert_eq!(index.summary(filter, 5, Some(Per::Day)).unwrap().total, 0);
        }
    }

    #[tokio::test]
    async fn concurrent_requests_wait_for_publication_during_a_refresh() {
        let captures = Captures::default();
        assert!(!captures.ready().await);
        let refreshing = captures.checked.lock().await;
        let mut ready = Box::pin(captures.ready());
        assert!(futures::poll!(&mut ready).is_pending());
        captures.index.write().unwrap().replace(Index::default());
        drop(refreshing);
        assert!(ready.await);
    }

    #[test]
    fn rebuilding_a_missing_index_waits_minutes() {
        assert!(LOAD_RETRY >= Duration::from_secs(120));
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
            index.page(filter, None, 10).unwrap().total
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

        index
            .append(batch(&[
                (6, 0, "05:00:00", 1, 2, 4),
                (7, 0, "02:30:00", 2, 1, 3),
                (8, 0, "00:30:00", 2, 2, 1),
            ]))
            .unwrap();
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
        index
            .append(batch(&[
                (6, 0, "02:20:00", 1, 1, 3),
                (7, 0, "02:40:00", 1, 3, 1),
            ]))
            .unwrap();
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
        loaded.append(batch(&rows)).unwrap();
        let mut grown = Index::default();
        grown.learn(dictionaries());
        for row in rows {
            grown.append(batch(&[row])).unwrap();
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
        index.append(new).unwrap();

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
        at_once.append(batch(&rows)).unwrap();
        let mut later = Index::default();
        later.learn((territories(), old.to_vec()));
        later.append(batch(&rows[..2])).unwrap();
        later.learn((territories(), [&old[..], &new[..]].concat()));
        later.append(batch(&rows[2..])).unwrap();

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
        index.append(batch(&[(6, 0, "05:00:00", 1, 2, 4)])).unwrap();
        assert_eq!(name(&index), "Bravo");
        index.append(batch(&[(7, 0, "06:00:00", 1, 3, 2)])).unwrap();
        assert_eq!(name(&index), "Charlie");
        assert_eq!(index.find_guild("nobody"), None);
        let nameless = index.find_guild("nameless").expect("guild");
        let view = serde_json::to_value(index.guild_view(nameless)).expect("view");
        assert_eq!(view["uuid"], Value::Null);
    }

    #[test]
    fn a_summary_counts_sides_rivals_and_buckets() {
        let index = index();
        let summary = |filter, per| {
            serde_json::to_value(index.summary(filter, 1, per).unwrap()).expect("summary")
        };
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

    #[test]
    fn late_capture_at_a_full_tail_preserves_the_last_second() {
        let start = at("00:00:00");
        let fact = |seq, seconds| {
            (
                seq,
                0,
                start + chrono::TimeDelta::seconds(seconds),
                1,
                1,
                Some(2),
            )
        };
        let mut index = Index::default();
        index.learn(dictionaries());
        index
            .append((1..=128).map(|i| fact(i, 2 * i)).collect())
            .unwrap();
        index.append(vec![fact(129, 255)]).unwrap();
        let filter = Filter {
            from: Some(start + chrono::TimeDelta::seconds(256)),
            ..Filter::default()
        };
        let totals = |index: &Index| {
            let page = index.page(filter, None, 10).unwrap();
            let summary = index.summary(filter, 2, None).unwrap();
            (page.total, page.captures.len(), summary.total)
        };
        let open = totals(&index);
        index.finish().unwrap();
        assert_eq!([open, totals(&index)], [(1, 1, 1); 2]);
    }

    #[test]
    fn a_late_capture_in_a_sealed_second_keeps_existing_cursors_and_recomputes_holds() {
        let mut index = Index::default();
        index.learn(dictionaries());
        let mut rows = Vec::new();
        for seq in 1..=300 {
            rows.push((seq, 0, at("01:00:00"), 1, 1, Some(2)));
        }
        rows.push((301, 0, at("03:00:00"), 1, 2, Some(3)));
        index.append(rows).unwrap();
        index.finish().unwrap();
        let filter = Filter {
            territory: Some(1),
            ..Filter::default()
        };
        let first = page(&index, filter, None, 100);
        assert!(first["captures"][0]["held_seconds"].is_null());
        index
            .append(batch(&[
                (302, 0, "01:00:00", 1, 3, 1),
                (302, 1, "02:00:00", 1, 3, 3),
                (303, 0, "04:00:00", 2, 1, 3),
            ]))
            .unwrap();
        let next = page(&index, filter, first["next"].as_str(), 500);
        assert_eq!(next["total"], 303);
        assert_eq!(times(&next).len(), 201);
        let updated = page(&index, filter, None, 4);
        assert_eq!(
            times(&updated),
            ["03:00:00", "02:00:00", "01:00:00", "01:00:00"]
        );
        assert_eq!(updated["captures"][0]["held_seconds"], 3600);
        assert_eq!(updated["captures"][2]["held_seconds"], 0);
        let filtered = Filter {
            guild: guild(&index, "Bravo"),
            against: guild(&index, "Alpha"),
            ..filter
        };
        let page1 = page(&index, filtered, None, 137);
        let page2 = page(&index, filtered, page1["next"].as_str(), 500);
        assert_eq!(page1["total"], 300);
        assert_eq!(times(&page2).len(), 163);
        assert!(page2["next"].is_null());
        let summary = index
            .summary(
                Filter {
                    from: Some(at("01:00:00.1")),
                    to: Some(at("04:00:00")),
                    ..Filter::default()
                },
                10,
                Some(Per::Day),
            )
            .unwrap();
        assert_eq!(summary.total, 2);
        assert_eq!(summary.top_losers.len(), 1);
        assert_eq!(summary.top_losers[0].captures, 1);
        assert_eq!(summary.buckets.unwrap()[0].total, 2);
    }
}
