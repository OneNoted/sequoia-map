# Deployment and operations

## Replacing a running server

Start the new server next to the old one on the same database. It prepares
itself, then asks for the recording lock. The old server sees the request, saves
its live state, lets go of the lock and keeps answering requests. The new server
loads that state and only then opens its port, so a health check on
`/api/health` is enough to know when to send visitors to it. Then stop the old
server with SIGTERM. It answers for two more seconds, tells open live feeds to
reconnect and exits. If the new server dies first, the old one records again.

On Kubernetes this is a rolling update with `maxSurge: 1` and
`maxUnavailable: 0`.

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

## Network policy

The edge blocks `/api/internal/ingest/*` and public metrics paths. Keep those
restrictions when changing proxies. Scrape private service addresses instead.
See [server configuration](configuration.md) before overriding these policies.

## Monitoring

- API health: `/api/health`.
- Private Prometheus target: `/api/metrics` on the server.
- Alert rules: [`ops/prometheus/alerts/sequoia-map-alerts.yml`](../ops/prometheus/alerts/sequoia-map-alerts.yml).

The metrics endpoints describe their series. The alert rules cover target and
metrics availability, persistence failures, dropped updates, unavailable history,
disabled sequence handoff and request spikes. Load the rules into Prometheus
and tune thresholds for the deployment rather than copying a second metrics
catalog into this guide.
