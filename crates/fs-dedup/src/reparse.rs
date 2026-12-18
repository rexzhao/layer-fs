//! Windows REPARSE_DATA_BUFFER values, keyed by workspace and inode, never by path.
use fs_winfsp::file_info::{
    JUNCTION, JUNCTION_TAG as MOUNT_POINT, REPARSE, SYMLINK_TAG as SYMLINK,
};
use rusqlite::{params, Connection, OptionalExtension};

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS inode_reparse (
    ws_id INTEGER NOT NULL,
    inode_id INTEGER NOT NULL CHECK(inode_id > 0),
    data BLOB NOT NULL CHECK(length(data) BETWEEN 16 AND 16384),
    PRIMARY KEY(ws_id,inode_id)
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS drop_reparse AFTER DELETE ON inodes
WHEN (OLD.attributes & 1024) != 0 BEGIN
    DELETE FROM inode_reparse WHERE ws_id=OLD.ws_id AND inode_id=OLD.inode_id;
END;
CREATE TRIGGER IF NOT EXISTS no_link_child BEFORE INSERT ON dentries
WHEN EXISTS(SELECT 1 FROM inode_reparse WHERE ws_id=NEW.ws_id AND inode_id=NEW.parent_id)
BEGIN SELECT RAISE(ABORT,'cannot insert into a reparse point'); END;
CREATE TRIGGER IF NOT EXISTS no_link_move BEFORE UPDATE OF parent_id ON dentries
WHEN EXISTS(SELECT 1 FROM inode_reparse WHERE ws_id=NEW.ws_id AND inode_id=NEW.parent_id)
BEGIN SELECT RAISE(ABORT,'cannot move into a reparse point'); END;";

pub fn bits(tag: u32) -> u32 {
    if tag == MOUNT_POINT {
        REPARSE | JUNCTION
    } else {
        REPARSE
    }
}

pub fn put(db: &Connection, ws: u64, id: u64, data: &[u8]) -> rusqlite::Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO inode_reparse(ws_id,inode_id,data) VALUES(?1,?2,?3)",
        params![ws as i64, id as i64, data],
    )?;
    Ok(())
}

// Validate both byte ranges before passing even persisted buffers back to WinFsp.
// Keep the original UTF-16 (including unpaired surrogates) and the print name intact.
pub fn validate(data: &[u8], directory: bool) -> Option<u32> {
    if !(16..=16384).contains(&data.len()) {
        return None;
    }
    let word = |i: usize| u16::from_le_bytes([data[i], data[i + 1]]) as usize;
    if word(4) + 8 != data.len() || word(10) == 0 {
        return None;
    }
    let tag = u32::from_le_bytes(data[..4].try_into().ok()?);
    let start = match tag {
        SYMLINK if data.len() >= 20 && word(16) <= 1 && word(18) == 0 => 20,
        MOUNT_POINT if directory => 16,
        _ => return None,
    };
    for i in [8, 12] {
        let offset = word(i);
        let len = word(i + 2);
        let name = data.get(start + offset..start + offset + len)?;
        if (offset | len) & 1 != 0 || name.chunks_exact(2).any(|c| c == [0, 0]) {
            return None;
        }
    }
    Some(tag)
}

pub fn load(conn: &Connection, ws: u64, id: u64) -> rusqlite::Result<Option<Vec<u8>>> {
    conn.query_row(
        "SELECT data FROM inode_reparse WHERE ws_id=?1 AND inode_id=?2",
        params![ws as i64, id as i64],
        |r| r.get(0),
    )
    .optional()
}

pub fn verify(db: &Connection) -> crate::Result<()> {
    let mut stmt = db.prepare(
        "SELECT i.ws_id,i.inode_id,i.kind,i.attributes,i.size,r.data,
                EXISTS(SELECT 1 FROM dentries d WHERE d.ws_id=i.ws_id AND d.parent_id=i.inode_id)
         FROM inodes i LEFT JOIN inode_reparse r USING(ws_id,inode_id)
         WHERE (i.attributes & ?1) != 0",
    )?;
    let mut rows = stmt.query([REPARSE | JUNCTION])?;
    while let Some(row) = rows.next()? {
        let kind: u8 = row.get(2)?;
        let attrs: u32 = row.get(3)?;
        let data: Option<Vec<u8>> = row.get(5)?;
        if !matches!(kind, crate::meta::KIND_FILE | crate::meta::KIND_DIR)
            || row.get::<_, i64>(4)? != 0
            || row.get::<_, bool>(6)?
            || data
                .as_deref()
                .and_then(|d| validate(d, kind == crate::meta::KIND_DIR))
                .map(bits)
                != Some(attrs & (REPARSE | JUNCTION))
        {
            return Err(crate::Error::Corrupt(format!(
                "invalid reparse point ws={} inode={}",
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?
            )));
        }
    }
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM inode_reparse r LEFT JOIN inodes i USING(ws_id,inode_id)
            WHERE i.inode_id IS NULL OR (i.attributes & ?1)=0)",
        [REPARSE],
        |r| r.get::<_, bool>(0),
    )? {
        return Err(crate::Error::Corrupt("orphan reparse data".into()));
    }
    Ok(())
}

#[cfg(windows)]
pub fn read_host(path: &std::path::Path) -> std::io::Result<Vec<u8>> {
    use std::ffi::c_void;
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(
            file: *mut c_void,
            code: u32,
            input: *const c_void,
            in_size: u32,
            output: *mut c_void,
            out_size: u32,
            returned: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
    }
    // OPEN_REPARSE_POINT | BACKUP_SEMANTICS: open the link, including dangling directories.
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(0x02200000)
        .open(path)?;
    let mut data = vec![0u8; 16384];
    let mut n = 0;
    // SAFETY: synchronous FSCTL_GET_REPARSE_POINT with a live file and writable output.
    if unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            0x900a8,
            std::ptr::null(),
            0,
            data.as_mut_ptr().cast(),
            data.len() as u32,
            &mut n,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    data.truncate(n as usize);
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_raw_link_buffers() {
        let mut data = vec![
            12, 0, 0, 160, 14, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 1, 0, 0, 0, 120, 0,
        ];
        assert_eq!(validate(&data, false), Some(SYMLINK));
        for i in 0..data.len() {
            assert_eq!(validate(&data[..i], true), None);
        }
        for i in [0, 4, 8, 10, 12, 14, 16, 18] {
            data[i] ^= 255;
            assert_eq!(validate(&data, false), None);
            data[i] ^= 255;
        }
        data.drain(16..20);
        data[0] = 3;
        data[4] = 10;
        assert_eq!(validate(&data, false), None);
        assert_eq!(validate(&data, true), Some(MOUNT_POINT));
    }

    #[test]
    fn v2_reparse_lifetime() {
        let mut db = Connection::open_in_memory().unwrap();
        crate::meta::create_schema(&db).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        let tx = db.transaction().unwrap();
        tx.execute_batch(
            "INSERT INTO inodes VALUES(1,1,1,0,1024,0,0,0,0,0,0,0,0,0,0);
            INSERT INTO inode_reparse VALUES(1,1,zeroblob(20))",
        )
        .unwrap();
        tx.commit().unwrap();
        let tx = db.transaction().unwrap();
        tx.execute_batch("DELETE FROM inodes").unwrap();
        assert_eq!(load(&tx, 1, 1).unwrap(), None);
        tx.rollback().unwrap();
        assert_eq!(load(&db, 1, 1).unwrap(), Some(vec![0; 20]));
    }
}
