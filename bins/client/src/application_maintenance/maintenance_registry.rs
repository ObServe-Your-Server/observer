use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};

#[async_trait]
pub trait MaintenanceStorageEngine: Send + Sync {
    async fn load_maintenance(&self) -> Result<Vec<(String, DateTime<Utc>)>>;
    async fn start_maintenance(&self, slug: &str, started_at: DateTime<Utc>) -> Result<()>;
    async fn end_maintenance(&self, slug: &str) -> Result<()>;
}

pub struct MaintenanceRegistry {
    storage: Arc<dyn MaintenanceStorageEngine>,
    active: RwLock<HashMap<String, DateTime<Utc>>>,
}

impl MaintenanceRegistry {
    pub async fn load(storage: Arc<dyn MaintenanceStorageEngine>) -> Result<Self> {
        let active = storage
            .load_maintenance()
            .await?
            .into_iter()
            .collect::<HashMap<String, DateTime<Utc>>>();

        Ok(MaintenanceRegistry {
            storage,
            active: RwLock::new(active),
        })
    }

    pub fn started_at(&self, slug: &str) -> Option<DateTime<Utc>> {
        self.active
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(slug)
            .copied()
    }

    pub fn is_active(&self, slug: &str) -> bool {
        self.started_at(slug).is_some()
    }

    pub async fn set(&self, slug: &str, active: bool) -> Result<()> {
        if self.is_active(slug) == active {
            return Ok(());
        }

        if self.is_active(slug) {
            if !active {
                self.storage.end_maintenance(slug).await?;
                self.active
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(slug);
            }
            Ok(())
        } else {
            if active {
                let started_at = Utc::now();
                self.storage.start_maintenance(slug, started_at).await?;
                self.active
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(slug.to_string(), started_at);
            }
            Ok(())
        }
    }
}
