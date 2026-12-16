use crate::application_monitoring::maintenance_registry::MaintenanceStorageEngine;
use crate::entities::{
    application_checks, application_maintenance, container_runtime_stats, container_stats,
    cpu_core_stats, cpu_stats, error, memory_stats, network_stats, partition_entry,
    partition_stats, process_stats, processes_stats, speedtest_stats, system_stats,
    tunnel_access_log,
};
use crate::error_handling::error::Error;
use crate::error_handling::error_store::ErrorStoreStorageEngine;
use crate::jobs::application_check_job::{ApplicationCheckStorageEngine, CheckResult};
use crate::jobs::base_metric_collection_job::BaseMetricCollectionStorageEngine;
use crate::jobs::base_metric_collection_job::BaseMetrics;
use crate::jobs::container_stats_collection_job::ContainerStatsCollectionStorageEngine;
use crate::jobs::data_cleanup_job::DataCleanupStorageEngine;
use crate::jobs::speedtest_stats_collection_job::SpeedtestStatsCollectionStorageEngine;
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use migration::{Migrator, MigratorTrait};
use open_eye::collector::container_runtime::collector::ContainerRuntimeStats;
use open_eye::collector::speedtest::collector::SpeedtestResult;
use open_eye::collector::uptime::collector::CheckOutcome;
use sea_orm::ActiveModelTrait;
use sea_orm::prelude::DateTimeWithTimeZone;
use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::sqlx::sqlite::{SqliteJournalMode, SqliteSynchronous};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectOptions, Database, DatabaseConnection, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
};
use std::sync::OnceLock;
use std::time::Duration;

/// A cpu sample at or above this usage counts as load.
const LOAD_SPIKE_PERCENT: f32 = 80.0;
/// A cpu sample below this usage counts as idle.
const IDLE_PERCENT: f32 = 20.0;

pub struct StorageEngine {
    database_path: String,
    db: OnceLock<DatabaseConnection>,
}

impl StorageEngine {
    pub fn new(database_path: impl Into<String>) -> StorageEngine {
        StorageEngine {
            database_path: database_path.into(),
            db: OnceLock::new(),
        }
    }

    pub async fn connect_to_db_and_migrate(self) -> Result<Self> {
        let mut opt = ConnectOptions::new(self.database_path.clone());
        opt.max_connections(12)
            .min_connections(1)
            .connect_timeout(Duration::from_secs(8))
            .acquire_timeout(Duration::from_secs(8))
            .idle_timeout(Duration::from_secs(60))
            .max_lifetime(Duration::from_secs(1800))
            .sqlx_logging(false)
            .sqlx_logging_level(log::LevelFilter::Info)
            .map_sqlx_sqlite_opts(|o| {
                o.create_if_missing(true)
                    .journal_mode(SqliteJournalMode::Wal)
                    .synchronous(SqliteSynchronous::Full) // full wal so committed transactions survive interruptions. Normal is faster, but can lead to data loss
                    .busy_timeout(Duration::from_secs(5))
                    .foreign_keys(true) // enforce foreign key constraints
            });

        let db_conn = Database::connect(opt).await?;

        Migrator::up(&db_conn, None).await?;
        self.db
            .set(db_conn)
            .map_err(|_| anyhow!("database connection already set"))?;
        log::debug!("Connected and migrated db at: {}", self.database_path);
        Ok(self)
    }

    fn db(&self) -> Result<&DatabaseConnection> {
        self.db
            .get()
            .ok_or_else(|| anyhow!("Unable to get database connection"))
    }

    // raw connection for tests to seed data
    #[cfg(test)]
    pub(crate) fn db_for_tests(&self) -> Result<&DatabaseConnection> {
        self.db()
    }

    pub async fn close(&self) -> Result<()> {
        self.db()?.close_by_ref().await?;
        log::debug!("Database connection closed for: {}", self.database_path);
        Ok(())
    }

    pub async fn cleanup_job(&self, clean_older_than: DateTime<Utc>) -> Result<()> {
        let db = self
            .db
            .get()
            .ok_or_else(|| anyhow!("database connection not initialized"))?;

        // no independent deletes to take load of connections
        // cpu_core_stats/disk_stats rows cascade-delete via the FK's on_delete = "Cascade"

        cpu_stats::Entity::delete_many()
            .filter(cpu_stats::Column::CollectedAt.lt(clean_older_than))
            .exec(db)
            .await?;
        memory_stats::Entity::delete_many()
            .filter(memory_stats::Column::CollectedAt.lt(clean_older_than))
            .exec(db)
            .await?;
        partition_entry::Entity::delete_many()
            .filter(partition_entry::Column::CollectedAt.lt(clean_older_than))
            .exec(db)
            .await?;
        network_stats::Entity::delete_many()
            .filter(network_stats::Column::CollectedAt.lt(clean_older_than))
            .exec(db)
            .await?;
        system_stats::Entity::delete_many()
            .filter(system_stats::Column::CollectedAt.lt(clean_older_than))
            .exec(db)
            .await?;

        Ok(())
    }

    pub async fn get_cpu_stats_between(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<(cpu_stats::Model, Vec<cpu_core_stats::Model>)>> {
        let db = self.db()?;
        let rows = cpu_stats::Entity::find()
            .filter(cpu_stats::Column::CollectedAt.between(start, end))
            .order_by_asc(cpu_stats::Column::CollectedAt)
            .find_with_related(cpu_core_stats::Entity)
            .all(db)
            .await?;
        Ok(rows)
    }

    pub async fn get_memory_stats_between(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<memory_stats::Model>> {
        let db = self.db()?;
        Ok(memory_stats::Entity::find()
            .filter(memory_stats::Column::CollectedAt.between(start, end))
            .order_by_asc(memory_stats::Column::CollectedAt)
            .all(db)
            .await?)
    }

    pub async fn get_partition_stats_between(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<(partition_entry::Model, Vec<partition_stats::Model>)>> {
        let db = self.db()?;
        let rows = partition_entry::Entity::find()
            .filter(partition_entry::Column::CollectedAt.between(start, end))
            .order_by_asc(partition_entry::Column::CollectedAt)
            .find_with_related(partition_stats::Entity)
            .all(db)
            .await?;
        Ok(rows)
    }

    pub async fn get_network_stats_between(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<network_stats::Model>> {
        let db = self.db()?;
        Ok(network_stats::Entity::find()
            .filter(network_stats::Column::CollectedAt.between(start, end))
            .order_by_asc(network_stats::Column::CollectedAt)
            .all(db)
            .await?)
    }

    pub async fn get_system_stats_between(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<system_stats::Model>> {
        let db = self.db()?;
        Ok(system_stats::Entity::find()
            .filter(system_stats::Column::CollectedAt.between(start, end))
            .order_by_asc(system_stats::Column::CollectedAt)
            .all(db)
            .await?)
    }

    pub async fn get_processes_stats_between(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<(processes_stats::Model, Vec<process_stats::Model>)>> {
        let db = self.db()?;
        let rows = processes_stats::Entity::find()
            .filter(processes_stats::Column::CollectedAt.between(start, end))
            .order_by_asc(processes_stats::Column::CollectedAt)
            .find_with_related(process_stats::Entity)
            .all(db)
            .await?;
        Ok(rows)
    }

    pub async fn get_container_runtime_stats_between(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<(container_runtime_stats::Model, Vec<container_stats::Model>)>> {
        let db = self.db()?;
        let rows = container_runtime_stats::Entity::find()
            .filter(container_runtime_stats::Column::CollectedAt.between(start, end))
            .order_by_asc(container_runtime_stats::Column::CollectedAt)
            .find_with_related(container_stats::Entity)
            .all(db)
            .await?;
        Ok(rows)
    }

    pub async fn get_speedtest_stats_between(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<speedtest_stats::Model>> {
        let db = self.db()?;
        Ok(speedtest_stats::Entity::find()
            .filter(speedtest_stats::Column::CollectedAt.between(start, end))
            .order_by_asc(speedtest_stats::Column::CollectedAt)
            .all(db)
            .await?)
    }

    pub async fn get_cpu_stats_latest(
        &self,
        last_n: u64,
    ) -> Result<Vec<(cpu_stats::Model, Vec<cpu_core_stats::Model>)>> {
        let db = self.db()?;
        let latest_ids: Vec<i64> = cpu_stats::Entity::find()
            .order_by_desc(cpu_stats::Column::CollectedAt)
            .limit(last_n)
            .all(db)
            .await?
            .into_iter()
            .map(|m| m.id)
            .collect();

        let mut rows = cpu_stats::Entity::find()
            .filter(cpu_stats::Column::Id.is_in(latest_ids))
            .order_by_desc(cpu_stats::Column::CollectedAt)
            .find_with_related(cpu_core_stats::Entity)
            .all(db)
            .await?;
        rows.reverse();
        Ok(rows)
    }

    pub async fn get_memory_stats_latest(&self, last_n: u64) -> Result<Vec<memory_stats::Model>> {
        let db = self.db()?;
        let mut rows = memory_stats::Entity::find()
            .order_by_desc(memory_stats::Column::CollectedAt)
            .limit(last_n)
            .all(db)
            .await?;
        rows.reverse();
        Ok(rows)
    }

    pub async fn get_partition_stats_latest(
        &self,
        last_n: u64,
    ) -> Result<Vec<(partition_entry::Model, Vec<partition_stats::Model>)>> {
        let db = self.db()?;
        let latest_ids: Vec<i64> = partition_entry::Entity::find()
            .order_by_desc(partition_entry::Column::CollectedAt)
            .limit(last_n)
            .all(db)
            .await?
            .into_iter()
            .map(|m| m.id)
            .collect();

        let mut rows = partition_entry::Entity::find()
            .filter(partition_entry::Column::Id.is_in(latest_ids))
            .order_by_desc(partition_entry::Column::CollectedAt)
            .find_with_related(partition_stats::Entity)
            .all(db)
            .await?;
        rows.reverse();
        Ok(rows)
    }

    pub async fn get_network_stats_latest(&self, last_n: u64) -> Result<Vec<network_stats::Model>> {
        let db = self.db()?;
        let mut rows = network_stats::Entity::find()
            .order_by_desc(network_stats::Column::CollectedAt)
            .limit(last_n)
            .all(db)
            .await?;
        rows.reverse();
        Ok(rows)
    }

    pub async fn get_system_stats_latest(&self, last_n: u64) -> Result<Vec<system_stats::Model>> {
        let db = self.db()?;
        let mut rows = system_stats::Entity::find()
            .order_by_desc(system_stats::Column::CollectedAt)
            .limit(last_n)
            .all(db)
            .await?;
        rows.reverse();
        Ok(rows)
    }

    pub async fn get_processes_stats_latest(
        &self,
        last_n: u64,
    ) -> Result<Vec<(processes_stats::Model, Vec<process_stats::Model>)>> {
        let db = self.db()?;
        let mut rows = processes_stats::Entity::find()
            .order_by_desc(processes_stats::Column::CollectedAt)
            .limit(last_n)
            .find_with_related(process_stats::Entity)
            .all(db)
            .await?;
        rows.reverse();
        Ok(rows)
    }

    pub async fn get_container_runtime_stats_latest(
        &self,
        last_n: u64,
    ) -> Result<Vec<(container_runtime_stats::Model, Vec<container_stats::Model>)>> {
        let db = self.db()?;

        let latest_ids: Vec<i64> = container_runtime_stats::Entity::find()
            .order_by_desc(container_runtime_stats::Column::CollectedAt)
            .limit(last_n)
            .all(db)
            .await?
            .into_iter()
            .map(|e| e.id)
            .collect();

        let mut rows = container_runtime_stats::Entity::find()
            .filter(container_runtime_stats::Column::Id.is_in(latest_ids))
            .order_by_desc(container_runtime_stats::Column::CollectedAt)
            .find_with_related(container_stats::Entity)
            .all(db)
            .await?;
        rows.reverse();
        Ok(rows)
    }

    ///the newest last_n checks of one application, oldest first.
    pub async fn get_application_checks_latest(
        &self,
        slug: &str,
        last_n: u64,
    ) -> Result<Vec<application_checks::Model>> {
        let db = self.db()?;
        let mut rows = application_checks::Entity::find()
            .filter(application_checks::Column::Slug.eq(slug))
            .order_by_desc(application_checks::Column::CheckedAt)
            .limit(last_n)
            .all(db)
            .await?;
        rows.reverse();
        Ok(rows)
    }

    pub async fn application_availability_percent(
        &self,
        slug: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Option<f64>> {
        let db = self.db()?;
        let in_window = || {
            application_checks::Entity::find()
                .filter(application_checks::Column::Slug.eq(slug))
                .filter(application_checks::Column::CheckedAt.between(start, end))
                .filter(application_checks::Column::Result.ne(CheckResult::Maintenance.as_str()))
        };
        let total = in_window().count(db).await?;
        if total == 0 {
            return Ok(None);
        }
        let down = in_window()
            .filter(application_checks::Column::Result.eq(CheckResult::Down.as_str()))
            .count(db)
            .await?;
        Ok(Some((total - down) as f64 / total as f64 * 100.0))
    }

    pub async fn get_speedtest_stats_latest(
        &self,
        last_n: u64,
    ) -> Result<Vec<speedtest_stats::Model>> {
        let db = self.db()?;
        let mut rows = speedtest_stats::Entity::find()
            .order_by_desc(speedtest_stats::Column::CollectedAt)
            .limit(last_n)
            .all(db)
            .await?;
        rows.reverse();
        Ok(rows)
    }

    pub async fn get_error_stats_between(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<error::Model>> {
        let db = self.db()?;
        Ok(error::Entity::find()
            .filter(error::Column::CollectedAt.between(start, end))
            .order_by_asc(error::Column::CollectedAt)
            .all(db)
            .await?)
    }

    pub async fn get_error_stats_latest(&self, last_n: u64) -> Result<Vec<error::Model>> {
        let db = self.db()?;
        let mut rows = error::Entity::find()
            .order_by_desc(error::Column::CollectedAt)
            .limit(last_n)
            .all(db)
            .await?;
        rows.reverse();
        Ok(rows)
    }

    pub async fn get_tunnel_access_log_between(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<tunnel_access_log::Model>> {
        let db = self.db()?;
        Ok(tunnel_access_log::Entity::find()
            .filter(tunnel_access_log::Column::SentAt.between(start, end))
            .order_by_asc(tunnel_access_log::Column::SentAt)
            .all(db)
            .await?)
    }

    pub async fn get_tunnel_access_log_latest(
        &self,
        last_n: u64,
    ) -> Result<Vec<tunnel_access_log::Model>> {
        let db = self.db()?;
        let mut rows = tunnel_access_log::Entity::find()
            .order_by_desc(tunnel_access_log::Column::SentAt)
            .limit(last_n)
            .all(db)
            .await?;
        rows.reverse();
        Ok(rows)
    }

    //--------------------------- recap ---------------------------//
    pub async fn cpu_avg_percent_over_time(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Option<f64>> {
        let db = self.db()?;
        let avg = cpu_stats::Entity::find()
            .select_only()
            .column_as(Expr::col(cpu_stats::Column::CpuUsagePercent).avg(), "avg")
            .filter(cpu_stats::Column::CollectedAt.between(start, end))
            .into_tuple::<Option<f64>>()
            .one(db)
            .await?;
        Ok(avg.flatten())
    }

    pub async fn cpu_load_spike_count_over_time(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Option<u64>> {
        let db = self.db()?;
        let mut stream = cpu_stats::Entity::find()
            .select_only()
            .column(cpu_stats::Column::CpuUsagePercent)
            .filter(cpu_stats::Column::CollectedAt.between(start, end))
            .order_by_asc(cpu_stats::Column::CollectedAt)
            .into_tuple::<f32>()
            .stream(db)
            .await?;

        let mut spikes = 0u64;
        let mut samples = 0u64;
        let mut in_spike = false;
        while let Some(usage) = stream.try_next().await? {
            samples += 1;
            let high = usage >= LOAD_SPIKE_PERCENT;
            if high && !in_spike {
                spikes += 1;
            }
            in_spike = high;
        }
        Ok((samples > 0).then_some(spikes))
    }

    pub async fn cpu_idle_to_load_ratio_over_time(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Option<f64>> {
        let db = self.db()?;
        let usage = cpu_stats::Column::CpuUsagePercent;
        let counts = cpu_stats::Entity::find()
            .select_only()
            .column_as(
                Expr::case(Expr::col(usage).lt(IDLE_PERCENT), 1)
                    .finally(0)
                    .sum(),
                "idle",
            )
            .column_as(
                Expr::case(Expr::col(usage).gte(LOAD_SPIKE_PERCENT), 1)
                    .finally(0)
                    .sum(),
                "load",
            )
            .filter(cpu_stats::Column::CollectedAt.between(start, end))
            .into_tuple::<(Option<i64>, Option<i64>)>()
            .one(db)
            .await?;
        Ok(counts.and_then(|(idle, load)| {
            let (idle, load) = (idle?, load?);
            (load > 0).then(|| idle as f64 / load as f64)
        }))
    }

    pub async fn network_total_bytes_in_over_time(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Option<i64>> {
        Ok(self
            .network_traffic_over_time(start, end)
            .await?
            .map(|(bytes_in, _, _)| bytes_in))
    }

    pub async fn network_total_bytes_out_over_time(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Option<i64>> {
        Ok(self
            .network_traffic_over_time(start, end)
            .await?
            .map(|(_, bytes_out, _)| bytes_out))
    }

    pub async fn network_avg_downlink_bytes_per_sec_over_time(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Option<f64>> {
        Ok(self
            .network_traffic_over_time(start, end)
            .await?
            .and_then(|(bytes_in, _, secs)| (secs > 0).then(|| bytes_in as f64 / secs as f64)))
    }

    pub async fn network_avg_uplink_bytes_per_sec_over_time(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Option<f64>> {
        Ok(self
            .network_traffic_over_time(start, end)
            .await?
            .and_then(|(_, bytes_out, secs)| (secs > 0).then(|| bytes_out as f64 / secs as f64)))
    }

    async fn network_traffic_over_time(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Option<(i64, i64, i64)>> {
        use network_stats::Column as C;
        let db = self.db()?;
        let rows = network_stats::Entity::find()
            .select_only()
            .column_as(Expr::col(C::TotalBytesReceived).max(), "rx_max")
            .column_as(Expr::col(C::TotalBytesReceived).min(), "rx_min")
            .column_as(Expr::col(C::TotalBytesTransmitted).max(), "tx_max")
            .column_as(Expr::col(C::TotalBytesTransmitted).min(), "tx_min")
            .column_as(Expr::col(C::CollectedAt).min(), "first_at")
            .column_as(Expr::col(C::CollectedAt).max(), "last_at")
            .filter(C::CollectedAt.between(start, end))
            .group_by(C::LocalIp)
            .into_tuple::<(
                i64,
                i64,
                i64,
                i64,
                DateTimeWithTimeZone,
                DateTimeWithTimeZone,
            )>()
            .all(db)
            .await?;

        if rows.is_empty() {
            return Ok(None);
        }
        let (mut bytes_in, mut bytes_out, mut seconds) = (0i64, 0i64, 0i64);
        for (rx_max, rx_min, tx_max, tx_min, first, last) in rows {
            bytes_in += rx_max - rx_min;
            bytes_out += tx_max - tx_min;
            seconds = Ord::max(seconds, (last - first).num_seconds());
        }
        Ok(Some((bytes_in, bytes_out, seconds)))
    }

    pub async fn uptime_percent_over_time(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        gap_threshold_secs: i64,
    ) -> Result<Option<f64>> {
        let total_secs = (Ord::min(end, Utc::now()) - start).num_seconds();
        if total_secs <= 0 {
            return Ok(None);
        }
        let Some(gaps) = self.system_sample_gaps_over_time(start, end).await? else {
            return Ok(None);
        };
        let up_secs: i64 = gaps
            .into_iter()
            .filter(|gap| *gap <= gap_threshold_secs)
            .sum();
        Ok(Some(
            (up_secs as f64 / total_secs as f64 * 100.0).min(100.0),
        ))
    }

    pub async fn disconnect_count_over_time(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        gap_threshold_secs: i64,
    ) -> Result<Option<u64>> {
        Ok(self
            .system_sample_gaps_over_time(start, end)
            .await?
            .map(|gaps| gaps.into_iter().filter(|g| *g > gap_threshold_secs).count() as u64))
    }

    async fn system_sample_gaps_over_time(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Option<Vec<i64>>> {
        let db = self.db()?;
        let mut stream = system_stats::Entity::find()
            .select_only()
            .column(system_stats::Column::CollectedAt)
            .filter(system_stats::Column::CollectedAt.between(start, end))
            .order_by_asc(system_stats::Column::CollectedAt)
            .into_tuple::<DateTimeWithTimeZone>()
            .stream(db)
            .await?;

        let mut gaps = Vec::new();
        let mut previous: Option<DateTimeWithTimeZone> = None;
        let mut samples = 0u64;
        while let Some(at) = stream.try_next().await? {
            samples += 1;
            if let Some(prev) = previous {
                gaps.push((at - prev).num_seconds());
            }
            previous = Some(at);
        }
        Ok((samples > 0).then_some(gaps))
    }

    pub async fn tunnel_access_count_over_time(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<u64> {
        Ok(tunnel_access_log::Entity::find()
            .filter(tunnel_access_log::Column::SentAt.between(start, end))
            .count(self.db()?)
            .await?)
    }

    pub async fn error_count_over_time(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<u64> {
        Ok(error::Entity::find()
            .filter(error::Column::CollectedAt.between(start, end))
            .count(self.db()?)
            .await?)
    }
    //--------------------------- recap ---------------------------//
}

#[async_trait]
impl ErrorStoreStorageEngine for StorageEngine {
    async fn save_error(&self, error: Error) -> Result<()> {
        let db = self.db()?;
        let model = error::ActiveModel {
            file: Set(Some(error.call_site().file().clone())),
            line: Set(*error.call_site().line() as i64),
            severity: Set(Some(error.severity().to_string())),
            message: Set(Some(error.message().clone())),
            collected_at: Set(Utc::now().into()),
            ..Default::default()
        };
        error::Entity::insert(model).exec(db).await?;
        Ok(())
    }
}

#[async_trait]
impl SpeedtestStatsCollectionStorageEngine for StorageEngine {
    async fn save_speedtest_stats(&self, speedtest_stats: SpeedtestResult) -> Result<()> {
        let db = self.db()?;

        let model = speedtest_stats::ActiveModel {
            download_mbps: Set(speedtest_stats.download_mbps),
            upload_mbps: Set(speedtest_stats.upload_mbps),
            ping_ms: Set(speedtest_stats.ping_ms),
            collected_at: Set(speedtest_stats.collected_at.into()),
            ..Default::default()
        };

        speedtest_stats::Entity::insert(model).exec(db).await?;
        Ok(())
    }
}

#[async_trait]
impl ApplicationCheckStorageEngine for StorageEngine {
    async fn save_application_check(
        &self,
        slug: &str,
        result: CheckResult,
        outcome: &CheckOutcome,
    ) -> Result<()> {
        let db = self.db()?;
        let model = application_checks::ActiveModel {
            slug: Set(slug.to_string()),
            result: Set(result.as_str().to_string()),
            latency_ms: Set(outcome
                .latency_ms
                .map(|ms| i32::try_from(ms).unwrap_or(i32::MAX))),
            status_code: Set(outcome.status_code.map(i32::from)),
            message: Set(outcome.message.clone()),
            checked_at: Set(outcome.checked_at.into()),
            ..Default::default()
        };
        application_checks::Entity::insert(model).exec(db).await?;
        Ok(())
    }
}

#[async_trait]
impl MaintenanceStorageEngine for StorageEngine {
    async fn load_maintenance(&self) -> Result<Vec<(String, DateTime<Utc>)>> {
        let db = self.db()?;
        let rows = application_maintenance::Entity::find()
            .select_only()
            .column(application_maintenance::Column::Slug)
            .column(application_maintenance::Column::StartedAt)
            .into_tuple::<(String, DateTimeWithTimeZone)>()
            .all(db)
            .await?;
        Ok(rows
            .into_iter()
            .map(|(slug, started_at)| (slug, started_at.into()))
            .collect())
    }
    async fn start_maintenance(&self, slug: &str, started_at: DateTime<Utc>) -> Result<()> {
        let db = self.db()?;
        let model = application_maintenance::ActiveModel {
            slug: Set(slug.to_string()),
            started_at: Set(started_at.into()),
        };
        application_maintenance::Entity::insert(model)
            .exec(db)
            .await?;
        Ok(())
    }

    async fn end_maintenance(&self, slug: &str) -> Result<()> {
        let db = self.db()?;
        application_maintenance::Entity::delete_many()
            .filter(application_maintenance::Column::Slug.eq(slug))
            .exec(db)
            .await?;
        Ok(())
    }
}

#[async_trait]
impl ContainerStatsCollectionStorageEngine for StorageEngine {
    async fn save_container_runtime_stats(
        &self,
        container_runtime_stats: ContainerRuntimeStats,
    ) -> Result<()> {
        let db = self.db()?;
        let model = container_runtime_stats::ActiveModel {
            collected_at: Set(container_runtime_stats.collected_at.into()),
            ..Default::default()
        };
        let inserted_container_runtime = container_runtime_stats::Entity::insert(model)
            .exec(db)
            .await?;

        let models: Vec<container_stats::ActiveModel> = container_runtime_stats
            .container_stats
            .into_iter()
            .map(|c| container_stats::ActiveModel {
                container_runtime_stats_id: Set(inserted_container_runtime.last_insert_id),
                container_runtime: Set(c.container_runtime.to_string()),
                container_id: Set(c.id),
                host_name: Set(c.host_name),
                created_at: Set(c.created_at),
                status: Set(c.status),
                running: Set(c.running),
                running_for_seconds: Set(c.running_for_seconds as i64),
                image_name: Set(c.image_name),
                networks: Set(c.networks.join("|")),
                cpu_usage_percent: Set(c.cpu_usage_percent),
                memory_usage_bytes: Set(c.memory_usage_bytes as i64),
                collected_at: Set(c.collected_at.into()),
                ..Default::default()
            })
            .collect();

        for model in models {
            container_stats::Entity::insert(model).exec(db).await?;
        }
        Ok(())
    }
}

#[async_trait]
impl BaseMetricCollectionStorageEngine for StorageEngine {
    async fn save_base_metrics(&self, base_metrics: BaseMetrics) -> Result<()> {
        let db = self.db()?;

        if let Some(cpu) = base_metrics.cpu {
            let model = cpu_stats::ActiveModel {
                cpu_name: Set(cpu.cpu_name),
                cpu_count: Set(cpu.cpu_count as i64),
                cpu_physical_count: Set(cpu.cpu_physical_count as i64),
                cpu_usage_percent: Set(cpu.cpu_usage_percent),
                cpu_temperature_celsius: Set(cpu.cpu_temperature_celsius),
                collected_at: Set(cpu.collected_at.into()),
                ..Default::default() // leaves id NotSet so the db auto-generates it
            };
            //gets the id to reference it
            let inserted = cpu_stats::Entity::insert(model).exec(db).await?;

            for core in cpu.core_information {
                let core_model = cpu_core_stats::ActiveModel {
                    cpu_stats_id: Set(inserted.last_insert_id),
                    core_name: Set(core.core_name),
                    core_usage_percent: Set(core.core_usage_percent),
                    core_frequency_mhz: Set(core.core_frequency_mhz as i64),
                    ..Default::default()
                };
                cpu_core_stats::Entity::insert(core_model).exec(db).await?;
            }
        }

        if let Some(memory) = base_metrics.memory {
            let model = memory_stats::ActiveModel {
                total_memory_in_byte: Set(memory.total_memory_in_byte as i64),
                available_memory_in_byte: Set(memory.available_memory_in_byte as i64),
                used_memory_in_byte: Set(memory.used_memory_in_byte as i64),
                total_swap_in_byte: Set(memory.total_swap_in_byte as i64),
                available_swap_in_byte: Set(memory.available_swap_in_byte as i64),
                used_swap_in_byte: Set(memory.used_swap_in_byte as i64),
                collected_at: Set(memory.collected_at.into()),
                ..Default::default()
            };
            memory_stats::Entity::insert(model).exec(db).await?;
        }

        if let Some(partitions) = base_metrics.partition
            && let Some(first_partition) = partitions.first()
        {
            let entry_model = partition_entry::ActiveModel {
                collected_at: Set(first_partition.collected_at.into()),
                ..Default::default()
            };
            //gets the id to reference it
            let inserted_entry = partition_entry::Entity::insert(entry_model)
                .exec(db)
                .await?;

            for partition in partitions {
                let model = partition_stats::ActiveModel {
                    partition_entry_id: Set(inserted_entry.last_insert_id),
                    name: Set(partition.name),
                    device: Set(partition.device),
                    mount_point: Set(partition.mount_point),
                    fs_type: Set(partition.fs_type),
                    total_bytes: Set(partition.total_bytes as i64),
                    used_bytes: Set(partition.used_bytes as i64),
                    available_bytes: Set(partition.available_bytes as i64),
                    used_blocks: Set(partition.used_blocks as i64),
                    available_blocks: Set(partition.available_blocks as i64),
                    block_size: Set(partition.block_size as i64),
                    collected_at: Set(partition.collected_at.into()),
                    ..Default::default()
                };
                partition_stats::Entity::insert(model).exec(db).await?;
            }
        }

        if let Some(network) = base_metrics.network {
            let model = network_stats::ActiveModel {
                local_ip: Set(network.local_ip),
                total_bytes_transmitted: Set(network.total_bytes_transmitted as i64),
                total_bytes_received: Set(network.total_bytes_received as i64),
                total_packets_transmitted: Set(network.total_packets_transmitted as i64),
                total_packets_received: Set(network.total_packets_received as i64),
                collected_at: Set(network.collected_at.into()),
                ..Default::default()
            };
            network_stats::Entity::insert(model).exec(db).await?;
        }

        if let Some(system) = base_metrics.system {
            let model = system_stats::ActiveModel {
                os_name: Set(system.os_name),
                uptime_seconds: Set(system.uptime_seconds as i64),
                host_name: Set(system.host_name),
                kernel_version: Set(system.kernel_version),
                collected_at: Set(system.collected_at.into()),
                ..Default::default()
            };
            system_stats::Entity::insert(model).exec(db).await?;
        }

        Ok(())
    }
}

#[async_trait]
impl DataCleanupStorageEngine for StorageEngine {
    async fn remove_all_older_than(&self, cutoff_time: DateTime<Utc>) -> Result<()> {
        let db = self.db()?;

        // no independent deletes needed for child tables (cpu_core_stats, partition_stats,
        // container_stats, process_stats) they cascade-delete via their FK's on_delete = "Cascade"

        container_runtime_stats::Entity::delete_many()
            .filter(container_runtime_stats::Column::CollectedAt.lt(cutoff_time))
            .exec(db)
            .await?;
        cpu_stats::Entity::delete_many()
            .filter(cpu_stats::Column::CollectedAt.lt(cutoff_time))
            .exec(db)
            .await?;
        memory_stats::Entity::delete_many()
            .filter(memory_stats::Column::CollectedAt.lt(cutoff_time))
            .exec(db)
            .await?;
        partition_entry::Entity::delete_many()
            .filter(partition_entry::Column::CollectedAt.lt(cutoff_time))
            .exec(db)
            .await?;
        network_stats::Entity::delete_many()
            .filter(network_stats::Column::CollectedAt.lt(cutoff_time))
            .exec(db)
            .await?;
        system_stats::Entity::delete_many()
            .filter(system_stats::Column::CollectedAt.lt(cutoff_time))
            .exec(db)
            .await?;
        processes_stats::Entity::delete_many()
            .filter(processes_stats::Column::CollectedAt.lt(cutoff_time))
            .exec(db)
            .await?;
        speedtest_stats::Entity::delete_many()
            .filter(speedtest_stats::Column::CollectedAt.lt(cutoff_time))
            .exec(db)
            .await?;
        error::Entity::delete_many()
            .filter(error::Column::CollectedAt.lt(cutoff_time))
            .exec(db)
            .await?;
        tunnel_access_log::Entity::delete_many()
            .filter(tunnel_access_log::Column::SentAt.lt(cutoff_time))
            .exec(db)
            .await?;

        Ok(())
    }

    async fn remove_application_checks_older_than(
        &self,
        cutoff_time: DateTime<Utc>,
    ) -> Result<u64> {
        let res = application_checks::Entity::delete_many()
            .filter(application_checks::Column::CheckedAt.lt(cutoff_time))
            .exec(self.db()?)
            .await?;
        Ok(res.rows_affected)
    }

    async fn thin_out_cpu_stats(
        &self,
        thin_out_before: DateTime<Utc>,
        keep_every_x: u16,
    ) -> Result<u64> {
        let db = self.db()?;
        Ok(cpu_stats::Entity::delete_many()
            .filter(cpu_stats::Column::CollectedAt.lt(thin_out_before))
            .filter(
                Expr::col(cpu_stats::Column::Id)
                    .modulo(keep_every_x as i64)
                    .ne(0),
            )
            .exec(db)
            .await?
            .rows_affected)
    }

    async fn thin_out_memory_stats(
        &self,
        thin_out_before: DateTime<Utc>,
        keep_every_x: u16,
    ) -> Result<u64> {
        let db = self.db()?;
        Ok(memory_stats::Entity::delete_many()
            .filter(memory_stats::Column::CollectedAt.lt(thin_out_before))
            .filter(
                Expr::col(memory_stats::Column::Id)
                    .modulo(keep_every_x as i64)
                    .ne(0),
            )
            .exec(db)
            .await?
            .rows_affected)
    }

    async fn thin_out_container_runtime_stats(
        &self,
        thin_out_before: DateTime<Utc>,
        keep_every_x: u16,
    ) -> Result<u64> {
        let db = self.db()?;
        Ok(container_runtime_stats::Entity::delete_many()
            .filter(container_runtime_stats::Column::CollectedAt.lt(thin_out_before))
            .filter(
                Expr::col(container_runtime_stats::Column::Id)
                    .modulo(keep_every_x as i64)
                    .ne(0),
            )
            .exec(db)
            .await?
            .rows_affected)
    }

    async fn thin_out_partition_entries(
        &self,
        thin_out_before: DateTime<Utc>,
        keep_every_x: u16,
    ) -> Result<u64> {
        let db = self.db()?;
        Ok(partition_entry::Entity::delete_many()
            .filter(partition_entry::Column::CollectedAt.lt(thin_out_before))
            .filter(
                Expr::col(partition_entry::Column::Id)
                    .modulo(keep_every_x as i64)
                    .ne(0),
            )
            .exec(db)
            .await?
            .rows_affected)
    }

    async fn thin_out_network_stats(
        &self,
        thin_out_before: DateTime<Utc>,
        keep_every_x: u16,
    ) -> Result<u64> {
        let db = self.db()?;
        Ok(network_stats::Entity::delete_many()
            .filter(network_stats::Column::CollectedAt.lt(thin_out_before))
            .filter(
                Expr::col(network_stats::Column::Id)
                    .modulo(keep_every_x as i64)
                    .ne(0),
            )
            .exec(db)
            .await?
            .rows_affected)
    }

    async fn thin_out_system_stats(
        &self,
        thin_out_before: DateTime<Utc>,
        keep_every_x: u16,
    ) -> Result<u64> {
        let db = self.db()?;
        Ok(system_stats::Entity::delete_many()
            .filter(system_stats::Column::CollectedAt.lt(thin_out_before))
            .filter(
                Expr::col(system_stats::Column::Id)
                    .modulo(keep_every_x as i64)
                    .ne(0),
            )
            .exec(db)
            .await?
            .rows_affected)
    }

    async fn thin_out_processes_stats(
        &self,
        thin_out_before: DateTime<Utc>,
        keep_every_x: u16,
    ) -> Result<u64> {
        let db = self.db()?;
        Ok(processes_stats::Entity::delete_many()
            .filter(processes_stats::Column::CollectedAt.lt(thin_out_before))
            .filter(
                Expr::col(processes_stats::Column::Id)
                    .modulo(keep_every_x as i64)
                    .ne(0),
            )
            .exec(db)
            .await?
            .rows_affected)
    }

    async fn thin_out_speedtest_stats(
        &self,
        thin_out_before: DateTime<Utc>,
        keep_every_x: u16,
    ) -> Result<u64> {
        let db = self.db()?;
        Ok(speedtest_stats::Entity::delete_many()
            .filter(speedtest_stats::Column::CollectedAt.lt(thin_out_before))
            .filter(
                Expr::col(speedtest_stats::Column::Id)
                    .modulo(keep_every_x as i64)
                    .ne(0),
            )
            .exec(db)
            .await?
            .rows_affected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use open_eye::collector::{
        cpu::collector::{Core, CpuStats},
        memory::collector::MemoryStats,
        network::collector::NetworkStats,
        partition::collector::PartitionInfo,
        systemstats::collector::SystemStats,
    };
    use std::collections::HashMap;
    use std::vec;
    use tempfile::TempDir;

    async fn tmp_storage_engine_for_test() -> StorageEngine {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");
        StorageEngine::new(format!("sqlite://{}?mode=rwc", db_path.display()))
            .connect_to_db_and_migrate()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn get_cpu_stats_between() {
        let storage_engine = tmp_storage_engine_for_test().await;
        let db = storage_engine.db().unwrap();
        let cpu_metrics = get_base_metrics_for_test().cpu.unwrap();
        // insert into db
        {
            let model = cpu_stats::ActiveModel {
                cpu_name: Set(cpu_metrics.cpu_name.clone()),
                cpu_count: Set(cpu_metrics.cpu_count as i64),
                cpu_physical_count: Set(cpu_metrics.cpu_physical_count as i64),
                cpu_usage_percent: Set(cpu_metrics.cpu_usage_percent),
                cpu_temperature_celsius: Set(cpu_metrics.cpu_temperature_celsius),
                collected_at: Set(cpu_metrics.collected_at.into()),
                ..Default::default() // leaves id NotSet so the db auto-generates it
            };
            //gets the id to reference it
            let inserted = cpu_stats::Entity::insert(model).exec(db).await.unwrap();
            for core in &cpu_metrics.core_information {
                let core_model = cpu_core_stats::ActiveModel {
                    cpu_stats_id: Set(inserted.last_insert_id),
                    core_name: Set(core.core_name.clone()),
                    core_usage_percent: Set(core.core_usage_percent),
                    core_frequency_mhz: Set(core.core_frequency_mhz as i64),
                    ..Default::default()
                };
                cpu_core_stats::Entity::insert(core_model)
                    .exec(db)
                    .await
                    .unwrap();
            }
        }
        let res = storage_engine
            .get_cpu_stats_between(cpu_metrics.collected_at, cpu_metrics.collected_at)
            .await
            .unwrap();
        assert_eq!(res.len(), 1);
        let row = res.first().unwrap();
        assert_eq!(row.0.collected_at, cpu_metrics.collected_at);
        compare_cpu_db_model_to_cpu_collector_struct(row, &cpu_metrics);

        //a window that ends before the sample was collected must not match it
        let before = cpu_metrics.collected_at - chrono::Duration::hours(1);
        let empty = storage_engine
            .get_cpu_stats_between(before, before)
            .await
            .unwrap();
        assert!(empty.is_empty());
    }

    fn get_base_metrics_for_test() -> BaseMetrics {
        let get_cpu_stats_for_test = || CpuStats {
            cpu_name: "Test Cpu".to_string(),
            cpu_count: 12,
            cpu_physical_count: 6,
            cpu_usage_percent: 50.0,
            cpu_temperature_celsius: 50.0,
            core_information: vec![
                Core {
                    core_name: "Core 1".to_string(),
                    core_usage_percent: 10.0,
                    core_frequency_mhz: 3600,
                },
                Core {
                    core_name: "Core 2".to_string(),
                    core_usage_percent: 20.0,
                    core_frequency_mhz: 3600,
                },
                Core {
                    core_name: "Core 3".to_string(),
                    core_usage_percent: 30.0,
                    core_frequency_mhz: 3600,
                },
                Core {
                    core_name: "Core 4".to_string(),
                    core_usage_percent: 40.0,
                    core_frequency_mhz: 3600,
                },
                Core {
                    core_name: "Core 5".to_string(),
                    core_usage_percent: 50.0,
                    core_frequency_mhz: 3600,
                },
                Core {
                    core_name: "Core 6".to_string(),
                    core_usage_percent: 60.0,
                    core_frequency_mhz: 3600,
                },
            ],
            collected_at: Utc.with_ymd_and_hms(2025, 02, 12, 10, 0, 0).unwrap(),
        };
        let get_memory_stats_for_test = || MemoryStats {
            total_memory_in_byte: 16_384,
            available_memory_in_byte: 12_288,
            used_memory_in_byte: 4096,
            total_swap_in_byte: 0,
            available_swap_in_byte: 0,
            used_swap_in_byte: 0,
            collected_at: Utc.with_ymd_and_hms(2025, 02, 12, 10, 0, 0).unwrap(),
        };
        let get_partition_stats_for_test = || {
            vec![
                PartitionInfo {
                    name: "disk1".to_string(),
                    device: "/dev/nvme01".to_string(),
                    mount_point: "/".to_string(),
                    fs_type: "ext4".to_string(),
                    total_bytes: 100_000_000_000,
                    used_bytes: 40_000_000_000,
                    available_bytes: 60_000_000_000,
                    used_blocks: 100_000_000,
                    available_blocks: 90_000_000,
                    block_size: 4096,
                    collected_at: Utc.with_ymd_and_hms(2025, 02, 12, 10, 0, 0).unwrap(),
                },
                PartitionInfo {
                    name: "disk2".to_string(),
                    device: "/dev/nvme02".to_string(),
                    mount_point: "/".to_string(),
                    fs_type: "ext4".to_string(),
                    total_bytes: 200_000_000_000,
                    used_bytes: 80_000_000_000,
                    available_bytes: 120_000_000_000,
                    used_blocks: 100_000_000,
                    available_blocks: 90_000_000,
                    block_size: 4096,
                    collected_at: Utc.with_ymd_and_hms(2025, 02, 12, 10, 0, 0).unwrap(),
                },
            ]
        };
        let get_network_stats_for_test = || NetworkStats {
            local_ip: "10.10.0.10".to_string(),
            total_bytes_transmitted: 40_000_000,
            total_bytes_received: 20_000_000,
            total_packets_transmitted: 120_000,
            total_packets_received: 60_000,
            collected_at: Utc.with_ymd_and_hms(2025, 02, 12, 10, 0, 0).unwrap(),
        };
        let get_system_stats_for_test = || SystemStats {
            os_name: Some("Linux (Fedora Linux 43)".to_string()),
            uptime_seconds: 10_000,
            host_name: Some("observe".to_string()),
            kernel_version: "Linux 7.2.8-100.fc43.x86_64".to_string(),
            collected_at: Utc.with_ymd_and_hms(2025, 02, 12, 10, 0, 0).unwrap(),
        };
        BaseMetrics {
            cpu: Some(get_cpu_stats_for_test()),
            memory: Some(get_memory_stats_for_test()),
            partition: Some(get_partition_stats_for_test()),
            network: Some(get_network_stats_for_test()),
            system: Some(get_system_stats_for_test()),
        }
    }

    fn compare_cpu_db_model_to_cpu_collector_struct(
        db_model: &(cpu_stats::Model, Vec<cpu_core_stats::Model>),
        collector_model: &CpuStats,
    ) {
        let (cpu, cores) = db_model;
        assert_eq!(cpu.cpu_name, collector_model.cpu_name);
        assert_eq!(cpu.cpu_count, collector_model.cpu_count as i64);
        assert_eq!(cpu.cpu_usage_percent, collector_model.cpu_usage_percent);
        assert_eq!(
            cpu.cpu_temperature_celsius,
            collector_model.cpu_temperature_celsius
        );

        assert_eq!(cores.len(), collector_model.core_information.len());
        let expected: HashMap<&str, &Core> = collector_model
            .core_information
            .iter()
            .map(|core| (core.core_name.as_str(), core))
            .collect();

        for db_core in cores {
            let core = expected
                .get(db_core.core_name.as_str())
                .unwrap_or_else(|| panic!("unexpected core {}", db_core.core_name));
            assert_eq!(db_core.core_usage_percent, core.core_usage_percent);
            assert_eq!(db_core.core_frequency_mhz, core.core_frequency_mhz as i64);
        }
    }

    #[tokio::test]
    async fn save_base_metrics_test() {
        let storage_engine = tmp_storage_engine_for_test().await;
        let base_metrics = get_base_metrics_for_test();
        storage_engine
            .save_base_metrics(base_metrics.clone())
            .await
            .unwrap();

        let db = storage_engine.db().unwrap();
        let cpu_stats = cpu_stats::Entity::find()
            .order_by_asc(cpu_stats::Column::CollectedAt)
            .find_with_related(cpu_core_stats::Entity)
            .all(db)
            .await
            .unwrap();
        assert_eq!(cpu_stats.len(), 1);
        compare_cpu_db_model_to_cpu_collector_struct(&cpu_stats[0], &base_metrics.cpu.unwrap());
    }

    fn partition(name: &str, collected_at: DateTime<Utc>) -> PartitionInfo {
        PartitionInfo {
            name: name.to_string(),
            device: format!("/dev/{name}"),
            mount_point: format!("/mnt/{name}"),
            fs_type: "ext4".to_string(),
            total_bytes: 1000,
            used_bytes: 400,
            available_bytes: 600,
            used_blocks: 40,
            available_blocks: 60,
            block_size: 4096,
            collected_at,
        }
    }

    fn base_metrics_with_disks(disks: Vec<PartitionInfo>) -> BaseMetrics {
        BaseMetrics {
            cpu: None,
            memory: None,
            partition: Some(disks),
            network: None,
            system: None,
        }
    }

    #[tokio::test]
    async fn get_partition_stats_latest_test() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");
        let engine = StorageEngine::new(format!("sqlite://{}?mode=rwc", db_path.display()))
            .connect_to_db_and_migrate()
            .await
            .unwrap();

        let t1 = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 1, 1, 0, 1, 0).unwrap();
        let t3 = Utc.with_ymd_and_hms(2026, 1, 1, 0, 2, 0).unwrap();

        engine
            .save_base_metrics(base_metrics_with_disks(vec![partition("sda1", t1)]))
            .await
            .unwrap();
        engine
            .save_base_metrics(base_metrics_with_disks(vec![
                partition("sda1", t2),
                partition("sdb1", t2),
            ]))
            .await
            .unwrap();
        engine
            .save_base_metrics(base_metrics_with_disks(vec![
                partition("sda1", t3),
                partition("sdb1", t3),
                partition("nvme0n1p1", t3),
            ]))
            .await
            .unwrap();

        let rows = engine.get_partition_stats_latest(2).await.unwrap();

        // only the 2 newest entries, oldest first
        assert_eq!(rows.len(), 2);
        let (entry_a, stats_a) = &rows[0];
        let (entry_b, stats_b) = &rows[1];
        assert_eq!(entry_a.collected_at, t2);
        assert_eq!(entry_b.collected_at, t3);

        // each entry carries exactly its own partitions
        let mut names_a: Vec<_> = stats_a.iter().map(|s| s.name.as_str()).collect();
        let mut names_b: Vec<_> = stats_b.iter().map(|s| s.name.as_str()).collect();
        names_a.sort();
        names_b.sort();
        assert_eq!(names_a, vec!["sda1", "sdb1"]);
        assert_eq!(names_b, vec!["nvme0n1p1", "sda1", "sdb1"]);

        // field values round-trip
        let sda1 = stats_b.iter().find(|s| s.name == "sda1").unwrap();
        assert_eq!(sda1.partition_entry_id, entry_b.id);
        assert_eq!(sda1.device, "/dev/sda1");
        assert_eq!(sda1.mount_point, "/mnt/sda1");
        assert_eq!(sda1.fs_type, "ext4");
        assert_eq!(sda1.total_bytes, 1000);
        assert_eq!(sda1.used_bytes, 400);
        assert_eq!(sda1.available_bytes, 600);
        assert_eq!(sda1.used_blocks, 40);
        assert_eq!(sda1.available_blocks, 60);
        assert_eq!(sda1.block_size, 4096);
        assert_eq!(sda1.collected_at, t3);

        engine.close().await.unwrap();
    }

    async fn remaining_cpu_stats_ids(engine: &StorageEngine) -> Vec<i64> {
        cpu_stats::Entity::find()
            .order_by_asc(cpu_stats::Column::Id)
            .all(engine.db_for_tests().unwrap())
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect()
    }

    #[tokio::test]
    async fn thin_out_cpu_stats_test() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");
        let engine = StorageEngine::new(format!("sqlite://{}?mode=rwc", db_path.display()))
            .connect_to_db_and_migrate()
            .await
            .unwrap();

        // 12 entries one minute apart, the ids are 1..=12 in a fresh db
        let start = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let mut ids = Vec::new();
        for minute in 1..=12 {
            ids.push(insert_cpu_stats(&engine, start + chrono::Duration::minutes(minute)).await);
        }
        assert_eq!(ids, (1..=12).collect::<Vec<_>>());

        // entries 1..=9 are older than the boundary, entry 10 is exactly on it and 11, 12 are newer
        let thin_out_before = start + chrono::Duration::minutes(10);

        // only the old entries whose id is not a multiple of 3 are removed
        let deleted = engine.thin_out_cpu_stats(thin_out_before, 3).await.unwrap();
        assert_eq!(deleted, 6);
        assert_eq!(
            remaining_cpu_stats_ids(&engine).await,
            vec![3, 6, 9, 10, 11, 12]
        );

        // running it again must not delete the kept entries
        let deleted = engine.thin_out_cpu_stats(thin_out_before, 3).await.unwrap();
        assert_eq!(deleted, 0);
        assert_eq!(
            remaining_cpu_stats_ids(&engine).await,
            vec![3, 6, 9, 10, 11, 12]
        );

        engine.close().await.unwrap();
    }
    #[tokio::test]
    async fn save_application_check_test() {
        let engine = tmp_storage_engine_for_test().await;
        let outcome = CheckOutcome {
            up: false,
            latency_ms: Some(42),
            status_code: Some(502),
            message: "HTTP status code 502 not accepted".to_string(),
            checked_at: Utc::now(),
        };

        engine
            .save_application_check("web", CheckResult::Pending, &outcome)
            .await
            .unwrap();
        let expired = CheckOutcome {
            checked_at: outcome.checked_at - chrono::Duration::days(31),
            ..outcome.clone()
        };
        engine
            .save_application_check("web", CheckResult::Down, &expired)
            .await
            .unwrap();

        let deleted = engine
            .remove_application_checks_older_than(outcome.checked_at - chrono::Duration::days(30))
            .await
            .unwrap();
        assert_eq!(deleted, 1);

        let rows = application_checks::Entity::find()
            .all(engine.db_for_tests().unwrap())
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].slug, "web");
        assert_eq!(rows[0].result, "pending");
        assert_eq!(rows[0].latency_ms, Some(42));
        assert_eq!(rows[0].status_code, Some(502));
        assert_eq!(rows[0].message, outcome.message);

        engine.close().await.unwrap();
    }

    async fn save_check(
        engine: &StorageEngine,
        slug: &str,
        result: CheckResult,
        checked_at: DateTime<Utc>,
    ) {
        let outcome = CheckOutcome {
            up: result == CheckResult::Up,
            latency_ms: None,
            status_code: None,
            message: String::new(),
            checked_at,
        };
        engine
            .save_application_check(slug, result, &outcome)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn get_application_checks_latest_test() {
        let engine = tmp_storage_engine_for_test().await;
        let now = Utc::now();
        for minutes_ago in [4, 3, 2, 1] {
            save_check(
                &engine,
                "web",
                CheckResult::Up,
                now - chrono::Duration::minutes(minutes_ago),
            )
            .await;
        }
        save_check(&engine, "other", CheckResult::Down, now).await;

        let rows = engine
            .get_application_checks_latest("web", 3)
            .await
            .unwrap();

        let times: Vec<_> = rows.iter().map(|r| r.checked_at.to_utc()).collect();
        assert_eq!(
            times,
            vec![
                now - chrono::Duration::minutes(3),
                now - chrono::Duration::minutes(2),
                now - chrono::Duration::minutes(1),
            ]
        );
        assert!(rows.iter().all(|r| r.slug == "web"));

        engine.close().await.unwrap();
    }

    #[tokio::test]
    async fn application_maintenance_test() {
        let engine = tmp_storage_engine_for_test().await;
        let started_at = Utc::now();

        engine.start_maintenance("web", started_at).await.unwrap();
        let rows = engine.load_maintenance().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "web");
        assert_eq!(rows[0].1.timestamp(), started_at.timestamp());

        engine.end_maintenance("web").await.unwrap();
        assert!(engine.load_maintenance().await.unwrap().is_empty());

        // ending maintenance that is not active is not an error
        engine.end_maintenance("web").await.unwrap();

        engine.close().await.unwrap();
    }

    #[tokio::test]
    async fn application_availability_percent_test() {
        let engine = tmp_storage_engine_for_test().await;
        let now = Utc::now();
        let start = now - chrono::Duration::hours(1);

        assert_eq!(
            engine
                .application_availability_percent("web", start, now)
                .await
                .unwrap(),
            None
        );

        save_check(
            &engine,
            "web",
            CheckResult::Maintenance,
            now - chrono::Duration::minutes(6),
        )
        .await;
        assert_eq!(
            engine
                .application_availability_percent("web", start, now)
                .await
                .unwrap(),
            None
        );

        // pending counts as available, maintenance and the check outside the window are ignored
        for result in [
            CheckResult::Up,
            CheckResult::Up,
            CheckResult::Pending,
            CheckResult::Down,
            CheckResult::Maintenance,
        ] {
            save_check(&engine, "web", result, now - chrono::Duration::minutes(5)).await;
        }
        save_check(
            &engine,
            "web",
            CheckResult::Down,
            now - chrono::Duration::hours(2),
        )
        .await;

        assert_eq!(
            engine
                .application_availability_percent("web", start, now)
                .await
                .unwrap(),
            Some(75.0)
        );

        engine.close().await.unwrap();
    }

    async fn insert_cpu_stats(engine: &StorageEngine, collected_at: DateTime<Utc>) -> i64 {
        cpu_stats::ActiveModel {
            cpu_name: Set("test-cpu".to_string()),
            cpu_count: Set(4),
            cpu_physical_count: Set(2),
            cpu_usage_percent: Set(10.0),
            cpu_temperature_celsius: Set(40.0),
            collected_at: Set(collected_at.into()),
            ..Default::default()
        }
        .insert(engine.db_for_tests().unwrap())
        .await
        .unwrap()
        .id
    }
}
