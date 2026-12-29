CREATE TABLE season_poll (
    id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    observed_at timestamptz NOT NULL,
    created_at timestamptz NOT NULL,
    UNIQUE (observed_at, created_at)
);

CREATE TABLE season_change (
    guild_name text NOT NULL,
    day date NOT NULL,
    season_id integer NOT NULL,
    season_rating integer NOT NULL,
    territory_count smallint NOT NULL,
    guild_uuid text,
    guild_prefix text,
    first_seen timestamptz NOT NULL,
    last_seen timestamptz NOT NULL,
    sightings integer[] NOT NULL,
    gains integer[] NOT NULL,
    ranks integer[] NOT NULL,
    UNIQUE NULLS NOT DISTINCT (guild_name, day, season_id, season_rating, territory_count, guild_uuid, guild_prefix),
    CHECK (cardinality(sightings) = cardinality(gains)
       AND cardinality(sightings) = cardinality(ranks))
);

CREATE INDEX season_change_day ON season_change (day);
CREATE INDEX season_change_name ON season_change (lower(guild_name), season_id);

CREATE TABLE season_storage (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    packed_before timestamptz NOT NULL DEFAULT '-infinity',
    visible_since timestamptz NOT NULL DEFAULT '-infinity'
);

INSERT INTO season_storage (packed_before)
SELECT CASE WHEN EXISTS (SELECT FROM season_guild_observations)
            THEN '-infinity'::timestamptz ELSE 'infinity'::timestamptz END;

CREATE VIEW season_unpacked AS
SELECT * FROM season_guild_observations
WHERE observed_at >= (SELECT packed_before FROM season_storage);

CREATE FUNCTION season_range(lo timestamptz, hi timestamptz)
RETURNS SETOF season_guild_observations LANGUAGE sql STABLE AS $$
SELECT * FROM season_unpacked
WHERE observed_at >= (SELECT visible_since FROM season_storage) AND observed_at BETWEEN lo AND hi
UNION ALL
SELECT p.observed_at, c.season_id, c.guild_name, c.guild_uuid, c.guild_prefix,
       c.territory_count, c.season_rating, p.created_at, s.sr_gain_5m, s.sample_rank
FROM season_change c
CROSS JOIN LATERAL unnest(sightings, gains, ranks) AS s(poll, sr_gain_5m, sample_rank)
JOIN season_poll p ON p.id = s.poll
WHERE c.day BETWEEN (lo AT TIME ZONE 'UTC')::date AND (hi AT TIME ZONE 'UTC')::date
  AND p.observed_at >= (SELECT visible_since FROM season_storage)
  AND p.observed_at BETWEEN lo AND hi
$$;

CREATE VIEW season_samples AS SELECT * FROM season_range('-infinity', 'infinity');

CREATE FUNCTION record_season_sample() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    poll integer;
    written timestamptz := coalesce(NEW.created_at, now());
    sample_day date := (NEW.observed_at AT TIME ZONE 'UTC')::date;
BEGIN
    IF (SELECT packed_before FROM season_storage FOR SHARE) = '-infinity' THEN
        INSERT INTO season_guild_observations VALUES (
            NEW.observed_at, NEW.season_id, NEW.guild_name, NEW.guild_uuid, NEW.guild_prefix,
            NEW.territory_count, NEW.season_rating, written, NEW.sr_gain_5m, NEW.sample_rank)
        ON CONFLICT DO NOTHING;
        RETURN NEW;
    END IF;
    IF EXISTS (SELECT FROM season_change c JOIN season_poll p ON p.id = ANY(c.sightings)
               WHERE c.guild_name = NEW.guild_name AND c.day = sample_day
                 AND p.observed_at = NEW.observed_at)
       OR EXISTS (SELECT FROM season_unpacked WHERE guild_name = NEW.guild_name
                  AND observed_at = NEW.observed_at) THEN
        RETURN NULL;
    END IF;
    SELECT id INTO poll FROM season_poll WHERE observed_at = NEW.observed_at AND created_at = written;
    IF NOT FOUND THEN
        INSERT INTO season_poll (observed_at, created_at) VALUES (NEW.observed_at, written)
        RETURNING id INTO poll;
    END IF;
    INSERT INTO season_change AS c VALUES (
        NEW.guild_name, sample_day, NEW.season_id, NEW.season_rating, NEW.territory_count,
        NEW.guild_uuid, NEW.guild_prefix, NEW.observed_at, NEW.observed_at,
        ARRAY[poll],
        ARRAY[NEW.sr_gain_5m], ARRAY[NEW.sample_rank])
    ON CONFLICT (guild_name, day, season_id, season_rating, territory_count, guild_uuid, guild_prefix)
    DO UPDATE SET first_seen = least(c.first_seen, NEW.observed_at),
                  last_seen = greatest(c.last_seen, NEW.observed_at),
                  sightings = c.sightings || excluded.sightings,
                  gains = c.gains || excluded.gains,
                  ranks = c.ranks || excluded.ranks;

    INSERT INTO season_guild_latest AS l VALUES (
        NEW.season_id, NEW.guild_name, NEW.guild_uuid, NEW.guild_prefix,
        NEW.territory_count, NEW.season_rating, NEW.observed_at)
    ON CONFLICT (season_id, guild_name) DO UPDATE
    SET guild_uuid = excluded.guild_uuid, guild_prefix = excluded.guild_prefix,
        territory_count = excluded.territory_count, season_rating = excluded.season_rating,
        observed_at = excluded.observed_at
    WHERE l.observed_at < excluded.observed_at;
    RETURN NEW;
END $$;

CREATE TRIGGER record_season_sample INSTEAD OF INSERT ON season_samples
FOR EACH ROW EXECUTE FUNCTION record_season_sample();

CREATE FUNCTION pack_season_day(d date) RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    lo timestamptz := d::timestamp AT TIME ZONE 'UTC';
    hi timestamptz := (d + 1)::timestamp AT TIME ZONE 'UTC';
BEGIN
    IF (SELECT packed_before FROM season_storage FOR UPDATE) >= hi THEN
        RETURN;
    END IF;
    IF EXISTS (SELECT FROM season_unpacked WHERE observed_at < lo) THEN
        RAISE EXCEPTION 'pack days in order';
    END IF;
    INSERT INTO season_poll (observed_at, created_at)
    SELECT DISTINCT observed_at, created_at FROM season_unpacked
    WHERE observed_at >= lo AND observed_at < hi
    ON CONFLICT DO NOTHING;
    INSERT INTO season_change AS c
    SELECT guild_name, d, season_id, season_rating, territory_count, guild_uuid, guild_prefix,
           min(observed_at), max(observed_at), array_agg(p.id ORDER BY observed_at),
           array_agg(sr_gain_5m ORDER BY observed_at), array_agg(sample_rank ORDER BY observed_at)
    FROM season_unpacked JOIN season_poll p USING (observed_at, created_at)
    WHERE observed_at >= lo AND observed_at < hi
    GROUP BY guild_name, season_id, season_rating, territory_count, guild_uuid, guild_prefix
    ON CONFLICT (guild_name, day, season_id, season_rating, territory_count, guild_uuid, guild_prefix)
    DO UPDATE SET first_seen = least(c.first_seen, excluded.first_seen),
                  last_seen = greatest(c.last_seen, excluded.last_seen),
                  sightings = c.sightings || excluded.sightings,
                  gains = c.gains || excluded.gains,
                  ranks = c.ranks || excluded.ranks;
    UPDATE season_storage SET packed_before = hi;
END $$;

CREATE FUNCTION season_at(guild text, moment timestamptz, season integer DEFAULT NULL)
RETURNS SETOF season_guild_observations LANGUAGE sql STABLE AS $$
    (SELECT * FROM season_unpacked
     WHERE guild_name = guild AND (season IS NULL OR season_id = season)
       AND observed_at BETWEEN (SELECT visible_since FROM season_storage) AND moment
     ORDER BY observed_at DESC LIMIT 1)
    UNION ALL
    SELECT p.observed_at, c.season_id, c.guild_name, c.guild_uuid, c.guild_prefix,
           c.territory_count, c.season_rating, p.created_at, s.gain, s.rank
    FROM season_change c
    CROSS JOIN LATERAL unnest(sightings, gains, ranks) AS s(poll, gain, rank)
    JOIN season_poll p ON p.id = s.poll
    WHERE c.guild_name = guild AND (season IS NULL OR c.season_id = season)
      AND c.day = (
          SELECT max(day) FROM season_change
          WHERE guild_name = guild AND (season IS NULL OR season_id = season)
            AND day <= (moment AT TIME ZONE 'UTC')::date AND first_seen <= moment
      )
      AND p.observed_at BETWEEN (SELECT visible_since FROM season_storage) AND moment
    ORDER BY observed_at DESC LIMIT 1
$$;
