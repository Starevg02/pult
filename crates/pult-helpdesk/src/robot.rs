//! Робот исполнения (ADR-0008, этап Р1): выдаёт и забирает доступ по запросам доступа.
//!
//! - Шаг «выдать» или «забрать» ставится в очередь: `access_requests.pending`, `dispatched_at` пусто.
//! - Задача [`JOB`] (раз в минуту и сразу после постановки) разбирает очередь:
//!   ресурс с группой AD — операция каталога от имени робота ([`ops::request_robot`]: права роли «Робот»,
//!   та же проверка области, что у людей); внешний ресурс — вебхук расширению (ADR-0005), ответ расширения —
//!   `POST /api/helpdesk/access/callback`; ручной ресурс — пункт чек-листа в заявке.
//! - «Остановить робота» замораживает очередь: начатые шаги доходят до конца, новые не начинаются.
//! - Лимит шагов в час. Временный доступ забирается сам; за день до срока — уведомление сотруднику и владельцу.
//! - Итог шага ([`complete`]) — один для всех путей: состояние запроса, история, лента заявки, уведомления.

use crate::{
    access,
    notify::{self, Ctx, Msg},
    tickets::{self, NewComment, T, Who},
};
use axum::{
    Json,
    extract::{FromRef, State},
    http::{HeaderMap, header},
};
use pult_core::{
    ApiError, ApiResult, Core, CurrentUser, Secret,
    audit::{self, Actor, Entry, Source},
    crypto::{random_token, sha256},
    l10n::{self, Lang, tr_to},
    settings::{self, SettingsGroup},
};
use pult_directory::ops::{self, Kind, NewOperation, Target};
use pult_jobs::NewJob;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use std::time::Duration;
use time::OffsetDateTime;
use utoipa::ToSchema;
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

/// Разбор очереди робота.
pub const JOB: &str = "helpdesk.access_robot";
/// Вебхук расширению внешнего ресурса.
pub const WEBHOOK_JOB: &str = "helpdesk.access_webhook";
/// Один разбор очереди за раз.
pub(crate) const LOCK: i64 = 7231010;
/// Токен ответа расширения.
pub const TOKEN_PREFIX: &str = "pult_acc_";
/// Шагов за один проход задачи.
const BATCH: usize = 50;
/// Сколько ждать ответа расширения на вебхук.
const CALLBACK_TTL_HOURS: i32 = 72;
/// Повторы отзыва по сроку: не больше стольких попыток, не чаще раза в час.
const EXPIRE_ATTEMPTS: i32 = 3;

/// Типы ресурсов, которые выдаются через группу AD.
pub const GROUP_KINDS: &[&str] = &["ad_group", "printer", "share", "application"];

/// Ресурс выдаётся операцией каталога: тип с группой и группа указана.
pub fn by_group(kind: &str, group: Option<&str>) -> bool {
    GROUP_KINDS.contains(&kind) && group.is_some()
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RobotSettings {
    /// «Робот выдаёт доступ после согласования»: шаг ставится сразу после решения владельца ресурса.
    #[serde(default)]
    pub auto_grant: bool,
    /// «Остановить робота»: очередь заморожена.
    #[serde(default)]
    pub stopped: bool,
    /// Не больше шагов (выдать или забрать, шаги сценариев с операциями AD) в час.
    #[serde(default = "default_limit")]
    pub max_per_hour: u32,
    /// Шаг сценария, который затрагивает больше объектов (групп, ресурсов), ждёт отдельного согласования.
    #[serde(default = "default_mass")]
    pub mass_threshold: u32,
}

fn default_limit() -> u32 {
    30
}

fn default_mass() -> u32 {
    10
}

impl Default for RobotSettings {
    fn default() -> Self {
        Self { auto_grant: false, stopped: false, max_per_hour: default_limit(), mass_threshold: default_mass() }
    }
}

impl SettingsGroup for RobotSettings {
    const KEY: &'static str = "access_robot";
}

/// Форма настроек робота. Остановка и запуск — отдельные действия, форма их не меняет.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct RobotSettingsInput {
    #[serde(default)]
    pub auto_grant: bool,
    #[serde(default = "default_limit")]
    pub max_per_hour: u32,
    #[serde(default = "default_mass")]
    pub mass_threshold: u32,
}

/// Шаг выдачи.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Grant,
    Revoke,
}

impl Step {
    pub fn code(self) -> &'static str {
        match self {
            Step::Grant => "grant",
            Step::Revoke => "revoke",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "grant" => Some(Step::Grant),
            "revoke" => Some(Step::Revoke),
            _ => None,
        }
    }
}

/// Ключ операции каталога → запрос доступа: `robot:<запрос>:<шаг>:<номер>` (робот)
/// или `access:<запрос>[:<прежняя операция>]` («Выполнить» инженера).
pub fn link(key: &str) -> Option<(Uuid, Step, Option<i32>)> {
    if let Some(rest) = key.strip_prefix(ops::ROBOT_KEY_PREFIX) {
        let mut it = rest.split(':');
        let id = it.next()?.parse().ok()?;
        let step = Step::parse(it.next()?)?;
        let seq = it.next()?.parse().ok()?;
        return it.next().is_none().then_some((id, step, Some(seq)));
    }
    let rest = key.strip_prefix("access:")?;
    let id = rest.split(':').next()?.parse().ok()?;
    Some((id, Step::Grant, None))
}

fn robot_key(id: Uuid, step: Step, seq: i32) -> String {
    format!("{}{id}:{}:{seq}", ops::ROBOT_KEY_PREFIX, step.code())
}

pub fn routes<S>() -> OpenApiRouter<S>
where
    S: Clone + Send + Sync + 'static,
    Core: FromRef<S>,
{
    OpenApiRouter::new()
        .routes(routes!(get_robot, put_robot))
        .routes(routes!(stop_robot))
        .routes(routes!(start_robot))
        .routes(routes!(callback))
}

// ------------------------------------------------------------------ История

/// Запись истории выдачи.
pub(crate) async fn history(
    tx: &mut Transaction<'_, Postgres>,
    req: Uuid,
    action: &str,
    by: Option<Uuid>,
    robot: bool,
    operation: Option<Uuid>,
    details: Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO access_events (request_id, action, by_user, robot, operation_id, details)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(req)
    .bind(action)
    .bind(by)
    .bind(robot)
    .bind(operation)
    .bind(details)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Поставить шаг роботу. Прежний незавершённый шаг заменяется (номер шага растёт — его итог не засчитается).
pub(crate) async fn queue(
    tx: &mut Transaction<'_, Postgres>,
    req: Uuid,
    step: Step,
    by: Option<Uuid>,
    details: Value,
) -> ApiResult<()> {
    // Пункт чек-листа заменяемого шага — не оставлять обязательным и без связи с запросом.
    let item: Option<Uuid> =
        sqlx::query_scalar("SELECT item_id FROM access_requests WHERE id = $1").bind(req).fetch_one(&mut **tx).await?;
    drop_item(tx, item, by).await?;
    let seq: i32 = sqlx::query_scalar(
        "UPDATE access_requests SET pending = $2, dispatched_at = NULL, step_seq = step_seq + 1, error = NULL,
                item_id = NULL, callback_hash = NULL, callback_secret = NULL, callback_expires_at = NULL
          WHERE id = $1 RETURNING step_seq",
    )
    .bind(req)
    .bind(step.code())
    .fetch_one(&mut **tx)
    .await?;
    let mut d = json!({"step": step.code()});
    if let (Some(o), Value::Object(extra)) = (d.as_object_mut(), details) {
        o.extend(extra);
    }
    history(tx, req, "queued", by, false, None, d).await?;
    pult_jobs::enqueue(&mut **tx, &NewJob::new(JOB, json!({})).idempotency_key(format!("access-robot:{req}:{seq}")))
        .await
        .map_err(ApiError::internal)?;
    Ok(())
}

/// Невыполненный пункт чек-листа шага — удалить (шаг заменён или сброшен); выполненный остаётся в истории.
async fn drop_item(tx: &mut Transaction<'_, Postgres>, item: Option<Uuid>, by: Option<Uuid>) -> ApiResult<()> {
    let Some(item) = item else { return Ok(()) };
    let row: Option<(Uuid, String)> = sqlx::query_as(
        "DELETE FROM ticket_checklist_items WHERE id = $1 AND done_at IS NULL RETURNING ticket_id, title",
    )
    .bind(item)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some((ticket, title)) = row {
        tickets::event(tx, ticket, by, "checklist_removed", json!(title), Value::Null).await?;
    }
    Ok(())
}

// ------------------------------------------------------------------ Настройки и кнопка «Остановить»

#[derive(Debug, Clone, Serialize, ToSchema, sqlx::FromRow)]
pub struct RobotEvent {
    pub request_id: Uuid,
    pub ticket_number: i64,
    pub resource_name: String,
    pub person_name: Option<String>,
    /// `grant`, `revoke`, `granted`, `revoked`, `failed`…
    pub action: String,
    #[schema(value_type = Object)]
    pub details: Value,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RobotStatus {
    pub settings: RobotSettings,
    /// Шаги в очереди.
    pub queued: i64,
    /// Начатые шаги: операция каталога, вебхук или пункт чек-листа.
    pub running: i64,
    /// Шагов за последний час (для лимита).
    pub last_hour: i64,
    /// Запросы с ошибкой последнего шага.
    pub failed: i64,
    /// Последние действия робота.
    pub recent: Vec<RobotEvent>,
}

fn can_view(user: &CurrentUser) -> bool {
    user.grants.has(&access::RESOURCES) || user.grants.has(&pult_directory::perm::MANAGE)
}

async fn status(core: &Core) -> ApiResult<RobotStatus> {
    let s: RobotSettings = settings::load(&core.db).await?;
    let (queued, running, failed): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE pending IS NOT NULL AND dispatched_at IS NULL),
                count(*) FILTER (WHERE dispatched_at IS NOT NULL),
                count(*) FILTER (WHERE pending IS NULL AND error IS NOT NULL)
           FROM access_requests WHERE pending IS NOT NULL OR error IS NOT NULL",
    )
    .fetch_one(&core.db)
    .await?;
    let last_hour = used_last_hour(&core.db).await?;
    let recent = sqlx::query_as(
        "SELECT e.request_id, t.number AS ticket_number, r.name AS resource_name,
                nullif(trim(concat_ws(' ', p.last_name, p.first_name)), '') AS person_name, e.action, e.details, e.created_at
           FROM access_events e
           JOIN access_requests q ON q.id = e.request_id
           JOIN tickets t ON t.id = q.ticket_id
           JOIN access_resources r ON r.id = q.resource_id
           LEFT JOIN persons p ON p.id = q.person_id
          WHERE e.robot OR e.action IN ('granted', 'revoked', 'failed')
          ORDER BY e.created_at DESC LIMIT 30",
    )
    .fetch_all(&core.db)
    .await?;
    Ok(RobotStatus { settings: s, queued, running, last_hour, failed, recent })
}

/// Действия робота за последний час: выдача и отзыв доступа и операции AD сценариев (каждая операция —
/// одно действие, шаг на 30 групп — 30) — лимит общий.
pub(crate) async fn used_last_hour(ex: impl sqlx::PgExecutor<'_>) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM access_events
                  WHERE robot AND action IN ('grant', 'revoke') AND created_at > now() - interval '1 hour')
              + (SELECT count(*) FROM directory_operations
                  WHERE robot AND idempotency_key LIKE 'robot:scn:%' AND created_at > now() - interval '1 hour')",
    )
    .fetch_one(ex)
    .await
}

/// Робот: настройки, очередь, последние действия.
#[utoipa::path(get, path = "/api/admin/helpdesk/access/robot", tag = "helpdesk", responses((status = 200, body = RobotStatus)))]
async fn get_robot(State(core): State<Core>, user: CurrentUser) -> ApiResult<Json<RobotStatus>> {
    if !can_view(&user) {
        return Err(ApiError::Forbidden);
    }
    Ok(Json(status(&core).await?))
}

/// Настройки робота: автоматическая выдача и лимит. Остановку и запуск форма не меняет.
#[utoipa::path(put, path = "/api/admin/helpdesk/access/robot", tag = "helpdesk", request_body = RobotSettingsInput,
    responses((status = 200, body = RobotStatus)))]
async fn put_robot(
    State(core): State<Core>,
    user: CurrentUser,
    Json(b): Json<RobotSettingsInput>,
) -> ApiResult<Json<RobotStatus>> {
    user.require(&pult_directory::perm::MANAGE)?;
    if !(1..=1000).contains(&b.max_per_hour) {
        return Err(ApiError::bad_request("invalid_settings", "Лимит робота — от 1 до 1000 шагов в час."));
    }
    if !(1..=1000).contains(&b.mass_threshold) {
        return Err(ApiError::bad_request("invalid_settings", "Порог массового шага — от 1 до 1000 объектов."));
    }
    let mut tx = core.db.begin().await?;
    // Под блокировкой очереди: одновременное «Остановить» не потеряется.
    sqlx::query("SELECT pg_advisory_xact_lock($1)").bind(LOCK).execute(&mut *tx).await?;
    let before: RobotSettings = settings::load(&mut *tx).await?;
    let b = RobotSettings {
        auto_grant: b.auto_grant,
        max_per_hour: b.max_per_hour,
        mass_threshold: b.mass_threshold,
        stopped: before.stopped,
    };
    settings::save(&mut *tx, &b, Some(user.user_id)).await?;
    audit::record(
        &mut *tx,
        &user.actor,
        Entry::new("access.robot.settings", Source::Portal)
            .details(json!({"changes": audit::diff(&json!(before), &json!(b))})),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(status(&core).await?))
}

/// «Запустить робота» после остановки: очередь снова разбирается.
#[utoipa::path(post, path = "/api/admin/helpdesk/access/robot/start", tag = "helpdesk", responses((status = 200, body = RobotStatus)))]
async fn start_robot(State(core): State<Core>, user: CurrentUser) -> ApiResult<Json<RobotStatus>> {
    user.require(&pult_directory::perm::MANAGE)?;
    let mut tx = core.db.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)").bind(LOCK).execute(&mut *tx).await?;
    let mut s: RobotSettings = settings::load(&mut *tx).await?;
    if s.stopped {
        s.stopped = false;
        settings::save(&mut *tx, &s, Some(user.user_id)).await?;
        audit::record(&mut *tx, &user.actor, Entry::new("access.robot.start", Source::Portal)).await?;
        // Очередь — сразу, не дожидаясь расписания.
        pult_jobs::enqueue(&mut *tx, &NewJob::new(JOB, json!({}))).await.map_err(ApiError::internal)?;
    }
    tx.commit().await?;
    Ok(Json(status(&core).await?))
}

/// «Остановить робота»: очередь замораживается, начатые шаги доходят до конца.
#[utoipa::path(post, path = "/api/admin/helpdesk/access/robot/stop", tag = "helpdesk", responses((status = 200, body = RobotStatus)))]
async fn stop_robot(State(core): State<Core>, user: CurrentUser) -> ApiResult<Json<RobotStatus>> {
    if !can_view(&user) {
        return Err(ApiError::Forbidden);
    }
    let mut tx = core.db.begin().await?;
    // Под той же блокировкой, что разбор очереди: после ответа новых шагов не начнётся.
    sqlx::query("SELECT pg_advisory_xact_lock($1)").bind(LOCK).execute(&mut *tx).await?;
    let mut s: RobotSettings = settings::load(&mut *tx).await?;
    if !s.stopped {
        s.stopped = true;
        settings::save(&mut *tx, &s, Some(user.user_id)).await?;
        audit::record(&mut *tx, &user.actor, Entry::new("access.robot.stop", Source::Portal)).await?;
    }
    tx.commit().await?;
    Ok(Json(status(&core).await?))
}

// ------------------------------------------------------------------ Разбор очереди

/// Проход робота: предупредить о сроке, забрать истёкший доступ, начать шаги из очереди (если робот не остановлен).
/// Возвращает число начатых шагов.
pub async fn tick(core: &Core) -> ApiResult<usize> {
    let lang = l10n::default_lang(&core.db).await;
    let c = notify::ctx(core).await?;
    warn_expiring(core, lang, &c).await?;
    no_answer(core, lang, &c).await?;
    expire(core).await?;
    let mut n = 0;
    while n < BATCH {
        // Настройки — на каждом шаге: «Остановить» действует сразу.
        if !dispatch_one(core, lang, &c).await? {
            break;
        }
        n += 1;
    }
    Ok(n)
}

/// Срок по часовому поясу Helpdesk: `2026-12-31 18:00`.
async fn until_text(tx: &mut Transaction<'_, Postgres>, at: OffsetDateTime) -> Result<String, sqlx::Error> {
    let cfg: crate::settings::HelpdeskSettings = settings::load(&mut **tx).await?;
    let tz = crate::schedule::known_tz(&mut **tx, &cfg.timezone).await?;
    sqlx::query_scalar("SELECT to_char($1 AT TIME ZONE $2, 'YYYY-MM-DD HH24:MI')")
        .bind(at)
        .bind(tz)
        .fetch_one(&mut **tx)
        .await
}

async fn person_users(tx: &mut Transaction<'_, Postgres>, person: Option<Uuid>) -> Result<Vec<Uuid>, sqlx::Error> {
    match person {
        Some(p) => {
            sqlx::query_scalar("SELECT id FROM users WHERE person_id = $1 AND is_active")
                .bind(p)
                .fetch_all(&mut **tx)
                .await
        }
        None => Ok(Vec::new()),
    }
}

#[derive(sqlx::FromRow)]
struct Expiring {
    id: Uuid,
    ticket_id: Uuid,
    name: String,
    person_id: Option<Uuid>,
    owner_id: Uuid,
    expires_at: OffsetDateTime,
}

/// За день до срока — сотруднику и владельцу ресурса.
async fn warn_expiring(core: &Core, lang: Lang, c: &Ctx) -> ApiResult<()> {
    let mut tx = core.db.begin().await?;
    let rows: Vec<Expiring> = sqlx::query_as(
        "UPDATE access_requests q SET expiry_warned_at = now()
           FROM access_resources r
          WHERE r.id = q.resource_id
            AND q.id IN (SELECT id FROM access_requests
                          WHERE status = 'done' AND pending IS NULL AND expiry_warned_at IS NULL
                            AND expires_at > now() AND expires_at <= now() + interval '1 day'
                          LIMIT 200 FOR UPDATE SKIP LOCKED)
         RETURNING q.id, q.ticket_id, r.name, q.person_id, r.owner_id, q.expires_at",
    )
    .fetch_all(&mut *tx)
    .await?;
    for e in rows {
        let t: T = sqlx::query_as(&tickets::select_t("WHERE id = $1")).bind(e.ticket_id).fetch_one(&mut *tx).await?;
        let until = until_text(&mut tx, e.expires_at).await?;
        history(&mut tx, e.id, "expiry_warning", None, false, None, json!({"until": until})).await?;
        let mut users = person_users(&mut tx, e.person_id).await?;
        for u in person_users(&mut tx, Some(e.owner_id)).await? {
            if !users.contains(&u) {
                users.push(u);
            }
        }
        let m = Msg::AccessExpiring { resource: &e.name, until: &until };
        for u in users {
            notify::bell(&mut tx, u, "helpdesk.access_expiring", &t).await?;
            notify::to_user(&mut tx, u, "helpdesk.access_expiring", &t, &m, c).await?;
        }
        let body = tr_to(lang, &format!("Временный доступ к «{}» закончится {until}.", e.name)).into_owned();
        comment(&mut tx, &t, None, None, false, body).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Срок вышел — роботу шаг «забрать». Неудачный отзыв по сроку повторяется не чаще раза в час, всего
/// [`EXPIRE_ATTEMPTS`] попыток; дальше — «Повторить» вручную.
async fn expire(core: &Core) -> ApiResult<()> {
    let mut tx = core.db.begin().await?;
    let ids: Vec<(Uuid, i32)> = sqlx::query_as(
        "SELECT id, revoke_attempts FROM access_requests q
          WHERE status = 'done' AND pending IS NULL AND expires_at <= now()
            AND (error IS NULL
                 OR (revoke_reason = 'expired' AND revoke_attempts < $1
                     AND NOT EXISTS (SELECT 1 FROM access_events e WHERE e.request_id = q.id AND e.action = 'failed'
                                        AND e.created_at > now() - interval '1 hour')))
          LIMIT 200 FOR UPDATE SKIP LOCKED",
    )
    .bind(EXPIRE_ATTEMPTS)
    .fetch_all(&mut *tx)
    .await?;
    for (id, attempts) in ids {
        sqlx::query(
            "UPDATE access_requests SET revoke_reason = 'expired', revoke_requested_by = NULL, revoke_comment = NULL,
                    revoke_attempts = revoke_attempts + 1
              WHERE id = $1",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        history(&mut tx, id, "expired", None, false, None, json!({"attempt": attempts + 1})).await?;
        queue(&mut tx, id, Step::Revoke, None, json!({"reason": "expired"})).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Расширение не ответило за [`CALLBACK_TTL_HOURS`] часов — шаг завершается ошибкой.
async fn no_answer(core: &Core, lang: Lang, c: &Ctx) -> ApiResult<()> {
    let mut tx = core.db.begin().await?;
    let rows: Vec<(Uuid, String, i32)> = sqlx::query_as(
        "SELECT id, pending, step_seq FROM access_requests
          WHERE pending IS NOT NULL AND dispatched_at IS NOT NULL AND callback_expires_at <= now()
          LIMIT 100 FOR UPDATE SKIP LOCKED",
    )
    .fetch_all(&mut *tx)
    .await?;
    for (id, pending, seq) in rows {
        let Some(step) = Step::parse(&pending) else { continue };
        let msg = "Расширение не ответило за 72 часа: проверьте в его системе и нажмите «Повторить».";
        let o = Outcome { ok: false, message: Some(tr_to(lang, msg).into_owned()), robot: true, ..Default::default() };
        complete(&mut tx, id, step, Some(seq), o, lang, c).await?;
    }
    tx.commit().await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Queued {
    id: Uuid,
    ticket_id: Uuid,
    number: i64,
    ticket_status: String,
    status: String,
    pending: String,
    step_seq: i32,
    person_id: Option<Uuid>,
    decided_by: Option<Uuid>,
    is_active: bool,
    /// Шаг сценария: робот действует от имени этого пользователя (пересечение прав).
    on_behalf_of: Option<Uuid>,
    /// Отзыв — тем путём, которым выдано (`granted_*`), а не по текущему ресурсу.
    kind: String,
    name: String,
    group_dn: Option<String>,
    extension_id: Option<Uuid>,
}

/// Путь шага: выдача — по текущему ресурсу, отзыв — тем путём, которым доступ выдан.
const STEP_PATH: &str = "CASE WHEN q.pending = 'revoke' AND q.granted_kind IS NOT NULL THEN q.granted_kind ELSE r.kind END AS kind,
        CASE WHEN q.pending = 'revoke' AND q.granted_kind IS NOT NULL THEN q.granted_group_dn ELSE r.group_dn END AS group_dn,
        CASE WHEN q.pending = 'revoke' AND q.granted_kind IS NOT NULL THEN q.granted_extension_id ELSE r.extension_id END
            AS extension_id";

/// Ошибка, при которой шаг остаётся в очереди: AD или база недоступны.
fn transient(e: &ApiError) -> bool {
    matches!(e, ApiError::Unavailable { .. } | ApiError::Internal(_))
}

fn error_text(e: &ApiError) -> String {
    match e {
        ApiError::Forbidden => {
            "У робота нет права на это действие или группа вне разрешённой области (роль «Робот», «Настройки → Active Directory: изменения»).".into()
        }
        ApiError::NotFound => "Сотрудник, учётка или группа не найдены.".into(),
        other => other.to_string(),
    }
}

/// Начать один шаг из очереди. `false` — очередь пуста, робот остановлен или исчерпан лимит.
async fn dispatch_one(core: &Core, lang: Lang, c: &Ctx) -> ApiResult<bool> {
    let mut tx = core.db.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)").bind(LOCK).execute(&mut *tx).await?;
    let s: RobotSettings = settings::load(&mut *tx).await?;
    if s.stopped {
        return Ok(false);
    }
    if used_last_hour(&mut *tx).await? >= i64::from(s.max_per_hour) {
        tracing::info!(limit = s.max_per_hour, "робот: лимит шагов в час исчерпан, очередь ждёт");
        return Ok(false);
    }
    let row: Option<Queued> = sqlx::query_as(&format!(
        "SELECT q.id, q.ticket_id, t.number, t.status AS ticket_status, q.status, q.pending, q.step_seq, q.person_id,
                q.decided_by, r.is_active, q.on_behalf_of, r.name, {STEP_PATH}
           FROM access_requests q
           JOIN access_resources r ON r.id = q.resource_id
           JOIN tickets t ON t.id = q.ticket_id
          WHERE q.pending IS NOT NULL AND q.dispatched_at IS NULL
          ORDER BY q.updated_at LIMIT 1 FOR UPDATE OF q SKIP LOCKED" // SAFE: константа
    ))
    .fetch_optional(&mut *tx)
    .await?;
    let Some(q) = row else { return Ok(false) };
    let Some(step) = Step::parse(&q.pending) else { return Ok(false) };
    if step == Step::Grant {
        // Выдаётся только согласованное, по открытой заявке и включённому ресурсу.
        let why = if q.status != "approved" {
            Some("Робот не выдаёт доступ: запрос не согласован владельцем ресурса.")
        } else if !tickets::is_open(&q.ticket_status) {
            Some("Робот не выдаёт доступ: заявка закрыта.")
        } else if !q.is_active {
            Some("Робот не выдаёт доступ: ресурс выключен.")
        } else {
            None
        };
        if let Some(why) = why {
            return fail(tx, &q, step, tr_to(lang, why).into_owned(), lang, c).await;
        }
        // Чем выдаётся — запоминается: отзыв пойдёт тем же путём, даже если ресурс потом изменят.
        sqlx::query(
            "UPDATE access_requests SET granted_kind = $2, granted_group_dn = $3, granted_extension_id = $4 WHERE id = $1",
        )
        .bind(q.id)
        .bind(&q.kind)
        .bind(&q.group_dn)
        .bind(q.extension_id)
        .execute(&mut *tx)
        .await?;
    } else if by_group(&q.kind, q.group_dn.as_deref())
        && let Some(other) = kept_by(&mut tx, &q).await?
    {
        // Та же группа выдана тому же сотруднику по другому действующему запросу: из группы не убираем.
        let o = Outcome { ok: true, kept: Some(other), robot: true, ..Default::default() };
        complete(&mut tx, q.id, step, Some(q.step_seq), o, lang, c).await?;
        tx.commit().await?;
        return Ok(true);
    }
    // Шаг начат: в истории и в лимите.
    history(&mut tx, q.id, step.code(), None, true, None, json!({"kind": q.kind})).await?;
    audit::record(
        &mut *tx,
        &Actor::system(),
        Entry::new(if step == Step::Grant { "access.robot.grant" } else { "access.robot.revoke" }, Source::Job)
            .object("access_request", q.id)
            .details(json!({"robot": true, "resource": q.name, "kind": q.kind, "ticket": q.number,
                            "approved_by": q.decided_by, "group_dn": q.group_dn})),
    )
    .await?;
    if by_group(&q.kind, q.group_dn.as_deref()) {
        dispatch_group(core, tx, q, step, lang, c).await
    } else if q.kind == "external" {
        dispatch_external(core, tx, q, step, lang, c).await
    } else {
        dispatch_manual(tx, q, step, lang).await
    }
}

/// Другой действующий запрос того же сотрудника на ту же группу: номер его заявки.
async fn kept_by(tx: &mut Transaction<'_, Postgres>, q: &Queued) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT t.number FROM access_requests o JOIN tickets t ON t.id = o.ticket_id
          WHERE o.id <> $1 AND o.person_id = $2 AND o.status = 'done'
            AND (o.pending IS NULL OR o.pending = 'grant') AND (o.expires_at IS NULL OR o.expires_at > now())
            AND lower(o.granted_group_dn) = lower($3)
          ORDER BY t.number LIMIT 1",
    )
    .bind(q.id)
    .bind(q.person_id)
    .bind(&q.group_dn)
    .fetch_optional(&mut **tx)
    .await
}

async fn fail(
    mut tx: Transaction<'_, Postgres>,
    q: &Queued,
    step: Step,
    message: String,
    lang: Lang,
    c: &Ctx,
) -> ApiResult<bool> {
    let o = Outcome { ok: false, message: Some(message), robot: true, ..Default::default() };
    complete(&mut tx, q.id, step, Some(q.step_seq), o, lang, c).await?;
    tx.commit().await?;
    Ok(true)
}

async fn dispatch_group(
    core: &Core,
    mut tx: Transaction<'_, Postgres>,
    q: Queued,
    step: Step,
    lang: Lang,
    c: &Ctx,
) -> ApiResult<bool> {
    let Some(person) = q.person_id else {
        return fail(tx, &q, step, tr_to(lang, "У сотрудника нет учётки AD.").into_owned(), lang, c).await;
    };
    let basis = match step {
        Step::Grant => {
            format!("Заявка #{}: робот выдаёт доступ к «{}» после согласования владельцем ресурса.", q.number, q.name)
        }
        Step::Revoke => format!("Заявка #{}: робот забирает доступ к «{}».", q.number, q.name),
    };
    let n = NewOperation {
        kind: if step == Step::Grant { Kind::AddMember } else { Kind::RemoveMember },
        target: Target::Person(person),
        group_dn: q.group_dn.clone(),
        params: Default::default(),
        basis: tr_to(lang, &basis).into_owned(),
        ticket_id: Some(q.ticket_id),
        checklist_item_id: None,
        idempotency_key: robot_key(q.id, step, q.step_seq),
        // Обычный запрос согласован владельцем ресурса — можно и свою учётку. Запрос сценария робот выполняет от
        // имени запустившего: его собственную учётку так не поменять.
        own_allowed: q.on_behalf_of.is_none(),
    };
    // Операция — в своей транзакции; запрос заблокирован до записи `dispatched_at`, поэтому итог операции
    // (`access::follow_up`) подождёт её и найдёт запрос по ключу.
    let requested = match q.on_behalf_of {
        Some(u) => ops::request_robot_for(core, u, n).await,
        None => ops::request_robot(core, n).await,
    };
    match requested {
        Ok(op) => {
            sqlx::query(
                "UPDATE access_requests SET dispatched_at = now(),
                        operation_id = CASE WHEN $3 THEN $2 ELSE operation_id END,
                        revoke_operation_id = CASE WHEN $3 THEN revoke_operation_id ELSE $2 END
                  WHERE id = $1",
            )
            .bind(q.id)
            .bind(op.id)
            .bind(step == Step::Grant)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            if matches!(op.status.as_str(), "done" | "failed") {
                // Операция с этим ключом уже была выполнена — итог в заявку, если его там ещё нет.
                access::follow_up(core, &op).await?;
            }
            Ok(true)
        }
        Err(e) if transient(&e) => {
            tracing::warn!(request = %q.id, error = %e, "робот: каталог недоступен, шаг остаётся в очереди");
            Ok(false)
        }
        Err(e) => {
            let msg = tr_to(lang, &error_text(&e)).into_owned();
            fail(tx, &q, step, msg, lang, c).await
        }
    }
}

async fn dispatch_external(
    core: &Core,
    mut tx: Transaction<'_, Postgres>,
    q: Queued,
    step: Step,
    lang: Lang,
    c: &Ctx,
) -> ApiResult<bool> {
    let hook: Option<bool> = sqlx::query_scalar(
        "SELECT w.is_active FROM extensions e JOIN webhooks w ON w.id = e.webhook_id WHERE e.id = $1 AND e.enabled",
    )
    .bind(q.extension_id)
    .fetch_optional(&mut *tx)
    .await?;
    if hook != Some(true) {
        let msg = tr_to(lang, "Расширение ресурса не установлено, выключено или без вебхука.").into_owned();
        return fail(tx, &q, step, msg, lang, c).await;
    }
    let token = format!("{TOKEN_PREFIX}{}", random_token(32).map_err(ApiError::internal)?);
    let secret = core.secrets.encrypt(&Secret::new(token.clone())).map_err(ApiError::internal)?;
    sqlx::query(
        "UPDATE access_requests SET dispatched_at = now(), callback_hash = $2, callback_secret = $3,
                callback_expires_at = now() + make_interval(hours => $4)
          WHERE id = $1",
    )
    .bind(q.id)
    .bind(sha256(token.as_bytes()))
    .bind(secret)
    .bind(CALLBACK_TTL_HOURS)
    .execute(&mut *tx)
    .await?;
    pult_jobs::enqueue(
        &mut *tx,
        &NewJob::new(WEBHOOK_JOB, json!({"request": q.id, "seq": q.step_seq}))
            .idempotency_key(format!("access-webhook:{}:{}", q.id, q.step_seq))
            .max_attempts(6),
    )
    .await
    .map_err(ApiError::internal)?;
    tx.commit().await?;
    Ok(true)
}

async fn dispatch_manual(mut tx: Transaction<'_, Postgres>, q: Queued, step: Step, lang: Lang) -> ApiResult<bool> {
    // Заявку робот не переоткрывает: пункт шага можно отметить и в закрытой заявке (см. `checklist::update`).
    let t: T =
        sqlx::query_as(&tickets::select_t("WHERE id = $1 FOR UPDATE")).bind(q.ticket_id).fetch_one(&mut *tx).await?;
    let person: Option<String> =
        sqlx::query_scalar("SELECT nullif(trim(concat_ws(' ', last_name, first_name)), '') FROM persons WHERE id = $1")
            .bind(q.person_id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
    let person = person.unwrap_or_default();
    let title = match step {
        Step::Grant => format!("Выдать доступ к «{}»: {person}", q.name),
        Step::Revoke => format!("Забрать доступ к «{}»: {person}", q.name),
    };
    let title: String = tr_to(lang, &title).chars().take(300).collect();
    let item: Uuid = sqlx::query_scalar(
        "INSERT INTO ticket_checklist_items (ticket_id, position, title, is_required)
         VALUES ($1, (SELECT coalesce(max(position), 0) + 1 FROM ticket_checklist_items WHERE ticket_id = $1), $2, true)
         RETURNING id",
    )
    .bind(t.id)
    .bind(&title)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("UPDATE access_requests SET dispatched_at = now(), item_id = $2 WHERE id = $1")
        .bind(q.id)
        .bind(item)
        .execute(&mut *tx)
        .await?;
    tickets::event(&mut tx, t.id, None, "checklist_added", Value::Null, json!(1)).await?;
    if let Some(a) = t.assignee_id {
        notify::bell(&mut tx, a, "helpdesk.task_assigned", &t).await?;
    }
    tickets::ping(&mut tx, &t).await?;
    tx.commit().await?;
    Ok(true)
}

// ------------------------------------------------------------------ Итог шага

/// Итог шага выдачи.
#[derive(Debug, Clone, Default)]
pub(crate) struct Outcome {
    pub ok: bool,
    pub message: Option<String>,
    /// Операция каталога, если шаг ею выполнялся.
    pub operation: Option<Uuid>,
    /// Группа, в которую добавила операция каталога (запоминается как путь выдачи).
    pub group_dn: Option<String>,
    /// Кто отметил: инженер (пункт чек-листа, «Выполнить»).
    pub by: Option<Uuid>,
    /// Шаг выполнял робот.
    pub robot: bool,
    /// Отзыв без изменения AD: группа остаётся по другому запросу (номер заявки).
    pub kept: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct Current {
    ticket_id: Uuid,
    status: String,
    pending: Option<String>,
    step_seq: i32,
    person_id: Option<Uuid>,
    expires_at: Option<OffsetDateTime>,
    name: String,
    owner_id: Uuid,
}

/// Записать итог шага. `seq` — номер шага робота (`None` — текущий шаг или «Выполнить» инженера).
/// Устаревший итог (шаг заменён) не засчитывается: `false`.
pub(crate) async fn complete(
    tx: &mut Transaction<'_, Postgres>,
    req: Uuid,
    step: Step,
    seq: Option<i32>,
    o: Outcome,
    lang: Lang,
    c: &Ctx,
) -> ApiResult<bool> {
    let row: Option<Current> = sqlx::query_as(
        "SELECT q.ticket_id, q.status, q.pending, q.step_seq, q.person_id, q.expires_at, r.name, r.owner_id
           FROM access_requests q JOIN access_resources r ON r.id = q.resource_id WHERE q.id = $1 FOR UPDATE OF q",
    )
    .bind(req)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(cur) = row else { return Ok(false) };
    let applies = match (cur.pending.as_deref(), seq) {
        (Some(p), Some(s)) => p == step.code() && cur.step_seq == s,
        (Some(p), None) => p == step.code(),
        (None, None) => step == Step::Grant && cur.status == "approved",
        (None, Some(_)) => false,
    };
    if !applies {
        return Ok(false);
    }
    let grant = step == Step::Grant;
    let (status, action) = match (o.ok, step) {
        (true, Step::Grant) => ("done", "granted"),
        (true, Step::Revoke) => ("revoked", "revoked"),
        (false, _) => (cur.status.as_str(), "failed"),
    };
    let message = o.message.as_deref().map(|m| m.chars().take(1000).collect::<String>());
    // Выдано — запоминается путь выдачи: отзыв пойдёт им же, даже если ресурс потом изменят.
    sqlx::query(
        "UPDATE access_requests SET status = $2, pending = NULL, dispatched_at = NULL, item_id = NULL,
                callback_hash = NULL, callback_secret = NULL, callback_expires_at = NULL, error = $3,
                granted_at = CASE WHEN $4 THEN now() ELSE granted_at END,
                revoked_at = CASE WHEN $5 THEN now() ELSE revoked_at END,
                expiry_warned_at = CASE WHEN $4 THEN NULL ELSE expiry_warned_at END,
                revoke_attempts = CASE WHEN $4 THEN 0 ELSE revoke_attempts END,
                granted_kind = CASE WHEN $4
                    THEN coalesce(granted_kind, (SELECT kind FROM access_resources WHERE id = resource_id))
                    ELSE granted_kind END,
                granted_group_dn = CASE WHEN $4
                    THEN coalesce($8, granted_group_dn, (SELECT group_dn FROM access_resources WHERE id = resource_id))
                    ELSE granted_group_dn END,
                granted_extension_id = CASE WHEN $4
                    THEN coalesce(granted_extension_id, (SELECT extension_id FROM access_resources WHERE id = resource_id))
                    ELSE granted_extension_id END,
                operation_id = CASE WHEN $6 THEN coalesce($7, operation_id) ELSE operation_id END,
                revoke_operation_id = CASE WHEN $6 THEN revoke_operation_id ELSE coalesce($7, revoke_operation_id) END
          WHERE id = $1",
    )
    .bind(req)
    .bind(status)
    .bind(if o.ok {
        None
    } else {
        message.clone().or_else(|| Some(tr_to(lang, "Ошибка без описания.").into_owned()))
    })
    .bind(o.ok && grant)
    .bind(o.ok && !grant)
    .bind(grant)
    .bind(o.operation)
    .bind(o.group_dn.as_deref().filter(|_| grant))
    .execute(&mut **tx)
    .await?;
    let mut details = json!({"step": step.code(), "message": message});
    if let Some(n) = o.kept {
        details["kept"] = json!(n);
    }
    history(tx, req, action, o.by, o.robot, o.operation, details).await?;
    let t: T = sqlx::query_as(&tickets::select_t("WHERE id = $1")).bind(cur.ticket_id).fetch_one(&mut **tx).await?;
    let name = &cur.name;
    let until = match (o.ok && grant, cur.expires_at) {
        (true, Some(at)) => Some(until_text(tx, at).await?),
        _ => None,
    };
    let text = match (o.ok, step, &until) {
        (true, Step::Revoke, _) if o.kept.is_some() => {
            let kept = o.kept.unwrap_or_default();
            format!("Доступ к «{name}» по этой заявке закрыт; группа в AD остаётся по заявке #{kept} — её не меняли.")
        }
        (true, Step::Grant, Some(u)) => format!("Доступ к «{name}» выдан до {u}."),
        (true, Step::Grant, None) => format!("Доступ к «{name}» выдан."),
        (true, Step::Revoke, _) => format!("Доступ к «{name}» забран."),
        (false, Step::Grant, _) => format!("Не удалось выдать доступ к «{name}»: {}", message.as_deref().unwrap_or("")),
        (false, Step::Revoke, _) => {
            format!("Не удалось забрать доступ к «{name}»: {}", message.as_deref().unwrap_or(""))
        }
    };
    let author = o.robot.then(|| tr_to(lang, "Робот").into_owned());
    comment(tx, &t, o.by, author, !o.ok, tr_to(lang, &text).into_owned()).await?;
    if o.ok && o.kept.is_some() {
        // Доступ у сотрудника остаётся — уведомлять о «забран» нечего.
    } else if o.ok {
        let mut users = person_users(tx, cur.person_id).await?;
        if !grant {
            for u in person_users(tx, Some(cur.owner_id)).await? {
                if !users.contains(&u) {
                    users.push(u);
                }
            }
        }
        let (kind, m) = if grant {
            ("helpdesk.access_granted", Msg::AccessGranted { resource: name, until: until.as_deref() })
        } else {
            ("helpdesk.access_revoked", Msg::AccessRevoked { resource: name })
        };
        for u in users {
            notify::bell(tx, u, kind, &t).await?;
            notify::to_user(tx, u, kind, &t, &m, c).await?;
        }
    } else {
        // Ошибка — исполнителю заявки; не удалось забрать — ещё владельцу ресурса и администраторам ресурсов:
        // доступ остался, хотя должен был уйти.
        let mut users: Vec<Uuid> = t.assignee_id.into_iter().collect();
        if !grant {
            for u in person_users(tx, Some(cur.owner_id)).await?.into_iter().chain(resource_admins(tx).await?) {
                if !users.contains(&u) {
                    users.push(u);
                }
            }
        }
        for u in users {
            notify::bell(tx, u, "helpdesk.access_failed", &t).await?;
        }
    }
    tickets::ping(tx, &t).await?;
    // Запрос шага сценария: шаг проверит итог своей задачей.
    crate::scenario::on_access(tx, req).await?;
    Ok(true)
}

/// Администраторы ресурсов доступа (и суперадминистраторы).
async fn resource_admins(tx: &mut Transaction<'_, Postgres>) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT DISTINCT u.id FROM users u
           JOIN user_roles ur ON ur.user_id = u.id
           JOIN roles r ON r.id = ur.role_id
          WHERE u.is_active
            AND (r.code = $1 OR EXISTS (SELECT 1 FROM role_permissions rp WHERE rp.role_id = r.id AND rp.permission = $2))",
    )
    .bind(pult_core::rbac::ROLE_SUPERADMIN)
    .bind(access::RESOURCES.code)
    .fetch_all(&mut **tx)
    .await
}

/// «Сбросить шаг» (администратор ресурсов): шаг завис — снять его с ошибкой, пункт чек-листа убрать.
/// Начатую операцию каталога не сбрасывает: её итог придёт сам.
pub(crate) async fn reset_step(
    tx: &mut Transaction<'_, Postgres>,
    req: Uuid,
    by: Uuid,
    lang: Lang,
    c: &Ctx,
) -> ApiResult<()> {
    let (pending, seq, item): (Option<String>, i32, Option<Uuid>) =
        sqlx::query_as("SELECT pending, step_seq, item_id FROM access_requests WHERE id = $1")
            .bind(req)
            .fetch_one(&mut **tx)
            .await?;
    let Some(step) = pending.as_deref().and_then(Step::parse) else {
        return Err(ApiError::bad_request("no_step", "У робота нет шага по этому запросу."));
    };
    let running: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM directory_operations WHERE idempotency_key = $1 AND status NOT IN ('done', 'failed'))",
    )
    .bind(robot_key(req, step, seq))
    .fetch_one(&mut **tx)
    .await?;
    if running {
        return Err(ApiError::bad_request(
            "operation_running",
            "Операция каталога ещё выполняется: дождитесь её итога.",
        ));
    }
    drop_item(tx, item, Some(by)).await?;
    let msg = "Шаг сброшен администратором ресурсов: проверьте, выдан ли доступ на самом деле, и нажмите «Повторить».";
    let o = Outcome { ok: false, message: Some(tr_to(lang, msg).into_owned()), by: Some(by), ..Default::default() };
    complete(tx, req, step, Some(seq), o, lang, c).await?;
    Ok(())
}

/// Комментарий в ленте заявки от робота или системы.
async fn comment(
    tx: &mut Transaction<'_, Postgres>,
    t: &T,
    by: Option<Uuid>,
    author: Option<String>,
    internal: bool,
    body: String,
) -> Result<(), sqlx::Error> {
    let mut who = Who::system();
    who.user = by;
    let author_name = if by.is_some() { None } else { author };
    let note = NewComment { body, internal, author_name, source: "system".into(), ..Default::default() };
    tickets::insert_comment(tx, t.id, &who, &note).await?;
    Ok(())
}

/// Пункт чек-листа ручного ресурса отмечен — шаг выполнен.
pub(crate) async fn item_done(
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    by: Option<Uuid>,
    lang: Lang,
    c: &Ctx,
) -> ApiResult<()> {
    let row: Option<(Uuid, String)> =
        sqlx::query_as("SELECT id, pending FROM access_requests WHERE item_id = $1 AND pending IS NOT NULL")
            .bind(item)
            .fetch_optional(&mut **tx)
            .await?;
    let Some((req, pending)) = row else { return Ok(()) };
    let Some(step) = Step::parse(&pending) else { return Ok(()) };
    let o = Outcome { ok: true, by, ..Default::default() };
    complete(tx, req, step, None, o, lang, c).await?;
    Ok(())
}

// ------------------------------------------------------------------ Внешний ресурс: вебхук и ответ

/// Доставка вебхука «выдать/забрать доступ» расширению. Ошибка — повтор задачи; последняя — шаг с ошибкой.
pub async fn deliver(core: &Core, payload: &Value, last_attempt: bool) -> ApiResult<()> {
    let Some(req) = payload.get("request").and_then(Value::as_str).and_then(|s| Uuid::parse_str(s).ok()) else {
        return Ok(());
    };
    let Some(seq) = payload.get("seq").and_then(Value::as_i64).and_then(|s| i32::try_from(s).ok()) else {
        return Ok(());
    };
    match send(core, req, seq).await {
        Ok(()) => Ok(()),
        Err(e) if last_attempt => {
            let lang = l10n::default_lang(&core.db).await;
            let c = notify::ctx(core).await?;
            let mut tx = core.db.begin().await?;
            let msg = format!("Расширение не приняло вебхук: {e}");
            let step: Option<String> = sqlx::query_scalar("SELECT pending FROM access_requests WHERE id = $1")
                .bind(req)
                .fetch_optional(&mut *tx)
                .await?
                .flatten();
            if let Some(step) = step.as_deref().and_then(Step::parse) {
                let o = Outcome {
                    ok: false,
                    message: Some(tr_to(lang, &msg).into_owned()),
                    robot: true,
                    ..Default::default()
                };
                complete(&mut tx, req, step, Some(seq), o, lang, &c).await?;
            }
            tx.commit().await?;
            Ok(())
        }
        Err(e) => Err(e),
    }
}

#[derive(sqlx::FromRow)]
struct HookRow {
    pending: Option<String>,
    step_seq: i32,
    dispatched: bool,
    callback_secret: Option<Vec<u8>>,
    number: i64,
    expires_at: Option<OffsetDateTime>,
    resource_id: Uuid,
    resource_name: String,
    person_id: Option<Uuid>,
    person_name: Option<String>,
    login: Option<String>,
    email: Option<String>,
    url: Option<String>,
    secret: Option<Vec<u8>>,
    active: bool,
}

async fn send(core: &Core, req: Uuid, seq: i32) -> ApiResult<()> {
    let row: Option<HookRow> = sqlx::query_as(
        "SELECT q.pending, q.step_seq, q.dispatched_at IS NOT NULL AS dispatched, q.callback_secret, t.number,
                q.expires_at, r.id AS resource_id, r.name AS resource_name, q.person_id,
                nullif(trim(concat_ws(' ', p.last_name, p.first_name)), '') AS person_name,
                a.sam_account_name AS login, coalesce(nullif(p.email, ''), a.mail) AS email,
                w.url, w.secret, coalesce(e.enabled AND w.is_active, false) AS active
           FROM access_requests q
           JOIN tickets t ON t.id = q.ticket_id
           JOIN access_resources r ON r.id = q.resource_id
           LEFT JOIN persons p ON p.id = q.person_id
           LEFT JOIN ad_accounts a ON a.id = p.ad_account_id
           LEFT JOIN extensions e ON e.id = CASE WHEN q.pending = 'revoke' AND q.granted_kind IS NOT NULL
                                                 THEN q.granted_extension_id ELSE r.extension_id END
           LEFT JOIN webhooks w ON w.id = e.webhook_id
          WHERE q.id = $1",
    )
    .bind(req)
    .fetch_optional(&core.db)
    .await?;
    let Some(h) = row else { return Ok(()) };
    // Шаг уже завершён или заменён — доставлять нечего.
    let Some(step) = h.pending.as_deref().and_then(Step::parse) else { return Ok(()) };
    if h.step_seq != seq || !h.dispatched {
        return Ok(());
    }
    let (Some(url), Some(secret), Some(token), true) = (h.url, h.secret, h.callback_secret, h.active) else {
        return Err(ApiError::bad_request("extension_unavailable", "Расширение выключено или без вебхука."));
    };
    let secret = core.secrets.decrypt(&secret).map_err(ApiError::internal)?;
    let token = core.secrets.decrypt(&token).map_err(ApiError::internal)?;
    let portal = notify::ctx(core).await?.portal;
    let event = if step == Step::Grant { "access.grant" } else { "access.revoke" };
    let delivery = format!("{req}:{seq}");
    // Метка времени — в подписанном теле и в заголовке: расширение отбрасывает старые повторы.
    let sent_at = OffsetDateTime::now_utc().unix_timestamp();
    let body = serde_json::to_vec(&json!({
        "event": event,
        "delivery": delivery,
        "sent_at": sent_at,
        "access": {
            "request": req,
            "ticket": h.number,
            "resource": {"id": h.resource_id, "name": h.resource_name},
            "person": {"id": h.person_id, "name": h.person_name, "login": h.login, "email": h.email},
            "expires_at": h.expires_at.and_then(|t| t.format(&time::format_description::well_known::Rfc3339).ok()),
        },
        "callback": {"url": format!("{portal}/api/helpdesk/access/callback"), "token": token.expose()},
    }))
    .map_err(ApiError::internal)?;
    let client = crate::egress::client().timeout(Duration::from_secs(10)).build().map_err(ApiError::internal)?;
    let res = client
        .post(&url)
        .header("content-type", "application/json")
        .header("x-pult-event", event)
        .header("x-pult-delivery", &delivery)
        .header("x-pult-timestamp", sent_at.to_string())
        .header("x-pult-signature", crate::integrations::sign(secret.expose(), &body))
        .body(body)
        .send()
        .await
        .map_err(|e| ApiError::Unavailable { code: "webhook_failed", message: e.without_url().to_string() })?;
    if !res.status().is_success() {
        return Err(ApiError::Unavailable {
            code: "webhook_failed",
            message: format!("HTTP {}", res.status().as_u16()),
        });
    }
    Ok(())
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct AccessCallback {
    /// Доступ выдан (забран) — `true`; не получилось — `false` и причина в `message`.
    pub ok: bool,
    pub message: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AccessCallbackResult {
    /// Состояние запроса после ответа: `done`, `revoked` или прежнее (ошибка).
    pub status: String,
}

/// Ответ расширения на вебхук «выдать/забрать доступ». Токен — `Authorization: Bearer pult_acc_…` из вебхука;
/// он одноразовый и действует 72 часа (после — 410).
#[utoipa::path(post, path = "/api/helpdesk/access/callback", tag = "integrations", request_body = AccessCallback,
    responses((status = 200, body = AccessCallbackResult), (status = 401, body = pult_core::error::ErrorBody),
              (status = 410, body = pult_core::error::ErrorBody)))]
async fn callback(
    State(core): State<Core>,
    headers: HeaderMap,
    Json(b): Json<AccessCallback>,
) -> ApiResult<Json<AccessCallbackResult>> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| t.starts_with(TOKEN_PREFIX))
        .ok_or(ApiError::Unauthorized)?;
    let lang = l10n::default_lang(&core.db).await;
    let c = notify::ctx(&core).await?;
    let mut tx = core.db.begin().await?;
    let row: Option<(Uuid, String, i32, bool)> = sqlx::query_as(
        "SELECT id, pending, step_seq, coalesce(callback_expires_at <= now(), false) FROM access_requests
          WHERE callback_hash = $1 AND pending IS NOT NULL AND dispatched_at IS NOT NULL FOR UPDATE",
    )
    .bind(sha256(token.as_bytes()))
    .fetch_optional(&mut *tx)
    .await?;
    let Some((req, pending, seq, expired)) = row else { return Err(ApiError::Unauthorized) };
    if expired {
        // Срок ответа вышел: шаг закроется ошибкой при следующем проходе робота.
        return Err(ApiError::Gone);
    }
    let step = Step::parse(&pending).ok_or(ApiError::Unauthorized)?;
    let message = b.message.map(|m| m.trim().chars().take(1000).collect::<String>()).filter(|m| !m.is_empty());
    let message = match (b.ok, message) {
        (false, None) => Some(tr_to(lang, "Расширение сообщило об ошибке без описания.").into_owned()),
        (_, m) => m,
    };
    let o = Outcome { ok: b.ok, message, ..Default::default() };
    complete(&mut tx, req, step, Some(seq), o, lang, &c).await?;
    audit::record(
        &mut *tx,
        &Actor::system(),
        Entry::new("access.callback", Source::Api)
            .object("access_request", req)
            .details(json!({"ok": b.ok, "step": step.code()})),
    )
    .await?;
    let status: String =
        sqlx::query_scalar("SELECT status FROM access_requests WHERE id = $1").bind(req).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(AccessCallbackResult { status }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_keys_link_to_requests() {
        let id = Uuid::now_v7();
        assert_eq!(link(&robot_key(id, Step::Revoke, 3)), Some((id, Step::Revoke, Some(3))));
        assert_eq!(link(&format!("access:{id}")), Some((id, Step::Grant, None)));
        assert_eq!(link(&format!("access:{id}:{}", Uuid::nil())), Some((id, Step::Grant, None)));
        assert_eq!(link(&format!("robot:{id}:grant:1:extra")), None);
        assert_eq!(link(&format!("robot:{id}:delete:1")), None);
        assert_eq!(link("checklist:abc"), None);
    }

    #[test]
    fn group_kinds() {
        assert!(by_group("printer", Some("CN=PRN-1,DC=corp,DC=local")));
        assert!(by_group("share", Some("CN=G,DC=x")) && !by_group("share", None));
        assert!(!by_group("external", Some("CN=G,DC=x")) && !by_group("manual", None));
    }

    #[test]
    fn robot_is_off_by_default() {
        let s = RobotSettings::default();
        assert!(!s.auto_grant && !s.stopped && s.max_per_hour == 30);
        let s: RobotSettings = serde_json::from_value(json!({"auto_grant": true})).unwrap();
        assert!(s.auto_grant && s.max_per_hour == 30);
        // В форме настроек «остановлен» нет: остановка и запуск — отдельные действия.
        let f: RobotSettingsInput =
            serde_json::from_value(json!({"auto_grant": true, "stopped": false, "max_per_hour": 5})).unwrap();
        assert!(f.auto_grant && f.max_per_hour == 5);
    }
}
