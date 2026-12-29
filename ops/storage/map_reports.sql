SELECT id, CASE WHEN raw_payload IS NULL THEN received_at END AS at,
       observed_at, acquired_at, confidence, guild_id, static_id, reporter_count,
       territory_id, source_id, visibility, idempotency_key, encode(runtime, 'hex') AS runtime_hex
FROM canonical_report
WHERE received_at >= $1 AND received_at < $2
ORDER BY guild_id, received_at, id
