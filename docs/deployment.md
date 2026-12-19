# Deployment and operations

## Live releases

A merge to main publishes a complete release to GHCR. A systemd timer on the map
host checks `ghcr.io/onenoted/sequoia-map-server:live` every 30 seconds. Only the
map host needs Docker access. GitHub uses its existing package token and the host
uses its existing registry login. No incoming deployment endpoint or key is needed.

[Deploy Images](../.github/workflows/deploy-images.yml) builds the affected images,
checks the WASM budget and server backend key, promotes the verified digests and
publishes the release last. The release image carries the commit, Compose source,
API input hash and all three digest references in `io.sequoia.release`. A partial
build or partial promotion cannot start a rollout. Only successful publication
advances the comparison baseline. A missed intermediate release is safe because
the host compares the complete target with what it last applied. A manual
`build-only` run builds all three SHA tags without publishing a release.

The [host controller](../ops/live/deploy.py) takes an exclusive lock, pulls missing
digests and compares each effective Compose service definition. It starts candidates
individually on the existing network using `compose run --no-deps` with unique
names and no service aliases. No application operation targets PostgreSQL or
postgres-backup. Their existing containers and named volumes stay under the
original Compose project. Keep the Coolify application and its network.
[OpenTofu](../ops/coolify/README.md) keeps automatic deploys disabled. **Do not use
Coolify Deploy, Restart or release:services on the live stack.**

Traefik still provides TLS. Its watched file routes this host to one persistent
[router](../ops/live/router.go) at port 8080. Ordinary requests go through the
current Caddy edge. Caddy uses the router's private ports 3000 and 3010 for the
API and Iris. Iris forwards to the same API address. Only Traefik is public. The
router has no Docker socket. Its control interface and each service's handoff
interface are Unix sockets in a private host directory.

- **Client** — A server artifact carries both clients. When only those inputs
  change, including CSS, the controller stages the embedded bundle on the release
  volume and atomically activates it on the existing API. Old assets remain
  available. Staging and starting a standby never switch the live link.
- **Server** — A standby runs migrations, warms caches and answers health checks
  with its writers gated. Between ticks the old instance takes the exclusive gate,
  flushes deferred history or refuses the swap, and transfers the live map, poll
  deadline, overrides, war cache, writer cursor, reservation and official state.
  A file lock fences writers even across container restarts. On a normal handoff
  the new poll compares with the transferred map and continues at the next
  position inside the reservation. After an unclean restart, recovery still skips
  the unused reservation to avoid reusing a position.
- **Events** — The router keeps each viewer's HTTP response open. It connects
  directly to the API for `GET /api/events`, forwarding the viewer's session.
  A drain marker follows the old writer's last event. The new server subscribes
  before returning response headers. A resumed subscription omits the duplicate
  seed. The new writer starts when all old streams have moved or closed.
- **Ingest** — The router queues new POSTs while the previous requests finish.
  The gateway transfers outstanding jobs, partial quorum votes, reporter state,
  throttles and replay windows between processes sharing the existing SQLite
  volume. A forward already in flight must finish before the transfer.
- **Edge** — A replacement must reach both services before the router changes
  its target. Outstanding requests keep their old target until they finish.

Ship additive, backwards-compatible migrations, API contracts and handoff formats.
The two revisions must be able to read each other's state for rollback. Managed
instances permit later migration versions on rollback. Do not remove columns or
change a deployed migration in a rolling release. Legacy history conversion must
already be complete before adopting this path.

## Coolify

### One-time production cutover

The original five-service stack must be healthy. Its current application network,
client and ingest volumes, local registry login and `.env` are reused. The legacy
ingest cannot export its in-memory queue. Check that the old gateway still has
zero active reporters before adoption. Keep the previous containers for undo.
Run the following from the checked-out release after its first successful
**Publish Live Release**. No earlier workflow should still be promoting.

1. Build the resident router on blackbox and copy the host tools into a new private
   directory. Use the existing SSH target.

   ```bash
   mkdir -p .data
   CGO_ENABLED=0 GOOS=linux GOARCH=amd64 go build -o .data/router ops/live/router.go
   ssh sequoia 'install -d -m 700 /opt/sequoia-map'
   scp .data/router ops/live/{deploy.py,prepare.sh,cutover.sh,route.yaml,map-release.service,map-release.timer} sequoia:/opt/sequoia-map/
   ```

2. Stage paused instances and check the printed private endpoint from the host.
   The original containers keep serving. The router uses the original map as its
   seed. Verify `/`, `/api/territories` and `/iris/health`.

   ```bash
   ssh sequoia 'cd /opt/sequoia-map && bash prepare.sh'
   ```

3. Switch Traefik and adopt the writers. The script confirms the live HTTPS
   route before stopping the three legacy application containers, refreshes the
   seed, enables the new owners and starts the timer. Existing pre-cutover
   EventSource connections reconnect automatically once. The legacy binary has
   no handoff protocol, so this first adoption uses the durable sequence ceiling.

   ```bash
   ssh sequoia 'cd /opt/sequoia-map && bash cutover.sh'
   curl -fsS https://map.seqwawa.com/api/health
   ```

If the route check fails, the script removes the override and keeps the original
stack. To abandon staging before adoption, remove only the staged containers
named in `state/*/bootstrap` and `map-live-router`. Leave named volumes intact.
To undo the first adoption, stop the timer and service, stop the managed server
and ingest named in `state/{server,ingest}/active`, then `docker start
server-sequoia-map ingest-sequoia-map edge-sequoia-map`. Once the original edge
passes both health checks, remove `/data/coolify/proxy/dynamic/map-live.yaml`.
Retiring the controller returns to the legacy cold-start semantics.

### Normal rollback and checks

```bash
ssh sequoia 'cd /opt/sequoia-map && python3 deploy.py rollback'
ssh sequoia 'journalctl -u map-release.service -n 30 --no-pager'
```

Rollback uses the same readiness checks, handoff and draining as forward delivery.
It exchanges the last two releases. The timer remembers which publication it saw,
so it does not immediately undo a rollback. A new publication advances normally.
Compare `current.json`, `previous.json` and `state/*/active` on the host. A failed
sync is retried on the next timer tick. Keep the last two sets of digests available.
Keep local settings in the root-only `/opt/sequoia-map/.env`.

### Reproduce the live probe

Use an isolated Linux Docker host with Compose, Buildx, Go, jq, Python 3.11+
and Python cryptography. Tag the three images from this checkout
`map-proof-server:1`, `map-proof-ingest:1` and `map-proof-edge:1` using the
root Dockerfile, services/sequoia-ingest/Dockerfile and ops/caddy/Dockerfile.coolify
respectively. Have the three legacy digests from [prove.sh](../ops/live/prove.sh)
and postgres:18.3-alpine locally. Run in an empty scratch directory.

```bash
repo="$PWD"
scratch="$(mktemp -d)"
CGO_ENABLED=0 go build -o "$scratch/router" ops/live/router.go
(cd "$scratch" && sudo bash "$repo/ops/live/prove.sh")
```

The probe boots the legacy stack and publishes to a loopback registry. It adopts
the stack and drives each release and rollback through Traefik over HTTP with a single open SSE connection,
new connections, pages, CSS, territory reads and paired signed reports. A local
feed gives each poll a unique owner. Only external Minecraft session verification
is disabled. The probe checks the ordered history and archive in PostgreSQL,
poll cadence, the SSE sequence and each container's identity and start time.
It removes the test containers and volumes on exit.

## Client releases

Both browser clients can change without rebuilding or restarting a service. The
server serves them from immutable releases in the `client-releases` volume
(`SEQUOIA_CLIENT_RELEASES`), and `cargo xtask release` publishes them:

```bash
mise run release:plan                         # what a change needs, from its paths
mise run release:client -- --from-target      # build a release on the live one
mise run release:activate -- <bundle> --dry-run
mise run release:activate -- <bundle>         # install, switch, check, or roll back
mise run release:status
mise run release:rollback
```

`SEQUOIA_RELEASE_EXEC` is the command prefix that runs a command in the server
container, such as `ssh <host> docker exec -i <server container>`.
`SEQUOIA_RELEASE_URL` is the public URL the activation checks. Every stage
appends a timed receipt to `.data/releases/receipts.jsonl`.

What each part guarantees:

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

The unmanaged Compose stack still reconciles the embedded clients at startup.
On the managed stack the controller owns activation. Manual static changes can
be superseded by the next published server artifact.

## Network and ingest policy

The edge blocks `/api/internal/ingest/*` and public metrics paths. Keep those
restrictions when changing proxies. Scrape private service addresses instead.

Production Compose leaves single-reporter and degraded-single-reporter modes
disabled. The default origin quorum is one, allowing separate reporters behind
the same NAT to corroborate. Set `INGEST_QUORUM_MIN_DISTINCT_ORIGINS=2` if you
need cross-origin corroboration; it is capped to the reporter threshold.

Compose trusts loopback and RFC1918 proxies by default. Narrow
`INGEST_TRUSTED_PROXY_CIDRS` to the actual edge proxy networks where possible.
See [gateway configuration](../services/sequoia-ingest/README.md) and
[server configuration](configuration.md) before overriding these policies.

## Backups and restore

The `postgres-backup` service writes compressed logical backups to the
`pgbackups` volume every six hours and retains them for 14 days. Override with
`BACKUP_INTERVAL_HOURS` and `BACKUP_RETENTION_DAYS`.

```bash
./ops/backup/list_backups.sh
./ops/backup/backup_now.sh
```

The scripts reach the deployed project through `SEQUOIA_COMPOSE_EXEC`, the same `docker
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
- Private Prometheus targets: `map-live-router:3000/api/metrics` and `map-live-router:3010/metrics`.
- Alert rules: [`ops/prometheus/alerts/sequoia-map-alerts.yml`](../ops/prometheus/alerts/sequoia-map-alerts.yml).

The metrics endpoints describe their series. The alert rules cover target and
metrics availability, persistence failures, dropped updates, unavailable history,
disabled sequence handoff and request spikes. Load the rules into Prometheus
and tune thresholds for the deployment rather than copying a second metrics
catalog into this guide.

Compose uses restart policies and log rotation. `DOCKER_LOG_MAX_SIZE` defaults
to `10m`; `DOCKER_LOG_MAX_FILE` defaults to `5`.
