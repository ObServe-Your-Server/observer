use crate::application_monitoring::ApplicationMonitoring;
use crate::config::applications_config::Application;
use crate::grpc::v1::metrics::ContainerRuntimeRequest;
use crate::grpc::v1::metrics::container_runtime_request::MessageType;
use crate::grpc::v1::metrics::container_runtime_response;
use crate::grpc::v1::metrics::{
    ApplicationCheck, ApplicationRequest, ApplicationResponse, ApplicationStatus, CheckResult,
    SetApplicationMaintenanceRequest, SetApplicationMaintenanceResponse,
};
use crate::grpc::v1::metrics_mapping;
use crate::grpc::v1::metrics_request::RequestedMetric;
use crate::grpc::v1::metrics_response::ReturnedMetric;
use crate::grpc::v1::query_range::QueryRange;
use crate::grpc::v1::statistics::{
    RecapActivity, RecapAvailability, RecapCpuUsage, RecapNetwork, RecapRequest, RecapResponse,
    RecapStat,
};
use crate::grpc::v1::{FullRequest, MetricsRequest, MetricsResponse, TimeQuery, TimeRange};
use crate::logging::LogTarget;
use crate::storage_engine::storage_engine::StorageEngine;
use chrono::{DateTime, Duration, TimeZone, Utc};
use std::sync::Arc;

const DEFAULT_APPLICATION_HISTORY_COUNT: u32 = 15;
const DEFAULT_AVAILABILITY_WINDOW_SECS: i64 = 24 * 60 * 60;

pub async fn build_metrics_response(
    storage_engine: Arc<StorageEngine>,
    application_monitoring: Option<Arc<ApplicationMonitoring>>,
    request: MetricsRequest,
) -> MetricsResponse {
    let request_id = request.request_id.clone();

    let requested_metric = request
        .requested_metric
        .unwrap_or(RequestedMetric::FullRequest(FullRequest {
            time_query: None,
        }));
    let returned_metric = match requested_metric {
        RequestedMetric::CpuRequest(r) => {
            build_cpu_response(storage_engine, range_of(&r.time_query)).await
        }
        RequestedMetric::PartitionRequest(r) => {
            build_partition_response(storage_engine, range_of(&r.time_query)).await
        }
        RequestedMetric::MemoryRequest(r) => {
            build_memory_response(storage_engine, range_of(&r.time_query)).await
        }
        RequestedMetric::NetworkRequest(r) => {
            build_network_response(storage_engine, range_of(&r.time_query)).await
        }
        RequestedMetric::ProcessRequest(r) => {
            build_process_response(storage_engine, range_of(&r.time_query)).await
        }
        RequestedMetric::SpeedtestRequest(r) => {
            build_speedtest_response(storage_engine, range_of(&r.time_query)).await
        }
        RequestedMetric::SystemRequest(r) => {
            build_system_response(storage_engine, range_of(&r.time_query)).await
        }
        RequestedMetric::ContainerRuntimeRequest(r) => {
            let query_range = range_of(&r.time_query);
            build_container_runtime_response(storage_engine, query_range, r).await
        }
        RequestedMetric::ErrorStatsRequest(r) => {
            build_error_stats_response(storage_engine, range_of(&r.time_query)).await
        }
        RequestedMetric::TunnelAccessLogRequest(r) => {
            build_tunnel_access_log_response(storage_engine, range_of(&r.time_query)).await
        }
        RequestedMetric::RecapRequest(r) => build_recap_response(storage_engine, r).await,
        RequestedMetric::FullRequest(r) => {
            build_full_response(storage_engine, range_of(&r.time_query)).await
        }
        RequestedMetric::ApplicationRequest(r) => {
            build_application_response(storage_engine, application_monitoring, r).await
        }
        RequestedMetric::SetApplicationMaintenanceRequest(r) => {
            set_application_maintenance(storage_engine, application_monitoring, r).await
        }
    };

    MetricsResponse {
        request_id,
        returned_metric,
    }
}

fn range_of(time_query: &Option<TimeQuery>) -> QueryRange {
    QueryRange::from_time_query(time_query.as_ref())
}

/// A gap between two system samples larger than this counts as a disconnect.
const RECAP_GAP_THRESHOLD_SECS: i64 = 180;

fn recap_range(range: &Option<TimeRange>) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let range = range.as_ref()?;
    Some((
        Utc.timestamp_opt(range.start, 0).single()?,
        Utc.timestamp_opt(range.end, 0).single()?,
    ))
}

/// All recap values of one range: (uptime, disconnects, avg cpu, spikes, idle/load, bytes in,
/// bytes out, downlink B/s, uplink B/s, tunnel accesses, errors).
type RecapValues = (
    Option<f64>,
    Option<u64>,
    Option<f64>,
    Option<u64>,
    Option<f64>,
    Option<i64>,
    Option<i64>,
    Option<f64>,
    Option<f64>,
    u64,
    u64,
);

async fn recap_values(
    storage_engine: &StorageEngine,
    (start, end): (DateTime<Utc>, DateTime<Utc>),
) -> anyhow::Result<RecapValues> {
    let gap = RECAP_GAP_THRESHOLD_SECS;
    tokio::try_join!(
        storage_engine.uptime_percent_over_time(start, end, gap),
        storage_engine.disconnect_count_over_time(start, end, gap),
        storage_engine.cpu_avg_percent_over_time(start, end),
        storage_engine.cpu_load_spike_count_over_time(start, end),
        storage_engine.cpu_idle_to_load_ratio_over_time(start, end),
        storage_engine.network_total_bytes_in_over_time(start, end),
        storage_engine.network_total_bytes_out_over_time(start, end),
        storage_engine.network_avg_downlink_bytes_per_sec_over_time(start, end),
        storage_engine.network_avg_uplink_bytes_per_sec_over_time(start, end),
        storage_engine.tunnel_access_count_over_time(start, end),
        storage_engine.error_count_over_time(start, end),
    )
}

async fn build_recap_response(
    storage_engine: Arc<StorageEngine>,
    request: RecapRequest,
) -> Option<ReturnedMetric> {
    let query = request.recap_query?;
    let (Some(one), Some(two)) = (recap_range(&query.range_one), recap_range(&query.range_two))
    else {
        log::warn!("recap request without two valid time ranges");
        return None;
    };

    let (one, two) = match tokio::try_join!(
        recap_values(&storage_engine, one),
        recap_values(&storage_engine, two)
    ) {
        Ok(values) => values,
        Err(e) => {
            log::error!("failed to build recap response: {e}");
            return None;
        }
    };

    Some(ReturnedMetric::RecapResponse(RecapResponse {
        availability: Some(RecapAvailability {
            uptime_percent: Some(RecapStat {
                range_one: one.0,
                range_two: two.0,
            }),
            disconnects: Some(RecapStat {
                range_one: one.1.map(|v| v as f64),
                range_two: two.1.map(|v| v as f64),
            }),
        }),
        cpu_usage: Some(RecapCpuUsage {
            avg_usage_percent: Some(RecapStat {
                range_one: one.2,
                range_two: two.2,
            }),
            load_spikes: Some(RecapStat {
                range_one: one.3.map(|v| v as f64),
                range_two: two.3.map(|v| v as f64),
            }),
            idle_to_load_ratio: Some(RecapStat {
                range_one: one.4,
                range_two: two.4,
            }),
        }),
        network: Some(RecapNetwork {
            total_in_gb: Some(RecapStat {
                range_one: one.5.map(|v| v as f64 / 1e9),
                range_two: two.5.map(|v| v as f64 / 1e9),
            }),
            total_out_gb: Some(RecapStat {
                range_one: one.6.map(|v| v as f64 / 1e9),
                range_two: two.6.map(|v| v as f64 / 1e9),
            }),
            avg_downlink_mb_s: Some(RecapStat {
                range_one: one.7.map(|v| v / 1e6),
                range_two: two.7.map(|v| v / 1e6),
            }),
            avg_uplink_mb_s: Some(RecapStat {
                range_one: one.8.map(|v| v / 1e6),
                range_two: two.8.map(|v| v / 1e6),
            }),
        }),
        activity: Some(RecapActivity {
            tunnel_access_count: Some(RecapStat {
                range_one: Some(one.9 as f64),
                range_two: Some(two.9 as f64),
            }),
            error_count: Some(RecapStat {
                range_one: Some(one.10 as f64),
                range_two: Some(two.10 as f64),
            }),
        }),
    }))
}

async fn build_full_response(
    storage_engine: Arc<StorageEngine>,
    query_range: QueryRange,
) -> Option<ReturnedMetric> {
    let full_container_request = ContainerRuntimeRequest {
        message_type: Some(MessageType::FullMetrics(
            crate::grpc::v1::metrics::GetFullMetrics {},
        )),
        time_query: None,
    };

    let (cpu, partition, memory, network, system, speedtest, process, containers, errors, tunnel) = tokio::join!(
        build_cpu_response(storage_engine.clone(), query_range),
        build_partition_response(storage_engine.clone(), query_range),
        build_memory_response(storage_engine.clone(), query_range),
        build_network_response(storage_engine.clone(), query_range),
        build_system_response(storage_engine.clone(), query_range),
        build_speedtest_response(storage_engine.clone(), query_range),
        build_process_response(storage_engine.clone(), query_range),
        build_container_runtime_response(
            storage_engine.clone(),
            query_range,
            full_container_request
        ),
        build_error_stats_response(storage_engine.clone(), query_range),
        build_tunnel_access_log_response(storage_engine.clone(), query_range),
    );

    let mut full = crate::grpc::v1::FullResponse::default();
    for built in [
        cpu, partition, memory, network, system, speedtest, process, containers, errors, tunnel,
    ] {
        match built {
            Some(ReturnedMetric::CpuResponse(r)) => full.cpu_response = Some(r),
            Some(ReturnedMetric::PartitionResponse(r)) => full.partition_response = Some(r),
            Some(ReturnedMetric::MemoryResponse(r)) => full.memory_response = Some(r),
            Some(ReturnedMetric::NetworkResponse(r)) => full.network_response = Some(r),
            Some(ReturnedMetric::SystemResponse(r)) => full.system_response = Some(r),
            Some(ReturnedMetric::SpeedtestResponse(r)) => full.speedtest_response = Some(r),
            Some(ReturnedMetric::ProcessResponse(r)) => full.process_response = Some(r),
            Some(ReturnedMetric::ContainerRuntimeResponse(r)) => {
                full.container_runtime_response = Some(r)
            }
            Some(ReturnedMetric::ErrorStatsResponse(r)) => full.error_stats_response = Some(r),
            Some(ReturnedMetric::TunnelAccessLogResponse(r)) => {
                full.tunnel_access_log_response = Some(r)
            }
            Some(ReturnedMetric::RecapResponse(_)) => {
                log::warn!("recap response in full metrics, ignoring")
            }
            Some(ReturnedMetric::FullResponse(_)) => {
                log::warn!("nested full response in full metrics, ignoring")
            }
            Some(ReturnedMetric::ApplicationResponse(_)) => {
                log::warn!("application response in full metrics, ignoring")
            }
            Some(ReturnedMetric::SetApplicationMaintenanceResponse(_)) => {
                log::warn!("maintenance response in full metrics, ignoring")
            }
            None => {}
        }
    }

    Some(ReturnedMetric::FullResponse(full))
}

async fn build_tunnel_access_log_response(
    storage_engine: Arc<StorageEngine>,
    query_range: QueryRange,
) -> Option<ReturnedMetric> {
    let rows = match query_range {
        QueryRange::Between(start, end) => {
            storage_engine
                .get_tunnel_access_log_between(start, end)
                .await
        }
        QueryRange::LastN(n) => storage_engine.get_tunnel_access_log_latest(n).await,
    };

    let items = match rows {
        Ok(rows) => rows
            .into_iter()
            .map(metrics_mapping::tunnel_access_log_metrics)
            .collect(),
        Err(e) => {
            log::error!("failed to build tunnel access log response: {e}");
            return None;
        }
    };

    Some(ReturnedMetric::TunnelAccessLogResponse(
        crate::grpc::v1::metrics::TunnelAccessLogResponse { items },
    ))
}

async fn build_container_runtime_response(
    storage_engine: Arc<StorageEngine>,
    query_range: QueryRange,
    request: ContainerRuntimeRequest,
) -> Option<ReturnedMetric> {
    let rows = match query_range {
        QueryRange::Between(start, end) => {
            storage_engine
                .get_container_runtime_stats_between(start, end)
                .await
        }
        QueryRange::LastN(n) => storage_engine.get_container_runtime_stats_latest(n).await,
    };

    let metrics = match rows {
        Ok(rows) => rows
            .into_iter()
            .map(metrics_mapping::container_runtime_stats),
        Err(e) => {
            log::error!("failed to build container runtime response: {e}");
            return None;
        }
    };

    let container_id = match request.message_type {
        Some(MessageType::OneContainerMetrics(one)) => Some(one.container_id),
        _ => None,
    };

    let response = match container_id {
        Some(id) => container_runtime_response::Response::ContainerMetricsList(
            crate::grpc::v1::metrics::ContainerMetricsList {
                container_metrics: metrics
                    .flat_map(|metric| metric.containers)
                    .filter(|container| container.container_id == id)
                    .collect(),
            },
        ),
        None => container_runtime_response::Response::ContainerRuntimeMetricsList(
            crate::grpc::v1::metrics::ContainerRuntimeMetricsList {
                items: metrics.collect(),
            },
        ),
    };

    Some(ReturnedMetric::ContainerRuntimeResponse(
        crate::grpc::v1::metrics::ContainerRuntimeResponse {
            response: Some(response),
        },
    ))
}

async fn build_error_stats_response(
    storage_engine: Arc<StorageEngine>,
    query_range: QueryRange,
) -> Option<ReturnedMetric> {
    let rows = match query_range {
        QueryRange::Between(start, end) => storage_engine.get_error_stats_between(start, end).await,
        QueryRange::LastN(n) => storage_engine.get_error_stats_latest(n).await,
    };

    let items = match rows {
        Ok(rows) => rows
            .into_iter()
            .map(metrics_mapping::error_stats_metrics)
            .collect(),
        Err(e) => {
            log::error!("failed to build error stats response: {e}");
            return None;
        }
    };

    Some(ReturnedMetric::ErrorStatsResponse(
        crate::grpc::v1::metrics::ErrorStatsResponse { items },
    ))
}

async fn build_system_response(
    storage_engine: Arc<StorageEngine>,
    query_range: QueryRange,
) -> Option<ReturnedMetric> {
    let rows = match query_range {
        QueryRange::Between(start, end) => {
            storage_engine.get_system_stats_between(start, end).await
        }
        QueryRange::LastN(n) => storage_engine.get_system_stats_latest(n).await,
    };

    let items = match rows {
        Ok(rows) => rows
            .into_iter()
            .map(metrics_mapping::system_metrics)
            .collect(),
        Err(e) => {
            log::error!("failed to build system response: {e}");
            return None;
        }
    };

    Some(ReturnedMetric::SystemResponse(
        crate::grpc::v1::metrics::SystemResponse { items },
    ))
}

//built from the config rather than the db, so an application without any check yet still
//shows up as unknown and removed applications disappear
async fn build_application_response(
    storage_engine: Arc<StorageEngine>,
    application_monitoring: Option<Arc<ApplicationMonitoring>>,
    request: ApplicationRequest,
) -> Option<ReturnedMetric> {
    let Some(application_monitoring) = application_monitoring else {
        return Some(ReturnedMetric::ApplicationResponse(
            ApplicationResponse::default(),
        ));
    };

    let history_count = match request.history_count {
        0 => DEFAULT_APPLICATION_HISTORY_COUNT,
        n => n,
    };
    let window_secs = match request.availability_window_secs {
        n if n > 0 => n,
        _ => DEFAULT_AVAILABILITY_WINDOW_SECS,
    };
    let end = Utc::now();
    let start = end - Duration::seconds(window_secs);

    let items = futures::future::join_all(application_monitoring.config.applications().iter().map(
        |application| {
            build_application(
                &storage_engine,
                &application_monitoring,
                application,
                history_count,
                start,
                end,
            )
        },
    ))
    .await;

    Some(ReturnedMetric::ApplicationResponse(ApplicationResponse {
        items,
    }))
}

//answers with the application after the change so the frontend can render the actual state
async fn set_application_maintenance(
    storage_engine: Arc<StorageEngine>,
    application_monitoring: Option<Arc<ApplicationMonitoring>>,
    request: SetApplicationMaintenanceRequest,
) -> Option<ReturnedMetric> {
    let Some(application_monitoring) = application_monitoring else {
        log::warn!(
            target: LogTarget::ApplicationMonitoring.as_str(),
            "maintenance requested for {} but no applications are configured",
            request.slug
        );
        return None;
    };
    let Some(application) = application_monitoring.config.application(&request.slug) else {
        log::warn!(
            target: LogTarget::ApplicationMonitoring.as_str(),
            "maintenance requested for unknown application {}",
            request.slug
        );
        return None;
    };

    if let Err(e) = application_monitoring
        .maintenance
        .set(&application.slug, request.active)
        .await
    {
        log::error!(
            target: LogTarget::ApplicationMonitoring.as_str(),
            "[{}] changing maintenance failed: {e}",
            application.slug
        );
        return None;
    }
    log::info!(
        target: LogTarget::ApplicationMonitoring.as_str(),
        "[{}] maintenance {}",
        application.slug,
        if request.active { "started" } else { "ended" }
    );

    let end = Utc::now();
    let start = end - Duration::seconds(DEFAULT_AVAILABILITY_WINDOW_SECS);
    let application = build_application(
        &storage_engine,
        &application_monitoring,
        application,
        DEFAULT_APPLICATION_HISTORY_COUNT,
        start,
        end,
    )
    .await;

    Some(ReturnedMetric::SetApplicationMaintenanceResponse(
        SetApplicationMaintenanceResponse {
            application: Some(application),
        },
    ))
}

async fn build_application(
    storage_engine: &StorageEngine,
    application_monitoring: &ApplicationMonitoring,
    application: &Application,
    history_count: u32,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> crate::grpc::v1::metrics::Application {
    let interval_secs = application.interval_secs(application_monitoring.config.defaults());
    let maintenance_started_at = application_monitoring
        .maintenance
        .started_at(&application.slug);
    let (checks, availability) = tokio::join!(
        storage_engine.get_application_checks_latest(&application.slug, history_count as u64),
        storage_engine.application_availability_percent(&application.slug, start, end),
    );

    let checks: Vec<ApplicationCheck> = match checks {
        Ok(rows) => rows
            .into_iter()
            .map(metrics_mapping::application_check)
            .collect(),
        Err(e) => {
            log::error!(
                "failed to load checks of application {}: {e}",
                application.slug
            );
            Vec::new()
        }
    };
    let availability_percent = availability.unwrap_or_else(|e| {
        log::error!(
            "failed to compute availability of application {}: {e}",
            application.slug
        );
        None
    });

    let next_check_at = checks
        .last()
        .and_then(|check| check.checked_at)
        .map(|checked_at| prost_types::Timestamp {
            seconds: checked_at.seconds + interval_secs as i64,
            nanos: checked_at.nanos,
        });

    crate::grpc::v1::metrics::Application {
        slug: application.slug.clone(),
        name: application.name.clone(),
        target: application.target(),
        interval_secs,
        availability_percent,
        status: application_status(maintenance_started_at.is_some(), &checks).into(),
        under_maintenance: maintenance_started_at.is_some(),
        checks,
        next_check_at,
        maintenance_started_at: maintenance_started_at.map(|started_at| prost_types::Timestamp {
            seconds: started_at.timestamp(),
            nanos: started_at.timestamp_subsec_nanos() as i32,
        }),
    }
}

fn application_status(under_maintenance: bool, checks: &[ApplicationCheck]) -> ApplicationStatus {
    if under_maintenance {
        return ApplicationStatus::Maintenance;
    }
    let newest = checks
        .iter()
        .rev()
        .map(|check| check.result())
        .find(|result| *result != CheckResult::Maintenance);
    match newest {
        Some(CheckResult::Up | CheckResult::Pending) => ApplicationStatus::Online,
        Some(CheckResult::Down) => ApplicationStatus::Offline,
        Some(CheckResult::Maintenance | CheckResult::Unspecified) | None => {
            ApplicationStatus::Unknown
        }
    }
}

async fn build_speedtest_response(
    storage_engine: Arc<StorageEngine>,
    query_range: QueryRange,
) -> Option<ReturnedMetric> {
    let rows = match query_range {
        QueryRange::Between(start, end) => {
            storage_engine.get_speedtest_stats_between(start, end).await
        }
        QueryRange::LastN(n) => storage_engine.get_speedtest_stats_latest(n).await,
    };

    let items = match rows {
        Ok(rows) => rows
            .into_iter()
            .map(metrics_mapping::speedtest_metrics)
            .collect(),
        Err(e) => {
            log::error!("failed to build speedtest response: {e}");
            return None;
        }
    };

    Some(ReturnedMetric::SpeedtestResponse(
        crate::grpc::v1::metrics::SpeedtestResponse { items },
    ))
}

async fn build_process_response(
    storage_engine: Arc<StorageEngine>,
    query_range: QueryRange,
) -> Option<ReturnedMetric> {
    let rows = match query_range {
        QueryRange::Between(start, end) => {
            storage_engine.get_processes_stats_between(start, end).await
        }
        QueryRange::LastN(n) => storage_engine.get_processes_stats_latest(n).await,
    };

    let items = match rows {
        Ok(rows) => rows
            .into_iter()
            .map(metrics_mapping::processes_stats)
            .collect(),
        Err(e) => {
            log::error!("failed to build process response: {e}");
            return None;
        }
    };

    Some(ReturnedMetric::ProcessResponse(
        crate::grpc::v1::metrics::ProcessResponse { items },
    ))
}

async fn build_network_response(
    storage_engine: Arc<StorageEngine>,
    query_range: QueryRange,
) -> Option<ReturnedMetric> {
    let rows = match query_range {
        QueryRange::Between(start, end) => {
            storage_engine.get_network_stats_between(start, end).await
        }
        QueryRange::LastN(n) => storage_engine.get_network_stats_latest(n).await,
    };

    let items = match rows {
        Ok(rows) => rows
            .into_iter()
            .map(metrics_mapping::network_metrics)
            .collect(),
        Err(e) => {
            log::error!("failed to build network response: {e}");
            return None;
        }
    };

    Some(ReturnedMetric::NetworkResponse(
        crate::grpc::v1::metrics::NetworkResponse { items },
    ))
}

async fn build_memory_response(
    storage_engine: Arc<StorageEngine>,
    query_range: QueryRange,
) -> Option<ReturnedMetric> {
    let rows = match query_range {
        QueryRange::Between(start, end) => {
            storage_engine.get_memory_stats_between(start, end).await
        }
        QueryRange::LastN(n) => storage_engine.get_memory_stats_latest(n).await,
    };

    let items = match rows {
        Ok(rows) => rows
            .into_iter()
            .map(metrics_mapping::memory_metrics)
            .collect(),
        Err(e) => {
            log::error!("failed to build memory response: {e}");
            return None;
        }
    };

    Some(ReturnedMetric::MemoryResponse(
        crate::grpc::v1::metrics::MemoryResponse { items },
    ))
}

async fn build_partition_response(
    storage_engine: Arc<StorageEngine>,
    query_range: QueryRange,
) -> Option<ReturnedMetric> {
    let rows = match query_range {
        QueryRange::Between(start, end) => {
            storage_engine.get_partition_stats_between(start, end).await
        }
        QueryRange::LastN(n) => storage_engine.get_partition_stats_latest(n).await,
    };

    let items = match rows {
        Ok(rows) => rows
            .into_iter()
            .map(metrics_mapping::partition_entry)
            .collect(),
        Err(e) => {
            log::error!("failed to build partition response: {e}");
            return None;
        }
    };

    Some(ReturnedMetric::PartitionResponse(
        crate::grpc::v1::metrics::PartitionResponse { items },
    ))
}

async fn build_cpu_response(
    storage_engine: Arc<StorageEngine>,
    query_range: QueryRange,
) -> Option<ReturnedMetric> {
    let rows = match query_range {
        QueryRange::Between(start, end) => storage_engine.get_cpu_stats_between(start, end).await,
        QueryRange::LastN(n) => storage_engine.get_cpu_stats_latest(n).await,
    };

    let items = match rows {
        Ok(rows) => rows.into_iter().map(metrics_mapping::cpu_metrics).collect(),
        Err(e) => {
            log::error!("failed to build cpu response: {e}");
            return None;
        }
    };

    Some(ReturnedMetric::CpuResponse(
        crate::grpc::v1::metrics::CpuResponse { items },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application_monitoring::maintenance_registry::MaintenanceStorageEngine;
    use crate::config::applications_config::{
        ApplicationCheck as CheckConfig, ApplicationDefaults, ApplicationsConfig,
    };
    use crate::jobs::application_check_job::{
        ApplicationCheckStorageEngine, CheckResult as StoredResult,
    };
    use open_eye::collector::uptime::collector::CheckOutcome;
    use tempfile::TempDir;

    fn check(result: CheckResult) -> ApplicationCheck {
        ApplicationCheck {
            result: result.into(),
            ..Default::default()
        }
    }

    #[test]
    fn application_status_follows_newest_non_maintenance_check() {
        use CheckResult::*;
        let cases = [
            (vec![], ApplicationStatus::Unknown),
            (vec![Down, Up], ApplicationStatus::Online),
            (vec![Up, Down], ApplicationStatus::Offline),
            (vec![Up, Pending], ApplicationStatus::Online),
            (
                vec![Down, Maintenance, Maintenance],
                ApplicationStatus::Offline,
            ),
            (vec![Maintenance], ApplicationStatus::Unknown),
        ];
        for (results, expected) in cases {
            let checks: Vec<_> = results.iter().copied().map(check).collect();
            assert_eq!(application_status(false, &checks), expected, "{results:?}");
        }
        assert_eq!(
            application_status(true, &[check(Up)]),
            ApplicationStatus::Maintenance
        );
    }

    fn app(slug: &str, interval_secs: Option<u32>) -> Application {
        Application {
            name: slug.to_uppercase(),
            slug: slug.to_string(),
            check: CheckConfig::Tcp {
                host: "db.local".to_string(),
                port: 5432,
            },
            interval_secs,
            timeout_secs: None,
            retries: None,
            notify: None,
        }
    }

    #[tokio::test]
    async fn application_response_lists_every_configured_application() {
        let dir = TempDir::new().unwrap();
        let engine = Arc::new(
            StorageEngine::new(format!(
                "sqlite://{}?mode=rwc",
                dir.path().join("test.db").display()
            ))
            .connect_to_db_and_migrate()
            .await
            .unwrap(),
        );
        let checked_at = Utc::now() - Duration::seconds(10);
        engine
            .save_application_check(
                "web",
                StoredResult::Down,
                &CheckOutcome {
                    up: false,
                    latency_ms: Some(12),
                    status_code: Some(502),
                    message: "bad gateway".to_string(),
                    checked_at,
                },
            )
            .await
            .unwrap();
        let config = ApplicationsConfig {
            defaults: ApplicationDefaults {
                interval_secs: 30,
                timeout_secs: 10,
                retries: 0,
                notify: true,
            },
            applications: vec![app("web", Some(60)), app("new", None)],
        };
        let monitoring = Arc::new(
            ApplicationMonitoring::load(config, engine.clone())
                .await
                .unwrap(),
        );

        let Some(ReturnedMetric::ApplicationResponse(response)) = build_application_response(
            engine.clone(),
            Some(monitoring),
            ApplicationRequest::default(),
        )
        .await
        else {
            panic!("expected an application response");
        };

        let [web, new] = response.items.as_slice() else {
            panic!("expected two applications, got {:?}", response.items);
        };
        assert_eq!(web.status(), ApplicationStatus::Offline);
        assert_eq!(web.target, "db.local:5432");
        assert_eq!(web.interval_secs, 60);
        assert_eq!(web.availability_percent, Some(0.0));
        assert_eq!(web.checks.len(), 1);
        assert_eq!(web.checks[0].status_code, Some(502));
        assert_eq!(
            web.next_check_at.unwrap().seconds,
            checked_at.timestamp() + 60
        );

        assert_eq!(new.status(), ApplicationStatus::Unknown);
        assert_eq!(new.interval_secs, 30);
        assert_eq!(new.availability_percent, None);
        assert!(new.checks.is_empty());
        assert!(new.next_check_at.is_none());

        engine.close().await.unwrap();
    }

    #[tokio::test]
    async fn set_application_maintenance_toggles_and_reports_state() {
        let dir = TempDir::new().unwrap();
        let engine = Arc::new(
            StorageEngine::new(format!(
                "sqlite://{}?mode=rwc",
                dir.path().join("test.db").display()
            ))
            .connect_to_db_and_migrate()
            .await
            .unwrap(),
        );
        let config = ApplicationsConfig {
            defaults: ApplicationDefaults {
                interval_secs: 30,
                timeout_secs: 10,
                retries: 0,
                notify: true,
            },
            applications: vec![app("web", None)],
        };
        let monitoring = Arc::new(
            ApplicationMonitoring::load(config, engine.clone())
                .await
                .unwrap(),
        );
        let request = |slug: &str, active: bool| SetApplicationMaintenanceRequest {
            slug: slug.to_string(),
            active,
        };

        let Some(ReturnedMetric::SetApplicationMaintenanceResponse(response)) =
            set_application_maintenance(
                engine.clone(),
                Some(monitoring.clone()),
                request("web", true),
            )
            .await
        else {
            panic!("expected a maintenance response");
        };
        let web = response.application.unwrap();
        assert!(web.under_maintenance);
        assert_eq!(web.status(), ApplicationStatus::Maintenance);
        assert!(web.maintenance_started_at.is_some());

        let Some(ReturnedMetric::SetApplicationMaintenanceResponse(response)) =
            set_application_maintenance(
                engine.clone(),
                Some(monitoring.clone()),
                request("web", false),
            )
            .await
        else {
            panic!("expected a maintenance response");
        };
        let web = response.application.unwrap();
        assert!(!web.under_maintenance);
        assert_eq!(web.status(), ApplicationStatus::Unknown);
        assert!(web.maintenance_started_at.is_none());

        assert!(
            set_application_maintenance(engine.clone(), Some(monitoring), request("nope", true))
                .await
                .is_none()
        );
        assert!(
            set_application_maintenance(engine.clone(), None, request("web", true))
                .await
                .is_none()
        );
        engine.close().await.unwrap();
    }

    #[tokio::test]
    async fn loading_ends_maintenance_of_removed_applications() {
        let dir = TempDir::new().unwrap();
        let engine = Arc::new(
            StorageEngine::new(format!(
                "sqlite://{}?mode=rwc",
                dir.path().join("test.db").display()
            ))
            .connect_to_db_and_migrate()
            .await
            .unwrap(),
        );
        engine.start_maintenance("web", Utc::now()).await.unwrap();
        engine.start_maintenance("gone", Utc::now()).await.unwrap();
        let config = ApplicationsConfig {
            defaults: ApplicationDefaults {
                interval_secs: 30,
                timeout_secs: 10,
                retries: 0,
                notify: true,
            },
            applications: vec![app("web", None)],
        };

        let monitoring = ApplicationMonitoring::load(config, engine.clone())
            .await
            .unwrap();

        assert_eq!(
            monitoring.maintenance.active_slugs(),
            vec!["web".to_string()]
        );
        let stored = engine.load_maintenance().await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].0, "web");
        engine.close().await.unwrap();
    }

    #[tokio::test]
    async fn application_response_is_empty_without_config() {
        let dir = TempDir::new().unwrap();
        let engine = Arc::new(
            StorageEngine::new(format!(
                "sqlite://{}?mode=rwc",
                dir.path().join("test.db").display()
            ))
            .connect_to_db_and_migrate()
            .await
            .unwrap(),
        );

        let response =
            build_application_response(engine.clone(), None, ApplicationRequest::default()).await;

        assert!(matches!(
            response,
            Some(ReturnedMetric::ApplicationResponse(r)) if r.items.is_empty()
        ));
        engine.close().await.unwrap();
    }
}
