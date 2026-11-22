//! SQLite store (WAL) for SMS messages and pending concatenation parts.
//!
//! The module's "ME" storage holds at most 23 SMS fragments, so the daemon
//! follows a strict read-store-delete discipline; this database is the
//! durable copy.

use rusqlite::{params, Connection};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct Message {
    pub id: i64,
    pub direction: String, // "in" | "out"
    pub address: String,
    pub body: String,
    /// Unix timestamp (message SCTS for incoming, local time for outgoing).
    pub ts: i64,
    pub status: String, // "received" | "sent" | "failed"
}

#[derive(Debug, Clone, Serialize)]
pub struct Call {
    pub id: i64,
    pub direction: String, // "in" | "out"
    pub address: String,
    /// Unix timestamp when the call was set up (dial / first ring).
    pub ts: i64,
    /// Seconds the call was connected (0 if never answered).
    pub duration: i64,
    pub outcome: String, // "answered" | "missed" | "rejected" | "busy" | "cancelled" | "failed"
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &str) -> rusqlite::Result<Store> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                direction TEXT NOT NULL,
                address TEXT NOT NULL,
                body TEXT NOT NULL,
                ts INTEGER NOT NULL,
                status TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS sms_parts (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                sender TEXT NOT NULL,
                ref_id INTEGER NOT NULL,
                total INTEGER NOT NULL,
                seq INTEGER NOT NULL,
                body TEXT NOT NULL,
                received_at INTEGER NOT NULL,
                UNIQUE(sender, ref_id, seq)
            );
            CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS calls (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                direction TEXT NOT NULL,
                address TEXT NOT NULL,
                ts INTEGER NOT NULL,
                duration INTEGER NOT NULL DEFAULT 0,
                outcome TEXT NOT NULL
            );",
        )?;
        Ok(Store { conn })
    }

    pub fn insert_message(
        &self,
        direction: &str,
        address: &str,
        body: &str,
        ts: i64,
        status: &str,
    ) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO messages (direction, address, body, ts, status) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![direction, address, body, ts, status],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn list_messages(&self, limit: i64, offset: i64) -> rusqlite::Result<Vec<Message>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, direction, address, body, ts, status FROM messages ORDER BY id DESC LIMIT ?1 OFFSET ?2",
        )?;
        let rows = stmt.query_map(params![limit, offset], |r| {
            Ok(Message {
                id: r.get(0)?,
                direction: r.get(1)?,
                address: r.get(2)?,
                body: r.get(3)?,
                ts: r.get(4)?,
                status: r.get(5)?,
            })
        })?;
        rows.collect()
    }

    pub fn delete_message(&self, id: i64) -> rusqlite::Result<bool> {
        Ok(self.conn.execute("DELETE FROM messages WHERE id = ?1", params![id])? > 0)
    }

    /// Store one concatenation part. When all parts of (sender, ref_id) are
    /// present, assemble them in sequence order, delete the parts, insert
    /// the complete message and return it.
    pub fn add_part(
        &self,
        sender: &str,
        ref_id: u16,
        total: u8,
        seq: u8,
        body: &str,
        ts: i64,
    ) -> rusqlite::Result<Option<Message>> {
        self.conn.execute(
            "INSERT OR IGNORE INTO sms_parts (sender, ref_id, total, seq, body, received_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![sender, ref_id as i64, total as i64, seq as i64, body, ts],
        )?;
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(DISTINCT seq) FROM sms_parts WHERE sender = ?1 AND ref_id = ?2",
            params![sender, ref_id as i64],
            |r| r.get(0),
        )?;
        if count < total as i64 {
            return Ok(None);
        }
        let mut stmt = self.conn.prepare(
            "SELECT body FROM sms_parts WHERE sender = ?1 AND ref_id = ?2 ORDER BY seq ASC",
        )?;
        let bodies: Vec<String> = stmt
            .query_map(params![sender, ref_id as i64], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let full = bodies.concat();
        self.conn.execute(
            "DELETE FROM sms_parts WHERE sender = ?1 AND ref_id = ?2",
            params![sender, ref_id as i64],
        )?;
        let id = self.insert_message("in", sender, &full, ts, "received")?;
        Ok(Some(Message {
            id,
            direction: "in".into(),
            address: sender.into(),
            body: full,
            ts,
            status: "received".into(),
        }))
    }

    /// Drop stale parts older than `max_age_secs` (sender never completed).
    pub fn prune_parts(&self, now: i64, max_age_secs: i64) -> rusqlite::Result<usize> {
        self.conn.execute(
            "DELETE FROM sms_parts WHERE received_at < ?1",
            params![now - max_age_secs],
        )
    }

    pub fn insert_call(
        &self,
        direction: &str,
        address: &str,
        ts: i64,
        duration: i64,
        outcome: &str,
    ) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO calls (direction, address, ts, duration, outcome) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![direction, address, ts, duration, outcome],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn delete_call(&self, id: i64) -> rusqlite::Result<bool> {
        Ok(self.conn.execute("DELETE FROM calls WHERE id = ?1", params![id])? > 0)
    }

    /// Delete every stored message of one conversation; returns how
    /// many rows went away.
    pub fn delete_messages_by_address(&self, address: &str) -> rusqlite::Result<usize> {
        self.conn.execute("DELETE FROM messages WHERE address = ?1", params![address])
    }

    pub fn list_calls(&self, limit: i64, offset: i64) -> rusqlite::Result<Vec<Call>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, direction, address, ts, duration, outcome FROM calls ORDER BY id DESC LIMIT ?1 OFFSET ?2",
        )?;
        let rows = stmt.query_map(params![limit, offset], |r| {
            Ok(Call {
                id: r.get(0)?,
                direction: r.get(1)?,
                address: r.get(2)?,
                ts: r.get(3)?,
                duration: r.get(4)?,
                outcome: r.get(5)?,
            })
        })?;
        rows.collect()
    }

    /// Next concatenation reference (persisted, cycles 1..=255).
    pub fn next_concat_ref(&self) -> rusqlite::Result<u8> {
        let cur: Option<String> = self
            .conn
            .query_row("SELECT value FROM meta WHERE key = 'concat_ref'", [], |r| {
                r.get(0)
            })
            .ok();
        let next = cur
            .and_then(|v| v.parse::<u32>().ok())
            .map(|v| (v % 255) + 1)
            .unwrap_or(1);
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES ('concat_ref', ?1)
             ON CONFLICT(key) DO UPDATE SET value = ?1",
            params![next.to_string()],
        )?;
        Ok(next as u8)
    }
}
