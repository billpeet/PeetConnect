//! The broker's SQLite database: registered devices and enrolment tokens.
//!
//! One file, opened by the server and by the admin subcommands (`peet-broker token ...`,
//! `peet-broker device ...`), which may run while the server does. WAL mode lets them share it.
//! Keys are stored as 64 hex digits. Tokens are stored only as their SHA-256.

use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};
use peet_broker_api::{hex, DeviceKind, HostId};
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{params, Connection, OptionalExtension};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS devices (
    key       TEXT PRIMARY KEY,          -- device public key, hex
    kind      TEXT NOT NULL,             -- host | viewer
    host_id   INTEGER UNIQUE,            -- hosts only
    name      TEXT NOT NULL,
    token_id  INTEGER,                   -- the token it enrolled with
    created   INTEGER NOT NULL,          -- unix seconds
    last_seen INTEGER NOT NULL           -- unix seconds: registration or heartbeat
);
CREATE TABLE IF NOT EXISTS tokens (
    id      INTEGER PRIMARY KEY,
    hash    TEXT NOT NULL UNIQUE,        -- sha256 of the token, hex
    label   TEXT NOT NULL,
    created INTEGER NOT NULL,
    revoked INTEGER                      -- unix seconds; NULL while valid
);
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub key: String,
    pub kind: DeviceKind,
    pub host_id: Option<HostId>,
    pub name: String,
    pub token_id: Option<i64>,
    pub created: u64,
    pub last_seen: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub id: i64,
    pub label: String,
    pub created: u64,
    pub revoked: Option<u64>,
    /// Devices enrolled with it.
    pub devices: u64,
}

#[derive(Debug)]
pub struct Db {
    conn: Mutex<Connection>,
    rng: SystemRandom,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        Self::init(conn)
    }

    #[cfg(test)]
    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA).context("creating the schema")?;
        Ok(Self {
            conn: Mutex::new(conn),
            rng: SystemRandom::new(),
        })
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("database mutex poisoned")
    }

    /// Creates an enrolment token. Returns its ID and the token, which is shown once and never
    /// stored.
    pub fn create_token(&self, label: &str, now: u64) -> Result<(i64, String)> {
        let mut bytes = [0u8; 24];
        self.rng
            .fill(&mut bytes)
            .map_err(|_| anyhow::anyhow!("no system random source"))?;
        let token = format!("pbt_{}", hex(&bytes));
        let conn = self.conn();
        conn.execute(
            "INSERT INTO tokens (hash, label, created) VALUES (?1, ?2, ?3)",
            params![token_hash(&token), label, now],
        )?;
        Ok((conn.last_insert_rowid(), token))
    }

    pub fn tokens(&self) -> Result<Vec<Token>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT t.id, t.label, t.created, t.revoked,
                    (SELECT COUNT(*) FROM devices d WHERE d.token_id = t.id)
             FROM tokens t ORDER BY t.id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Token {
                id: r.get(0)?,
                label: r.get(1)?,
                created: r.get(2)?,
                revoked: r.get(3)?,
                devices: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Revokes a token: it enrols nobody new. Devices it already enrolled stay registered.
    pub fn revoke_token(&self, id: i64, now: u64) -> Result<bool> {
        let changed = self.conn().execute(
            "UPDATE tokens SET revoked = ?2 WHERE id = ?1 AND revoked IS NULL",
            params![id, now],
        )?;
        Ok(changed > 0)
    }

    /// The ID of a valid (unrevoked) token.
    pub fn valid_token(&self, token: &str) -> Result<Option<i64>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT id FROM tokens WHERE hash = ?1 AND revoked IS NULL",
                params![token_hash(token.trim())],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn device(&self, key: &str) -> Result<Option<Device>> {
        Ok(self
            .conn()
            .query_row(
                &format!("{DEVICE_COLUMNS} WHERE key = ?1"),
                params![key],
                device_row,
            )
            .optional()?)
    }

    pub fn host(&self, id: HostId) -> Result<Option<Device>> {
        Ok(self
            .conn()
            .query_row(
                &format!("{DEVICE_COLUMNS} WHERE host_id = ?1"),
                params![id.0],
                device_row,
            )
            .optional()?)
    }

    pub fn devices(&self) -> Result<Vec<Device>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!("{DEVICE_COLUMNS} ORDER BY created"))?;
        let rows = stmt.query_map([], device_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Every registered key, for the relay's allow-list.
    pub fn keys(&self) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT key FROM devices")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Adds a new device. A host gets a fresh random ID.
    pub fn insert_device(
        &self,
        key: &str,
        kind: DeviceKind,
        name: &str,
        token_id: i64,
        now: u64,
    ) -> Result<Device> {
        let conn = self.conn();
        // A clash among 900 million IDs is rare; retry a few times rather than loop forever.
        for _ in 0..16 {
            let host_id = match kind {
                DeviceKind::Host => {
                    let mut bytes = [0u8; 4];
                    self.rng
                        .fill(&mut bytes)
                        .map_err(|_| anyhow::anyhow!("no system random source"))?;
                    Some(HostId::from_random(u32::from_le_bytes(bytes)))
                }
                DeviceKind::Viewer => None,
            };
            let inserted = conn.execute(
                "INSERT INTO devices (key, kind, host_id, name, token_id, created, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                params![
                    key,
                    kind.to_string(),
                    host_id.map(|h| h.0),
                    name,
                    token_id,
                    now
                ],
            );
            match inserted {
                Ok(_) => {
                    return Ok(Device {
                        key: key.to_string(),
                        kind,
                        host_id,
                        name: name.to_string(),
                        token_id: Some(token_id),
                        created: now,
                        last_seen: now,
                    })
                }
                Err(rusqlite::Error::SqliteFailure(e, Some(msg)))
                    if e.code == rusqlite::ErrorCode::ConstraintViolation
                        && msg.contains("host_id") => {}
                Err(err) => return Err(err.into()),
            }
        }
        anyhow::bail!("could not find a free host ID")
    }

    /// Records that a device is alive, and renames it when `name` is given.
    pub fn touch(&self, key: &str, name: Option<&str>, now: u64) -> Result<bool> {
        let changed = self.conn().execute(
            "UPDATE devices SET last_seen = ?2, name = COALESCE(?3, name) WHERE key = ?1",
            params![key, now, name],
        )?;
        Ok(changed > 0)
    }

    pub fn remove_device(&self, key: &str) -> Result<bool> {
        Ok(self
            .conn()
            .execute("DELETE FROM devices WHERE key = ?1", params![key])?
            > 0)
    }
}

const DEVICE_COLUMNS: &str =
    "SELECT key, kind, host_id, name, token_id, created, last_seen FROM devices";

fn device_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Device> {
    let kind: String = r.get(1)?;
    Ok(Device {
        key: r.get(0)?,
        kind: kind.parse().map_err(|e: String| {
            rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, e.into())
        })?,
        host_id: r.get::<_, Option<u32>>(2)?.map(HostId),
        name: r.get(3)?,
        token_id: r.get(4)?,
        created: r.get(5)?,
        last_seen: r.get(6)?,
    })
}

fn token_hash(token: &str) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, token.as_bytes()).as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_enrol_until_revoked() {
        let db = Db::in_memory().unwrap();
        let (id, token) = db.create_token("office", 10).unwrap();
        assert!(token.starts_with("pbt_"));
        assert_eq!(db.valid_token(&token).unwrap(), Some(id));
        assert_eq!(db.valid_token("pbt_nope").unwrap(), None);
        assert!(db.revoke_token(id, 20).unwrap());
        assert!(!db.revoke_token(id, 30).unwrap());
        assert_eq!(db.valid_token(&token).unwrap(), None);
        assert_eq!(db.tokens().unwrap()[0].revoked, Some(20));
    }

    #[test]
    fn devices_round_trip() {
        let db = Db::in_memory().unwrap();
        let (token, _) = db.create_token("t", 1).unwrap();
        let host = db
            .insert_device(&"a".repeat(64), DeviceKind::Host, "pc", token, 5)
            .unwrap();
        let id = host.host_id.unwrap();
        assert!((HostId::MIN..=HostId::MAX).contains(&id.0));
        let viewer = db
            .insert_device(&"b".repeat(64), DeviceKind::Viewer, "laptop", token, 6)
            .unwrap();
        assert_eq!(viewer.host_id, None);
        assert_eq!(db.host(id).unwrap(), Some(host.clone()));
        assert!(db.touch(&host.key, Some("studio"), 9).unwrap());
        let touched = db.device(&host.key).unwrap().unwrap();
        assert_eq!((touched.name.as_str(), touched.last_seen), ("studio", 9));
        assert!(db.touch(&host.key, None, 11).unwrap());
        assert_eq!(db.device(&host.key).unwrap().unwrap().name, "studio");
        assert_eq!(db.keys().unwrap().len(), 2);
        assert_eq!(db.tokens().unwrap()[0].devices, 2);
        assert!(db.remove_device(&viewer.key).unwrap());
        assert_eq!(db.device(&viewer.key).unwrap(), None);
        assert!(db
            .insert_device(&"a".repeat(64), DeviceKind::Viewer, "dup", token, 12)
            .is_err());
    }
}
