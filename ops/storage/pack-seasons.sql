\set ON_ERROR_STOP on
SET TIME ZONE 'UTC';
SELECT format('SELECT pack_season_day(%L)', day::date)
FROM generate_series((SELECT min(observed_at)::date FROM season_unpacked),
                     (SELECT max(observed_at)::date FROM season_unpacked),
                     interval '1 day') day ORDER BY day
\gexec
ANALYZE season_change;
