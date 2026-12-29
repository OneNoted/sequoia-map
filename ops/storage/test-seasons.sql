\set ON_ERROR_STOP on
BEGIN;
CREATE SCHEMA season_test;
SET LOCAL search_path = season_test;
\ir ../../server/migrations/007_season_guild_observations.sql
\ir ../../server/migrations/008_season_guild_observation_metrics.sql
\ir ../../server/migrations/009_deduplicate_season_observation_indexes.sql
\ir ../../server/migrations/015_season_guild_latest.sql
INSERT INTO season_guild_observations VALUES
('2026-01-01 10:00Z', 1, 'A', NULL, NULL, 0, 9, now(), NULL, NULL),
('2026-01-01 10:05Z', 1, 'A', NULL, NULL, 0, 9, now(), 0, 2),
('2026-01-01 10:05Z', 1, 'B', 'b', 'B', 1, 15, now(), 2, 1),
('2026-01-01 10:10Z', 1, 'A', 'a', 'A', 1, 9, now(), 0, 1),
('2026-01-02 10:15Z', 2, 'A', 'a', 'A', 0, 1, now(), NULL, 1);
CREATE TEMP TABLE expected AS TABLE season_guild_observations;
\ir ../../server/migrations/017_season_changes.sql
INSERT INTO season_samples VALUES
('2026-01-01 11:00Z', 1, 'B', 'b', 'B', 1, 16, now(), 1, 1);
INSERT INTO expected VALUES
('2026-01-01 11:00Z', 1, 'B', 'b', 'B', 1, 16, now(), 1, 1);
DO $$
BEGIN
    IF NOT EXISTS (SELECT FROM season_guild_observations WHERE season_rating=16) THEN
        RAISE EXCEPTION 'rollback image cannot see new sample';
    END IF;
END $$;
SELECT pack_season_day('2026-01-01');
SELECT pack_season_day('2026-01-01');
INSERT INTO season_samples VALUES
('2026-01-02 10:25Z', 2, 'A', 'a', 'A', 0, 6, now(), 5, 1),
('2026-01-02 10:20Z', 2, 'A', 'a', 'A', 0, 1, now(), -5, 2),
('2026-01-02 10:20Z', 2, 'A', 'a', 'A', 0, 10, now(), 9, 3);
INSERT INTO expected VALUES
('2026-01-02 10:25Z', 2, 'A', 'a', 'A', 0, 6, now(), 5, 1),
('2026-01-02 10:20Z', 2, 'A', 'a', 'A', 0, 1, now(), -5, 2);
SELECT pack_season_day('2026-01-02');
DO $$
BEGIN
    IF EXISTS ((TABLE expected EXCEPT ALL TABLE season_samples)
        UNION ALL (TABLE season_samples EXCEPT ALL TABLE expected)) THEN
        RAISE EXCEPTION 'samples differ';
    END IF;
    IF (SELECT season_rating FROM season_at('A', '2026-01-02 10:21Z', 2)) IS DISTINCT FROM 1
        OR (SELECT sr_gain_5m FROM season_at('A', '2026-01-02 10:21Z')) IS DISTINCT FROM -5 THEN
        RAISE EXCEPTION 'point lookup differs';
    END IF;
    IF (SELECT season_rating FROM season_guild_latest WHERE season_id=2) IS DISTINCT FROM 6 THEN
        RAISE EXCEPTION 'latest rating changed';
    END IF;
END $$;
ROLLBACK;
