# Server configuration

`DATABASE_URL` is required. The server applies committed SQL migrations at
startup and exits unsuccessfully if `DATABASE_URL` is missing, the database
connection or migrations fail, or the listener cannot bind. This is not blanket
configuration validation: invalid tokens are treated as unset, and many malformed
numeric settings fall back to defaults.

## Backend integration

- `SEQUOIA_BACKEND_BASE_URL`: Sequoia backend origin for sign-in, season data and
  the war-controller feed. Unset disables the war-controller poller and leaves
  visitors signed out; `/api/auth/login` returns 503.
- `SEQUOIA_BACKEND_PUBLIC_BASE_URL`: browser-facing backend origin for redirects
  in split deployments. Defaults to `SEQUOIA_BACKEND_BASE_URL`.
- `SEQUOIA_BACKEND_WARCONTROLLER_PATH`: defaults to `/internal/warcontroller`.
- `SEQUOIA_BACKEND_INTERNAL_TOKEN`: bearer token for backend calls.
- `INTERNAL_INGEST_TOKEN`: shared secret for the server's private ingestion routes.

Both tokens must contain at least 24 characters; the ingest token also rejects
known placeholders. Use separate secrets for these two integrations. The server
must remain behind an edge that blocks public access to `/api/internal/ingest/*`.

## Runtime settings

Defaults below are the server's defaults.
See [`server/src/config.rs`](../server/src/config.rs) for parsing, bounds and
settings not listed here.

| Variable | Purpose | Default |
| --- | --- | --- |
| `SEQUOIA_SERVER_BIND` | API listener | `0.0.0.0:3000` |
| `RUST_LOG` | Tracing filter | `info` |
| `DB_MAX_CONNECTIONS` | PostgreSQL pool limit | `10` |
| `WYNNCRAFT_TERRITORY_URL` | Territory ownership source | `https://api.wynncraft.com/v3/guild/list/territory` |
| `TERRITORY_POLL_INTERVAL_SECS` | Territory polling interval | `10` |
| `WARCONTROLLER_POLL_INTERVAL_SECS` | War-controller polling interval | `5` |
| `WARCONTROLLER_MAX_STALENESS_SECS` | Drop stale war-controller cache after this interval; `0` disables expiry | `60` |
| `SSE_BROADCAST_BUFFER` | Live-event broadcast capacity | `256` |
| `SEQ_LIVE_HANDOFF_V1` | Sequence-aware live-state handoff | `true` |
| `API_BODY_LIMIT_BYTES` | Request body limit | `2097152` |
| `MAX_INGEST_UPDATES_PER_REQUEST` | Canonical updates per ingest request | `1024` |
| `MAX_HISTORY_SR_SAMPLE_ROWS` | Raw rows loaded for SR history samples | `20000` |
| `TERRITORY_HISTORY_RETENTION_DAYS` | Territory history retention; the checkpoint before the cutoff is kept | `365` |
| `SEASON_HISTORY_RETENTION_DAYS` | Scalar sample/guild observation retention | `365` |
| `GUILDS_ONLINE_CACHE_TTL_SECS` | Online-guild cache lifetime | `120` |
| `GUILDS_ONLINE_MAX_CONCURRENCY` | Concurrent upstream guild requests | `20` |
| `GUILD_SEASONS_CACHE_TTL_SECS` | Season-definition cache lifetime | `130` |
| `SEQUOIA_CLIENT_ROOT` | Directory holding the built `client/dist` and `claims-client/dist`; `mise run dev` sets `.data/dev-web` | working directory |
| `TMPDIR` | Writable disk for the [capture index](api.md#errors-and-caching) and map exports. A memory-backed filesystem charges these files to the memory limit. | `/tmp` in the image, system temp directory otherwise |
| `MAP_IMAGE_ASSETS_DIR` | Tiles, fonts and icons for map image exports | `client/dist` under the client root |

## Map image export

`GET /api/live/map.webp` and `GET /api/live/map.png` render the public live
territory map. Only the public live snapshot is drawn: no Intel, player
positions or other signed-in overlays. `?width=` takes 800 to 4096 pixels and
defaults to 4096, about one pixel per block; the WebP is about 7.5 MB there.

Responses carry a strong `ETag` over the drawn content (ownership, headquarters,
connections and hold times to the minute), the deployed `SOURCE_COMMIT` and the
asset contents, so `If-None-Match` answers 304 only for identical bytes.
`X-Map-Seq` and `X-Map-Timestamp` describe the live snapshot and `X-Map-As-Of`
the minute hold times are measured from; all come from one snapshot read.
`Cache-Control` is `public, max-age=5`. Invalid widths answer 400, an empty
snapshot or a full render queue 503 with `Retry-After`, and render failures 500.

WebP exports up to 12 megapixels use libwebp's sharp YUV conversion, which keeps thin
saturated borders and legend swatches close to the lossless colours; the 4096-pixel
default keeps plain conversion to bound memory. The Discord `/map` command attaches
`?width=2657`, the widest export no taller than 4096 pixels. This fits the media
proxy's observed limit for explicit width/height transformations; other proxy
renditions can be larger. The command links the full-resolution export separately.

One render runs at a time. At most ten requests can wait, render or download at once.
The renderer processes up to three terrain tiles at a time in draw order. It
encodes PNGs a row at a time. WebP imports the pixels before releasing the canvas
and running the encoder. Both formats use anonymous temporary files and stream
downloads in 64 KiB chunks. The cache keeps up to four files totaling at most
48 MiB for one minute. Allow disk space for the cache and active downloads in
addition to the capture index. Ten distinct full-size PNGs can use about 340 MiB.

The server image sets `MALLOC_ARENA_MAX=2`, `MALLOC_MMAP_THRESHOLD_=131072` and
`MALLOC_TRIM_THRESHOLD_=131072` to return large allocations to the system.

### Discord board

`GET /api/live/board.jpg` draws the same snapshot for Discord in the map's own colours:
every territory with its guild's tag and hold time, the guild list and the latest
captures, 4000 by 3000 pixels. With `?around=NAME` it draws the surroundings of one
territory, 1024 by 720, with its connections marked and named; the backend writes its card
over the left and lower part. A label that does not fit its territory is left out. Unknown
names answer 404, an empty snapshot or a full queue 503.

The terrain is prepared once after startup and kept in two unnamed files under `TMPDIR`,
48 MB for the whole board and 92 MB for the surroundings. Pictures are kept until the
territories or the minute change.

## Deployment settings

The [deployment guide](deployment.md) covers domains, TLS and images.
Local-only settings live in [development](development.md).
