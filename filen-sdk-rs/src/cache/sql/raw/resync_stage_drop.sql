-- Drop the resync's staging tables (see `resync_stage_reset.sql`), with
-- their indexes.
DROP TABLE IF EXISTS resync_listing;
DROP TABLE IF EXISTS resync_stage;
DROP TABLE IF EXISTS resync_record;
DROP TABLE IF EXISTS resync_depth;
DROP TABLE IF EXISTS resync_plan;
