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

The [timer](../ops/live/map-release.timer) checks the pointer 10 seconds after
the last sync finishes.
The host reads only registry metadata before verifying the file with
[gh attestation verify](https://cli.github.com/manual/gh_attestation_verify).
It requires GitHub-hosted provenance for `OneNoted/sequoia-map`, the exact
`.github/workflows/deploy-images.yml@refs/heads/main` certificate identity, the
main source ref and the release commit. Only the server, ingest and edge
repositories at full SHA-256 digests are accepted. This covers the Compose text,
backend fingerprint and publication number as well as the images. Invalid
publications are logged and ignored. Older run/attempt pairs cannot undo a
newer release or an operator rollback. The bundle travels with the release.
No deployment key, incoming webhook or new Coolify secret is required.

The [controller](../ops/live/deploy.py) takes an exclusive host lock, compares
effective Compose definitions and runs candidates individually with
`compose run --no-deps` on the existing project network, without aliases.
Keep the Coolify project, database, backup, volumes and network. Leave automatic
Coolify deploys disabled. The controller never restarts PostgreSQL or the backup.

Traefik terminates TLS and forwards to the resident [router](../ops/live/router.go)
on port 8080. The router sends ordinary traffic to Caddy. Caddy reaches the API
and Iris through private router ports 3000 and 3010. The router has no Docker
socket. Its admin socket and the handoff sockets stay on private host mounts.

- A client change stages both embedded bundles and switches the live link on
  the existing API. Earlier hashed assets stay available.
- A server change warms a paused standby. It loads the persisted owners
  before accepting reads, then takes the latest state at handoff.
  Between ticks the old writer flushes
  pending history and transfers the map, poll deadline, reservation, overrides,
  official state and war cache. Pending history that cannot be saved aborts
  the transfer. PostgreSQL holds a dedicated advisory lock. The managed writer
  migration also checks the owner on history writes and prevents pre-handoff
  binaries passing their migration check. Loss of the lease connection stops
  the process.
- The router keeps the browser's event stream open through a normal swap. The
  old server drains after the last ordered event. Resumed subscriptions skip
  the seed. The new server carries unexpired war decisions by session digest
  with their original deadlines and limits concurrent backend lookups to eight.
  Subscriptions read the live snapshot independently of database commits.
- Iris transfers its pending jobs, votes, reporter state, throttles and replay
  windows. Each writer needs the lock beside the SQLite file. While managed,
  the report table is behind a writable view. Legacy startup cannot index
  that view. Each new lease initializes or upgrades the schema and indexes
  the table behind the view. Undo restores the original table name in one
  transaction.
- Caddy must reach both services before it can replace the old edge.

**A warm swap can pause writing for up to 12 seconds** on a functioning
host and database. POSTs have 2 seconds to finish before freeze. A busy
writer keeps running and can defer an attempt for 10 seconds. Freeze through
start shares 8 seconds, including up to 2 seconds to move streams. The
router sends take only while at least 3 seconds remain.

Both services run a watchdog every 100 ms independently of socket I/O.
The candidate takes the database lease with its write gate closed and
syncs a file containing its own name. The server then verifies its PostgreSQL
lease and withdraws the offer on failure.
Ingest cannot lose its `flock` while it holds the file open.
The router commits by renaming that file to `active` and routes to
the new name immediately. This is the only
decision. A lost start or status reply cannot reverse it.

- The candidate gives the router **4 seconds from take**. Once named, it
  opens its gate even if start never arrives. On expiry it unlinks the
  offer before checking the name again. If the rename won, it starts.
  If the unlink won, no late rename can succeed and the lease is released.
- The frozen writer waits **8 seconds from freeze**. A returning owner,
  including a cold restart, takes the lease, removes any outstanding
  offers and checks the name again. If still named, a frozen writer
  resumes with its saved poll deadline. An early
  cancel and start can shorten this pause. Neither is required.
- A warm take consumes the snapshot loaded from its predecessor. A cold
  take always recovers from storage, even on a previously active instance
  or one whose offer expired. It skips the unused sequence reservation and
  rebuilds the Iris registry without replaying old in-memory work.

The 12-second budget includes the last possible offer, watchdog scheduling
and reacquisition with a responsive database. The next update also depends
on the feed and poll interval. No sync, timer tick or working control socket
is required. A restarted router reads the same names. The
[Traefik retry middleware](https://doc.traefik.io/traefik/reference/routing-configuration/http/middlewares/retry/)
retries GET and HEAD only if it cannot reach the router. Four connection
attempts with a one-second dial limit and short backoff add at most five
seconds. HTTP responses, including 502 and 504, pass through immediately.

Old reads drain for at most 2 seconds after start. Stragglers are cut and
EventSource reconnects. A retry gets a fresh request group. The admin call
times out at 40 seconds. An already dead writer, a host failure or a database
outage has a separate recovery time, including the timer interval and container
startup. On a transport error the router can wait up to 8 seconds for a
replacement and retry a bodyless GET or HEAD once. It never retries a POST.
If the replacement for a dead instance stalls before taking ownership, a read
held past those 8 seconds gets a 502.

Sync checks the local release before contacting the registry. Only a missing,
exited, dead or restarting container qualifies for automatic replacement.
If a running service misses a probe, sync reports the instance and exits.
Inspect its logs or use rollback for a cooperative handoff. A cold start uses
durable storage and skips the unused sequence reservation. Only a cooperative
handoff can preserve an in-memory queue.

A publication that fails after a service has switched is returned to the
committed release, recorded in `failed.json` and skipped on later ticks. Sync
prints the publication and the reason each time. A newer publication deploys
normally: push a fix, or re-run that Deploy Images run if the failure was
transient. A failure before any switch is retried on the next tick.

The controller records the committed release, previous release, last publication
and names together in `current.json`. Both that file and the per-service `active`
files are synced and atomically renamed. After interruption sync and rollback
wait for any router operation to finish, restore the committed release and
remove unreferenced managed containers. If a committed target has stopped,
the controller starts a fresh instance of that release and verifies the switch
before recording its replacement. Only controller image references outside
the current and previous releases are removed.

Keep migrations, API contracts and handoff formats backwards compatible across
the rollback pair. Never edit a deployed migration. Legacy history conversion
must be complete before adopting this path.

## Coolify

### One-time production cutover

Start from the healthy five-container stack with its existing registry login,
project network and volumes. Check that the old gateway has no active reporters.
It cannot export an in-memory queue. Keep the three original application
containers for undo. Wait for the first successful **Publish Live Release** on
main, then use that checkout. The host needs Python 3.13, Compose, Buildx,
curl with HTTP/2, tar and sha256sum on Linux amd64. Preparation downloads the
[pinned GitHub CLI](../ops/live/install-gh.sh), verifies the archive checksum
and installs the executable at `/opt/sequoia-map/gh`. The timer and manual
commands use that path. The system package stays unchanged.

1. Install the resident router and tools in a fresh private directory.

   ```bash
   mkdir -p .data
   CGO_ENABLED=0 GOOS=linux GOARCH=amd64 go build -o .data/router ops/live/router.go
   ssh sequoia 'install -d -m 700 /opt/sequoia-map'
   scp .data/router ops/live/{deploy.py,prepare.sh,install-gh.sh,cutover.sh,route.yaml,map-release.service,map-release.timer} sequoia:/opt/sequoia-map/
   ssh sequoia 'bash /opt/sequoia-map/prepare.sh'
   ```

   Preparation verifies the published release and checks the seeded private
   endpoint while the original containers keep serving. The standby installs
   dormant history triggers once. They enforce the writer fence only while
   the managed migration record exists. To abandon staging
   before cutover, remove the three containers named in `state/*/active` and
   `map-live-router`. Keep the named volumes.

2. Run the cutover. A header-only canary first checks the real TLS proxy path
   to the router. The script refreshes the standby from the live server just
   before publishing the route, confirms it over TLS, stops the legacy edge
   and ingest, then seeds again before stopping the legacy server. After the
   old server exits, recovery reads the final committed
   owners and sequence ceiling in PostgreSQL, including any poll after the seed
   read. Existing legacy streams reconnect once. The timer starts last.

   ```bash
   ssh sequoia 'bash /opt/sequoia-map/cutover.sh'
   curl --http2 -fsS https://map.seqwawa.com/api/health
   ```

   A preflight failure removes the route. A failure during adoption runs the
   same restoration as the explicit undo below. The router continues serving
   the paused map while the original stack warms up. The override is removed
   only after the old edge serves a nonempty map, the page and Iris health.

   Stay with the first cutover until the timer starts. If it is interrupted
   after the real route goes live and before adoption finishes, run
   `ssh sequoia 'bash /opt/sequoia-map/cutover.sh undo'`. This restores the
   original stack or completes managed adoption if restoration fails. Check
   the public map before attempting the cutover again.

3. To undo **the first adoption**, before later schema migrations, run

   ```bash
   ssh sequoia 'bash /opt/sequoia-map/cutover.sh undo'
   ```

   Undo waits for the deploy lock and for the router to finish. It refuses
   once a later publication has been applied, even after a rollback.
   Use normal rollback in that case. Undo freezes
   the server first, then Iris, before either guard changes. Each guard
   is reversed under its database lock. The public override stays in place
   until the original edge serves a nonempty map, Iris health and the page.
   Allow up to a minute for a busy writer to freeze and a minute for legacy
   startup and the first feed response. Managed reads continue with the last
   map. Only a successful return to the original route disables the timer.

   If a step fails, the script stops the original apps, resumes both managed
   writers, activates the staged clients and checks the router before saving
   the release. If undo is interrupted, the next timer tick does the same.
   The staging file names the route so this also works between removing
   `current.json` and removing the override. A writer that might have been
   superseded by a legacy process recovers from storage before writing again.

### Normal rollback and checks

```bash
ssh sequoia 'cd /opt/sequoia-map && python3 deploy.py rollback'
ssh sequoia 'journalctl -u map-release.service -n 30 --no-pager'
```

Rollback swaps the last two releases with the same handoff protocol. A new
publication advances normally. Compare `current.json` with `state/*/active`.
Keep the host settings in the root-only `/opt/sequoia-map/.env`.

### Reproduce the live probe

Use an isolated Linux Docker host with Compose, Buildx, Go, jq, OpenSSL,
curl, Python 3.11+, cryptography and httpx with HTTP/2. Tag the three images
from this checkout `map-proof-server:1`, `map-proof-ingest:1` and
`map-proof-edge:1` using the root Dockerfile, services/sequoia-ingest/Dockerfile
and ops/caddy/Dockerfile.coolify. Have the three legacy digests from
[prove.sh](../ops/live/prove.sh) and postgres:18.3-alpine locally.

```bash
repo="$PWD"
scratch="$(mktemp -d)"
CGO_ENABLED=0 go build -o "$scratch/router" ops/live/router.go
(cd "$scratch" && sudo bash "$repo/ops/live/prove.sh" "$(command -v python3)")
```

The probe uses a loopback registry and ephemeral signing key for synthetic
releases. The untrusted case goes through the host's real GitHub verifier.
Traefik uses a temporary certificate trusted by the probe. The script redirects
the cutover's host paths and skips systemd installation. It drives releases
and rollbacks over TLS with HTTP/2, a continuous event stream, new streams,
pages, CSS, territory reads and paired signed reports. A local feed gives
each poll a distinct owner and repeats the final legacy poll at adoption.
The probe checks PostgreSQL history, archive order, cadence and container
identity. A real pg_dump holds its table locks through adoption and undo.
For each service the [fault matrix](../ops/live/faults.py) injects failures,
kills the deployer and restarts the router at warm and cold swap boundaries.
It drops cancel requests and delays take, start and status replies. With the
timer disabled it kills both controller processes and waits for the named
writer and a fresh public territory owner before running sync or rollback.
It also kills a writer after new commits, reuses expired candidates, stalls
a rename after candidate death and checks both empty and upgraded Iris
databases. It slows legacy startup, fails and kills each undo step, exercises
an incompatible legacy migration and tries undo after a later release.
The probe checks both leases, HTTP responses, cleanup and the largest gap
between polls and public owner changes against 13 seconds with its one-second
feed. The deliberately incompatible legacy startup gets a separate 75-second
bound. Failed reads during router restarts, and while a dead instance's
replacement stalls before taking ownership, are counted separately. The
probe removes test containers, registry images and volumes on exit.

## Client releases

For an approved browser change, run `mise run ship` in a clean checkout. The command
builds both clients, installs them in the `client-releases` volume, checks the public
files and rolls back a failed switch. The API and database stay online.

Set `SEQUOIA_RELEASE_EXEC` to the command prefix that runs the server CLI in the
container, such as `ssh <host> docker exec -i <server container>`. Set
`SEQUOIA_RELEASE_URL` to the public base URL. Use `mise run ship -- --dry-run` to
build and check compatibility without publishing.

The command records the current release before building. It refuses to overwrite a
concurrent activation. If the backend keys differ, it stops before compiling.
Use `mise run release:status` to find the current release's `source_commit`. For a
client-only backport, branch from that commit and cherry-pick the browser fix.
If the branch predates `ship`, bring over the build tools first. Check that the
tool versions still match the branch's Dockerfile and Cargo.lock.

```bash
git restore --source=origin/main --staged --worktree -- .cargo/config.toml tools/xtask mise.toml scripts/ci-lane.sh scripts/test-ci-lane.sh
git commit -m "Use the faster build on the deployed client revision"
```

For changes that require a new backend, release the server first.
The automatic publication workflow needs the [one-time cutover](#one-time-production-cutover)
before the host can pick up published images.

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

The backup container writes a gzip-compressed logical dump directly to a private
partial file. A successful dump is renamed into `/backups/scheduled`. Restarts
respect the last completion time. The defaults are one every six hours and two local
copies. Set positive integers for `BACKUP_INTERVAL_HOURS` and `BACKUP_KEEP`.
Earlier and manual backups outside that directory stay untouched.

Schedule `ops/backup/offsite.sh` after each scheduled dump on a trusted host with
a dedicated initialized Restic repository in the backup bucket. Set
`SEQUOIA_COMPOSE_EXEC` to the remote Compose command, `RESTIC_REPOSITORY`
to the map prefix, and supply Restic and bucket credentials there only.
The script refuses stale backups, streams the decompressed SQL into encrypted
storage, and keeps seven daily and four weekly snapshots. Alert on nonzero
exit. Validate a restore into an empty disposable database with
`restic dump latest /sequoia.sql | psql -X -v ON_ERROR_STOP=1` under
`set -o pipefail`. Verify counts before changing local retention. The live
release controller never recreates this service. Apply the Compose change
separately after provisioning the off-site schedule.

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
- Private Prometheus targets: `map-live-router:3000/api/metrics` and `map-live-router:3010/metrics`.
- Alert rules: [`ops/prometheus/alerts/sequoia-map-alerts.yml`](../ops/prometheus/alerts/sequoia-map-alerts.yml).

The metrics endpoints describe their series. The alert rules cover target and
metrics availability, persistence failures, dropped updates, unavailable history,
disabled sequence handoff and request spikes. Load the rules into Prometheus
and tune thresholds for the deployment rather than copying a second metrics
catalog into this guide.

Compose uses restart policies and log rotation. `DOCKER_LOG_MAX_SIZE` defaults
to `10m`; `DOCKER_LOG_MAX_FILE` defaults to `5`.
