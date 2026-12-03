//! Фоновые задачи Helpdesk.

use crate::{HelpdeskState, files};
use pult_core::{ApiResult, Core, JobDefinition};
use uuid::Uuid;

pub const AUTO_CLOSE: &str = "helpdesk.auto_close";
pub const ORPHANS: &str = "helpdesk.orphans";
pub const FILES_GC: &str = "helpdesk.files_gc";
pub const SLA: &str = "helpdesk.sla";
pub const WAITING: &str = "helpdesk.waiting";
pub const RECURRING: &str = "helpdesk.recurring";
pub const WEEKLY_REPORT: &str = "helpdesk.weekly_report";
pub use crate::hr::JOB as HR_EVENTS;
pub use crate::integrations::WEBHOOK_JOB as WEBHOOK;
pub use crate::inventory::SYNC_JOB as NETBOX;
pub use crate::reconcile::JOB as RECONCILE;
pub use crate::robot::{JOB as ACCESS_ROBOT, WEBHOOK_JOB as ACCESS_WEBHOOK};
pub use crate::scenario::{JOB as SCENARIO, STEP_JOB as SCENARIO_STEP};
pub use crate::triggers::JOB as TRIGGERS;

pub fn definitions() -> Vec<JobDefinition> {
    vec![
        JobDefinition { name: AUTO_CLOSE, schedule: Some("*/10 * * * *") },
        JobDefinition { name: ORPHANS, schedule: Some("* * * * *") },
        JobDefinition { name: FILES_GC, schedule: Some("23 4 * * *") },
        JobDefinition { name: SLA, schedule: Some("* * * * *") },
        JobDefinition { name: WAITING, schedule: Some("17 * * * *") },
        JobDefinition { name: RECURRING, schedule: Some("* * * * *") },
        JobDefinition { name: WEEKLY_REPORT, schedule: Some("0 8 * * 1") },
        JobDefinition { name: WEBHOOK, schedule: None },
        JobDefinition { name: NETBOX, schedule: Some("41 3 * * *") },
        // Робот исполнения: очередь, сроки временного доступа; ещё и сразу после постановки шага.
        JobDefinition { name: ACCESS_ROBOT, schedule: Some("* * * * *") },
        JobDefinition { name: ACCESS_WEBHOOK, schedule: None },
        // Сценарии: ожидания и очередь шагов; каждый шаг — своя задача.
        JobDefinition { name: SCENARIO, schedule: Some("* * * * *") },
        JobDefinition { name: SCENARIO_STEP, schedule: None },
        // События AD — после очередной синхронизации (она раз в 5 минут); сверка доступа — ночью.
        JobDefinition { name: TRIGGERS, schedule: Some("7-59/15 * * * *") },
        JobDefinition { name: RECONCILE, schedule: Some("37 4 * * *") },
        // Кадровые события — сразу после приёма; по расписанию — связи новых сотрудников и очистка журнала.
        JobDefinition { name: HR_EVENTS, schedule: Some("3-59/10 * * * *") },
    ]
}

/// Файлы, загруженные, но так и не прикреплённые за сутки (ни к заявке, ни к статье базы знаний).
pub async fn files_gc(core: &Core, st: &HelpdeskState) -> ApiResult<usize> {
    let gone: Vec<(Uuid, String)> = sqlx::query_as(
        "DELETE FROM files f WHERE f.created_at < now() - interval '1 day'
            AND NOT EXISTS (SELECT 1 FROM ticket_attachments a WHERE a.file_id = f.id)
            AND NOT EXISTS (SELECT 1 FROM kb_attachments k WHERE k.file_id = f.id)
         RETURNING f.id, f.sha256",
    )
    .fetch_all(&core.db)
    .await?;
    for (_, sha) in &gone {
        // Под той же блокировкой, что загрузка (`files::store`): одинаковый файл, загружаемый прямо сейчас,
        // либо уже в `files`, либо запишет содержимое заново после нас.
        let mut tx = core.db.begin().await?;
        files::lock_content(&mut tx, sha).await?;
        let used: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM files WHERE sha256 = $1)")
            .bind(sha)
            .fetch_one(&mut *tx)
            .await?;
        if !used {
            let _ = tokio::fs::remove_file(files::path_of(st, sha)).await;
        }
        tx.commit().await?;
    }
    Ok(gone.len())
}
