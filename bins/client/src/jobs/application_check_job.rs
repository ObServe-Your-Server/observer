use crate::application_monitoring::maintenance_registry::MaintenanceRegistry;
use crate::config::applications_config::{Application, ApplicationCheck, ApplicationDefaults};
use crate::jobs::job::JobTrait;
use crate::logging::LogTarget;
use crate::notification::notification_manager::NotificationSender;
use crate::notification::types::application_notification::ApplicationNotification;
use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use open_eye::collector::uptime::collector::{CheckOutcome, check_http, check_tcp};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const MAINTENANCE_MESSAGE: &str = "Under maintenance";

#[async_trait]
pub trait ApplicationCheckStorageEngine: Send + Sync {
    async fn save_application_check(
        &self,
        slug: &str,
        result: CheckResult,
        outcome: &CheckOutcome,
    ) -> Result<()>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckResult {
    Up,
    Pending,
    Down,
    Maintenance,
}

impl CheckResult {
    pub fn as_str(&self) -> &'static str {
        match self {
            CheckResult::Up => "up",
            CheckResult::Pending => "pending",
            CheckResult::Down => "down",
            CheckResult::Maintenance => "maintenance",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Confirmed {
    Unknown,
    Up,
    Down { since: DateTime<Utc> },
}

#[derive(Debug, PartialEq, Eq)]
enum Alert {
    Down,
    Recovered { down_since: DateTime<Utc> },
}

#[derive(Debug)]
struct State {
    confirmed: Confirmed,
    consecutive_failures: u32,
}

impl State {
    fn new() -> State {
        State {
            confirmed: Confirmed::Unknown,
            consecutive_failures: 0,
        }
    }

    fn apply(&mut self, outcome: &CheckOutcome, retries: u32) -> (CheckResult, Option<Alert>) {
        if outcome.up {
            let alert = match self.confirmed {
                Confirmed::Down { since } => Some(Alert::Recovered { down_since: since }),
                _ => None,
            };
            self.confirmed = Confirmed::Up;
            self.consecutive_failures = 0;
            return (CheckResult::Up, alert);
        }

        if matches!(self.confirmed, Confirmed::Down { .. }) {
            return (CheckResult::Down, None);
        }

        self.consecutive_failures += 1;
        if self.consecutive_failures <= retries {
            return (CheckResult::Pending, None);
        }

        self.confirmed = Confirmed::Down {
            since: outcome.checked_at,
        };
        (CheckResult::Down, Some(Alert::Down))
    }

    fn reset(&mut self) {
        self.confirmed = Confirmed::Unknown;
        self.consecutive_failures = 0;
    }
}

pub struct ApplicationCheckJob {
    application: Application,
    timeout: Duration,
    retries: u32,
    notify: bool,
    storage_engine: Arc<dyn ApplicationCheckStorageEngine>,
    notification_sender: Arc<dyn NotificationSender>,
    state: Mutex<State>,
    maintenance: Arc<MaintenanceRegistry>,
}

impl ApplicationCheckJob {
    pub fn new(
        application: Application,
        defaults: &ApplicationDefaults,
        storage_engine: Arc<dyn ApplicationCheckStorageEngine>,
        notification_sender: Arc<dyn NotificationSender>,
        maintenance: Arc<MaintenanceRegistry>,
    ) -> ApplicationCheckJob {
        ApplicationCheckJob {
            timeout: Duration::from_secs(
                application.timeout_secs.unwrap_or(defaults.timeout_secs) as u64
            ),
            retries: application.retries.unwrap_or(defaults.retries),
            notify: application.notify.unwrap_or(defaults.notify),
            application,
            storage_engine,
            notification_sender,
            state: Mutex::new(State::new()),
            maintenance,
        }
    }

    async fn probe(&self) -> CheckOutcome {
        match &self.application.check {
            ApplicationCheck::Tcp { host, port } => check_tcp(host, *port, self.timeout).await,
            ApplicationCheck::Http { .. } => {
                let probe = self
                    .application
                    .check
                    .http_probe()
                    .expect("http checks always yield a probe");
                check_http(&probe, self.timeout).await
            }
        }
    }

    async fn handle(&self, outcome: CheckOutcome) {
        let (result, alert) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if self.maintenance.is_active(&self.application.slug) {
                state.reset();
                (CheckResult::Maintenance, None)
            } else {
                state.apply(&outcome, self.retries)
            }
        };

        if let Err(e) = self
            .storage_engine
            .save_application_check(&self.application.slug, result, &outcome)
            .await
        {
            log::error!(
                target: LogTarget::ApplicationMonitoring.as_str(),
                "[{}] saving check failed: {e}",
                self.application.slug
            );
        }

        let Some(alert) = alert else { return };
        if !self.notify {
            return;
        }

        let notification = self.notification_for(alert, &outcome);
        if let Err(e) = self
            .notification_sender
            .suggest_notification(&notification)
            .await
        {
            log::error!(
                target: LogTarget::ApplicationMonitoring.as_str(),
                "[{}] sending notification failed: {e}",
                self.application.slug
            );
        }
    }

    fn notification_for(&self, alert: Alert, outcome: &CheckOutcome) -> ApplicationNotification {
        let name = self.application.name.to_uppercase();
        match alert {
            Alert::Down => ApplicationNotification {
                title: format!("{name} DOWN"),
                body: format!("{}: {}", self.application.target(), outcome.message),
            },
            Alert::Recovered { down_since } => {
                let secs = (outcome.checked_at - down_since).num_seconds().max(0);
                ApplicationNotification {
                    title: format!("{name} UP"),
                    body: format!(
                        "{} is reachable again after {}m {}s",
                        self.application.target(),
                        secs / 60,
                        secs % 60
                    ),
                }
            }
        }
    }
}

#[async_trait]
impl JobTrait for ApplicationCheckJob {
    async fn run(&self) -> Result<()> {
        let outcome = if self.maintenance.is_active(&self.application.slug) {
            CheckOutcome {
                up: false,
                latency_ms: None,
                status_code: None,
                message: MAINTENANCE_MESSAGE.to_string(),
                checked_at: Utc::now(),
            }
        } else {
            self.probe().await
        };
        self.handle(outcome).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application_monitoring::maintenance_registry::MaintenanceStorageEngine;
    use crate::notification::notification::Notification;
    use anyhow::anyhow;

    #[derive(Default)]
    struct FakeStorage {
        saved: Mutex<Vec<CheckResult>>,
        messages: Mutex<Vec<String>>,
        fail: bool,
    }

    #[async_trait]
    impl ApplicationCheckStorageEngine for FakeStorage {
        async fn save_application_check(
            &self,
            _slug: &str,
            result: CheckResult,
            outcome: &CheckOutcome,
        ) -> Result<()> {
            if self.fail {
                return Err(anyhow!("db gone"));
            }
            self.saved.lock().unwrap().push(result);
            self.messages.lock().unwrap().push(outcome.message.clone());
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeSender {
        titles: Mutex<Vec<String>>,
        fail: bool,
    }

    #[async_trait]
    impl NotificationSender for FakeSender {
        async fn suggest_notification(&self, notification: &dyn Notification) -> Result<()> {
            if self.fail {
                return Err(anyhow!("push failed"));
            }
            self.titles
                .lock()
                .unwrap()
                .push(notification.title().to_string());
            Ok(())
        }
    }

    struct NoopMaintenanceStorage;

    #[async_trait]
    impl MaintenanceStorageEngine for NoopMaintenanceStorage {
        async fn load_maintenance(&self) -> Result<Vec<(String, DateTime<Utc>)>> {
            Ok(Vec::new())
        }

        async fn start_maintenance(&self, _slug: &str, _started_at: DateTime<Utc>) -> Result<()> {
            Ok(())
        }

        async fn end_maintenance(&self, _slug: &str) -> Result<()> {
            Ok(())
        }
    }

    async fn job(
        retries: u32,
        notify: bool,
        storage: Arc<FakeStorage>,
        sender: Arc<FakeSender>,
    ) -> ApplicationCheckJob {
        let application = Application {
            name: "web".to_string(),
            slug: "web".to_string(),
            check: ApplicationCheck::Tcp {
                host: "127.0.0.1".to_string(),
                port: 1,
            },
            interval_secs: None,
            timeout_secs: None,
            retries: Some(retries),
            notify: Some(notify),
        };
        let defaults = ApplicationDefaults {
            interval_secs: 30,
            timeout_secs: 10,
            retries: 0,
            notify: true,
        };
        let maintenance = Arc::new(
            MaintenanceRegistry::load(Arc::new(NoopMaintenanceStorage))
                .await
                .unwrap(),
        );
        ApplicationCheckJob::new(application, &defaults, storage, sender, maintenance)
    }

    fn outcome(up: bool) -> CheckOutcome {
        CheckOutcome {
            up,
            latency_ms: None,
            status_code: None,
            message: String::new(),
            checked_at: Utc::now(),
        }
    }

    async fn feed(job: &ApplicationCheckJob, ups: &[bool]) {
        for &up in ups {
            job.handle(outcome(up)).await;
        }
    }

    #[tokio::test]
    async fn retries_report_pending_before_down() {
        let storage = Arc::new(FakeStorage::default());
        let sender = Arc::new(FakeSender::default());
        let job = job(2, true, storage.clone(), sender.clone()).await;

        feed(&job, &[true, false, false, false, false]).await;

        use CheckResult::*;
        assert_eq!(
            *storage.saved.lock().unwrap(),
            vec![Up, Pending, Pending, Down, Down]
        );
        assert_eq!(*sender.titles.lock().unwrap(), vec!["WEB DOWN"]);
    }

    #[tokio::test]
    async fn recovery_resets_retries_and_notifies_up() {
        let storage = Arc::new(FakeStorage::default());
        let sender = Arc::new(FakeSender::default());
        let job = job(1, true, storage.clone(), sender.clone()).await;

        feed(&job, &[false, false, true, false, true]).await;

        use CheckResult::*;
        assert_eq!(
            *storage.saved.lock().unwrap(),
            vec![Pending, Down, Up, Pending, Up]
        );
        assert_eq!(*sender.titles.lock().unwrap(), vec!["WEB DOWN", "WEB UP"]);
    }

    #[tokio::test]
    async fn first_up_is_silent() {
        let storage = Arc::new(FakeStorage::default());
        let sender = Arc::new(FakeSender::default());
        let job = job(0, true, storage, sender.clone()).await;

        feed(&job, &[true, true]).await;

        assert!(sender.titles.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn notify_off_still_stores_checks() {
        let storage = Arc::new(FakeStorage::default());
        let sender = Arc::new(FakeSender::default());
        let job = job(0, false, storage.clone(), sender.clone()).await;

        feed(&job, &[false, true]).await;

        assert_eq!(storage.saved.lock().unwrap().len(), 2);
        assert!(sender.titles.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_succeeds_when_storage_and_notifications_fail() {
        let storage = Arc::new(FakeStorage {
            fail: true,
            ..Default::default()
        });
        let sender = Arc::new(FakeSender {
            fail: true,
            ..Default::default()
        });
        // port 1 on localhost is closed, so this is a real failing probe
        let job = job(0, true, storage, sender).await;

        assert!(job.run().await.is_ok());
    }

    #[tokio::test]
    async fn maintenance_skips_probe_and_stays_silent() {
        let storage = Arc::new(FakeStorage::default());
        let sender = Arc::new(FakeSender::default());
        let job = job(0, true, storage.clone(), sender.clone()).await;
        job.maintenance.set("web", true).await.unwrap();

        job.run().await.unwrap();

        assert_eq!(
            *storage.saved.lock().unwrap(),
            vec![CheckResult::Maintenance]
        );
        assert_eq!(*storage.messages.lock().unwrap(), vec![MAINTENANCE_MESSAGE]);
        assert!(sender.titles.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn down_after_maintenance_alerts_again() {
        let storage = Arc::new(FakeStorage::default());
        let sender = Arc::new(FakeSender::default());
        let job = job(0, true, storage.clone(), sender.clone()).await;

        feed(&job, &[false]).await;
        job.maintenance.set("web", true).await.unwrap();
        feed(&job, &[false, true]).await;
        job.maintenance.set("web", false).await.unwrap();
        feed(&job, &[false]).await;

        use CheckResult::*;
        assert_eq!(
            *storage.saved.lock().unwrap(),
            vec![Down, Maintenance, Maintenance, Down]
        );
        assert_eq!(*sender.titles.lock().unwrap(), vec!["WEB DOWN", "WEB DOWN"]);
    }
}
