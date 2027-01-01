CREATE UNLOGGED TABLE map_handover (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    saved_at timestamptz NOT NULL DEFAULT now(),
    state bytea NOT NULL
);

DROP FUNCTION IF EXISTS require_map_writer() CASCADE;
DROP TABLE IF EXISTS map_writer;
