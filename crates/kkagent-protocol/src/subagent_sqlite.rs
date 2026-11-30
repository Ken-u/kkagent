//! SQLite implementation of [`SubagentStore`] (cargo feature `sqlite`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::{params, Connection};

use crate::subagent::{SubagentConfig, SubagentState, SubagentStatus, SubagentStore};

/// [`SubagentStore`] over a SQLite connection, shareable with the other
/// stores that live in the same database file.
pub struct SqliteSubagentStore {
    connection: Arc<Mutex<Connection>>,
}

impl SqliteSubagentStore {
    /// Open (creating when missing) the database file at `path`.
    pub fn open(path: &std::path::Path) -> anyhow::Result<Self> {
        let connection = Connection::open(path)?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        Self::from_shared(Arc::new(Mutex::new(connection)))
    }

    /// Use a connection that is already open, e.g. one shared with the
    /// transcript database.
    pub fn from_shared(connection: Arc<Mutex<Connection>>) -> anyhow::Result<Self> {
        let store = Self { connection };
        store.lock()?.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS durable_subagents (
                agent_id TEXT PRIMARY KEY,
                config_json TEXT NOT NULL,
                description TEXT NOT NULL,
                status TEXT NOT NULL,
                result TEXT,
                error TEXT,
                turns_used INTEGER NOT NULL DEFAULT 0,
                attempts INTEGER NOT NULL DEFAULT 0,
                max_attempts INTEGER NOT NULL DEFAULT 3,
                updated_at TEXT NOT NULL
             );",
        )?;
        Ok(store)
    }

    fn lock(&self) -> anyhow::Result<MutexGuard<'_, Connection>> {
        self.connection
            .lock()
            .map_err(|_| anyhow::anyhow!("subagent store lock poisoned"))
    }
}

impl SubagentStore for SqliteSubagentStore {
    fn recover(&self) -> anyhow::Result<Vec<SubagentState>> {
        let connection = self.lock()?;
        connection.execute_batch(
            "UPDATE durable_subagents SET status = 'pending',
                error = 'recovered after unclean shutdown', updated_at = datetime('now')
                WHERE status = 'running' AND attempts < max_attempts;
             UPDATE durable_subagents SET status = 'failed',
                error = 'retry limit exhausted after unclean shutdown', updated_at = datetime('now')
                WHERE status = 'running' AND attempts >= max_attempts;",
        )?;
        let mut statement = connection.prepare(
            "SELECT agent_id, description, status, result, error, turns_used, config_json FROM durable_subagents",
        )?;
        let rows = statement.query_map([], |row| {
            let status: String = row.get(2)?;
            let config = row
                .get::<_, String>(6)
                .ok()
                .and_then(|json| serde_json::from_str::<SubagentConfig>(&json).ok());
            Ok(SubagentState {
                agent_id: row.get(0)?,
                description: row.get(1)?,
                status: SubagentStatus::from_stored(&status),
                result: row.get(3)?,
                error: row.get(4)?,
                turns_used: row.get(5)?,
                profile: config.as_ref().and_then(|config| config.profile.clone()),
                subagents: config.as_ref().and_then(|config| config.subagents.clone()),
                working_dir: config.as_ref().map(|config| config.working_dir.clone()),
                parent_session_id: config
                    .as_ref()
                    .and_then(|config| config.parent_session_id.clone()),
            })
        })?;
        let mut states: HashMap<String, SubagentState> = HashMap::new();
        for row in rows {
            let state = row?;
            states.insert(state.agent_id.clone(), state);
        }
        Ok(states.into_values().collect())
    }

    fn recoverable_configs(&self) -> anyhow::Result<Vec<SubagentConfig>> {
        let connection = self.lock()?;
        let mut statement = connection.prepare(
            "SELECT config_json FROM durable_subagents WHERE status = 'pending' AND attempts < max_attempts ORDER BY updated_at",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut configs = Vec::new();
        for row in rows {
            configs.push(serde_json::from_str(&row?)?);
        }
        Ok(configs)
    }

    fn record_spawn(&self, config: &SubagentConfig) -> anyhow::Result<()> {
        self.lock()?.execute(
            "INSERT INTO durable_subagents(agent_id, config_json, description, status, attempts, max_attempts, updated_at)
             VALUES (?1, ?2, ?3, 'running', 1, 3, ?4)",
            params![
                config.agent_id,
                serde_json::to_string(config)?,
                config.description,
                chrono::Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }

    fn record_status(
        &self,
        agent_id: &str,
        status: &str,
        result: Option<&str>,
        error: Option<&str>,
        increment_attempts: bool,
    ) -> anyhow::Result<()> {
        self.lock()?.execute(
            "UPDATE durable_subagents SET status = ?1, result = COALESCE(?2, result), error = ?3,
             attempts = attempts + ?4, updated_at = ?5 WHERE agent_id = ?6",
            params![
                status,
                result,
                error,
                i64::from(increment_attempts),
                chrono::Utc::now().to_rfc3339(),
                agent_id
            ],
        )?;
        Ok(())
    }
}
