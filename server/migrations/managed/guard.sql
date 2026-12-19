CREATE TABLE map_writer (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    instance text NOT NULL,
    backend integer NOT NULL
);

CREATE FUNCTION require_map_writer() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT FROM _sqlx_migrations WHERE version = 1000000) AND NOT EXISTS (
        SELECT 1 FROM map_writer w JOIN pg_locks l ON l.pid = w.backend
        WHERE w.instance = current_setting('application_name')
          AND l.locktype = 'advisory' AND l.classid = 0 AND l.objid = 1936548176
          AND l.objsubid = 1 AND l.granted
    ) THEN
        RAISE EXCEPTION 'inactive map writer';
    END IF;
    RETURN NULL;
END;
$$;

CREATE TRIGGER require_map_writer BEFORE UPDATE ON history_meta
    FOR EACH STATEMENT EXECUTE FUNCTION require_map_writer();
CREATE TRIGGER require_map_writer BEFORE INSERT ON canonical_report
    FOR EACH STATEMENT EXECUTE FUNCTION require_map_writer();
CREATE TRIGGER require_map_writer BEFORE INSERT ON history_checkpoint
    FOR EACH STATEMENT EXECUTE FUNCTION require_map_writer();
