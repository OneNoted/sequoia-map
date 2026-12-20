CREATE TABLE history_resource_poll (
    observed_at TIMESTAMPTZ PRIMARY KEY,
    restarted BOOLEAN NOT NULL,
    headers JSONB
);

CREATE TABLE history_resource_cursor (
    singleton BOOLEAN PRIMARY KEY DEFAULT true CHECK (singleton),
    through_seq BIGINT NOT NULL DEFAULT 0,
    checkpoint BYTEA
);

INSERT INTO history_resource_cursor DEFAULT VALUES;

CREATE TABLE resource_samples (
    stream_seq BIGINT PRIMARY KEY,
    observed_at TIMESTAMPTZ NOT NULL,
    stored_changes INTEGER NOT NULL,
    published_at TIMESTAMPTZ NOT NULL,
    publication_source TEXT NOT NULL,
    production_age_us BIGINT,
    agreeing INTEGER,
    eligible INTEGER,
    measured_at TIMESTAMPTZ,
    tick_id BIGINT NOT NULL,
    best_at TIMESTAMPTZ NOT NULL,
    earliest_at TIMESTAMPTZ,
    latest_at TIMESTAMPTZ NOT NULL,
    period_us BIGINT,
    predicted_at TIMESTAMPTZ,
    missed INTEGER,
    continuity TEXT NOT NULL,
    interruption TEXT,
    CHECK (earliest_at <= best_at AND best_at <= latest_at),
    CHECK (tick_id <= stream_seq)
);

CREATE INDEX resource_samples_tick ON resource_samples (tick_id, stream_seq);
CREATE INDEX resource_samples_time ON resource_samples (best_at, tick_id) WHERE tick_id = stream_seq;

CREATE VIEW resource_ticks AS
SELECT tick_id, best_at, earliest_at, latest_at, period_us, missed, continuity,
       interruption, measured_at, predicted_at, published_at, observed_at, publication_source
FROM resource_samples WHERE tick_id = stream_seq;

CREATE FUNCTION resource_tick_at(moment TIMESTAMPTZ)
RETURNS TABLE (tick_id BIGINT, placement TEXT, other_tick_id BIGINT)
LANGUAGE SQL STABLE STRICT AS $$
    WITH prior AS (
        SELECT * FROM resource_ticks WHERE best_at <= moment
        ORDER BY best_at DESC, tick_id DESC LIMIT 1
    ), following AS (
        SELECT * FROM resource_ticks WHERE best_at > moment
        ORDER BY best_at, tick_id LIMIT 1
    )
    SELECT CASE WHEN status IN ('gap', 'unobserved') THEN NULL ELSE p.tick_id END,
           status,
           CASE WHEN moment < p.latest_at THEN
                      (SELECT tick_id FROM resource_ticks WHERE best_at < p.best_at
                       ORDER BY best_at DESC, tick_id DESC LIMIT 1)
                WHEN moment >= f.earliest_at THEN f.tick_id END
    FROM (VALUES (1)) AS one(n)
    LEFT JOIN prior p ON true LEFT JOIN following f ON true
    CROSS JOIN LATERAL (
        SELECT greatest(p.best_at, max(s.published_at)) AS seen_through
        FROM resource_samples s WHERE s.tick_id = p.tick_id AND s.continuity <> 'regression'
    ) AS coverage
    CROSS JOIN LATERAL (
        SELECT CASE WHEN p.tick_id IS NULL OR p.continuity = 'no_consensus'
                    OR (f.tick_id IS NULL AND moment > seen_through) THEN 'unobserved'
                WHEN f.tick_id IS NOT NULL AND f.missed IS DISTINCT FROM 0
                    AND moment > seen_through THEN 'gap'
                WHEN moment < p.latest_at OR moment >= f.earliest_at
                    OR (f.tick_id IS NOT NULL AND f.earliest_at IS NULL) THEN 'uncertain'
                ELSE 'bounded' END AS status
    ) AS placement;
$$;
