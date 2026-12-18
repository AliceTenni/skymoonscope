use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
    FromRow, SqlitePool,
};
use std::str::FromStr;
use thiserror::Error;
use utoipa::ToSchema;
use uuid::Uuid;
use sqlx::Error as SqlxError;

impl From<SqlxError> for FeeStoreError {
    fn from(err: SqlxError) -> Self {
        match err {
            SqlxError::PoolTimedOut(_) => FeeStoreError::PoolTimedOut(err.to_string()),
            _ => FeeStoreError::Database(err),
        }
    }
}

/// Errors that can occur during fee store operations
#[derive(Error, Debug)]
pub enum FeeStoreError {
    #[error("Database error: {0}")]
    Database(sqlx::Error),

    #[error("Pool timed out: {0}")]
    PoolTimedOut(String),

    #[error("Record not found: {0}")]
    NotFound(String),

    #[error("Invalid data: {0}")]
    InvalidData(String),
}

/// Historical fee sample from a ledger header
#[derive(Debug, Clone, Serialize, Deserialize, FromRow, ToSchema)]
pub struct LedgerFeeSample {
    pub ledger_sequence: i64,
    pub collected_at: DateTime<Utc>,
    pub base_reserve: i64,
    pub base_fee: i64,
    pub max_fee: i64,
    pub fee_charged: i64,
    pub transaction_count: i32,
    pub ledger_close_time: DateTime<Utc>,
}

/// Individual transaction fee record
#[derive(Debug, Clone, Serialize, Deserialize, FromRow, ToSchema)]
pub struct TransactionFeeRecord {
    pub id: String,
    pub ledger_sequence: i64,
    pub tx_hash: String,
    pub fee_bid: i64,
    pub fee_charged: i64,
    pub resource_fee: i64,
    pub inclusion_success: bool,
    pub recorded_at: DateTime<Utc>,
}

/// A fee sample that exhausted every write retry and was persisted for later
/// replay instead of being discarded when the fee collector's in-memory
/// dead-letter buffer overflowed (ISSUE-057).
#[derive(Debug, Clone, Serialize, Deserialize, FromRow, ToSchema)]
pub struct DeadLetterFeeRecord {
    /// Auto-incrementing row id, usable to replay/delete a single record.
    pub id: i64,
    pub ledger_sequence: i64,
    pub collected_at: DateTime<Utc>,
    pub base_reserve: i64,
    pub base_fee: i64,
    pub max_fee: i64,
    pub fee_charged: i64,
    pub transaction_count: i32,
    pub ledger_close_time: DateTime<Utc>,
    /// Number of write attempts made before the sample was dead-lettered.
    pub attempts: i64,
    /// Error returned by the final write attempt.
    pub last_error: String,
    /// When the sample was dead-lettered by the collector.
    pub enqueued_at: DateTime<Utc>,
    /// When the record was dropped from the in-memory buffer and persisted.
    pub dropped_at: DateTime<Utc>,
}

/// Ensure a SQLite database URL carries the `sqlite://` scheme so that
/// connection options (WAL mode, busy timeout, pool limits) are honoured.
///
/// - `sqlite://...` and `sqlite::memory:` are returned unchanged.
/// - Bare file paths (e.g. `/tmp/fees.db` or `fees.db`) are prefixed with
///   `sqlite://`.
fn normalise_sqlite_url(database_url: &str) -> String {
    if database_url.starts_with("sqlite://") || database_url.starts_with("sqlite::memory:") {
        database_url.to_string()
    } else {
        format!("sqlite://{}", database_url)
    }
}

/// Thread-safe fee data store backed by SQLite
pub struct FeeStore {
    pool: SqlitePool,
}

impl FeeStore {
    /// Create a new fee store, building a connection pool configured for concurrent writes.
    ///
    /// - WAL journal mode: allows concurrent readers alongside a writer, eliminating
    ///   the `SQLITE_BUSY` / "database is locked" errors that occurred in the default
    ///   DELETE mode when multiple async tasks wrote simultaneously.
    /// - `busy_timeout(5000 ms)`: instead of returning `SQLITE_BUSY` immediately,
    ///   SQLite will retry for up to 5 s before giving up, covering brief contention.
    /// - `max_connections(5)`: caps the pool so writers queue rather than race.
    pub async fn connect(database_url: &str) -> Result<Self, FeeStoreError> {
        // Normalise bare file paths to a `sqlite://` URL. Without the scheme,
        // `SqliteConnectOptions::from_str` falls back to defaults and silently
        // ignores the WAL / busy_timeout / pool settings below, which caused
        // `SQLITE_BUSY` errors and dropped fee records under concurrency
        // (ISSUE-013).
        let normalised_url = normalise_sqlite_url(database_url);

        let options = SqliteConnectOptions::from_str(&normalised_url)?
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::from_millis(5000))
            .create_if_missing(true);

        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .acquire_timeout(std::time::Duration::from_secs(10))
            .idle_timeout(std::time::Duration::from_secs(300))
            .connect_with(options)
            .await?;

        Ok(Self { pool })
    }

    /// Create a fee store from an already-configured pool (used in tests).
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Returns a reference to the inner connection pool, e.g. for running migrations.
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Insert or update a ledger fee sample (upsert)
    pub async fn upsert_ledger_sample(
        &self,
        sample: &LedgerFeeSample,
    ) -> Result<(), FeeStoreError> {
        sqlx::query(
            r#"
            INSERT INTO ledger_fee_samples (
                ledger_sequence, collected_at, base_reserve, base_fee, 
                max_fee, fee_charged, transaction_count, ledger_close_time
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            ON CONFLICT(ledger_sequence) DO UPDATE SET
                collected_at = excluded.collected_at,
                base_reserve = excluded.base_reserve,
                base_fee = excluded.base_fee,
                max_fee = excluded.max_fee,
                fee_charged = excluded.fee_charged,
                transaction_count = excluded.transaction_count,
                ledger_close_time = excluded.ledger_close_time
            "#,
        )
        .bind(sample.ledger_sequence)
        .bind(sample.collected_at)
        .bind(sample.base_reserve)
        .bind(sample.base_fee)
        .bind(sample.max_fee)
        .bind(sample.fee_charged)
        .bind(sample.transaction_count)
        .bind(sample.ledger_close_time)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// Insert a transaction fee record
    pub async fn insert_tx_record(
        &self,
        record: &TransactionFeeRecord,
    ) -> Result<(), FeeStoreError> {
        sqlx::query(
            r#"
            INSERT INTO transaction_fee_records (
                id, ledger_sequence, tx_hash, fee_bid, fee_charged,
                resource_fee, inclusion_success, recorded_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            "#,
        )
        .bind(&record.id)
        .bind(record.ledger_sequence)
        .bind(&record.tx_hash)
        .bind(record.fee_bid)
        .bind(record.fee_charged)
        .bind(record.resource_fee)
        .bind(record.inclusion_success)
        .bind(record.recorded_at)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// Get recent ledger fee samples (most recent first)
    pub async fn get_recent_samples(
        &self,
        limit: i64,
    ) -> Result<Vec<LedgerFeeSample>, FeeStoreError> {
        let samples = sqlx::query_as::<_, LedgerFeeSample>(
            r#"
            SELECT 
                ledger_sequence, collected_at, base_reserve, base_fee,
                max_fee, fee_charged, transaction_count, ledger_close_time
            FROM ledger_fee_samples
            ORDER BY ledger_sequence DESC
            LIMIT ?1
            "#,
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;

        Ok(samples)
    }

    /// Get ledger samples within a sequence range
    pub async fn get_samples_in_range(
        &self,
        from_sequence: i64,
        to_sequence: i64,
    ) -> Result<Vec<LedgerFeeSample>, FeeStoreError> {
        let samples = sqlx::query_as::<_, LedgerFeeSample>(
            r#"
            SELECT 
                ledger_sequence, collected_at, base_reserve, base_fee,
                max_fee, fee_charged, transaction_count, ledger_close_time
            FROM ledger_fee_samples
            WHERE ledger_sequence BETWEEN ?1 AND ?2
            ORDER BY ledger_sequence ASC
            "#,
        )
        .bind(from_sequence)
        .bind(to_sequence)
        .fetch_all(&self.pool)
        .await?;

        Ok(samples)
    }

    /// Get the latest ledger sequence in the database
    pub async fn get_latest_sequence(&self) -> Result<Option<i64>, FeeStoreError> {
        let latest = sqlx::query_scalar::<_, Option<i64>>(
            r#"
            SELECT MAX(ledger_sequence) as latest FROM ledger_fee_samples
            "#,
        )
        .fetch_one(&self.pool)
        .await?;

        Ok(latest)
    }

    /// Get transaction records for a specific ledger
    pub async fn get_tx_records_for_ledger(
        &self,
        ledger_sequence: i64,
    ) -> Result<Vec<TransactionFeeRecord>, FeeStoreError> {
        let records = sqlx::query_as::<_, TransactionFeeRecord>(
            r#"
            SELECT 
                id, ledger_sequence, tx_hash, fee_bid, fee_charged,
                resource_fee, inclusion_success, recorded_at
            FROM transaction_fee_records
            WHERE ledger_sequence = ?1
            ORDER BY recorded_at ASC
            "#,
        )
        .bind(ledger_sequence)
        .fetch_all(&self.pool)
        .await?;

        Ok(records)
    }

    /// Delete old samples beyond retention period
    pub async fn cleanup_old_samples(&self, retention_days: i32) -> Result<u64, FeeStoreError> {
        let result = sqlx::query(
            r#"
            DELETE FROM ledger_fee_samples
            WHERE ledger_close_time < datetime('now', ? || ' days')
            "#,
        )
        .bind(format!("-{}", retention_days))
        .execute(&self.pool)
        .await?;

        let deleted = result.rows_affected();

        if deleted > 0 {
            tracing::info!(deleted, "Cleaned up old fee samples");
        }

        Ok(deleted)
    }

    /// Get count of stored samples
    pub async fn get_sample_count(&self) -> Result<i64, FeeStoreError> {
        let count = sqlx::query_scalar::<_, i64>(
            r#"
            SELECT COUNT(*) as count FROM ledger_fee_samples
            "#,
        )
        .fetch_one(&self.pool)
        .await?;

        Ok(count)
    }

    /// Persist a fee sample that overflowed the collector's in-memory
    /// dead-letter buffer, so it can be replayed later instead of being lost
    /// permanently (ISSUE-057). Returns the new row id.
    pub async fn insert_dead_letter_record(
        &self,
        sample: &LedgerFeeSample,
        attempts: usize,
        last_error: &str,
        enqueued_at: DateTime<Utc>,
        dropped_at: DateTime<Utc>,
    ) -> Result<i64, FeeStoreError> {
        let result = sqlx::query(
            r#"
            INSERT INTO dead_letter_fee_records (
                ledger_sequence, collected_at, base_reserve, base_fee,
                max_fee, fee_charged, transaction_count, ledger_close_time,
                attempts, last_error, enqueued_at, dropped_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
            "#,
        )
        .bind(sample.ledger_sequence)
        .bind(sample.collected_at)
        .bind(sample.base_reserve)
        .bind(sample.base_fee)
        .bind(sample.max_fee)
        .bind(sample.fee_charged)
        .bind(sample.transaction_count)
        .bind(sample.ledger_close_time)
        .bind(attempts as i64)
        .bind(last_error)
        .bind(enqueued_at)
        .bind(dropped_at)
        .execute(&self.pool)
        .await?;

        Ok(result.last_insert_rowid())
    }

    /// List persisted dead-letter records, earliest-dropped first, so operators
    /// can inspect and replay them.
    pub async fn get_dead_letter_records(
        &self,
        limit: i64,
    ) -> Result<Vec<DeadLetterFeeRecord>, FeeStoreError> {
        let records = sqlx::query_as::<_, DeadLetterFeeRecord>(
            r#"
            SELECT
                id, ledger_sequence, collected_at, base_reserve, base_fee,
                max_fee, fee_charged, transaction_count, ledger_close_time,
                attempts, last_error, enqueued_at, dropped_at
            FROM dead_letter_fee_records
            ORDER BY dropped_at ASC, id ASC
            LIMIT ?1
            "#,
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;

        Ok(records)
    }

    /// Count persisted dead-letter records still awaiting operator recovery.
    pub async fn get_dead_letter_record_count(&self) -> Result<i64, FeeStoreError> {
        let count = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM dead_letter_fee_records",
        )
        .fetch_one(&self.pool)
        .await?;

        Ok(count)
    }

    /// Delete a single persisted dead-letter record once it has been replayed.
    /// Returns `true` when a row was removed.
    pub async fn delete_dead_letter_record(&self, id: i64) -> Result<bool, FeeStoreError> {
        let result = sqlx::query(
            r#"
            DELETE FROM dead_letter_fee_records WHERE id = ?1
            "#,
        )
        .bind(id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    /// Close the database connection pool
    pub async fn close(&self) {
        tracing::info!("Closing FeeStore database connections");
        self.pool.close().await;
        tracing::info!("FeeStore database connections closed");
    }

    /// Batch insert multiple ledger samples
    pub async fn batch_insert_samples(
        &self,
        samples: &[LedgerFeeSample],
    ) -> Result<(), FeeStoreError> {
        if samples.is_empty() {
            return Ok(());
        }

        let mut tx = self.pool.begin().await?;

        for sample in samples {
            sqlx::query(
                r#"
                INSERT INTO ledger_fee_samples (
                    ledger_sequence, collected_at, base_reserve, base_fee, 
                    max_fee, fee_charged, transaction_count, ledger_close_time
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                ON CONFLICT(ledger_sequence) DO NOTHING
                "#,
            )
            .bind(sample.ledger_sequence)
            .bind(sample.collected_at)
            .bind(sample.base_reserve)
            .bind(sample.base_fee)
            .bind(sample.max_fee)
            .bind(sample.fee_charged)
            .bind(sample.transaction_count)
            .bind(sample.ledger_close_time)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(())
    }
}

/// Helper to create a new transaction fee record with auto-generated ID
impl TransactionFeeRecord {
    pub fn new(
        ledger_sequence: i64,
        tx_hash: String,
        fee_bid: i64,
        fee_charged: i64,
        resource_fee: i64,
        inclusion_success: bool,
    ) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            ledger_sequence,
            tx_hash,
            fee_bid,
            fee_charged,
            resource_fee,
            inclusion_success,
            recorded_at: Utc::now(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
    use std::str::FromStr;
    use std::sync::Arc;

    #[test]
    fn test_transaction_fee_record_creation() {
        let record = TransactionFeeRecord::new(12345, "abc123".to_string(), 100, 100, 50, true);

        assert_eq!(record.ledger_sequence, 12345);
        assert_eq!(record.tx_hash, "abc123");
        assert_eq!(record.fee_bid, 100);
        assert!(!record.id.is_empty());
    }

    /// Verify that concurrent writes to an in-memory SQLite database configured with
    /// WAL mode and a busy timeout produce zero `DatabaseLocked` errors.
    #[tokio::test]
    async fn test_concurrent_writes_no_database_locked() {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")
            .unwrap()
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::from_millis(5000));

        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(options)
            .await
            .expect("in-memory sqlite pool");

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS ledger_fee_samples (
                ledger_sequence BIGINT PRIMARY KEY,
                collected_at TEXT NOT NULL,
                base_reserve BIGINT NOT NULL,
                base_fee BIGINT NOT NULL,
                max_fee BIGINT NOT NULL,
                fee_charged BIGINT NOT NULL,
                transaction_count INTEGER NOT NULL,
                ledger_close_time TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .expect("create table");

        let store = Arc::new(FeeStore::new(pool));
        let mut handles = Vec::new();

        for i in 0..20_u32 {
            let store = Arc::clone(&store);
            let sample = LedgerFeeSample {
                ledger_sequence: i as i64,
                collected_at: Utc::now(),
                base_reserve: 100,
                base_fee: 100,
                max_fee: 1000,
                fee_charged: 100,
                transaction_count: 1,
                ledger_close_time: Utc::now(),
            };
            handles.push(tokio::spawn(
                async move { store.upsert_ledger_sample(&sample).await },
            ));
        }

        let mut errors = 0u32;
        for handle in handles {
            if let Ok(Err(e)) = handle.await {
                eprintln!("Write error: {e}");
                errors += 1;
            }
        }

        assert_eq!(errors, 0, "expected zero DatabaseLocked errors under concurrent writes");
    }

    #[test]
    fn test_normalise_sqlite_url() {
        assert_eq!(normalise_sqlite_url("/tmp/fees.db"), "sqlite:///tmp/fees.db");
        assert_eq!(normalise_sqlite_url("fees.db"), "sqlite://fees.db");
        assert_eq!(
            normalise_sqlite_url("sqlite:///tmp/fees.db"),
            "sqlite:///tmp/fees.db"
        );
        assert_eq!(normalise_sqlite_url("sqlite::memory:"), "sqlite::memory:");
    }

    /// Open a store from a bare file path (no `sqlite://` scheme) and verify
    /// that concurrent writes neither fail with `SQLITE_BUSY`/`DatabaseLocked`
    /// nor lose records (ISSUE-013).
    #[tokio::test]
    async fn test_connect_bare_file_path_concurrent_writes() {
        let dir = std::env::temp_dir().join(format!("feestore-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fees.db");
        let bare_path = db_path.to_str().expect("utf-8 path").to_string();

        let store = Arc::new(
            FeeStore::connect(&bare_path)
                .await
                .expect("connect from bare file path"),
        );

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS ledger_fee_samples (
                ledger_sequence BIGINT PRIMARY KEY,
                collected_at TEXT NOT NULL,
                base_reserve BIGINT NOT NULL,
                base_fee BIGINT NOT NULL,
                max_fee BIGINT NOT NULL,
                fee_charged BIGINT NOT NULL,
                transaction_count INTEGER NOT NULL,
                ledger_close_time TEXT NOT NULL
            )",
        )
        .execute(store.pool())
        .await
        .expect("create table");

        let mut handles = Vec::new();
        for i in 0..10_i64 {
            let store = Arc::clone(&store);
            handles.push(tokio::spawn(async move {
                let samples: Vec<LedgerFeeSample> = (0..5)
                    .map(|j| {
                        let seq = i * 5 + j;
                        LedgerFeeSample {
                            ledger_sequence: seq,
                            collected_at: Utc::now(),
                            base_reserve: 100,
                            base_fee: 100,
                            max_fee: 1000,
                            fee_charged: 100,
                            transaction_count: 1,
                            ledger_close_time: Utc::now(),
                        }
                    })
                    .collect();
                store.batch_insert_samples(&samples).await
            }));
        }

        for handle in handles {
            let result = handle.await.expect("task join");
            if let Err(e) = result {
                let msg = e.to_string();
                assert!(
                    !msg.contains("database is locked") && !msg.contains("SQLITE_BUSY"),
                    "unexpected lock error under concurrent writes: {msg}"
                );
                panic!("write failed: {msg}");
            }
        }

        let count = store.get_sample_count().await.expect("count samples");
        assert_eq!(count, 50, "all concurrently written records must persist");

        store.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
