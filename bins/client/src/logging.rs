use log::debug;
use std::env;

pub enum LogTarget {
    MetricCollection,
    Speedtest,
    CommandPolling,
    DockerSystem,
    HostSystemHealth,
    ApplicationMonitoring,
}

impl LogTarget {
    pub fn as_str(&self) -> &'static str {
        match self {
            LogTarget::MetricCollection => "metric_collection",
            LogTarget::Speedtest => "speedtest",
            LogTarget::CommandPolling => "command_polling",
            LogTarget::DockerSystem => "docker_system",
            LogTarget::HostSystemHealth => "host_system_health",
            LogTarget::ApplicationMonitoring => "application_monitoring",
        }
    }
}

pub fn init_logging() {
    let level_str = env::var("OBSERVER_LOG_LEVEL").unwrap_or_else(|_| "info".to_string());
    let level = level_str
        .parse::<log::LevelFilter>()
        .unwrap_or(log::LevelFilter::Info);

    env_logger::Builder::new()
        .filter(Some("observer"), level)
        //.filter(Some("open_eye"), level)
        .init();

    debug!("Logging initialized at level: {}", level);
}
