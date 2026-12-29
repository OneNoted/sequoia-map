# Season storage

Migration 017 creates empty tables. On a populated database the sampler keeps
writing the original rows until the first day is packed. Fresh databases use
compact storage immediately. Keep both rollback images on 017 before packing.

Run from the root with the active server sampling and the previous writer gone.

```sh
psql -X -f ops/storage/pack-seasons.sql
```

Each UTC day commits on its own. Run the same command after interruption.
The server sees the original day or the complete replacement in one snapshot.
The original rows stay on disk. A day groups sightings by exact guild identity,
season, territory count and rating. Each sighting keeps its poll ID, gain and
rank. Polls keep the original observation and insertion times. Late arrivals
can have different gains than timestamp order suggests. A fallback poll ranks
only its responders. The history endpoints return both values.

The unique change index handles sample inserts and exact guild lookups. The day
index bounds history pages, and the lowercase guild index serves series and
component queries. Poll IDs join sightings to clocks. The clock pair identifies
a repeated poll. Retention advances the read cutoff without erasing any samples.

Before copying, require zero rows from `SELECT * FROM season_unpacked LIMIT 1`.
Keep the schema but omit the original table's data from the new database only
after comparison. Roll back to the previous 017-aware image. To return to an
older sampler, stop sampling, finish packing, then copy the visible rows back
using `INSERT INTO season_guild_observations SELECT * FROM season_samples ON CONFLICT DO NOTHING`.
Keep the migration directory in place. Before resuming compact sampling, use
a fresh restore of that expanded table with migration 017 applied once.

Run `psql -X -f ops/storage/test-seasons.sql` on a disposable database for a
transactional comparison of every field, including duplicate and late samples.
