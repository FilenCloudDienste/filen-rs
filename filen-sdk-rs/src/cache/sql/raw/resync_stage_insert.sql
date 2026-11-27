-- A listing that names one uuid twice keeps its last record, as the maps
-- the listing used to be collected into did. The record the replaced row
-- named stays in `resync_record`, unread, until the stage is emptied.
INSERT OR REPLACE INTO resync_stage (
	anchor, uuid, parent, type, content_hash, record
)
VALUES (?1, ?2, ?3, ?4, ?5, ?6);
