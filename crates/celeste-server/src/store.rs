use std::{
    fs, io,
    path::Path,
    sync::{Mutex, MutexGuard},
    time::Duration,
};

use celeste_core::{Message, Reasoning};
use celeste_protocol::{
    Checkpoint, CompactionId, CompactionOutcome, CompactionRecord, ConfiguredEntry, History,
    HistoryItem, PreferenceChange, Preferences, ServerExtension, ServerItem, SessionInfo,
    SessionOptions, SessionSnapshot, StatusId, StatusRecord, StatusReport, ThreadId, ThreadInfo,
    TurnId, TurnOutcome, TurnStatus, WorkspaceInfo,
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Params, Row, TransactionBehavior, params,
};

const DEFAULT_WORKSPACE: u64 = 1;
const SCHEMA: &str = "
    CREATE TABLE workspaces (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL
    );
    INSERT INTO workspaces (id, name) VALUES (1, 'Default');
    CREATE TABLE sessions (
        id INTEGER PRIMARY KEY,
        workspace_id INTEGER NOT NULL REFERENCES workspaces(id),
        title TEXT NOT NULL
    );
    CREATE INDEX workspace_sessions ON sessions(workspace_id);
    CREATE TABLE threads (
        id BLOB PRIMARY KEY CHECK (length(id) = 8),
        session_id INTEGER NOT NULL REFERENCES sessions(id),
        options TEXT NOT NULL
    ) WITHOUT ROWID;
    CREATE INDEX session_threads ON threads(session_id);
    CREATE TABLE messages (
        id INTEGER PRIMARY KEY,
        thread_id BLOB NOT NULL REFERENCES threads(id),
        content TEXT NOT NULL
    );
    CREATE INDEX thread_messages ON messages(thread_id);
";

// Keep historical asset rows in upgraded databases, but don't create an asset
// table in new ones. A NULL directory never implies access to the server cwd.
const WORKSPACE_DIRECTORIES: &str = "
    ALTER TABLE workspaces ADD COLUMN directory TEXT;
    CREATE UNIQUE INDEX workspace_directory ON workspaces(directory);
";

const SCHEMA_V3: &str = "
    ALTER TABLE sessions ADD COLUMN auto_approve INTEGER NOT NULL DEFAULT 0
        CHECK (auto_approve IN (0, 1));
    PRAGMA user_version = 3;
";

const SCHEMA_V4: &str = "
    ALTER TABLE sessions ADD COLUMN title_locked INTEGER NOT NULL DEFAULT 0
        CHECK (title_locked IN (0, 1));
    PRAGMA user_version = 4;
";

const SCHEMA_V5: &str = "
    ALTER TABLE threads ADD COLUMN checkpoint TEXT;
    PRAGMA user_version = 5;
";

const SCHEMA_V6: &str = "
    ALTER TABLE sessions ADD COLUMN main_thread_id BLOB REFERENCES threads(id) ON DELETE SET NULL;
    CREATE INDEX session_main ON sessions(main_thread_id);
    ALTER TABLE threads ADD COLUMN title TEXT NOT NULL DEFAULT 'New thread';
    ALTER TABLE threads ADD COLUMN title_locked INTEGER NOT NULL DEFAULT 0
        CHECK (title_locked IN (0, 1));
    ALTER TABLE threads ADD COLUMN parent_thread_id BLOB REFERENCES threads(id) ON DELETE SET NULL;
    CREATE INDEX thread_parent ON threads(parent_thread_id);
    ALTER TABLE threads ADD COLUMN fork_point INTEGER NOT NULL DEFAULT 0 CHECK (fork_point >= 0);
    ALTER TABLE threads ADD COLUMN read_only INTEGER NOT NULL DEFAULT 0 CHECK (read_only IN (0, 1));

    UPDATE sessions SET main_thread_id = (SELECT min(id) FROM threads WHERE session_id = sessions.id);
    UPDATE threads SET title = sessions.title, title_locked = sessions.title_locked
        FROM sessions WHERE threads.id = sessions.main_thread_id;

    CREATE VIEW session_info AS
        SELECT s.id, s.workspace_id, coalesce(t.title, s.title) AS title, s.auto_approve, s.main_thread_id
        FROM sessions s LEFT JOIN threads t ON t.id = s.main_thread_id;
    PRAGMA user_version = 6;
";

const SCHEMA_V7: &str = "
    CREATE TABLE entries (
        id INTEGER PRIMARY KEY,
        thread_id BLOB NOT NULL REFERENCES threads(id),
        position INTEGER NOT NULL,
        content TEXT NOT NULL
    );
    CREATE INDEX thread_entries ON entries(thread_id, id);
    PRAGMA user_version = 7;
";

const SCHEMA_V8: &str = "
    ALTER TABLE threads DROP COLUMN read_only;
    PRAGMA user_version = 8;
";

const SCHEMA_V9: &str = "
    CREATE TABLE items (
        id INTEGER PRIMARY KEY,
        thread_id BLOB NOT NULL REFERENCES threads(id),
        content TEXT NOT NULL
    );
    CREATE INDEX thread_items ON items(thread_id, id);
    ALTER TABLE threads ADD COLUMN turn TEXT;
";

pub(crate) struct Store {
    connection: Mutex<Connection>,
}

impl Store {
    pub fn open(dir: &Path) -> io::Result<Self> {
        let storage = dir.join("storage");
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&storage)?;
        if !storage.symlink_metadata()?.is_dir() {
            return Err(io::Error::other("expected a private storage directory"));
        }
        let path = storage.canonicalize()?.join("celeste.sqlite3");
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
            fs::set_permissions(&storage, fs::Permissions::from_mode(0o700))?;
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(_) => (),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    let meta = path.symlink_metadata()?;
                    if !meta.is_file() || meta.nlink() != 1 {
                        return Err(io::Error::other("expected a private database file"));
                    }
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
                }
                Err(e) => return Err(e),
            }
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let mut db = Connection::open_with_flags(path, flags).map_err(sql_error)?;
        db.busy_timeout(Duration::from_secs(10))
            .map_err(sql_error)?;
        db.pragma_update(None, "foreign_keys", true)
            .map_err(sql_error)?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_error)?;
        let version: u32 = tx
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(sql_error)?;
        // Keep deleted IDs out of circulation so stale clients cannot target
        // a newer conversation. Create this before importing legacy sessions.
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS deleted_ids (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                session_id INTEGER NOT NULL,
                thread_id BLOB
            );",
        )
        .map_err(sql_error)?;
        match version {
            0 => tx.execute_batch(SCHEMA).map_err(sql_error)?,
            1 => tx
                .execute_batch("ALTER TABLE sessions DROP COLUMN auto_approve;")
                .map_err(sql_error)?,
            2 => tx
                .execute_batch("ALTER TABLE sessions DROP COLUMN mode;")
                .map_err(sql_error)?,
            3..=12 => (),
            _ => {
                return Err(io::Error::other(format!(
                    "unsupported storage version {version}"
                )));
            }
        }
        if version < 2 {
            tx.execute_batch(WORKSPACE_DIRECTORIES).map_err(sql_error)?;
        }
        if version < 3 {
            tx.execute_batch(SCHEMA_V3).map_err(sql_error)?;
        }
        if version < 4 {
            tx.execute_batch(SCHEMA_V4).map_err(sql_error)?;
        }
        if version < 5 {
            tx.execute_batch(SCHEMA_V5).map_err(sql_error)?;
        }
        if version < 6 {
            tx.execute_batch(SCHEMA_V6).map_err(sql_error)?;
            let siblings = query(
                &tx,
                "SELECT t.id FROM threads t JOIN sessions s ON s.id = t.session_id
                 WHERE t.id != s.main_thread_id",
                [],
                thread_id,
            )?;
            let mut rename = tx
                .prepare("UPDATE threads SET title = ? WHERE id = ?")
                .map_err(sql_error)?;
            for id in siblings {
                rename
                    .execute(params![format!("Thread {id}"), id.get().to_be_bytes()])
                    .map_err(sql_error)?;
            }
        }
        // NULL preserves the tool set of existing and imported sessions.
        if version < 10 {
            tx.execute_batch("ALTER TABLE sessions ADD COLUMN web_backend TEXT CHECK(web_backend IN ('generic','deepseek'));").map_err(sql_error)?;
        }
        if version == 0 {
            migrate(&tx, &dir.join("sessions"))?;
        }
        if version < 7 {
            tx.execute_batch(SCHEMA_V7).map_err(sql_error)?;
        }
        if version < 8 {
            tx.execute_batch(SCHEMA_V8).map_err(sql_error)?;
        }
        if version < 9 {
            tx.execute_batch(SCHEMA_V9).map_err(sql_error)?;
            migrate_items(&tx)?;
            tx.execute_batch(
                "DROP TABLE entries;
                 DROP TABLE messages;
                 ALTER TABLE threads DROP COLUMN checkpoint;
                 PRAGMA user_version = 9;",
            )
            .map_err(sql_error)?;
        }
        if version < 10 {
            tx.execute_batch("PRAGMA user_version = 10;")
                .map_err(sql_error)?;
        }
        if version < 11 {
            tx.execute_batch(
                "CREATE TABLE providers (
                    id TEXT PRIMARY KEY NOT NULL,
                    registration TEXT NOT NULL
                );
                PRAGMA user_version = 11;",
            )
            .map_err(sql_error)?;
        }
        if version < 12 {
            tx.execute_batch("CREATE TABLE preferences (id INTEGER PRIMARY KEY CHECK(id = 1), value TEXT NOT NULL); PRAGMA user_version = 12;").map_err(sql_error)?;
        }
        tx.commit().map_err(sql_error)?;
        Ok(Self {
            connection: Mutex::new(db),
        })
    }

    pub fn preferences(&self) -> io::Result<Preferences> {
        let db = self.db()?;
        read_preferences(&db)
    }

    pub fn update_preferences(&self, change: PreferenceChange) -> io::Result<Preferences> {
        self.write(|db| {
            let mut prefs = read_preferences(db)?;
            match change {
                PreferenceChange::Model(model) => prefs.model = Some(model),
                PreferenceChange::Worker(worker) => prefs.worker = worker,
                PreferenceChange::Favourite(model) => {
                    if let Some(saved) = prefs.favourites.iter_mut().find(|m| m.same_model(&model))
                    {
                        *saved = model;
                    } else {
                        prefs.favourites.push(model);
                    }
                }
                PreferenceChange::Unfavourite(model) => {
                    prefs.favourites.retain(|m| !m.same_model(&model))
                }
            }
            db.execute(
                "INSERT OR REPLACE INTO preferences (id, value) VALUES (1, ?)",
                [serde_json::to_string(&prefs)?],
            )
            .map_err(sql_error)?;
            Ok(prefs)
        })
    }

    fn db(&self) -> io::Result<MutexGuard<'_, Connection>> {
        self.connection
            .lock()
            .map_err(|_| io::Error::other("database lock poisoned"))
    }

    fn write<T>(&self, f: impl FnOnce(&Connection) -> io::Result<T>) -> io::Result<T> {
        let mut db = self.db()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_error)?;
        let result = f(&tx)?;
        tx.commit().map_err(sql_error)?;
        Ok(result)
    }

    pub fn providers(&self) -> io::Result<crate::registry::Providers> {
        let rows = query(
            &*self.db()?,
            "SELECT id, registration FROM providers",
            [],
            |row| Ok((row.get(0)?, decode(row, 1)?)),
        )?;
        Ok(rows.into_iter().collect())
    }

    pub fn save_provider(&self, id: &str, entry: &crate::registry::Registered) -> io::Result<()> {
        self.write(|db| save_provider(db, id, entry))
    }

    pub fn workspaces(&self) -> io::Result<Vec<WorkspaceInfo>> {
        query(
            &*self.db()?,
            "SELECT id, name, directory FROM workspaces ORDER BY id",
            [],
            workspace_row,
        )
    }

    pub fn workspace(&self, id: u64) -> io::Result<WorkspaceInfo> {
        self.db()?
            .query_row(
                "SELECT id, name, directory FROM workspaces WHERE id = ?",
                [id],
                workspace_row,
            )
            .map_err(sql_error)
    }

    pub fn create_workspace(&self, directory: &Path) -> io::Result<WorkspaceInfo> {
        if !directory.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an absolute directory",
            ));
        }
        let path = directory.canonicalize()?;
        if !path.metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a directory",
            ));
        }
        let directory = path.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "expected a UTF-8 directory")
        })?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(directory);
        self.db()?
            .query_row(
                "INSERT INTO workspaces(name, directory) VALUES (?, ?)
                 ON CONFLICT(directory) DO UPDATE SET directory = excluded.directory
                 RETURNING id, name, directory",
                params![label(name)?, directory],
                workspace_row,
            )
            .map_err(sql_error)
    }

    pub fn session(&self, id: u64) -> io::Result<SessionInfo> {
        read_session(&*self.db()?, id)
    }

    pub fn sessions(&self, workspace_id: u64) -> io::Result<Vec<SessionInfo>> {
        query(
            &*self.db()?,
            "SELECT * FROM session_info WHERE workspace_id = ? ORDER BY id",
            [workspace_id],
            session_row,
        )
    }

    pub fn web_backend(&self, id: u64) -> io::Result<Option<String>> {
        self.db()?
            .query_row(
                "SELECT web_backend FROM sessions WHERE id = ?",
                [id],
                |row| row.get(0),
            )
            .map_err(sql_error)
    }

    #[cfg(test)]
    pub fn create_session(&self, workspace_id: u64, title: &str) -> io::Result<SessionInfo> {
        self.create_session_with_web(workspace_id, title, None)
    }

    pub fn create_session_with_web(
        &self,
        workspace_id: u64,
        title: &str,
        web: Option<&str>,
    ) -> io::Result<SessionInfo> {
        insert_session(&*self.db()?, workspace_id, label(title)?, web)
    }

    pub fn delete_session(&self, id: u64) -> io::Result<()> {
        self.write(|db| {
            db.execute(
                "INSERT INTO deleted_ids VALUES (1, ?1, (SELECT max(id) FROM threads WHERE session_id = ?1))
                 ON CONFLICT(singleton) DO UPDATE SET
                    session_id = max(session_id, excluded.session_id),
                    thread_id = CASE WHEN thread_id IS NULL OR excluded.thread_id > thread_id
                                     THEN excluded.thread_id ELSE thread_id END",
                [id],
            ).map_err(sql_error)?;
            db.execute(
                "DELETE FROM items WHERE thread_id IN (SELECT id FROM threads WHERE session_id = ?)",
                [id],
            )
            .map_err(sql_error)?;
            db.execute("DELETE FROM threads WHERE session_id = ?", [id])
                .map_err(sql_error)?;
            if db.execute("DELETE FROM sessions WHERE id = ?", [id]).map_err(sql_error)? == 0 {
                return Err(io::Error::new(io::ErrorKind::NotFound, "session not found"));
            }
            Ok(())
        })
    }

    pub fn set_auto_approve(&self, session_id: u64, enabled: bool) -> io::Result<SessionInfo> {
        self.write(|db| {
            db.execute(
                "UPDATE sessions SET auto_approve = ? WHERE id = ?",
                params![enabled, session_id],
            )
            .map_err(sql_error)?;
            read_session(db, session_id)
        })
    }

    pub fn update_title(&self, session_id: u64, title: &str) -> io::Result<SessionInfo> {
        let title = label(title)?;
        self.write(|db| {
            let changed = db
                .execute(
                    "UPDATE threads SET title = ?, title_locked = 1
                     WHERE id = (SELECT main_thread_id FROM sessions WHERE id = ?)",
                    params![title, session_id],
                )
                .map_err(sql_error)?;
            if changed == 0 {
                db.execute(
                    "UPDATE sessions SET title = ?, title_locked = 1 WHERE id = ?",
                    params![title, session_id],
                )
                .map_err(sql_error)?;
            }
            read_session(db, session_id)
        })
    }

    pub fn update_thread_title(&self, id: ThreadId, title: &str) -> io::Result<ThreadInfo> {
        self.db()?
            .query_row(
                "UPDATE threads SET title = ?, title_locked = 1 WHERE id = ?
                 RETURNING id, session_id, options, title, parent_thread_id, fork_point",
                params![label(title)?, id.get().to_be_bytes()],
                thread_row,
            )
            .map_err(sql_error)
    }

    pub fn can_title(&self, id: ThreadId) -> io::Result<bool> {
        self.db()?
            .query_row(
                "SELECT NOT title_locked FROM threads WHERE id = ?",
                [id.get().to_be_bytes()],
                |row| row.get(0),
            )
            .map_err(sql_error)
    }

    pub fn auto_title(
        &self,
        id: ThreadId,
        title: &str,
        generated: bool,
    ) -> io::Result<Option<ThreadInfo>> {
        self.db()?
            .query_row(
                "UPDATE threads SET title = ?1, title_locked = ?2
                 WHERE id = ?3 AND NOT title_locked AND (title != ?1 OR ?2)
                 RETURNING id, session_id, options, title, parent_thread_id, fork_point",
                params![label(title)?, generated, id.get().to_be_bytes()],
                thread_row,
            )
            .optional()
            .map_err(sql_error)
    }

    pub fn threads(&self, session_id: u64) -> io::Result<Vec<ThreadInfo>> {
        query(
            &*self.db()?,
            "SELECT id, session_id, options, title, parent_thread_id, fork_point
             FROM threads WHERE session_id = ? ORDER BY id",
            [session_id],
            thread_row,
        )
    }

    #[cfg(test)]
    pub fn create_thread(
        &self,
        session_id: Option<u64>,
        options: SessionOptions,
    ) -> io::Result<ThreadInfo> {
        self.create_thread_with_web(session_id, options, None)
    }

    pub fn create_thread_with_web(
        &self,
        session_id: Option<u64>,
        options: SessionOptions,
        web: Option<&str>,
    ) -> io::Result<ThreadInfo> {
        self.write(|db| insert_thread(db, next_thread_id(db)?, session_id, options, web))
    }

    pub fn fork_thread(&self, id: ThreadId) -> io::Result<ThreadInfo> {
        self.write(|db| {
            let key = id.get().to_be_bytes();
            let items: Vec<ServerItem> = query(
                db,
                "SELECT content FROM items WHERE thread_id = ? ORDER BY id",
                [key],
                |row| decode(row, 0),
            )?;
            let fork_point = items
                .iter()
                .filter(|item| matches!(item, HistoryItem::Message(_)))
                .count();
            let parent = db
                .query_row(
                    "SELECT coalesce(turn, '{}') FROM threads WHERE id = ?",
                    [key],
                    |row| decode::<TurnStatus>(row, 0),
                )
                .map_err(sql_error)?;
            let turn = TurnStatus {
                active: None,
                last_outcome: parent.last_outcome,
            };
            let next = next_thread_id(db)?;
            let next_key = next.get().to_be_bytes();
            let fork = db
                .query_row(
                    "INSERT INTO threads(id, session_id, options, title,
                                         parent_thread_id, fork_point, turn)
                     SELECT ?1, session_id, options, 'Fork of ' || title, id, ?2, ?3
                     FROM threads WHERE id = ?4
                     RETURNING id, session_id, options, title, parent_thread_id, fork_point",
                    params![next_key, fork_point, serde_json::to_string(&turn)?, key],
                    thread_row,
                )
                .map_err(sql_error)?;
            let mut insert = db
                .prepare_cached("INSERT INTO items(thread_id, content) VALUES (?, ?)")
                .map_err(sql_error)?;
            for item in items {
                insert
                    .execute(params![next_key, serde_json::to_string(&item)?])
                    .map_err(sql_error)?;
            }
            Ok(fork)
        })
    }

    pub fn promote_thread(&self, id: ThreadId) -> io::Result<SessionInfo> {
        self.write(|db| {
            let session_id = db
                .query_row(
                    "UPDATE sessions SET main_thread_id = ?1
                     WHERE id = (SELECT session_id FROM threads WHERE id = ?1) RETURNING id",
                    [id.get().to_be_bytes()],
                    |row| row.get(0),
                )
                .map_err(sql_error)?;
            read_session(db, session_id)
        })
    }

    pub fn delete_thread(&self, id: ThreadId) -> io::Result<SessionInfo> {
        self.write(|db| {
            let key = [id.get().to_be_bytes()];
            db.execute("DELETE FROM items WHERE thread_id = ?", key)
                .map_err(sql_error)?;
            let session_id = db
                .query_row(
                    "DELETE FROM threads WHERE id = ? RETURNING session_id",
                    key,
                    |row| row.get(0),
                )
                .map_err(sql_error)?;
            db.execute(
                "INSERT INTO deleted_ids VALUES (1, 0, ?)
                 ON CONFLICT(singleton) DO UPDATE SET thread_id = excluded.thread_id
                 WHERE thread_id IS NULL OR thread_id < excluded.thread_id",
                key,
            )
            .map_err(sql_error)?;
            db.execute(
                "UPDATE sessions SET title = 'New session', title_locked = 0,
                    main_thread_id = (SELECT min(id) FROM threads WHERE session_id = ?1)
                 WHERE id = ?1 AND main_thread_id IS NULL",
                [session_id],
            )
            .map_err(sql_error)?;
            read_session(db, session_id)
        })
    }

    pub fn list(&self) -> io::Result<Vec<ThreadId>> {
        query(
            &*self.db()?,
            "SELECT id FROM threads ORDER BY id",
            [],
            thread_id,
        )
    }

    pub fn thread(&self, id: ThreadId) -> io::Result<ThreadInfo> {
        read_thread(&*self.db()?, id)
    }

    pub fn load(&self, id: ThreadId) -> io::Result<SessionSnapshot> {
        let db = self.db()?;
        let key = id.get().to_be_bytes();
        let (options, turn) = db
            .query_row(
                "SELECT options, coalesce(turn, '{}') FROM threads WHERE id = ?",
                [key],
                |row| Ok((decode(row, 0)?, decode::<TurnStatus>(row, 1)?)),
            )
            .map_err(sql_error)?;
        let items: Vec<ServerItem> = query(
            &db,
            "SELECT content FROM items WHERE thread_id = ? ORDER BY id",
            [key],
            |row| decode(row, 0),
        )?;
        Ok(SessionSnapshot {
            id,
            options,
            history: History::from_items(items),
            turn,
            pending: vec![],
        })
    }

    /// Persist whatever changed about a thread in one transaction. Messages do
    /// not need to be batched with their answers: an incomplete tool exchange
    /// is repaired before a model request is built.
    pub fn save(
        &self,
        id: ThreadId,
        options: Option<&SessionOptions>,
        turn: Option<&TurnStatus>,
        items: &[ServerItem],
    ) -> io::Result<()> {
        if options.is_none() && turn.is_none() && items.is_empty() {
            return Ok(());
        }
        self.write(|db| {
            let key = id.get().to_be_bytes();
            let mut changed = 0usize;
            if let Some(options) = options {
                changed += db
                    .execute(
                        "UPDATE threads SET options = ? WHERE id = ?",
                        params![serde_json::to_string(options)?, key],
                    )
                    .map_err(sql_error)?;
            }
            if let Some(turn) = turn {
                changed += db
                    .execute(
                        "UPDATE threads SET turn = ? WHERE id = ?",
                        params![serde_json::to_string(turn)?, key],
                    )
                    .map_err(sql_error)?;
            }
            if options.is_some() || turn.is_some() {
                if changed == 0 {
                    return Err(io::Error::new(io::ErrorKind::NotFound, "thread not found"));
                }
            }
            if !items.is_empty() {
                let mut insert = db
                    .prepare_cached("INSERT INTO items(thread_id, content) VALUES (?, ?)")
                    .map_err(sql_error)?;
                for item in items {
                    insert
                        .execute(params![key, serde_json::to_string(item)?])
                        .map_err(sql_error)?;
                }
            }
            Ok(())
        })
    }
}

// A registration and its model catalog are refreshed as a single snapshot.
fn save_provider(db: &Connection, id: &str, entry: &crate::registry::Registered) -> io::Result<()> {
    db.execute(
        "INSERT INTO providers (id, registration) VALUES (?1, ?2)
         ON CONFLICT(id) DO UPDATE SET registration = excluded.registration",
        params![id, serde_json::to_string(entry)?],
    )
    .map_err(sql_error)?;
    Ok(())
}

fn sql_error(err: rusqlite::Error) -> io::Error {
    match err {
        rusqlite::Error::QueryReturnedNoRows => {
            io::Error::new(io::ErrorKind::NotFound, "record not found")
        }
        rusqlite::Error::SqliteFailure(ref code, _)
            if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY =>
        {
            io::Error::new(io::ErrorKind::NotFound, "workspace or session not found")
        }
        _ => io::Error::other(err),
    }
}

fn label(text: &str) -> io::Result<&str> {
    if text.trim().is_empty() || text.contains(char::is_control) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a nonempty, single-line name",
        ));
    }
    Ok(text)
}

fn query<T>(
    db: &Connection,
    sql: &str,
    args: impl Params,
    read: fn(&Row<'_>) -> rusqlite::Result<T>,
) -> io::Result<Vec<T>> {
    db.prepare(sql)
        .map_err(sql_error)?
        .query_map(args, read)
        .map_err(sql_error)?
        .collect::<rusqlite::Result<_>>()
        .map_err(sql_error)
}

fn decode<T: serde::de::DeserializeOwned>(row: &Row<'_>, index: usize) -> rusqlite::Result<T> {
    serde_json::from_str(&row.get::<_, String>(index)?).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(err))
    })
}

fn workspace_row(row: &Row<'_>) -> rusqlite::Result<WorkspaceInfo> {
    Ok(WorkspaceInfo {
        id: row.get(0)?,
        name: row.get(1)?,
        directory: row.get::<_, Option<String>>(2)?.map(Into::into),
    })
}

fn session_row(row: &Row<'_>) -> rusqlite::Result<SessionInfo> {
    Ok(SessionInfo {
        id: row.get(0)?,
        workspace_id: row.get(1)?,
        title: row.get(2)?,
        auto_approve: row.get(3)?,
        main_thread_id: optional_thread_id(row, 4)?,
    })
}

fn read_preferences(db: &Connection) -> io::Result<Preferences> {
    Ok(db
        .query_row("SELECT value FROM preferences WHERE id = 1", [], |row| {
            decode(row, 0)
        })
        .optional()
        .map_err(sql_error)?
        .unwrap_or_default())
}

fn read_session(db: &Connection, id: u64) -> io::Result<SessionInfo> {
    db.query_row("SELECT * FROM session_info WHERE id = ?", [id], session_row)
        .map_err(sql_error)
}

fn optional_thread_id(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<ThreadId>> {
    Ok(row
        .get::<_, Option<[u8; 8]>>(index)?
        .map(|bytes| ThreadId(u64::from_be_bytes(bytes))))
}

fn thread_id(row: &Row<'_>) -> rusqlite::Result<ThreadId> {
    Ok(ThreadId(u64::from_be_bytes(row.get(0)?)))
}

fn thread_row(row: &Row<'_>) -> rusqlite::Result<ThreadInfo> {
    Ok(ThreadInfo {
        id: thread_id(row)?,
        session_id: row.get(1)?,
        options: decode(row, 2)?,
        title: row.get(3)?,
        parent_thread_id: optional_thread_id(row, 4)?,
        fork_point: row.get(5)?,
    })
}

fn read_thread(db: &Connection, id: ThreadId) -> io::Result<ThreadInfo> {
    db.query_row(
        "SELECT id, session_id, options, title, parent_thread_id, fork_point
         FROM threads WHERE id = ?",
        [id.get().to_be_bytes()],
        thread_row,
    )
    .map_err(sql_error)
}

fn insert_session(
    db: &Connection,
    workspace_id: u64,
    title: &str,
    web: Option<&str>,
) -> io::Result<SessionInfo> {
    db.query_row(
        "INSERT INTO sessions(id, workspace_id, title, web_backend)
         SELECT coalesce(max(id), 0) + 1, ?, ?, ? FROM
             (SELECT max(id) AS id FROM sessions UNION ALL SELECT session_id FROM deleted_ids)
         RETURNING id, workspace_id, title, auto_approve, main_thread_id",
        params![workspace_id, title, web],
        session_row,
    )
    .map_err(sql_error)
}

fn next_thread_id(db: &Connection) -> io::Result<ThreadId> {
    let last = db
        .query_row(
            "SELECT max(id) FROM
                (SELECT max(id) AS id FROM threads UNION ALL SELECT thread_id FROM deleted_ids)",
            [],
            |row| optional_thread_id(row, 0),
        )
        .map_err(sql_error)?;
    match last {
        Some(id) => id
            .get()
            .checked_add(1)
            .map(ThreadId)
            .ok_or_else(|| io::Error::other("thread id overflow")),
        None => Ok(ThreadId::FIRST),
    }
}

fn insert_thread(
    db: &Connection,
    id: ThreadId,
    session_id: Option<u64>,
    options: SessionOptions,
    web: Option<&str>,
) -> io::Result<ThreadInfo> {
    let session_id = match session_id {
        Some(id) => id,
        None => insert_session(db, DEFAULT_WORKSPACE, &format!("Session {id}"), web)?.id,
    };
    let thread = db
        .query_row(
            "INSERT INTO threads(id, session_id, options, title, title_locked)
             SELECT ?, id, ?, CASE WHEN main_thread_id IS NULL THEN title ELSE ? END,
                    main_thread_id IS NULL AND title_locked
             FROM sessions WHERE id = ?
             RETURNING id, session_id, options, title, parent_thread_id, fork_point",
            params![
                id.get().to_be_bytes(),
                serde_json::to_string(&options)?,
                format!("Thread {id}"),
                session_id
            ],
            thread_row,
        )
        .map_err(sql_error)?;
    db.execute(
        "UPDATE sessions SET main_thread_id = ? WHERE id = ? AND main_thread_id IS NULL",
        params![id.get().to_be_bytes(), session_id],
    )
    .map_err(sql_error)?;
    Ok(thread)
}

fn update_checkpoint(db: &Connection, id: ThreadId, checkpoint: &Checkpoint) -> io::Result<()> {
    db.query_row(
        "UPDATE threads SET checkpoint = ? WHERE id = ? RETURNING id",
        params![serde_json::to_string(checkpoint)?, id.get().to_be_bytes()],
        |_| Ok(()),
    )
    .map_err(sql_error)
}

fn append(db: &Connection, id: ThreadId, messages: &[Message]) -> io::Result<()> {
    celeste_core::check(messages).map_err(io::Error::other)?;
    let mut insert = db
        .prepare_cached("INSERT INTO messages(thread_id, content) VALUES (?, ?)")
        .map_err(sql_error)?;
    for message in messages {
        insert
            .execute(params![
                id.get().to_be_bytes(),
                serde_json::to_string(message)?
            ])
            .map_err(sql_error)?;
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct LegacySnapshot {
    id: ThreadId,
    options: SessionOptions,
    #[serde(default)]
    history: Vec<Message>,
    #[serde(default)]
    checkpoint: Option<Checkpoint>,
}

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum LegacyEntryKind {
    Model {
        provider: String,
        model: String,
        #[serde(default)]
        context_window: Option<u32>,
        #[serde(default)]
        reasoning: Option<Reasoning>,
    },
    Compaction {
        covered_messages: usize,
        estimated_tokens: u32,
        automatic: bool,
        #[serde(default)]
        instructions: Option<String>,
    },
    Status(StatusReport),
    Turn {
        state: LegacyTurnState,
    },
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum LegacyTurnState {
    Started,
    Finished { outcome: TurnOutcome },
}

fn migrate_items(db: &Connection) -> io::Result<()> {
    let threads: Vec<(ThreadId, Option<Checkpoint>)> = query(
        db,
        "SELECT id, coalesce(checkpoint, 'null') FROM threads ORDER BY id",
        [],
        |row| Ok((thread_id(row)?, decode::<Option<Checkpoint>>(row, 1)?)),
    )?;
    for (id, checkpoint) in threads {
        let key = id.get().to_be_bytes();
        let messages: Vec<Message> = query(
            db,
            "SELECT content FROM messages WHERE thread_id = ? ORDER BY id",
            [key],
            |row| decode(row, 0),
        )?;
        let entries: Vec<(usize, LegacyEntryKind)> = query(
            db,
            "SELECT position, content FROM entries WHERE thread_id = ? ORDER BY id",
            [key],
            |row| Ok((row.get::<_, usize>(0)?, decode(row, 1)?)),
        )?;
        let total = messages.len();
        let mut slots: Vec<Vec<LegacyEntryKind>> = (0..=total).map(|_| Vec::new()).collect();
        for (position, kind) in entries {
            slots[position.min(total)].push(kind);
        }
        let mut items: Vec<ServerItem> = Vec::new();
        let mut turn = TurnStatus::default();
        let mut next_status = 0u64;
        let mut next_compaction = 0u64;
        let mut compactions: Vec<(usize, usize)> = Vec::new();
        for (index, slot) in slots.into_iter().enumerate() {
            for entry in slot {
                match entry {
                    LegacyEntryKind::Model {
                        provider,
                        model,
                        context_window,
                        reasoning,
                    } => items.push(HistoryItem::Configured(ConfiguredEntry {
                        provider,
                        model,
                        context_window,
                        reasoning,
                    })),
                    LegacyEntryKind::Compaction {
                        covered_messages,
                        estimated_tokens,
                        automatic,
                        instructions,
                    } => {
                        let id = CompactionId(next_compaction);
                        next_compaction = next_compaction.saturating_add(1);
                        items.push(HistoryItem::Compaction(CompactionRecord::Started {
                            id,
                            automatic,
                            instructions,
                        }));
                        items.push(HistoryItem::Compaction(CompactionRecord::Ended {
                            id,
                            outcome: CompactionOutcome::Completed {
                                summary: String::new(),
                                covered_messages,
                                estimated_tokens,
                            },
                        }));
                        compactions.push((items.len() - 1, covered_messages));
                    }
                    LegacyEntryKind::Status(report) => {
                        let id = StatusId(next_status);
                        next_status = next_status.saturating_add(1);
                        items.push(HistoryItem::Custom(ServerExtension::Status(
                            StatusRecord::Requested { id },
                        )));
                        items.push(HistoryItem::Custom(ServerExtension::Status(
                            StatusRecord::Received { id, report },
                        )));
                    }
                    LegacyEntryKind::Turn { state } => match state {
                        LegacyTurnState::Started => turn.active = Some(TurnId::FIRST),
                        LegacyTurnState::Finished { outcome } => {
                            turn.active = None;
                            turn.last_outcome = Some(outcome);
                        }
                    },
                }
            }
            if index < total {
                items.push(HistoryItem::Message(messages[index].clone()));
            }
        }
        if let Some(checkpoint) = &checkpoint {
            if let Some((index, _)) = compactions
                .iter()
                .rev()
                .find(|(_, covered)| *covered == checkpoint.covered_messages)
            {
                if let HistoryItem::Compaction(CompactionRecord::Ended {
                    outcome: CompactionOutcome::Completed { summary, .. },
                    ..
                }) = &mut items[*index]
                {
                    *summary = checkpoint.summary.clone();
                }
            } else {
                let id = CompactionId(next_compaction);
                next_compaction = next_compaction.saturating_add(1);
                items.push(HistoryItem::Compaction(CompactionRecord::Started {
                    id,
                    automatic: false,
                    instructions: None,
                }));
                items.push(HistoryItem::Compaction(CompactionRecord::Ended {
                    id,
                    outcome: CompactionOutcome::Completed {
                        summary: checkpoint.summary.clone(),
                        covered_messages: checkpoint.covered_messages,
                        estimated_tokens: 0,
                    },
                }));
            }
            let _ = next_compaction;
        }
        let mut insert = db
            .prepare_cached("INSERT INTO items(thread_id, content) VALUES (?, ?)")
            .map_err(sql_error)?;
        for item in &items {
            insert
                .execute(params![key, serde_json::to_string(item)?])
                .map_err(sql_error)?;
        }
        db.execute(
            "UPDATE threads SET turn = ? WHERE id = ?",
            params![serde_json::to_string(&turn)?, key],
        )
        .map_err(sql_error)?;
    }
    Ok(())
}

fn migrate(db: &Connection, dir: &Path) -> io::Result<()> {
    match dir.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(meta) if !meta.is_dir() => {
            return Err(io::Error::other("invalid legacy sessions directory"));
        }
        _ => (),
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.strip_suffix(".json"))
            .and_then(|s| s.parse::<u64>().ok())
            && entry.file_type()?.is_file()
        {
            files.push((ThreadId(id), entry.path()));
        }
    }
    files.sort_unstable();
    for (id, path) in files {
        let snapshot: LegacySnapshot =
            serde_json::from_slice(&fs::read(&path)?).map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid legacy session {id}: {err}"),
                )
            })?;
        if snapshot.id != id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("legacy session {id} has a mismatched ID"),
            ));
        }
        insert_thread(db, id, None, snapshot.options, None)?;
        append(db, id, &snapshot.history)?;
        if let Some(checkpoint) = snapshot.checkpoint {
            update_checkpoint(db, id, &checkpoint)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use celeste_core::ToolCall;
    use std::{sync::Barrier, thread};

    fn options() -> SessionOptions {
        SessionOptions::new("scripted", "first")
    }

    fn message_items(messages: impl IntoIterator<Item = Message>) -> Vec<ServerItem> {
        messages.into_iter().map(HistoryItem::Message).collect()
    }

    fn save_messages(
        store: &Store,
        id: ThreadId,
        options: &SessionOptions,
        messages: impl IntoIterator<Item = Message>,
    ) -> io::Result<()> {
        store.save(id, Some(options), None, &message_items(messages))
    }

    #[test]
    fn web_backend_is_frozen_for_the_whole_session() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let legacy = store.create_session(DEFAULT_WORKSPACE, "Legacy")?;
        let session =
            store.create_session_with_web(DEFAULT_WORKSPACE, "Generic", Some("generic"))?;
        let thread = store.create_thread_with_web(Some(session.id), options(), None)?;
        let fork = store.fork_thread(thread.id)?;
        let implicit = store.create_thread_with_web(None, options(), Some("deepseek"))?;
        drop(store);
        let store = Store::open(dir.path())?;
        assert_eq!(store.web_backend(legacy.id)?, None);
        assert_eq!(
            store.web_backend(fork.session_id)?.as_deref(),
            Some("generic")
        );
        assert_eq!(
            store.web_backend(implicit.session_id)?.as_deref(),
            Some("deepseek")
        );
        Ok(())
    }

    fn old_thread(db: &Connection, id: ThreadId, session_id: u64) -> io::Result<()> {
        db.execute(
            "INSERT INTO threads(id, session_id, options) VALUES (?, ?, ?)",
            params![
                id.get().to_be_bytes(),
                session_id,
                serde_json::to_string(&options())?
            ],
        )
        .map_err(sql_error)?;
        Ok(())
    }

    #[test]
    fn deletion_removes_history_without_recycling_ids() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let first = store.create_thread(None, options())?;
        save_messages(
            &store,
            first.id,
            &options(),
            [Message::assistant("deleted")],
        )?;
        store.delete_session(first.session_id)?;
        assert!(store.load(first.id).is_err());
        assert!(store.delete_session(first.session_id).is_err());
        drop(store);

        let store = Store::open(dir.path())?;
        let next = store.create_thread(None, options())?;
        assert!(next.id > first.id);
        assert!(next.session_id > first.session_id);
        Ok(())
    }

    #[test]
    fn auto_approval_titles_and_threads_survive_restart() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let workspace = store.create_workspace(dir.path())?;
        let session = store.create_session(workspace.id, "Review")?;
        assert!(!session.auto_approve);
        let first = store.create_thread(None, options())?;
        let mut second = store.create_thread(Some(session.id), options())?;
        assert_eq!(second.title, session.title);
        let third = store.create_thread(Some(session.id), options())?;
        assert_eq!(first.id, ThreadId::FIRST);
        assert!(store.set_auto_approve(session.id, true)?.auto_approve);
        let updated = store.update_title(session.id, "Review workspace")?;
        assert_eq!(updated.title, "Review workspace");
        assert_eq!(updated.main_thread_id, Some(second.id));
        second.title.clone_from(&updated.title);
        assert!(updated.auto_approve);
        assert!(store.update_title(session.id, "bad\ntitle").is_err());
        drop(store);

        let store = Store::open(dir.path())?;
        assert_eq!(store.workspace(workspace.id)?, workspace);
        assert!(!store.can_title(second.id)?);
        assert!(store.can_title(third.id)?);
        assert!(
            store
                .auto_title(second.id, "Late model result", true)?
                .is_none()
        );
        assert!(store.auto_title(second.id, "Next prompt", false)?.is_none());
        assert_eq!(store.session(session.id)?, updated);
        assert_eq!(store.sessions(workspace.id)?, [updated]);
        assert_eq!(store.sessions(DEFAULT_WORKSPACE)?[0].id, first.session_id);
        assert!(!store.session(first.session_id)?.auto_approve);
        assert_eq!(store.list()?, [first.id, second.id, third.id]);
        assert_eq!(store.thread(second.id)?, second);
        assert_eq!(store.threads(session.id)?, [second, third]);
        let disabled = store.set_auto_approve(session.id, false)?;
        assert!(!disabled.auto_approve);
        assert_eq!(disabled.title, "Review workspace");
        drop(store);
        assert_eq!(Store::open(dir.path())?.session(session.id)?, disabled);
        Ok(())
    }

    #[test]
    fn titles_follow_main_and_lock_independently() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let session = store.create_session(DEFAULT_WORKSPACE, "Original")?;
        let seed = store.update_title(session.id, "Chosen")?;
        assert_eq!(seed.main_thread_id, None);
        let first = store.create_thread(Some(session.id), options())?;
        let second = store.create_thread(Some(session.id), options())?;
        assert_eq!(first.title, "Chosen");
        assert!(!store.can_title(first.id)?);
        assert!(store.auto_title(second.id, "Draft", false)?.is_some());
        assert!(store.auto_title(second.id, "Draft", false)?.is_none());
        assert!(store.can_title(second.id)?);
        assert!(store.auto_title(second.id, "Draft", true)?.is_some());
        assert!(!store.can_title(second.id)?);
        assert_eq!(store.session(session.id)?.title, first.title);
        let promoted = store.promote_thread(second.id)?;
        assert_eq!(promoted.main_thread_id, Some(second.id));
        assert_eq!(promoted.title, "Draft");
        assert_eq!(store.set_auto_approve(session.id, true)?.title, "Draft");
        store.update_title(session.id, "Published")?;
        assert_eq!(store.thread(second.id)?.title, "Published");
        assert_eq!(store.thread(first.id)?, first);
        assert!(store.update_thread_title(second.id, "bad\nname").is_err());
        let renamed = store.update_thread_title(second.id, "Final")?;
        assert!(store.auto_title(second.id, "Late", true)?.is_none());
        drop(store);
        let store = Store::open(dir.path())?;
        assert_eq!(store.thread(second.id)?, renamed);
        assert_eq!(store.sessions(DEFAULT_WORKSPACE)?[0].title, "Final");
        assert_eq!(store.session(session.id)?.main_thread_id, Some(second.id));
        Ok(())
    }

    #[test]
    fn deleting_main_promotes_oldest_then_resets_seed_without_reusing_ids() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let first = store.create_thread(None, options())?;
        let session = Some(first.session_id);
        let second = store.create_thread(session, options())?;
        let third = store.create_thread(session, options())?;
        store.promote_thread(third.id)?;
        let promoted = store.delete_thread(third.id)?;
        assert_eq!(promoted.main_thread_id, Some(first.id));
        assert_eq!(promoted.title, first.title);
        assert_eq!(store.delete_thread(second.id)?, promoted);
        store.update_thread_title(first.id, "Locked")?;
        let empty = store.delete_thread(first.id)?;
        assert_eq!(empty.main_thread_id, None);
        assert_eq!(empty.title, "New session");
        assert!(store.delete_thread(first.id).is_err());
        assert!(store.promote_thread(first.id).is_err());
        assert!(store.fork_thread(first.id).is_err());
        assert!(store.auto_title(first.id, "Late", true)?.is_none());
        drop(store);
        let store = Store::open(dir.path())?;
        assert_eq!(store.session(empty.id)?, empty);
        let new = store.create_thread(session, options())?;
        assert!(new.id > third.id);
        assert_eq!(new.title, "New session");
        assert!(store.can_title(new.id)?);
        assert_eq!(store.session(empty.id)?.main_thread_id, Some(new.id));
        Ok(())
    }

    #[test]
    fn fork_copies_saved_state_without_its_parent() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let parent = store.create_thread(None, options())?;
        store.update_thread_title(parent.id, "Locked")?;
        let history = [
            Message::user("first"),
            Message::assistant("reply"),
            Message::user("next"),
        ];
        let updated = SessionOptions::new("scripted", "second");
        store.save(
            parent.id,
            Some(&updated),
            None,
            &message_items(history.clone()),
        )?;
        let compaction = CompactionId(0);
        store.save(
            parent.id,
            None,
            None,
            &[
                HistoryItem::Compaction(CompactionRecord::Started {
                    id: compaction,
                    automatic: false,
                    instructions: None,
                }),
                HistoryItem::Compaction(CompactionRecord::Ended {
                    id: compaction,
                    outcome: CompactionOutcome::Completed {
                        summary: "prior".into(),
                        covered_messages: 2,
                        estimated_tokens: 10,
                    },
                }),
            ],
        )?;
        let fork = store.fork_thread(parent.id)?;
        assert_eq!(fork.parent_thread_id, Some(parent.id));
        assert_eq!(fork.session_id, parent.session_id);
        assert_eq!(fork.fork_point, history.len());
        assert_eq!(fork.options, updated);
        assert!(store.can_title(fork.id)?);
        assert_eq!(
            store.session(parent.session_id)?.main_thread_id,
            Some(parent.id)
        );
        let mut expected = store.load(parent.id)?;
        expected.id = fork.id;
        save_messages(&store, parent.id, &options(), [Message::assistant("later")])?;
        assert_eq!(store.load(fork.id)?, expected);
        let promoted = store.delete_thread(parent.id)?;
        assert_eq!(promoted.main_thread_id, Some(fork.id));
        assert_eq!(promoted.title, fork.title);
        drop(store);
        let store = Store::open(dir.path())?;
        assert_eq!(
            store.thread(fork.id)?,
            ThreadInfo {
                parent_thread_id: None,
                ..fork
            }
        );
        assert_eq!(store.load(fork.id)?, expected);
        let nested = store.fork_thread(fork.id)?;
        assert_eq!(nested.parent_thread_id, Some(fork.id));
        store.delete_session(promoted.id)?;
        assert!(store.list()?.is_empty());
        assert!(store.create_thread(None, options())?.id > nested.id);
        Ok(())
    }

    #[test]
    fn fork_rolls_back_if_message_copy_fails() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let parent = store.create_thread(None, options())?;
        save_messages(&store, parent.id, &options(), [Message::user("question")])?;
        store.db()?.execute_batch(
            "CREATE TRIGGER fail_copy BEFORE INSERT ON items BEGIN SELECT raise(ABORT, 'failed'); END;",
        ).map_err(sql_error)?;
        assert!(store.fork_thread(parent.id).is_err());
        assert_eq!(store.threads(parent.session_id)?, [parent]);
        Ok(())
    }

    #[test]
    fn workspace_identity_is_the_canonical_directory() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let project = dir.path().join("project");
        assert!(store.create_workspace(Path::new(".")).is_err());
        assert!(store.create_workspace(&project).is_err());
        assert!(
            store
                .create_workspace(&dir.path().join("storage/celeste.sqlite3"))
                .is_err()
        );
        fs::create_dir(&project)?;
        let workspace = store.create_workspace(&project)?;
        assert_eq!(workspace.name, "project");
        assert_eq!(workspace.directory, Some(project.canonicalize()?));
        let other = Store::open(dir.path())?;
        assert_eq!(
            other.create_workspace(&project.join("../project"))?,
            workspace
        );
        #[cfg(unix)]
        {
            let alias = dir.path().join("alias");
            std::os::unix::fs::symlink(&project, &alias)?;
            assert_eq!(other.create_workspace(&alias)?, workspace);
        }
        assert_eq!(store.workspaces()?.len(), 2);
        Ok(())
    }

    #[test]
    fn v1_migration_preserves_records_without_expanding_grants() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let storage = dir.path().join("storage");
        fs::create_dir(&storage)?;
        let db = Connection::open(storage.join("celeste.sqlite3")).map_err(sql_error)?;
        db.execute_batch(SCHEMA).map_err(sql_error)?;
        db.execute_batch(
            "ALTER TABLE sessions ADD COLUMN auto_approve INTEGER NOT NULL DEFAULT 0
                 CHECK (auto_approve IN (0, 1));
             CREATE TABLE assets (
                 id INTEGER PRIMARY KEY, session_id INTEGER NOT NULL REFERENCES sessions(id),
                 name TEXT NOT NULL, media_type TEXT NOT NULL, data BLOB NOT NULL
             );
             INSERT INTO workspaces VALUES (7, 'Legacy');
             INSERT INTO sessions VALUES (42, 7, 'Original', 1), (43, 7, 'Other', 0);
             INSERT INTO assets VALUES (3, 42, 'old', 'application/octet-stream', x'00ff');
             PRAGMA user_version = 1;",
        )
        .map_err(sql_error)?;
        let id = ThreadId(99);
        old_thread(&db, id, 42)?;
        append(&db, id, &[Message::user("hello")])?;
        drop(db);

        let store = Store::open(dir.path())?;
        let workspace = store.workspace(7)?;
        assert_eq!(workspace.name, "Legacy");
        assert_eq!(workspace.directory, None);
        assert_eq!(store.session(42)?.title, "Original");
        assert!(!store.session(42)?.auto_approve);
        assert!(!store.session(43)?.auto_approve);
        assert_eq!(store.thread(id)?.session_id, 42);
        assert_eq!(store.load(id)?.messages(), [Message::user("hello")]);
        let bytes: Vec<u8> = store
            .db()?
            .query_row(
                "SELECT data FROM assets WHERE id = 3 AND session_id = 42",
                [],
                |row| row.get(0),
            )
            .map_err(sql_error)?;
        assert_eq!(bytes, [0, 255]);
        Ok(())
    }

    #[test]
    fn v2_migration_resets_all_modes_but_preserves_fresh_consent() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let storage = dir.path().join("storage");
        fs::create_dir(&storage)?;
        let db = Connection::open(storage.join("celeste.sqlite3")).map_err(sql_error)?;
        db.execute_batch(SCHEMA).map_err(sql_error)?;
        db.execute_batch(WORKSPACE_DIRECTORIES).map_err(sql_error)?;
        db.execute_batch(
            "ALTER TABLE sessions ADD COLUMN mode TEXT NOT NULL DEFAULT 'ask'
                 CHECK (mode IN ('read_only', 'ask', 'auto_approve'));
             INSERT INTO workspaces VALUES (7, 'Project', '/project');
             INSERT INTO sessions VALUES (42, 7, 'Granted', 'auto_approve'),
                                         (43, 7, 'Ask', 'ask'),
                                         (44, 7, 'Read only', 'read_only');
             PRAGMA user_version = 2;",
        )
        .map_err(sql_error)?;
        let id = ThreadId(99);
        old_thread(&db, id, 42)?;
        append(&db, id, &[Message::user("hello")])?;
        drop(db);

        let store = Store::open(dir.path())?;
        assert_eq!(store.workspace(7)?.directory, Some("/project".into()));
        let sessions = store.sessions(7)?;
        assert_eq!(sessions.len(), 3);
        assert!(sessions.iter().all(|s| !s.auto_approve));
        assert_eq!(store.thread(id)?.session_id, 42);
        assert_eq!(store.load(id)?.messages(), [Message::user("hello")]);
        let granted = store.set_auto_approve(42, true)?;
        assert!(granted.auto_approve);
        assert_eq!(granted.title, "Granted");
        drop(store);

        let reopened = Store::open(dir.path())?;
        assert_eq!(reopened.session(42)?, granted);
        assert!(!reopened.create_session(7, "New")?.auto_approve);
        Ok(())
    }

    fn v4_database(dir: &Path) -> io::Result<Connection> {
        let storage = dir.join("storage");
        fs::create_dir(&storage)?;
        let db = Connection::open(storage.join("celeste.sqlite3")).map_err(sql_error)?;
        for schema in [SCHEMA, WORKSPACE_DIRECTORIES, SCHEMA_V3, SCHEMA_V4] {
            db.execute_batch(schema).map_err(sql_error)?;
        }
        db.execute_batch(
            "INSERT INTO sessions(id, workspace_id, title, auto_approve, title_locked)
             VALUES (42, 1, 'Original', 1, 1), (43, 1, 'Empty', 0, 0);",
        )
        .map_err(sql_error)?;
        Ok(db)
    }

    #[test]
    fn v4_migration_preserves_history_and_adds_thread_checkpoints() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = v4_database(dir.path())?;
        let id = ThreadId::FIRST;
        old_thread(&db, id, 42)?;
        let history = [Message::user("question"), Message::assistant("answer")];
        append(&db, id, &history)?;
        drop(db);

        let store = Store::open(dir.path())?;
        let snapshot = store.load(id)?;
        assert_eq!(snapshot.messages(), history);
        assert_eq!(snapshot.checkpoint(), None);
        assert_eq!(snapshot.history.items.len(), history.len());
        drop(store);
        assert_eq!(Store::open(dir.path())?.load(id)?.messages(), history);
        Ok(())
    }

    #[test]
    fn v5_migration_transfers_title_and_lock_only_to_lowest_id() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = v4_database(dir.path())?;
        db.execute_batch(SCHEMA_V5).map_err(sql_error)?;
        let main = ThreadId(7);
        let other = ThreadId(1 << 63);
        old_thread(&db, other, 42)?;
        old_thread(&db, main, 42)?;
        append(&db, main, &[Message::user("before")])?;
        let checkpoint = Checkpoint {
            summary: "summary".into(),
            covered_messages: 1,
        };
        update_checkpoint(&db, main, &checkpoint)?;
        drop(db);

        let store = Store::open(dir.path())?;
        let migrated = store.session(42)?;
        assert_eq!(migrated.main_thread_id, Some(main));
        assert_eq!(migrated.title, "Original");
        assert!(migrated.auto_approve);
        assert_eq!(store.thread(main)?.title, migrated.title);
        assert!(!store.can_title(main)?);
        assert_eq!(store.load(main)?.checkpoint(), Some(checkpoint));
        let sibling = store.thread(other)?;
        assert!(!sibling.title.is_empty());
        assert_ne!(sibling.title, migrated.title);
        assert!(store.can_title(other)?);
        assert_eq!(sibling.parent_thread_id, None);
        assert_eq!(sibling.fork_point, 0);
        assert_eq!(store.session(43)?.main_thread_id, None);
        assert_eq!(store.create_thread(Some(43), options())?.title, "Empty");
        Ok(())
    }

    #[test]
    fn missing_parents_cannot_create_orphaned_records() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        assert!(store.workspace(999).is_err());
        assert!(store.create_session(999, "Review").is_err());
        assert!(store.create_thread(Some(999), options()).is_err());
        assert!(store.set_auto_approve(999, true).is_err());
        assert!(store.update_title(999, "New title").is_err());
        assert!(store.session(999).is_err());
        assert!(
            store
                .save(ThreadId::FIRST, Some(&options()), None, &[])
                .is_err()
        );
        assert!(store.sessions(DEFAULT_WORKSPACE)?.is_empty());
        assert!(store.list()?.is_empty());
        Ok(())
    }

    #[test]
    fn incomplete_tool_exchanges_can_be_stored_and_repaired() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let id = store.create_thread(None, options())?.id;
        let updated = SessionOptions::new("scripted", "second");
        save_messages(&store, id, &options(), [Message::user("test")])?;
        let call = Message::tool_use(vec![ToolCall::new("id", "read", serde_json::json!({}))]);
        save_messages(&store, id, &options(), [call])?;
        let snapshot = store.load(id)?;
        let messages = snapshot.messages();
        assert_eq!(messages.len(), 2);
        assert!(celeste_core::check(&messages).is_err());
        let repair = celeste_core::repair(&messages);
        assert_eq!(repair.len(), 1);
        store.save(id, None, None, &message_items(repair))?;
        store.save(id, Some(&updated), None, &[])?;
        drop(store);
        let snapshot = Store::open(dir.path())?.load(id)?;
        let messages = snapshot.messages();
        assert_eq!(messages.len(), 3);
        celeste_core::check(&messages).unwrap();
        assert_eq!(snapshot.options, updated);
        Ok(())
    }

    #[test]
    fn legacy_import_is_atomic_preserves_ids_and_only_runs_once() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let old = dir.path().join("sessions");
        fs::create_dir(&old)?;
        let first_json = serde_json::json!({
            "id": ThreadId::FIRST,
            "options": options(),
            "history": [Message::user("legacy")],
            "checkpoint": null
        });
        let checkpoint = Checkpoint {
            summary: "imported".into(),
            covered_messages: 1,
        };
        let last_json = serde_json::json!({
            "id": ThreadId(1 << 63),
            "options": options(),
            "history": [Message::user("legacy")],
            "checkpoint": checkpoint
        });
        let first = SessionSnapshot {
            id: ThreadId::FIRST,
            options: options(),
            history: History::from_messages([Message::user("legacy")]),
            turn: TurnStatus::default(),
            pending: vec![],
        };
        let last = SessionSnapshot {
            id: ThreadId(1 << 63),
            history: History::from_items(vec![
                HistoryItem::Message(Message::user("legacy")),
                HistoryItem::Compaction(CompactionRecord::Started {
                    id: CompactionId(0),
                    automatic: false,
                    instructions: None,
                }),
                HistoryItem::Compaction(CompactionRecord::Ended {
                    id: CompactionId(0),
                    outcome: CompactionOutcome::Completed {
                        summary: "imported".into(),
                        covered_messages: 1,
                        estimated_tokens: 0,
                    },
                }),
            ]),
            ..first.clone()
        };
        let path = old.join(format!("{}.json", last.id));
        fs::write(old.join("0.json"), serde_json::to_vec(&first_json)?)?;
        fs::write(old.join("unrelated.json"), "ignore")?;
        fs::write(&path, serde_json::to_vec(&first_json)?)?;
        assert!(Store::open(dir.path()).is_err());
        fs::write(&path, serde_json::to_vec(&last_json)?)?;
        let store = Store::open(dir.path())?;
        assert_eq!(store.load(first.id)?, first);
        assert_eq!(store.load(last.id)?, last);
        assert_eq!(store.list()?, [first.id, last.id]);
        save_messages(&store, first.id, &options(), [Message::assistant("new")])?;
        drop(store);
        let reopened = Store::open(dir.path())?;
        assert_eq!(reopened.load(first.id)?.messages().len(), 2);
        let sessions = reopened.sessions(DEFAULT_WORKSPACE)?;
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].main_thread_id, Some(first.id));
        assert_eq!(sessions[1].main_thread_id, Some(last.id));
        assert_eq!(
            reopened.create_thread(None, options())?.id,
            last.id.following()
        );
        assert!(path.is_file());
        Ok(())
    }

    #[test]
    fn independent_connections_allocate_unique_ids_and_append_whole_batches() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let shared = store.create_thread(None, options())?;
        let empty = store.create_session(DEFAULT_WORKSPACE, "Seed")?;
        let barrier = Barrier::new(4);
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    barrier.wait();
                    let other = Store::open(dir.path()).unwrap();
                    let next = other.create_thread(Some(empty.id), options()).unwrap();
                    let name = next.id.to_string();
                    other
                        .save(
                            shared.id,
                            Some(&options()),
                            None,
                            &message_items([Message::user(&name), Message::assistant(&name)]),
                        )
                        .unwrap();
                    assert_eq!(store.thread(next.id).unwrap(), next);
                });
            }
        });
        assert_eq!(store.list()?, (0..5).map(ThreadId).collect::<Vec<_>>());
        let threads = store.threads(empty.id)?;
        assert_eq!(store.session(empty.id)?.main_thread_id, Some(threads[0].id));
        assert_eq!(threads[0].title, "Seed");
        assert!(threads[1..].iter().all(|thread| thread.title != "Seed"));
        let history = store.load(shared.id)?.messages();
        assert_eq!(history.len(), 8);
        for [prompt, answer] in history.as_chunks::<2>().0 {
            assert_eq!(prompt.text(), answer.text());
        }
        Ok(())
    }

    fn configured(model: &str) -> ServerItem {
        HistoryItem::Configured(ConfiguredEntry {
            provider: "scripted".into(),
            model: model.into(),
            context_window: Some(100_000),
            reasoning: None,
        })
    }

    #[test]
    fn history_items_round_trip_in_order() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let id = store.create_thread(None, options())?.id;
        let status = StatusId(0);
        let compaction = CompactionId(0);
        let items = vec![
            HistoryItem::Message(Message::user("first")),
            configured("one"),
            HistoryItem::Custom(ServerExtension::Status(StatusRecord::Requested {
                id: status,
            })),
            HistoryItem::Message(Message::assistant("second")),
            HistoryItem::Compaction(CompactionRecord::Started {
                id: compaction,
                automatic: true,
                instructions: None,
            }),
            HistoryItem::Compaction(CompactionRecord::Ended {
                id: compaction,
                outcome: CompactionOutcome::Completed {
                    summary: "halfway".into(),
                    covered_messages: 2,
                    estimated_tokens: 50,
                },
            }),
        ];
        store.save(id, Some(&options()), None, &items)?;
        drop(store);

        let snapshot = Store::open(dir.path())?.load(id)?;
        assert_eq!(snapshot.history.items, items);
        assert_eq!(snapshot.messages().len(), 2);
        assert_eq!(
            snapshot.checkpoint(),
            Some(Checkpoint {
                summary: "halfway".into(),
                covered_messages: 2,
            })
        );
        Ok(())
    }

    #[test]
    fn forks_copy_items_and_deletes_take_them_along() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let id = store.create_thread(None, options())?.id;
        let items = vec![
            HistoryItem::Message(Message::user("before")),
            configured("forked"),
        ];
        store.save(id, Some(&options()), None, &items)?;
        let fork = store.fork_thread(id)?;
        assert_eq!(store.load(fork.id)?.history.items, items);
        store.delete_thread(id)?;
        assert!(store.load(id).is_err());
        assert_eq!(store.load(fork.id)?.history.items, items);
        store.delete_session(fork.session_id)?;
        drop(store);
        let store = Store::open(dir.path())?;
        assert!(store.load(fork.id).is_err());
        assert!(store.list()?.is_empty());
        Ok(())
    }

    #[test]
    fn v6_databases_gain_an_empty_item_stream() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = v4_database(dir.path())?;
        for schema in [SCHEMA_V5, SCHEMA_V6] {
            db.execute_batch(schema).map_err(sql_error)?;
        }
        let id = ThreadId(9);
        db.execute(
            "INSERT INTO threads(id, session_id, options) VALUES (?, 42, ?)",
            params![id.get().to_be_bytes(), serde_json::to_string(&options())?],
        )
        .map_err(sql_error)?;
        append(&db, id, &[Message::user("kept")])?;
        drop(db);

        let store = Store::open(dir.path())?;
        let snapshot = store.load(id)?;
        assert_eq!(snapshot.messages(), [Message::user("kept")]);
        let added = configured("new");
        store.save(id, None, None, std::slice::from_ref(&added))?;
        let snapshot = store.load(id)?;
        assert_eq!(snapshot.history.items.len(), 2);
        assert_eq!(snapshot.history.items[1], added);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn storage_is_private_and_does_not_follow_database_links() -> io::Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir()?;
        let storage = dir.path().join("storage");
        let path = storage.join("celeste.sqlite3");
        drop(Store::open(dir.path())?);
        assert_eq!(storage.metadata()?.permissions().mode() & 0o777, 0o700);
        assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        let target = dir.path().join("other");
        fs::rename(&path, &target)?;
        symlink(target, path)?;
        assert!(Store::open(dir.path()).is_err());
        Ok(())
    }
}
