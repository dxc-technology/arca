-- When the tags of the row's version last changed: orders two copies of the
-- tags across cluster nodes, as lock_updated_at does for the lock state.
ALTER TABLE objects ADD COLUMN tags_updated_at TIMESTAMPTZ;
