use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};
use tokio::sync::Mutex;

#[async_trait]
pub trait MaintenanceStorageEngine: Send + Sync {
    async fn load_maintenance(&self) -> Result<Vec<(String, DateTime<Utc>)>>;
    async fn start_maintenance(&self, slug: &str, started_at: DateTime<Utc>) -> Result<()>;
    async fn end_maintenance(&self, slug: &str) -> Result<()>;
}

pub struct MaintenanceRegistry {
    storage: Arc<dyn MaintenanceStorageEngine>,
    active: RwLock<HashMap<String, DateTime<Utc>>>,
    toggle: Mutex<()>,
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
            toggle: Mutex::new(()),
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

    pub fn active_slugs(&self) -> Vec<String> {
        self.active
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    pub async fn set(&self, slug: &str, active: bool) -> Result<()> {
        let _guard = self.toggle.lock().await;
        if self.is_active(slug) == active {
            return Ok(());
        }

        if active {
            let started_at = Utc::now();
            self.storage.start_maintenance(slug, started_at).await?;
            self.active
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(slug.to_string(), started_at);
        } else {
            self.storage.end_maintenance(slug).await?;
            self.active
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(slug);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use async_trait::async_trait;
    use chrono::{DateTime, Utc};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    struct MockStorageEngine {
        maintenance: Mutex<HashMap<String, DateTime<Utc>>>,
    }

    #[async_trait]
    impl MaintenanceStorageEngine for MockStorageEngine {
        async fn load_maintenance(&self) -> Result<Vec<(String, DateTime<Utc>)>> {
            let maintenance = self.maintenance.lock().unwrap();
            Ok(maintenance.iter().map(|(k, v)| (k.clone(), *v)).collect())
        }

        async fn start_maintenance(&self, slug: &str, started_at: DateTime<Utc>) -> Result<()> {
            let mut maintenance = self.maintenance.lock().unwrap();
            maintenance.insert(slug.to_string(), started_at);
            Ok(())
        }

        async fn end_maintenance(&self, slug: &str) -> Result<()> {
            let mut maintenance = self.maintenance.lock().unwrap();
            maintenance.remove(slug);
            Ok(())
        }
    }

    fn storage(rows: &[(&str, DateTime<Utc>)]) -> Arc<MockStorageEngine> {
        Arc::new(MockStorageEngine {
            maintenance: Mutex::new(
                rows.iter()
                    .map(|(slug, started_at)| (slug.to_string(), *started_at))
                    .collect(),
            ),
        })
    }

    #[tokio::test]
    async fn load_picks_up_stored_maintenance() {
        let started_at = Utc::now();
        let registry = MaintenanceRegistry::load(storage(&[("web", started_at)]))
            .await
            .unwrap();

        assert_eq!(registry.started_at("web"), Some(started_at));
        assert!(!registry.is_active("other"));
    }

    #[tokio::test]
    async fn set_updates_registry_and_storage() {
        let storage = storage(&[]);
        let registry = MaintenanceRegistry::load(storage.clone()).await.unwrap();

        registry.set("web", true).await.unwrap();
        assert!(registry.is_active("web"));
        assert!(storage.maintenance.lock().unwrap().contains_key("web"));

        registry.set("web", false).await.unwrap();
        assert!(!registry.is_active("web"));
        assert!(storage.maintenance.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn setting_active_twice_keeps_started_at() {
        let registry = MaintenanceRegistry::load(storage(&[])).await.unwrap();

        registry.set("web", true).await.unwrap();
        let started_at = registry.started_at("web");
        registry.set("web", true).await.unwrap();

        assert_eq!(registry.started_at("web"), started_at);
    }

    #[tokio::test]
    async fn concurrent_toggles_start_maintenance_once() {
        let storage = storage(&[]);
        let registry = MaintenanceRegistry::load(storage.clone()).await.unwrap();

        let (a, b) = tokio::join!(registry.set("web", true), registry.set("web", true));
        a.unwrap();
        b.unwrap();

        assert_eq!(registry.active_slugs(), vec!["web".to_string()]);
        assert_eq!(storage.maintenance.lock().unwrap().len(), 1);
    }
}
