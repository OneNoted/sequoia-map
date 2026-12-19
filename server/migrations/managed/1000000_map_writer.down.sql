DROP TRIGGER require_map_writer ON history_meta;
DROP TRIGGER require_map_writer ON canonical_report;
DROP TRIGGER require_map_writer ON history_checkpoint;
DROP FUNCTION require_map_writer();
DROP TABLE map_writer;
