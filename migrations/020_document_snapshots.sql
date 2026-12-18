ALTER TABLE snapshots DROP COLUMN endofline;
ALTER TABLE snapshots DROP COLUMN fileformat;
ALTER TABLE snapshots DROP COLUMN lease_json;
PRAGMA user_version = 8;
