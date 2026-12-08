pub mod maintenance_registry;

use crate::application_monitoring::maintenance_registry::{
    MaintenanceRegistry, MaintenanceStorageEngine,
};
use crate::config::applications_config::ApplicationsConfig;
use anyhow::Result;
use std::sync::Arc;

///everything application monitoring needs at runtime. Only exists when an applications.toml was loaded
pub struct ApplicationMonitoring {
    pub config: ApplicationsConfig,
    pub maintenance: Arc<MaintenanceRegistry>,
}

impl ApplicationMonitoring {
    pub async fn load(
        config: ApplicationsConfig,
        storage: Arc<dyn MaintenanceStorageEngine>,
    ) -> Result<ApplicationMonitoring> {
        Ok(ApplicationMonitoring {
            config,
            maintenance: Arc::new(MaintenanceRegistry::load(storage).await?),
        })
    }
}
