# Moving the map

## Canonical reports

The live ingest route stages accepted updates in the history writer. Its commit
still inserts canonical reports, and the unique idempotency index suppresses
retries. The conversion, verification and rollback commands also use this table.
The handoff probe checks its locks and the order of report keys. No public page
reads archived reports. A quiet table alone cannot justify removing the writer
or discarding its keys.

Run the shared monthly exporter from the backend Rust workspace on a trusted
host with `DATABASE_URL` set to the source. Use the absolute path to this
checkout in `MAP`. The dataset is for converted reports without raw payloads.
A raw payload makes the required timestamp null and stops the exporter.
Each file keeps all other fields. Recover `received_at` from `at` and the
runtime bytes with `decode(runtime_hex, 'hex')`. Retain the territory, source,
guild and static dictionaries with their original IDs.

```sh
set -eu
cargo build --locked --release -p sequoia-archive
for month in 2026-03 2026-04 2026-05 2026-06 2026-07; do
    target/release/sequoia-archive "$MAP/ops/storage/map_reports.sql" "$month" /archive
done
target/release/sequoia-archive "$MAP/ops/storage/map_reports.sql" check /archive
```

Files cover closed UTC receipt months. Each file is ordered by guild, receipt
time and ID. The exporter compares every field against a second scan of the
same snapshot before sealing it. The source column warning covers the two
aliases above and the required absence of raw payloads. Back up both dataset
files, the Parquet files and their seals. Repeat `check` after freezing writes
at cutover. It fails on new months without seals or changes to sealed months.
Preserve the sequence high water mark and idempotency keys on the
destination. Until those keys are accounted for, keep full reports in the database.

## Gateway

Iris restores reporters, identities and unused challenges from SQLite. Keep
those tables and their indexes. The service records raw submissions before
corroboration and expires them after seven days by default. No startup or
serving query reads them. Managed deployments write through the `raw_reports`
view to `managed_reports`. Keep the view and triggers while the writer handoff
uses them.

Stop writes at handoff and run the following command on a trusted host with
the SQLite database and its WAL together. Use a new destination. Switch only
after success. The source stays intact. The copy reclaims free pages and uses
full auto-vacuum to return pages after future retention deletes.

```sh
python3 ops/storage/compact-ingest.py source.db destination.db
```

Keep the original file for rollback. Transfer the pending queue, replay
windows and throttles through handoff too.

## Rolling updates

Once the cluster owns releases, retire Coolify provisioning, Docker discovery,
Compose candidate creation and cleanup, the host release timer and image
selection scripts. Keep the current deployment path until the switch.

Readiness alone does not move an established event stream. Keep the stream
router or equivalent ordered drain and resume, the writer lease and database
guards, and the paused standby protocol. Before routing to a candidate, flush
pending history and transfer the snapshot, sequence reservation, poll deadline,
overrides, official state and war cache. Iris needs exclusive access to its
SQLite volume and the in-memory handoff. Preserve earlier hashed client assets,
the private ingest boundary and the trusted proxy policy. Exercise the stream
and gateway probes across rollout and rollback before removing host routing.
