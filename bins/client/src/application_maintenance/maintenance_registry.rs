use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};

#[async_trait]
pub trait MaintenanceStorageEngine: Send + Sync {
    async fn load_maintenance(&self) -> Result<Vec<(String, DateTime<Utc>)>>;
    async fn start_maintenance(&self, slug: &str, started_at: DateTime<Utc>) -> Result<()>;
    async fn end_maintenance(&self, slug: &str) -> Result<()>;
}
