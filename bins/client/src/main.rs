use mimalloc::MiMalloc;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

use observer_client::config::app_config::AppConfig;
use observer_client::logging::init_logging;
use observer_client::scheduling::scheduling_master::SchedulingMaster;
use std::env;
use std::path::PathBuf;

#[tokio::main]
async fn main() {
    init_logging();

    let config_path = env::var("OBSERVER_CONFIG").unwrap_or_else(|_| "observer.toml".to_string());
    let applications_config_path = env::var("OBSERVER_APPLICATIONS_CONFIG")
        .unwrap_or_else(|_| "applications.toml".to_string());

    let mut config = AppConfig::load_from_path(
        PathBuf::from(config_path),
        PathBuf::from(applications_config_path),
    )
    .expect("Failed to load config. Check if file exists and observer can read it or values are not valid");
    config.resolve_machine_name().await.unwrap();
    log::info!("Observer v{} starting", config.version());

    SchedulingMaster::register_and_start_background_jobs(config).await;
}
