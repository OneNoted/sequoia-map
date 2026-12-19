# Resource ticks

A tick estimates when territories sent resources along their routes. A sample is
one publication of stored amounts. A sample can arrive late and two samples can
describe different stock levels during the same tick.

## Joining the data

Use the map database with a read-only role. All instants are UTC. The tick ID is
the first storage change's stream position. It is permanent and sparse. Subtract
times to measure durations.

```sql
SELECT * FROM resource_tick_at('2026-12-19 11:42:00+00');

SELECT tick_id, best_at, earliest_at, latest_at, period_us, missed, continuity
FROM resource_ticks
WHERE best_at >= '2026-12-19 11:00+00' AND best_at < '2026-12-19 12:00+00'
ORDER BY best_at;

SELECT s.tick_id, s.stream_seq, s.production_age_us, s.stored_changes,
       s.published_at, s.observed_at, h.changes
FROM resource_samples s JOIN history_api_state h USING (stream_seq)
WHERE s.tick_id = 5080332 ORDER BY s.stream_seq;
```

`sequoia-server ticks changes 5080332` uses `DATABASE_URL` without running
migrations. It decodes the last query's compact payloads to the same named
territories and changed fields as history events. Each stored amount is an
absolute reading. For a delta, compare consecutive amounts for that holding.
Never infer a transfer between two specific territories from a delta alone.

For a local table of tower readings, join with
`CROSS JOIN LATERAL resource_tick_at(r.observed_at) AS t`. The placement can be
`bounded` or `uncertain` around a boundary. The latter returns the best ID and
an adjacent candidate when available. `gap` and `unobserved` return a null ID.
Use only bounded placements for labels that must be unambiguous. For stock
observations always join on `stream_seq`. A receipt can lag the represented
traversal by more than a period.

## Reading the clock

A non-HQ producer that empties its emeralds on traversal then accumulates
roughly `age × hourly generation / 3600`. In the first 74,121 storage samples
the modal age clustered at four-second increments. The clock excludes capped
stock and non-producers. It averages ages within one increment of the modal
second, requiring at least eight votes and one third of eligible territories.
The support counts are in `resource_samples`.

In the 45 minutes ending at noon UTC on 19 December, the two groups had medians
of 76 and 437 territories. All 25 smaller bursts repeated the same production
age within two seconds. All 23 larger bursts changed it. Repeating the phase
leaves ordinary producers at their previous amounts while HQs and territories
with changing balances still move. Over the whole archive, publications changing
at most half the map followed the previous one by 59.99 seconds on average,
against 50.82 seconds for the larger group. Neither size is a tick detector.

The existing poll supplies the evidence. `TerritoryLastTick` dates the API
publication. The previous and current cache origins constrain the publication
when that stamp is absent, repeated or implausible. Origins use Date minus Age,
allow a second of rounding and use Expires minus max-age where consistent.
Older history has only receipt times of changed states. The nominal publication
is one polling interval earlier, with a window from the previous receipt less
the cache lifetime through this receipt. Missing quiet polls widen that window.

Subtract the production age to get `measured_at`. Allow one four-second
production step on either side, capped at the publication time. A null lower
bound means unknown. These bounds depend on the producer model and API clock.
They cannot bound an unreported delay between the game and the API's own
snapshot. A wall-clock prediction checked against the next measurement tests
repeatability. It cannot establish when a defence was charged.

The median pairwise slope of up to 21 distinct boundaries estimates the period.
The median projected time gives `best_at`, constrained to the new evidence.
Repeated observations keep their original ID. A large phase change starts a
new fit. A short gap gets an estimated count only if the period and window
identify a single multiple within the tolerance. A null `missed` means the
count is unknown. No synthetic ticks fill a gap. `phase_break` can indicate a
game restart, but the API supplies no restart event. `interruption` records a
poller restart, failed fetch or polling gap separately. A delayed delivery
whose window contains the next prediction but ends before the following one
keeps that next tick and records `delayed`. It counts in the sequence but
contributes no timing point to the slope fit. After a break, a change larger
than one production step needs ten fresh points before replacing the learned
period. `history_resource_poll`
retains quiet polls and failures, which have null headers. Historical gaps
without these records have no attributed cause.

## Reproducing the checks

```sh
sequoia-server ticks watch 7260 > field.jsonl
python3 scripts/tick-accuracy.py field.jsonl towers.tsv
psql -XAt -c 'SELECT row_to_json(t) FROM resource_ticks t ORDER BY best_at' > ticks.jsonl
python3 scripts/tick-accuracy.py ticks.jsonl towers.tsv
```

The observation command runs independently of the server and needs no database.
It uses one public territory request per ten seconds or less. The live server
reuses its own poll. The score uses forecasts issued before the earliest
plausible boundary and before the forecast itself. The error is against
`measured_at`, before fitting the new point. Multi-tick gaps are excluded.

For the optional second input, use this query in a **read-only** backend session
and pipe its output to a private local file. The map has no backend credentials.

```sql
COPY (
    SELECT territory, observed_at, ehp, dps FROM war_tower_readings
    WHERE observed_at IS NOT NULL AND ehp IS NOT NULL AND dps IS NOT NULL
    ORDER BY territory, observed_at
) TO STDOUT;
```

The independent check uses consecutive readings of the same territory up to
eight seconds apart with identical initial EHP as a proxy for one war. It
counts changes straddling a best boundary, changes compatible with a boundary
window and changes straddling the halfway point as a control. Multiple members
can observe one war. Zero DPS changes leave the recomputation hypothesis open.

## Operations

The history writer persists poll metadata in the state transaction. An
independent worker processes up to 512 state rows per transaction and saves
the fitted clock, feed, producer stocks and cursor with the results. It holds
the writer gate for one page and reloads the committed cursor on every page.
A freeze flushes pending polls with history. The next writer resumes at the
first unindexed state, including any rows committed just before the freeze.
The transferred poll deadline distinguishes a warm swap from a cold restart.
Both recover the latest clock gauges from storage.

The managed candidate runs migration 016 while the old writer serves. It
creates only new objects and seeds one cursor row. The managed setup then
fences poll and sample inserts and cursor updates with `require_map_writer`.
The handoff payload stays unchanged. During a rollback the previous release
continues recording official state. Its changes use archive timing when the
clock returns because that release does not record poll headers.

For a disposable database restored from an archive, `sequoia-server history ticks`
runs catch-up synchronously and requires the exclusive writer lease.
`ticks changes` and `ticks watch` run without migrations or a lease.

On the existing Prometheus scrape, divide rates of
`sequoia_resource_prediction_error_seconds_total` and
`sequoia_resource_predictions_inside_total` by the rate of
`sequoia_resource_predictions_total` for mean absolute error and coverage.
These counters score timed publications only. Also check
`sequoia_resource_period_seconds`, `sequoia_resource_window_seconds`,
`sequoia_resource_last_observation_timestamp_seconds`, missed ticks, unknown
gaps and index errors. A stale clock warrants checking failed polls, the cursor
against the newest state position and database query time in `pg_stat_statements`.
