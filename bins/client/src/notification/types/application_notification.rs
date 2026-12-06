use crate::config::config_parts::notification_config::NotificationConfig;
use crate::notification::notification::Notification;
use crate::notification::reporting::notification_delivery_mode::NotificationDeliveryMode;
use crate::notification::reporting::notification_usage_type::NotificationUsageType;
use crate::notification::reporting::reporter::Reporter;

/// DOWN / UP of a monitored application. The check job already decides when a state changed,
/// so the manager delivers it without its own repetition logic.
#[derive(Clone)]
pub struct ApplicationNotification {
    pub title: String,
    pub body: String,
}

impl Notification for ApplicationNotification {
    fn reporter(&self) -> &Reporter {
        &Reporter::Application
    }

    fn should_deliver_based_on_ruleset(
        &self,
        _notification_config: &NotificationConfig,
    ) -> NotificationDeliveryMode {
        NotificationDeliveryMode::AlwaysDeliver
    }

    fn notification_usage_type(
        &self,
        _notification_config: &NotificationConfig,
    ) -> NotificationUsageType {
        NotificationUsageType::NormaleState
    }

    fn title(&self) -> &str {
        &self.title
    }

    fn body(&self) -> &str {
        &self.body
    }

    fn boxed_self(&self) -> Box<dyn Notification> {
        Box::new(self.clone())
    }
}
