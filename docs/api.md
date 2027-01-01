# Public API

JSON over HTTPS, no key needed. Times are RFC 3339 in UTC.

## Capture history

Every recorded change of a territory's owner since January 2018. `at` is when the server
recorded the change, in whole seconds. It checks every 10 seconds.

### `GET /api/history/captures`

Captures, newest first. All parameters are optional and combine.

| Parameter | Meaning |
| --- | --- |
| `territory` | Territory name. Case does not matter, and `'` matches `’`. |
| `guild` | Captures this guild made or suffered. A UUID, name or prefix in any case. If guilds share a prefix, the one with the newest capture is used. A guild's former names find it too. |
| `against` | With `guild`: only captures between the two, in either direction. |
| `from`, `to` | Time window. `from` is included, `to` is not. |
| `limit` | 1 to 500 captures per page, 50 by default. |
| `before` | The `next` value of the previous page. |

```bash
curl 'https://map.example.com/api/history/captures?guild=SEQ&territory=ragni&limit=1'
```

```json
{
  "guild": {"uuid": "…", "name": "Sequoia", "prefix": "SEQ"},
  "against": null,
  "territory": "Ragni",
  "total": 214,
  "captures": [
    {
      "at": "2026-12-27T17:00:00+00:00",
      "territory": "Ragni",
      "guild": {"uuid": "…", "name": "Sequoia", "prefix": "SEQ"},
      "previous": {"uuid": "…", "name": "Avicia", "prefix": "AVO"},
      "held_seconds": 5400
    }
  ],
  "next": "6a4f1c90-0"
}
```

- `total` counts the whole window, not the page.
- Guilds appear under their newest recorded name. Imported records from before February 2026
  carry no real guild ID, so they belong to the guild that has their name. `uuid` is null for
  guilds that only appear in those.
- `held_seconds` is how long the previous owner had held the territory. It is null when
  their own capture is not on record.
- `next` is null on the last page. Treat it as opaque. It stays valid when new captures
  arrive.

### `GET /api/history/captures/summary`

Takes `territory`, `guild`, `against`, `from` and `to` as above, plus:

| Parameter | Meaning |
| --- | --- |
| `top` | Length of each ranking, 1 to 100, 10 by default. |
| `per` | `day` or `month` adds `buckets`, one per UTC period with captures. |

The answer holds the matched `guild`, `against` and `territory`, `total`, `first_at`,
`last_at`, `top_takers`, `top_losers`, `top_territories` and, on request, `buckets`. With a
`guild` it also has `taken` and `lost`, in total and per bucket. The rankings then leave that
guild out: `top_takers` took the most from it and `top_losers` lost the most to it.

### Errors and caching

| Status | `error` | Cause |
| --- | --- | --- |
| 400 | `against_needs_guild`, `invalid_cursor` | Malformed times or numbers also answer 400, with a plain text reason. |
| 404 | `unknown_guild`, `unknown_territory` | No capture record has that name. |
| 503 | `history_loading` | The index is loading or unavailable after an I/O failure. |
| 503 | `busy` | Too many requests are waiting. |

Both 503 answers carry `Retry-After`. Windows that ended over an hour ago may be cached for a
day, anything else for 5 seconds.

The server builds a local capture index before it takes over from another server, or a few
seconds after a cold start.
It reads newer captures from the database on demand, at most once every 3 seconds.
A failed index read or write makes captures unavailable until the server can rebuild
the index. Health reports `captures_available: false` during that time. The server
retries a failed build after five minutes. It never caches a partial result.

The index uses an anonymous temporary file on the server. Place `TMPDIR` on writable
disk with room for roughly 80 bytes per capture plus partially filled blocks. The file
closes with the process and is rebuilt from PostgreSQL on the next start. The server
keeps block boundaries and counts in memory so it can locate a page without scanning
the full history. Every five minutes it recycles expired blocks, keeping the previous
block for each territory to compute hold times. The file stays at its high-water mark.
For example, 300,000 new captures per month add about 23 MiB per month until the
configured retention window fills. A long retention period needs proportionally more disk.

## Load protection

The guild, season, map intel and history endpoints share one guard
([`guard.rs`](../server/src/routes/guard.rs)):

- Identical requests at the same time share one computation.
- An answer with a public `max-age` is reused for that long, with an `Age` header. At most
  8 MiB of answers up to 4 MiB each are kept.
- Cached and outgoing answers share a 48 MiB limit. Copies of an answer count once
  until the last reader releases it. Requests over the limit receive 503 with `Retry-After`.
- Each group of endpoints runs a few computations at once and queues a bounded number. Past
  that it answers 503 with `Retry-After`.

[Map exports](configuration.md#map-image-export) have a separate queue. Live territories,
the event stream and everything tied to a session stay outside the guard.
