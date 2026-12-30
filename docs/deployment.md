# Deployment and operations

## Live releases

For ready pull requests that OneNoted opens from this repository into main,
[CI](../.github/workflows/ci.yml) runs Rust checks and
[builds the selected images](../.github/workflows/build-images.yml) in parallel.
After both succeed, CI checks that the PR is still ready and the head and base
are unchanged, then squash-merges the checked head. Keep work in draft to
hold it. Marking it ready starts the checks. If main moves, update the branch
to check the new base. Outside contributions require a manual merge.

CI sends a [repository dispatch](https://docs.github.com/actions/how-tos/write-workflows/choose-when-workflows-run/trigger-a-workflow)
after merging because a workflow token's push does not start workflows.
Ordinary pushes to main also start [Deploy Images](../.github/workflows/deploy-images.yml).
The last successful publication supplies unchanged digests. The selector
recomputes the required images and reuses checked digests from the merged PR
only when the Git tree matches.

Changes confined to the map’s source, HTML and CSS can replace just
`/app/client/dist` in the published server image. The build checks the backend
key and keeps the claims bundle. The release records the original base image
so successive map changes do not accumulate layers. Main checks the tree,
the base and the candidate digest before signing. Changes to shared code,
the claims editor or the server use the regular image builds.
The embedded source revision identifies the build commit. The signed release
identifies the commit on main.

The build checks the WASM budget and backend key. Only the main workflow
promotes by digest, attests the complete release with GitHub's short-lived
OIDC identity and publishes it with its Sigstore bundle as labels on
`ghcr.io/onenoted/sequoia-map-server:live`. A manual `build-only` run cannot
publish a release. To recover a missed dispatch, run Deploy Images on main
with `promote`.

Publication makes the signed images available. The deployment selects verified
image digests separately. Publishing a release does not switch a running service.

## Client releases

For an approved browser change, run `mise run ship` in a clean checkout. The command
builds both clients, installs them in the `client-releases` volume, checks the public
files and rolls back a failed switch. The API and database stay online.

Set `SEQUOIA_RELEASE_EXEC` to the command prefix that runs the server CLI in the
container. Set
`SEQUOIA_RELEASE_URL` to the public base URL. Use `mise run ship -- --dry-run` to
build and check compatibility without publishing.

The command records the current release before building. It refuses to overwrite a
concurrent activation. If the backend keys differ, it stops before compiling.
Use `mise run release:status` to find the current release's `source_commit`. For a
client-only backport, branch from that commit and cherry-pick the browser fix.
For changes that require a new backend, release the server first.

Use the individual steps to inspect or reuse a bundle.

```bash
mise run release:plan
mise run release:client -- --from-target
mise run release:activate -- <bundle> --dry-run
mise run release:activate -- <bundle>
mise run release:status
mise run release:rollback
```

Check stage times in `.data/releases/receipts.jsonl`.

- **Stylesheet changes reuse the live release.** When a change since the live
  release's commit is only `client/input.css` (plus paths that need nothing,
  such as docs), `release:client` reuses every other byte of that release. It
  compiles the stylesheet with the image's Tailwind version and rewrites only its
  link, integrity and compressed copies. Any other client change runs the release
  client build once. Compressed copies carry no timestamp, so rebuilding the same
  commit produces the same release.
- **Installs are checked before anything changes.** The server installs a bundle
  only when every file matches its manifest and every page integrity reference
  matches the release's own bytes. A release's id comes from its contents, so a
  retry installs to the same place.
- **Activation is a guarded swap.** It is an atomic link switch under a lock, and
  it fails if the live release is no longer the one the command read. It refuses
  a release built for a different backend key: a digest of `Cargo.toml`,
  `Cargo.lock`, `shared/` and `server/`, which the image build records. Such a
  change needs a server release. Activating the live release again changes
  nothing, and a failed check after activation rolls back.
- **Pages loaded earlier keep working.** The live release and the two previously
  active ones are kept. A hashed CSS, JS or WASM name the live release lacks is
  served from a retained one. A `?v=` tile, font or icon comes from the release
  with that asset version, and an unknown version is not cached as immutable.
  Manifests and other control files are never served.

## Network and ingest policy

The edge blocks `/api/internal/ingest/*` and public metrics paths. Keep those
restrictions when changing proxies. Scrape private service addresses instead.

The Compose example leaves single-reporter and degraded-single-reporter modes
disabled. The default origin quorum is one, allowing separate reporters behind
the same NAT to corroborate. Set `INGEST_QUORUM_MIN_DISTINCT_ORIGINS=2` if you
need cross-origin corroboration; it is capped to the reporter threshold.

Compose trusts loopback and RFC1918 proxies by default. Narrow
`INGEST_TRUSTED_PROXY_CIDRS` to the actual edge proxy networks where possible.
See [gateway configuration](../services/sequoia-ingest/README.md) and
[server configuration](configuration.md) before overriding these policies.

The following backup commands apply only to self-hosted Compose installations.

## Backups and restore

The `postgres-backup` service writes compressed logical backups to the
`pgbackups` volume every six hours and retains them for 14 days. Override with
`BACKUP_INTERVAL_HOURS` and `BACKUP_RETENTION_DAYS`.

```bash
./ops/backup/list_backups.sh
./ops/backup/backup_now.sh
```

The scripts reach the Compose project through `SEQUOIA_COMPOSE_EXEC`, the same `docker
compose` prefix as `release:services`; without it they use the project started from
this checkout's `compose.yaml`.

**Restore replaces dumped objects in the target database.** Dumps use
`--clean --if-exists`; they do not drop the database itself. Confirm the target
stack and take a current backup before running either form:

```bash
./ops/backup/restore_backup.sh                             # latest backup
./ops/backup/restore_backup.sh /backups/<backup-file>.sql.gz
```

PostgreSQL 18 mounts `/var/lib/postgresql` with
`PGDATA=/var/lib/postgresql/18/docker`; a new PostgreSQL major version needs its own
dump-and-restore or `pg_upgrade` plan, not a changed image tag.

## Territory history store

Migration 013 adds the compact history tables beside the legacy `territory_events`,
`territory_snapshots` and `canonical_territory_updates`, which it leaves untouched.

**Cutover needs the previous server stopped.** Conversion follows the legacy tables by
their ids and stream positions, which only stay in commit order once nothing writes them.
Stop the previous server (history and the live map are unavailable until the new one
starts), then start the new image: before it records anything it converts the legacy
events and snapshots, about 30 s for the current history on the test machine. Running
`sequoia-server history convert` from the new image first does the same work.

The canonical archive is converted separately and may run any time after cutover, with
the new server live: the legacy archive no longer receives rows, and new reports go only to
the compact archive. A report the gateway retried after cutover under the key of a legacy
row is replaced by that legacy row.

```bash
sequoia-server history convert   # ownership events and snapshots (previous server stopped)
sequoia-server history archive   # canonical archive; any time after cutover
sequoia-server history verify    # every legacy event, snapshot and archive row
```

Run `history verify` and `history archive` inside the active server container
when managed. They use its database configuration without taking the exclusive
writer lock. Convert and rollback still require an exclusive writer.

All three need `DATABASE_URL` and run from a directory holding `server/migrations` (the
image's working directory, `/app`). `verify` compares every legacy event, snapshot and
archive row with the new tables and the reconstructed ownership at sampled instants of the
period the legacy tables cover; history recorded after cutover has no legacy counterpart.
It exits non-zero when anything is missing or differs.

While the database is unreachable the server keeps recent history in a bounded in-memory
queue, waits at most 2 s for a connection while it holds the history writer, and commits
the queue when the database returns; a restart in that time loses the queue, and beyond its
bound the oldest entries are dropped and counted in `sequoia_dropped_update_events_total`
and `sequoia_dropped_archive_reports_total`. Live updates stop once the stream positions
reserved before the outage are used up.

**Rolling back to the previous image:**

1. Stop the new server, then run `sequoia-server history rollback` from the new image. It
   copies facts, checkpoints and archive reports recorded after the legacy tables' last
   rows back into them; rerunning it copies nothing twice. Changes of a canonical batch
   after its first share one stream position, which the legacy event table cannot hold;
   `rollback` reports their count and they stay in `history_fact`.
2. Start the previous image with the new image's migrations directory in place of its own.
   The database records migrations the previous image does not ship (013, and 014 for
   official territory state), and its migration check stops it with `VersionMissing`
   otherwise:

   ```bash
   docker create --name history-migrations <new image>
   docker cp history-migrations:/app/server/migrations ./history-migrations
   docker rm history-migrations
   # previous image, with: -v "$PWD/history-migrations:/app/server/migrations:ro"
   ```

   Do not delete the migration record instead: the next start of the new image would then
   try to create the history tables again. Starting the new image again later converts what
   the previous one recorded meanwhile. An image without migration 014 records no official
   territory state and writes checkpoints without it; that state is unknown for its time,
   and the first poll after the new image returns records every territory's state again.

**Retiring the legacy tables** reclaims their space only after `verify` is clean on the
production database and a backup containing them exists. Keep that backup for as long as a
rollback to the legacy image must remain possible: after the tables are dropped, restoring
them from it and running `history rollback` is the way back.

## Monitoring

- API health: `/api/health`; ingest health: `/health`.
- Private Prometheus targets: `/api/metrics` on the server and `/metrics` on ingest.
- Alert rules: [`ops/prometheus/alerts/sequoia-map-alerts.yml`](../ops/prometheus/alerts/sequoia-map-alerts.yml).

The metrics endpoints describe their series. The alert rules cover target and
metrics availability, persistence failures, dropped updates, unavailable history,
disabled sequence handoff and request spikes. Load the rules into Prometheus
and tune thresholds for the deployment rather than copying a second metrics
catalog into this guide.

Compose uses restart policies and log rotation. `DOCKER_LOG_MAX_SIZE` defaults
to `10m`; `DOCKER_LOG_MAX_FILE` defaults to `5`.
