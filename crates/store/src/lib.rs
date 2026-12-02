//! The app's own SQLite database: saved connection profiles.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use pgzed_db::ConnectOptions;
use rusqlite::{OptionalExtension as _, Row, params};

/// A connection profile as stored on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedConnection {
    pub id: i64,
    pub name: String,
    pub options: ConnectOptions,
}

pub struct ConnectionStore {
    db: rusqlite::Connection,
}

/// `~/Library/Application Support/pgzed/pgzed.sqlite` on macOS, the platform
/// data directory elsewhere.
pub fn default_path() -> Option<PathBuf> {
    Some(dirs::data_dir()?.join("pgzed").join("pgzed.sqlite"))
}

/// Ordered schema steps; `PRAGMA user_version` records how many have run.
/// Append only: existing user databases have already run the earlier steps.
const MIGRATIONS: &[&str] = &[
    "CREATE TABLE connections (
        id       INTEGER PRIMARY KEY,
        name     TEXT NOT NULL,
        host     TEXT NOT NULL,
        port     INTEGER NOT NULL,
        user     TEXT NOT NULL,
        password TEXT NOT NULL,
        database TEXT
    )",
    "ALTER TABLE connections ADD COLUMN last_schema TEXT",
];

const COLUMNS: &str = "id, name, host, port, user, password, database";

impl ConnectionStore {
    /// Opens or creates the store at `path`, creating parent directories.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("cannot create {}", dir.display()))?;
        }
        let db = rusqlite::Connection::open(path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        Self::init(db)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(rusqlite::Connection::open_in_memory()?)
    }

    fn init(mut db: rusqlite::Connection) -> Result<Self> {
        let applied: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let applied = usize::try_from(applied).context("corrupt schema version")?;
        if applied < MIGRATIONS.len() {
            let tx = db.transaction()?;
            for sql in &MIGRATIONS[applied..] {
                tx.execute_batch(sql)?;
            }
            tx.pragma_update(None, "user_version", MIGRATIONS.len() as i64)?;
            tx.commit()?;
        }
        Ok(Self { db })
    }

    pub fn list(&self) -> Result<Vec<SavedConnection>> {
        let mut stmt = self.db.prepare(&format!(
            "SELECT {COLUMNS} FROM connections ORDER BY name COLLATE NOCASE, id"
        ))?;
        let rows = stmt.query_map([], from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get(&self, id: i64) -> Result<Option<SavedConnection>> {
        Ok(self
            .db
            .query_row(
                &format!("SELECT {COLUMNS} FROM connections WHERE id = ?1"),
                [id],
                from_row,
            )
            .optional()?)
    }

    pub fn insert(&self, name: &str, options: &ConnectOptions) -> Result<SavedConnection> {
        self.db.execute(
            "INSERT INTO connections (name, host, port, user, password, database)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                name,
                options.host,
                options.port,
                options.user,
                options.password,
                options.database
            ],
        )?;
        Ok(SavedConnection {
            id: self.db.last_insert_rowid(),
            name: name.to_owned(),
            options: options.clone(),
        })
    }

    pub fn update(&self, saved: &SavedConnection) -> Result<()> {
        let options = &saved.options;
        let changed = self.db.execute(
            "UPDATE connections
             SET name = ?2, host = ?3, port = ?4, user = ?5, password = ?6, database = ?7
             WHERE id = ?1",
            params![
                saved.id,
                saved.name,
                options.host,
                options.port,
                options.user,
                options.password,
                options.database
            ],
        )?;
        if changed == 0 {
            bail!("connection {} no longer exists", saved.id);
        }
        Ok(())
    }

    pub fn delete(&self, id: i64) -> Result<()> {
        self.db
            .execute("DELETE FROM connections WHERE id = ?1", [id])?;
        Ok(())
    }

    /// The schema last opened with this connection, if any.
    pub fn last_schema(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row(
                "SELECT last_schema FROM connections WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()?
            .flatten())
    }

    pub fn set_last_schema(&self, id: i64, schema: &str) -> Result<()> {
        self.db.execute(
            "UPDATE connections SET last_schema = ?2 WHERE id = ?1",
            params![id, schema],
        )?;
        Ok(())
    }
}

fn from_row(row: &Row) -> rusqlite::Result<SavedConnection> {
    Ok(SavedConnection {
        id: row.get(0)?,
        name: row.get(1)?,
        options: ConnectOptions {
            host: row.get(2)?,
            port: row.get(3)?,
            user: row.get(4)?,
            password: row.get(5)?,
            database: row.get(6)?,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(host: &str, database: Option<&str>) -> ConnectOptions {
        ConnectOptions {
            host: host.into(),
            port: 5432,
            user: "alice".into(),
            password: "p@ss:'word".into(),
            database: database.map(Into::into),
        }
    }

    #[test]
    fn crud_round_trip() -> Result<()> {
        let store = ConnectionStore::open_in_memory()?;
        let prod = store.insert("prod", &options("db.example.com", Some("app")))?;
        let local = store.insert("Local", &options("localhost", None))?;

        // Case-insensitive name order; optional database survives as None.
        assert_eq!(store.list()?, vec![local.clone(), prod.clone()]);

        let renamed = SavedConnection {
            name: "staging".into(),
            options: ConnectOptions {
                port: 6543,
                database: None,
                ..prod.options.clone()
            },
            ..prod.clone()
        };
        store.update(&renamed)?;
        assert_eq!(store.get(prod.id)?, Some(renamed.clone()));

        store.delete(local.id)?;
        assert_eq!(store.list()?, vec![renamed.clone()]);
        assert!(
            store.update(&local).is_err(),
            "updating a deleted row must fail"
        );
        Ok(())
    }

    #[test]
    fn reopening_keeps_connections() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("nested").join("pgzed.sqlite");
        let saved = ConnectionStore::open(&path)?.insert("prod", &options("h", Some("d")))?;
        assert_eq!(ConnectionStore::open(&path)?.list()?, vec![saved]);
        Ok(())
    }

    #[test]
    fn last_schema_is_per_connection_and_survives_edits() -> Result<()> {
        let store = ConnectionStore::open_in_memory()?;
        let a = store.insert("a", &options("h", None))?;
        let b = store.insert("b", &options("h", None))?;
        assert_eq!(store.last_schema(a.id)?, None);

        store.set_last_schema(a.id, "tenant_1")?;
        store.update(&SavedConnection {
            name: "a2".into(),
            ..a.clone()
        })?;
        assert_eq!(store.last_schema(a.id)?.as_deref(), Some("tenant_1"));
        assert_eq!(store.last_schema(b.id)?, None);
        Ok(())
    }

    #[test]
    fn upgrades_a_version_1_database() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("pgzed.sqlite");
        {
            let db = rusqlite::Connection::open(&path)?;
            db.execute_batch(MIGRATIONS[0])?;
            db.pragma_update(None, "user_version", 1)?;
            db.execute(
                "INSERT INTO connections (name, host, port, user, password) \
                 VALUES ('old', 'h', 5432, 'u', '')",
                [],
            )?;
        }
        let store = ConnectionStore::open(&path)?;
        let old = store.list()?.remove(0);
        assert_eq!(store.last_schema(old.id)?, None);
        store.set_last_schema(old.id, "public")?;
        assert_eq!(store.last_schema(old.id)?.as_deref(), Some("public"));
        Ok(())
    }
}
