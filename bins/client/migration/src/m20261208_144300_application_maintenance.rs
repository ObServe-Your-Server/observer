use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::{string, timestamp_with_time_zone};

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20261208_144300_application_maintenance"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(ApplicationMaintenance::Table)
                    .if_not_exists()
                    .col(string(ApplicationMaintenance::Slug).primary_key())
                    .col(timestamp_with_time_zone(ApplicationMaintenance::StartedAt))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(ApplicationMaintenance::Table)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum ApplicationMaintenance {
    Table,
    Slug,
    StartedAt,
}
