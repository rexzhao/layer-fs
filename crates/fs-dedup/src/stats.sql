-- Derived counts. The triggers share the transaction that publishes each metadata change.
CREATE TABLE workspace_stats (
    ws_id INTEGER PRIMARY KEY, files INTEGER NOT NULL, dirs INTEGER NOT NULL,
    logical_bytes INTEGER NOT NULL, overlay_files INTEGER NOT NULL, overlay_bytes INTEGER NOT NULL
);
CREATE TABLE store_stats (
    id INTEGER PRIMARY KEY CHECK(id=1), unique_chunks INTEGER NOT NULL,
    raw_bytes INTEGER NOT NULL, stored_bytes INTEGER NOT NULL
);
INSERT INTO store_stats VALUES(1,0,0,0);

CREATE VIEW counted_workspaces AS
SELECT w.ws_id, total_files, total_dirs, logical, overlays, bytes FROM workspaces w
JOIN (
    SELECT ws_id AS id, sum(kind=1) AS total_files, sum(kind=2) AS total_dirs,
           sum((kind=1)*size) AS logical, sum(storage_mode=1) AS overlays,
           sum((storage_mode=1)*size) AS bytes FROM inodes GROUP BY ws_id
) ON id=w.ws_id;
CREATE VIEW counted_store AS
SELECT 1, count(*), coalesce(sum(raw_len),0), coalesce(sum(stored_len),0) FROM chunks;

CREATE TRIGGER add_workspace AFTER INSERT ON workspaces BEGIN
    INSERT INTO workspace_stats VALUES(NEW.ws_id,0,0,0,0,0);
END;
CREATE TRIGGER remove_workspace AFTER DELETE ON workspaces BEGIN
    DELETE FROM workspace_stats WHERE ws_id=OLD.ws_id;
END;
CREATE TRIGGER add_inode AFTER INSERT ON inodes BEGIN
    UPDATE workspace_stats SET files=files+(NEW.kind=1), dirs=dirs+(NEW.kind=2),
        logical_bytes=logical_bytes+(NEW.kind=1)*NEW.size,
        overlay_files=overlay_files+(NEW.storage_mode=1),
        overlay_bytes=overlay_bytes+(NEW.storage_mode=1)*NEW.size WHERE ws_id=NEW.ws_id;
END;
CREATE TRIGGER remove_inode AFTER DELETE ON inodes BEGIN
    UPDATE workspace_stats SET files=files-(OLD.kind=1), dirs=dirs-(OLD.kind=2),
        logical_bytes=logical_bytes-(OLD.kind=1)*OLD.size,
        overlay_files=overlay_files-(OLD.storage_mode=1),
        overlay_bytes=overlay_bytes-(OLD.storage_mode=1)*OLD.size WHERE ws_id=OLD.ws_id;
END;
CREATE TRIGGER resize_inode AFTER UPDATE OF size,storage_mode ON inodes
WHEN NEW.kind=1 AND (NEW.size<>OLD.size OR NEW.storage_mode<>OLD.storage_mode) BEGIN
    UPDATE workspace_stats SET logical_bytes=logical_bytes-OLD.size+NEW.size,
        overlay_files=overlay_files-(OLD.storage_mode=1)+(NEW.storage_mode=1),
        overlay_bytes=overlay_bytes-(OLD.storage_mode=1)*OLD.size+(NEW.storage_mode=1)*NEW.size
        WHERE ws_id=NEW.ws_id;
END;
CREATE TRIGGER add_chunk AFTER INSERT ON chunks BEGIN
    UPDATE store_stats SET unique_chunks=unique_chunks+1,
        raw_bytes=raw_bytes+NEW.raw_len, stored_bytes=stored_bytes+NEW.stored_len;
END;
CREATE TRIGGER remove_chunk AFTER DELETE ON chunks BEGIN
    UPDATE store_stats SET unique_chunks=unique_chunks-1,
        raw_bytes=raw_bytes-OLD.raw_len, stored_bytes=stored_bytes-OLD.stored_len;
END;
CREATE TRIGGER resize_chunk AFTER UPDATE OF raw_len,stored_len ON chunks BEGIN
    UPDATE store_stats SET raw_bytes=raw_bytes-OLD.raw_len+NEW.raw_len,
        stored_bytes=stored_bytes-OLD.stored_len+NEW.stored_len;
END;
