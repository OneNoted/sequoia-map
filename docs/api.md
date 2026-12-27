# Public API

JSON over HTTPS, no key needed. Times are RFC 3339 in UTC.

## Load protection

The guild, season, map intel, map image and history endpoints share one guard
([`guard.rs`](../server/src/routes/guard.rs)):

- Identical requests at the same time share one computation.
- An answer with a public `max-age` is reused for that long, with an `Age` header. At most
  24 MiB of answers up to 4 MiB each are kept.
- Each group of endpoints runs a few computations at once and queues a bounded number. Past
  that it answers 503 with `Retry-After`.

Live territories, the event stream and everything tied to a session stay outside it.
