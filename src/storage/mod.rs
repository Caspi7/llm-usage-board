//! SQLite usage history and application preferences.

use std::path::Path;

use chrono::{DateTime, TimeDelta, Utc};
use rusqlite::{Connection, OptionalExtension, Result, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq)]
pub struct UsageSnapshot {
    pub provider: String,
    pub used: f64,
    pub limit: f64,
    pub remaining: f64,
    pub recorded_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SparklinePoint {
    pub recorded_at: DateTime<Utc>,
    pub used: f64,
    pub limit: f64,
    pub remaining: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowPosition {
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowSize {
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSettings {
    pub theme: String,
    pub auto_update: bool,
    pub compact_mode: bool,
    pub window_pos: Option<WindowPosition>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme: "system".into(),
            auto_update: true,
            compact_mode: false,
            window_pos: None,
        }
    }
}

pub struct Storage {
    connection: Connection,
}

impl Storage {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::initialize(Connection::open(path)?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::initialize(Connection::open_in_memory()?)
    }

    fn initialize(mut connection: Connection) -> Result<Self> {
        connection.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        let auto_vacuum: u32 =
            connection.pragma_query_value(None, "auto_vacuum", |row| row.get(0))?;
        if auto_vacuum != 2 {
            // Existing databases created without auto-vacuum need a one-time rebuild.
            connection.execute_batch("VACUUM")?;
        }
        let schema = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        schema.execute_batch(
            r#"CREATE TABLE IF NOT EXISTS usage_snapshots (
                id INTEGER PRIMARY KEY,
                provider TEXT NOT NULL,
                used REAL NOT NULL,
                "limit" REAL NOT NULL,
                remaining REAL NOT NULL,
                recorded_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS usage_snapshots_provider_time
                ON usage_snapshots(provider, recorded_at);
            CREATE INDEX IF NOT EXISTS usage_snapshots_time
                ON usage_snapshots(recorded_at);
            CREATE TABLE IF NOT EXISTS app_settings (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                theme TEXT NOT NULL,
                auto_update INTEGER NOT NULL CHECK (auto_update IN (0, 1)),
                compact_mode INTEGER NOT NULL CHECK (compact_mode IN (0, 1)),
                window_pos TEXT,
                window_size TEXT
            );"#,
        )?;
        let has_window_size = schema.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('app_settings') WHERE name = 'window_size')",
            [],
            |row| row.get::<_, bool>(0),
        )?;
        if !has_window_size {
            schema.execute("ALTER TABLE app_settings ADD COLUMN window_size TEXT", [])?;
        }
        schema.commit()?;
        let storage = Self { connection };
        storage.optimize()?;
        Ok(storage)
    }

    pub fn record_snapshot(&self, snapshot: &UsageSnapshot) -> Result<()> {
        self.connection.execute(
            r#"INSERT INTO usage_snapshots (provider, used, "limit", remaining, recorded_at)
               VALUES (?1, ?2, ?3, ?4, ?5)"#,
            params![
                snapshot.provider,
                snapshot.used,
                snapshot.limit,
                snapshot.remaining,
                snapshot.recorded_at.timestamp_micros(),
            ],
        )?;
        Ok(())
    }

    /// Samples from the 24 hours ending at `now`, oldest first.
    pub fn sparkline_24h(&self, provider: &str, now: DateTime<Utc>) -> Result<Vec<SparklinePoint>> {
        self.sparkline(provider, now, TimeDelta::hours(24))
    }

    /// Samples from the seven days ending at `now`, oldest first.
    pub fn sparkline_7d(&self, provider: &str, now: DateTime<Utc>) -> Result<Vec<SparklinePoint>> {
        self.sparkline(provider, now, TimeDelta::days(7))
    }

    fn sparkline(
        &self,
        provider: &str,
        now: DateTime<Utc>,
        duration: TimeDelta,
    ) -> Result<Vec<SparklinePoint>> {
        let start = now.checked_sub_signed(duration).unwrap_or(DateTime::<Utc>::MIN_UTC);
        let mut query = self.connection.prepare_cached(
            r#"SELECT recorded_at, used, "limit", remaining
               FROM usage_snapshots
               WHERE provider = ?1 AND recorded_at BETWEEN ?2 AND ?3
               ORDER BY recorded_at, id"#,
        )?;
        query
            .query_map(
                params![provider, start.timestamp_micros(), now.timestamp_micros()],
                |row| {
                    let timestamp = row.get(0)?;
                    let recorded_at = DateTime::from_timestamp_micros(timestamp)
                        .ok_or(rusqlite::Error::IntegralValueOutOfRange(0, timestamp))?;
                    Ok(SparklinePoint {
                        recorded_at,
                        used: row.get(1)?,
                        limit: row.get(2)?,
                        remaining: row.get(3)?,
                    })
                },
            )?
            .collect()
    }

    pub fn load_settings(&self) -> Result<AppSettings> {
        let mut query = self.connection.prepare_cached(
            "SELECT theme, auto_update, compact_mode, window_pos FROM app_settings WHERE id = 1",
        )?;
        query.query_row([], |row| {
            let json: Option<String> = row.get(3)?;
            let window_pos = json
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        3,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?;
            Ok(AppSettings {
                theme: row.get(0)?,
                auto_update: row.get(1)?,
                compact_mode: row.get(2)?,
                window_pos,
            })
        })
        .or_else(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => Ok(AppSettings::default()),
            other => Err(other),
        })
    }

    pub fn save_settings(&self, settings: &AppSettings) -> Result<()> {
        self.save_settings_with_window_size(settings, None)
    }

    pub fn load_window_size(&self) -> Result<Option<WindowSize>> {
        self.connection
            .query_row("SELECT window_size FROM app_settings WHERE id = 1", [], |row| {
                row.get::<_, Option<String>>(0)?
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()
                    .map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })
            })
            .optional()
            .map(Option::flatten)
    }

    pub fn save_settings_with_window_size(
        &self,
        settings: &AppSettings,
        window_size: Option<WindowSize>,
    ) -> Result<()> {
        let window_pos = settings
            .window_pos
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let window_size = window_size
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        self.connection.execute(
            "INSERT INTO app_settings (id, theme, auto_update, compact_mode, window_pos, window_size)
             VALUES (1, ?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET theme = excluded.theme, auto_update = excluded.auto_update,
                 compact_mode = excluded.compact_mode, window_pos = excluded.window_pos,
                 window_size = COALESCE(excluded.window_size, app_settings.window_size)",
            params![settings.theme, settings.auto_update, settings.compact_mode, window_pos, window_size],
        )?;
        Ok(())
    }

    /// Deletes snapshots strictly older than the cutoff.
    pub fn prune_before(&self, cutoff: DateTime<Utc>) -> Result<usize> {
        self.connection.execute(
            "DELETE FROM usage_snapshots WHERE recorded_at < ?1",
            [cutoff.timestamp_micros()],
        )
    }

    pub fn optimize(&self) -> Result<()> {
        self.connection.execute_batch("PRAGMA optimize")
    }

    /// Reclaims up to `max_pages` free pages. A zero budget skips vacuuming.
    pub fn incremental_vacuum(&self, max_pages: u32) -> Result<()> {
        if max_pages == 0 {
            return Ok(());
        }
        let mut query = self
            .connection
            .prepare(&format!("PRAGMA incremental_vacuum({max_pages})"))?;
        let mut rows = query.query([])?;
        while rows.next()?.is_some() {}
        Ok(())
    }

    /// Reclaims free pages and refreshes the query planner's statistics as needed.
    pub fn maintenance(&self, max_pages: u32) -> Result<()> {
        self.incremental_vacuum(max_pages)?;
        self.optimize()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp_micros(1_750_000_000_123_456).unwrap()
    }

    fn snapshot(provider: &str, recorded_at: DateTime<Utc>, used: f64) -> UsageSnapshot {
        UsageSnapshot {
            provider: provider.into(),
            used,
            limit: 100.0,
            remaining: 100.0 - used,
            recorded_at,
        }
    }

    #[test]
    fn sparklines_include_both_edges_and_are_provider_scoped_and_ordered() {
        let storage = Storage::open_in_memory().unwrap();
        let now = now();
        for (provider, offset, used) in [
            ("a", TimeDelta::zero(), 90.0),
            ("a", TimeDelta::days(7), 10.0),
            ("a", TimeDelta::hours(24), 40.0),
            ("a", TimeDelta::hours(24), 41.0),
            ("a", TimeDelta::days(7) + TimeDelta::microseconds(1), 0.0),
            ("a", TimeDelta::microseconds(-1), 95.0),
            ("b", TimeDelta::zero(), 60.0),
        ] {
            storage.record_snapshot(&snapshot(provider, now - offset, used)).unwrap();
        }

        let day = storage.sparkline_24h("a", now).unwrap();
        assert_eq!(day.iter().map(|point| point.used).collect::<Vec<_>>(), [40.0, 41.0, 90.0]);
        assert_eq!(day[2], SparklinePoint { recorded_at: now, used: 90.0, limit: 100.0, remaining: 10.0 });
        let week = storage.sparkline_7d("a", now).unwrap();
        assert_eq!(week[0].recorded_at, now - TimeDelta::days(7));
        assert_eq!(week[1..], day);
        assert_eq!(storage.sparkline_7d("b", now).unwrap().len(), 1);
        assert!(storage.sparkline_7d("missing", now).unwrap().is_empty());
    }

    #[test]
    fn settings_default_round_trip_and_replace_the_single_row() {
        let storage = Storage::open_in_memory().unwrap();
        assert_eq!(storage.load_settings().unwrap(), AppSettings::default());
        let settings = AppSettings {
            theme: "dark".into(),
            auto_update: false,
            compact_mode: true,
            window_pos: Some(WindowPosition { x: -420, y: 120 }),
        };
        storage.save_settings(&settings).unwrap();
        assert_eq!(storage.load_settings().unwrap(), settings);
        storage.save_settings(&AppSettings::default()).unwrap();
        assert_eq!(storage.load_settings().unwrap(), AppSettings::default());
        let rows: u32 = storage.connection.query_row("SELECT COUNT(*) FROM app_settings", [], |row| row.get(0)).unwrap();
        assert_eq!(rows, 1);
    }

    #[test]
    fn migrates_widget_bounds_and_preserves_size_on_preference_changes() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(
            r#"CREATE TABLE app_settings (
                id INTEGER PRIMARY KEY,
                theme TEXT NOT NULL,
                auto_update INTEGER NOT NULL,
                compact_mode INTEGER NOT NULL,
                window_pos TEXT
            );
            INSERT INTO app_settings VALUES (1, 'dark', 1, 0, '{"x":-420,"y":120}');"#,
        ).unwrap();
        let storage = Storage::initialize(connection).unwrap();
        let mut settings = storage.load_settings().unwrap();
        assert_eq!(settings.window_pos, Some(WindowPosition { x: -420, y: 120 }));
        assert_eq!(storage.load_window_size().unwrap(), None);

        let size = WindowSize { width: 500, height: 260 };
        settings.window_pos = Some(WindowPosition { x: -390, y: 100 });
        storage.save_settings_with_window_size(&settings, Some(size)).unwrap();
        settings.auto_update = false;
        storage.save_settings(&settings).unwrap();

        let reopened = Storage::initialize(storage.connection).unwrap();
        assert_eq!(reopened.load_settings().unwrap(), settings);
        assert_eq!(reopened.load_window_size().unwrap(), Some(size));
    }

    #[test]
    fn enables_incremental_vacuum_for_an_existing_database_without_losing_data() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch("CREATE TABLE legacy (value INTEGER); INSERT INTO legacy VALUES (42);").unwrap();
        let storage = Storage::initialize(connection).unwrap();
        let mode: u32 = storage.connection.pragma_query_value(None, "auto_vacuum", |row| row.get(0)).unwrap();
        let value: u32 = storage.connection.query_row("SELECT value FROM legacy", [], |row| row.get(0)).unwrap();
        assert_eq!(mode, 2);
        assert_eq!(value, 42);
    }

    #[test]
    fn pruning_preserves_cutoff_and_maintenance_reclaims_only_the_requested_pages() {
        let storage = Storage::open_in_memory().unwrap();
        let now = now();
        for id in 0..16 {
            let provider = format!("{id}{}", "x".repeat(8192));
            storage.record_snapshot(&snapshot(&provider, now - TimeDelta::days(8), 0.0)).unwrap();
        }
        storage.record_snapshot(&snapshot("a", now, 10.0)).unwrap();
        assert_eq!(storage.prune_before(now).unwrap(), 16);
        let free_pages = || -> u32 {
            storage.connection.pragma_query_value(None, "freelist_count", |row| row.get(0)).unwrap()
        };
        storage.maintenance(0).unwrap();
        let before = free_pages();
        assert!(before > 2);
        storage.incremental_vacuum(0).unwrap();
        assert_eq!(free_pages(), before);
        storage.maintenance(2).unwrap();
        assert_eq!(free_pages(), before - 2);
        assert_eq!(storage.sparkline_24h("a", now).unwrap().len(), 1);
    }
}
