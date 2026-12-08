use crate::application_monitoring::ApplicationMonitoring;
use crate::config::app_config::AppConfig;
use crate::grpc::v1::metrics_tunnel::MetricsTunnel;
use crate::jobs::application_check_job::ApplicationCheckJob;
use crate::jobs::base_metric_collection_job::BaseMetricCollectionJob;
use crate::jobs::container_stats_collection_job::ContainerStatsCollectionJob;
use crate::jobs::data_cleanup_job::DataCleanupJob;
use crate::jobs::job::Job;
use crate::jobs::speedtest_stats_collection_job::SpeedtestStatsCollectionJob;
use crate::notification::notification_manager::NotificationManager;
use crate::scheduling::scheduler::Scheduler;
use crate::storage_engine::storage_engine::StorageEngine;
use chrono::Duration;
use std::process::exit;
use std::sync::Arc;

pub struct SchedulingMaster {}

impl SchedulingMaster {
    pub async fn register_and_start_background_jobs(config: AppConfig) {
        // we can clone it around because the db connection is thread save and with the pool meant to be cloned
        let storage_engine = Arc::new(
            StorageEngine::new(&config.toml_config().storage_config().database_url)
                .connect_to_db_and_migrate()
                .await
                .unwrap(),
        );
        log::info!("Database connected with no errors.");

        let application_monitoring = match config.applications_config() {
            Some(applications_config) => Some(Arc::new(
                ApplicationMonitoring::load(applications_config.clone(), storage_engine.clone())
                    .await
                    .expect("Failed to load application maintenance state"),
            )),
            None => None,
        };

        //let notification_handler = NotificationHandler::new(config.server.push_notification_url.to_string().clone(), config.server.api_key.clone(), machine_name.clone());
        let notification_manager = Arc::new(NotificationManager::new(
            config.toml_config().notification_config().clone(),
            config.toml_config().client_config().clone(),
        ));

        let base_metric_collection_job = Job::new(
            "Base Metrics",
            Box::new(BaseMetricCollectionJob::new(
                storage_engine.clone(),
                notification_manager.clone(),
            )),
            Duration::seconds(config.toml_config().interval_config().base_metric_secs as i64),
            15, // TODO implement over the config
        );
        let data_cleanup_job = Job::new(
            "Data Cleanup",
            Box::new(DataCleanupJob::new(
                storage_engine.clone(),
                config.toml_config().storage_config().clone(),
            )),
            Duration::seconds(
                config
                    .toml_config()
                    .interval_config()
                    .data_cleanup_job_secs
                    .unwrap_or(300) as i64,
            ), // TODO set default time more elegant
            15,
        );
        let speed_test_job = Job::new(
            "Speedtest",
            Box::new(SpeedtestStatsCollectionJob::new(storage_engine.clone())),
            Duration::seconds(config.toml_config().interval_config().speedtest_secs as i64), // TODO set default time more elegant
            15,
        );

        let metrics_tunnel = MetricsTunnel::new(
            &config.toml_config().client_config().base_server_grpc_url,
            &config.toml_config().client_config().api_key,
            storage_engine.clone(),
            application_monitoring.clone(),
        );

        // -------------- first add essential jobs --------------
        let mut scheduler = Scheduler::new(vec![
            data_cleanup_job,
            base_metric_collection_job,
            speed_test_job,
        ]);

        // -------------- addons like container stats --------------
        if config.toml_config().interval_config().enable_docker_socket {
            let container_stats_collection_job = Job::new(
                "Container Stats",
                Box::new(ContainerStatsCollectionJob::new(storage_engine.clone())),
                Duration::seconds(
                    config
                        .toml_config()
                        .interval_config()
                        .container_metrics_secs
                        .unwrap_or(15) as i64,
                ),
                15,
            );

            scheduler.add_job(container_stats_collection_job);
        }

        if let Some(application_monitoring) = &application_monitoring {
            let defaults = application_monitoring.config.defaults();
            for application in application_monitoring.config.applications() {
                let interval_secs = application.interval_secs(defaults);
                let application_check_job = Job::new(
                    format!("Application [{}]", application.slug),
                    Box::new(ApplicationCheckJob::new(
                        application.clone(),
                        defaults,
                        storage_engine.clone(),
                        notification_manager.clone(),
                        application_monitoring.maintenance.clone(),
                    )),
                    Duration::seconds(interval_secs as i64),
                    15,
                );
                scheduler.add_job(application_check_job);
            }
            log::info!(
                "Monitoring {} application(s)",
                application_monitoring.config.applications().len()
            );
        }

        // -------------- start the jobs --------------
        let scheduler_future_handle =
            tokio::spawn(async move { scheduler.start_jobs_blocking().await });

        // metrics grpc tunnel
        let metrics_tunnel_future_handle =
            tokio::spawn(async move { metrics_tunnel.run_blocking().await });

        // TODO send message that observer client started

        // whichever terminates first (cleanly, via signal, or not) brings the whole process down
        tokio::select! {
            res = scheduler_future_handle => {
                log::error!("Scheduler termination: {:?}", res)
            }
            res = metrics_tunnel_future_handle => {
                log::error!("Metrics tunnel terminated: {:?}", res);
            }
            _ = Self::watch_for_termination() => {
                log::info!("Termination signal received");
            }
        }

        // TODO send shutdown notification

        if let Err(e) = storage_engine.close().await {
            log::error!("Failed to close database connection: {}", e);
        }

        exit(1);
    }

    pub async fn watch_for_termination() {
        use tokio::signal::unix::{SignalKind, signal};

        let mut sigterm =
            signal(SignalKind::terminate()).expect("failed to register SIGTERM handler");
        let mut sigint =
            signal(SignalKind::interrupt()).expect("failed to register SIGINT handler");

        tokio::select! {
            _ = sigterm.recv() => log::info!("received SIGTERM"),
            _ = sigint.recv() => log::info!("received SIGINT"),
        }
    }
}
