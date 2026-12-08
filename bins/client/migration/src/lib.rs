pub use sea_orm_migration::prelude::*;

mod m20260712_221402_cpu_stats;
mod m20260713_143522_container_runtime_stats;
mod m20260713_143538_partition_stats;
mod m20260713_143549_memory_stats;
mod m20260713_143558_network_stats;
mod m20260713_143612_process_stats;
mod m20260713_143619_speedtest_stats;
mod m20260713_143634_system_stats;
mod m20260813_115107_tunnel_access_log;
mod m20260813_115239_errors;
mod m20261206_150000_application_checks;
mod m20261208_144300_application_maintenance;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20260712_221402_cpu_stats::Migration),
            Box::new(m20260713_143522_container_runtime_stats::Migration),
            Box::new(m20260713_143538_partition_stats::Migration),
            Box::new(m20260713_143549_memory_stats::Migration),
            Box::new(m20260713_143558_network_stats::Migration),
            Box::new(m20260713_143612_process_stats::Migration),
            Box::new(m20260713_143619_speedtest_stats::Migration),
            Box::new(m20260713_143634_system_stats::Migration),
            Box::new(m20260813_115107_tunnel_access_log::Migration),
            Box::new(m20260813_115239_errors::Migration),
            Box::new(m20261206_150000_application_checks::Migration),
            Box::new(m20261208_144300_application_maintenance::Migration),
        ]
    }
}
