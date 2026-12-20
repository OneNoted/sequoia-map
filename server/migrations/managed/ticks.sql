DO $$
BEGIN
    IF NOT EXISTS (
        SELECT FROM pg_trigger WHERE tgrelid = 'history_resource_poll'::regclass
            AND tgname = 'require_map_writer'
    ) THEN
        CREATE TRIGGER require_map_writer BEFORE INSERT ON history_resource_poll
            FOR EACH STATEMENT EXECUTE FUNCTION require_map_writer();
        CREATE TRIGGER require_map_writer BEFORE INSERT ON resource_samples
            FOR EACH STATEMENT EXECUTE FUNCTION require_map_writer();
        CREATE TRIGGER require_map_writer BEFORE UPDATE ON history_resource_cursor
            FOR EACH STATEMENT EXECUTE FUNCTION require_map_writer();
    END IF;
END;
$$;
