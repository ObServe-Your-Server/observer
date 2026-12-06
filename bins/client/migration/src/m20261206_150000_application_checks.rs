use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::{integer_null, pk_auto, string, text, timestamp_with_time_zone};

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20261206_150000_application_checks"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(ApplicationChecks::Table)
                    .if_not_exists()
                    .col(pk_auto(ApplicationChecks::Id))
                    .col(string(ApplicationChecks::Slug))
                    .col(string(ApplicationChecks::Result))
                    .col(integer_null(ApplicationChecks::LatencyMs))
                    .col(integer_null(ApplicationChecks::StatusCode))
                    .col(text(ApplicationChecks::Message))
                    .col(timestamp_with_time_zone(ApplicationChecks::CheckedAt))
                    .to_owned(),
            )
            .await?;

        // every read is "the latest checks of one application"
        manager
            .create_index(
                Index::create()
                    .name("idx_application_checks_slug_checked_at")
                    .table(ApplicationChecks::Table)
                    .col(ApplicationChecks::Slug)
                    .col(ApplicationChecks::CheckedAt)
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(ApplicationChecks::Table).to_owned())
            .await
    }
}

#[derive(DeriveIden)]
enum ApplicationChecks {
    Table,
    Id,
    Slug,
    Result,
    LatencyMs,
    StatusCode,
    Message,
    CheckedAt,
}
