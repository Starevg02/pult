//! Кадровые события: приём от кадровой системы по своему ключу, CSV, журнал, разбор и настройки ([`crate::hr`]).

use crate::{
    hr::{self, Clean, Data, HrEventInput, HrResult, HrSettings, MAX_CSV_BYTES, Submitter},
    hr_csv, triggers,
};
use axum::{
    Json,
    extract::{DefaultBodyLimit, FromRef, FromRequestParts, Path, Query, State},
    http::{StatusCode, header, request::Parts},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use pult_core::{
    ApiError, ApiResult, Core, CurrentUser, Permission,
    audit::{self, Actor, Entry, Source},
    crypto::{random_token, sha256},
    l10n,
    rbac::ROLE_SUPERADMIN,
    settings,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::OffsetDateTime;
use utoipa::{IntoParams, ToSchema};
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

pub const EVENTS: Permission = Permission {
    code: "helpdesk.hr.events",
    description: "Кадровые события: журнал, разбор, загрузка CSV",
    default_roles: &[ROLE_SUPERADMIN],
};
pub const MANAGE: Permission = Permission {
    code: "helpdesk.hr.manage",
    description: "Кадровые события: настройки, ключи кадровой системы, подтверждение массовых событий",
    default_roles: &[ROLE_SUPERADMIN],
};

const PREFIX: &str = "pult_hr_";
const MAX_EVENTS: usize = 100;
const MAX_BODY: usize = 256 * 1024;
const PER_MINUTE: i32 = 60;

pub fn routes<S>() -> OpenApiRouter<S>
where
    S: Clone + Send + Sync + 'static,
    Core: FromRef<S>,
{
    OpenApiRouter::new()
        .merge(OpenApiRouter::new().routes(routes!(submit_events)).layer(DefaultBodyLimit::max(MAX_BODY)))
        // base64 длиннее файла на треть.
        .merge(OpenApiRouter::new().routes(routes!(hr_csv)).layer(DefaultBodyLimit::max(MAX_CSV_BYTES * 3 / 2)))
        .routes(routes!(hr_status, put_hr_settings))
        .routes(routes!(create_hr_key))
        .routes(routes!(revoke_hr_key))
        .routes(routes!(list_hr_events))
        .routes(routes!(release_hr_events))
        .routes(routes!(resolve_hr_event))
        .routes(routes!(dismiss_hr_event))
}

// ------------------------------------------------------------------ Приём от кадровой системы

/// Ключ кадровой системы: проверяется до чтения тела. Больше ни к чему доступа не даёт.
struct HrKey {
    id: Uuid,
    created_by: Uuid,
}

impl<S> FromRequestParts<S> for HrKey
where
    S: Send + Sync,
    Core: FromRef<S>,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let core = Core::from_ref(state);
        let key = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::trim)
            .filter(|t| t.starts_with(PREFIX))
            .ok_or(ApiError::Unauthorized)?;
        let row: Option<(Uuid, Uuid, i32)> = sqlx::query_as(
            "UPDATE hr_keys SET last_used_at = now(),
                    window_count = CASE WHEN window_started_at > now() - interval '1 minute' THEN window_count + 1 ELSE 1 END,
                    window_started_at = CASE WHEN window_started_at > now() - interval '1 minute' THEN window_started_at
                                             ELSE now() END
              WHERE key_hash = $1 AND revoked_at IS NULL AND expires_at > now()
              RETURNING id, created_by, window_count",
        )
        .bind(sha256(key.as_bytes()))
        .fetch_optional(&core.db)
        .await?;
        let Some((id, created_by, count)) = row else { return Err(ApiError::Unauthorized) };
        if count > PER_MINUTE {
            return Err(ApiError::TooManyRequests {
                message: "Слишком много запросов: подождите минуту.".into(),
                retry_after_secs: 60,
            });
        }
        enabled(&core).await?;
        Ok(Self { id, created_by })
    }
}

async fn enabled(core: &Core) -> ApiResult<()> {
    let s: HrSettings = settings::load(&core.db).await?;
    if s.enabled {
        return Ok(());
    }
    Err(ApiError::Refused {
        code: "hr_disabled", message: "Приём кадровых событий выключен.".into()
    })
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct HrSubmit {
    /// До 100 событий.
    #[schema(value_type = Vec<HrEventInput>)]
    pub events: Vec<Value>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct HrSubmitted {
    /// По одному итогу на событие, в том же порядке.
    pub results: Vec<HrResult>,
}

/// Принять кадровые события. Ключ — `Authorization: Bearer pult_hr_…` со страницы «Кадровые события».
#[utoipa::path(post, path = "/api/helpdesk/hr/events", tag = "integrations", request_body = HrSubmit,
    responses((status = 200, body = HrSubmitted), (status = 401, body = pult_core::error::ErrorBody),
              (status = 403, body = pult_core::error::ErrorBody), (status = 429, body = pult_core::error::ErrorBody)))]
async fn submit_events(State(core): State<Core>, key: HrKey, Json(b): Json<HrSubmit>) -> ApiResult<Json<HrSubmitted>> {
    if b.events.is_empty() || b.events.len() > MAX_EVENTS {
        return Err(ApiError::bad_request("invalid_events", format!("В запросе — от 1 до {MAX_EVENTS} событий.")));
    }
    let today = hr::today(&core.db).await?;
    let items = b
        .events
        .into_iter()
        .map(|v| {
            // Источник узнаёт своё событие, даже если остальное не разобрать.
            let event_id = match &v["event_id"] {
                Value::String(s) => s.chars().take(100).collect(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            };
            (event_id, serde_json::from_value::<HrEventInput>(v))
        })
        .map(|(event_id, e)| match e {
            Ok(e) => (event_id, hr::clean(&e, today)),
            Err(_) => (event_id, Err("Неверный формат события.".to_string())),
        })
        .collect();
    let by = Submitter { key: Some(key.id), user: key.created_by, actor: Actor::default() };
    Ok(Json(HrSubmitted { results: hr::submit(&core, &by, hr::unique(items)).await? }))
}

// ------------------------------------------------------------------ CSV

#[derive(Debug, Deserialize, ToSchema)]
pub struct HrCsvInput {
    /// Файл в base64: UTF-8 или Windows-1251, до 1 МБ и 1000 строк.
    pub file: String,
    /// `hash` проверки, которую человек подтвердил. Пусто или файл с тех пор изменился — только проверить.
    #[serde(default)]
    pub confirm: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct HrCsvRow {
    /// Номер строки файла.
    pub line: usize,
    pub event_id: String,
    /// `hire`, `dismissal`, `transfer`; пусто — отмена или ошибка.
    pub kind: Option<String>,
    pub name: String,
    pub date: String,
    /// Как у API (`accepted`, `unchanged`, `invalid`…); при проверке — что будет.
    pub result: String,
    pub message: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct HrCsv {
    pub applied: bool,
    /// Что проверено: вернуть в `confirm`.
    pub hash: String,
    pub rows: Vec<HrCsvRow>,
}

/// Проверить CSV с кадровыми событиями или принять его строки без ошибок.
#[utoipa::path(post, path = "/api/admin/helpdesk/hr/csv", tag = "helpdesk", request_body = HrCsvInput,
    responses((status = 200, body = HrCsv)))]
async fn hr_csv(State(core): State<Core>, user: CurrentUser, Json(b): Json<HrCsvInput>) -> ApiResult<Json<HrCsv>> {
    user.require(&EVENTS)?;
    enabled(&core).await?;
    let bad = |m: &str| ApiError::bad_request("invalid_file", m);
    let bytes = STANDARD.decode(b.file.as_bytes()).map_err(|_| bad("Файл не прочитан."))?;
    let hash = STANDARD.encode(sha256(&bytes));
    let apply = b.confirm.is_some_and(|h| h == hash);
    let text = hr_csv::decode(&bytes).map_err(bad)?;
    let today = hr::today(&core.db).await?;
    let mut rows = Vec::new();
    let mut items = Vec::new();
    for (line, r) in hr_csv::parse(&text).map_err(|m| bad(&m))? {
        let (e, c) = match r {
            Ok(e) => {
                let c = hr::clean(&e, today);
                (e, c)
            }
            Err(m) => (HrEventInput::default(), Err(m)),
        };
        let kind = matches!(c, Ok(Clean::Event { .. })).then(|| e.kind.clone());
        let name = format!("{} {}", e.last_name, e.first_name).trim().chars().take(200).collect();
        let event_id: String = e.event_id.chars().take(100).collect();
        items.push((event_id.clone(), c));
        rows.push(HrCsvRow { line, event_id, kind, name, date: e.date, result: String::new(), message: None });
    }
    let items = hr::unique(items);
    let results = if apply {
        let by = Submitter { key: None, user: user.user_id, actor: user.actor.clone() };
        hr::submit(&core, &by, items).await?
    } else {
        hr::preview(&core.db, items).await?
    };
    for (row, r) in rows.iter_mut().zip(results) {
        row.result = r.result;
        row.message = r.message;
    }
    Ok(Json(HrCsv { applied: apply, hash, rows }))
}

// ------------------------------------------------------------------ Настройки и ключи

#[derive(Debug, Serialize, sqlx::FromRow, ToSchema)]
pub struct HrKeyView {
    pub id: Uuid,
    pub name: String,
    pub created_by_name: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    pub expires_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_used_at: Option<OffsetDateTime>,
    /// Отозван или истёк.
    pub dead: bool,
    /// Создатель отключён: ключ работает, решите, нужен ли он.
    pub owner_disabled: bool,
}

/// Типовой сценарий вида события.
#[derive(Debug, Serialize, ToSchema)]
pub struct HrScenario {
    /// `onboarding`, `temporary`, `offboarding`, `transfer`.
    pub code: String,
    pub name: String,
    /// Почему не запустится; пусто — готов.
    pub problem: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct HrStatus {
    pub settings: HrSettings,
    pub scenarios: Vec<HrScenario>,
    /// Без права на настройки — пусто.
    pub keys: Vec<HrKeyView>,
    pub review: i64,
    pub held: HrHeld,
}

/// Сколько событий ждёт подтверждения администратора.
#[derive(Debug, Serialize, sqlx::FromRow, ToSchema)]
pub struct HrHeld {
    pub hire: i64,
    pub dismissal: i64,
    pub transfer: i64,
}

fn can_view(user: &CurrentUser) -> ApiResult<()> {
    if user.grants.has(&EVENTS) || user.grants.has(&MANAGE) { Ok(()) } else { Err(ApiError::Forbidden) }
}

async fn status(core: &Core, user: &CurrentUser) -> ApiResult<HrStatus> {
    let mut scenarios = Vec::new();
    for code in ["onboarding", "temporary", "offboarding", "transfer"] {
        let row: Option<(Uuid, String)> = sqlx::query_as("SELECT id, name FROM scenarios WHERE code = $1")
            .bind(code)
            .fetch_optional(&core.db)
            .await?;
        let (name, problem) = match row {
            None => (code.to_string(), Some(l10n::tr("Сценарий не найден.").into_owned())),
            Some((id, name)) => match triggers::launchable(&core.db, id).await {
                Ok(_) => (name, None),
                Err(ApiError::BadRequest { message, .. }) => (name, Some(l10n::tr(&message).into_owned())),
                Err(e) => return Err(e),
            },
        };
        scenarios.push(HrScenario { code: code.into(), name, problem });
    }
    let keys = if user.grants.has(&MANAGE) {
        sqlx::query_as(
            "SELECT k.id, k.name, k.expires_at, k.last_used_at,
                    (k.revoked_at IS NOT NULL OR k.expires_at <= now()) AS dead, NOT u.is_active AS owner_disabled,
                    coalesce(nullif(trim(concat_ws(' ', p.last_name, p.first_name)), ''), a.sam_account_name) AS created_by_name
               FROM hr_keys k JOIN users u ON u.id = k.created_by LEFT JOIN persons p ON p.id = u.person_id
               LEFT JOIN ad_accounts a ON a.id = u.ad_account_id ORDER BY dead, k.created_at DESC LIMIT 100",
        )
        .fetch_all(&core.db)
        .await?
    } else {
        Vec::new()
    };
    let review =
        sqlx::query_scalar("SELECT count(*) FROM hr_events WHERE status = 'review'").fetch_one(&core.db).await?;
    let held = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE kind = 'hire') AS hire, count(*) FILTER (WHERE kind = 'dismissal') AS dismissal,
                count(*) FILTER (WHERE kind = 'transfer') AS transfer
           FROM hr_events WHERE status = 'held'",
    )
    .fetch_one(&core.db)
    .await?;
    Ok(HrStatus { settings: settings::load(&core.db).await?, scenarios, keys, review, held })
}

/// Кадровые события: настройки, готовность сценариев, ключи.
#[utoipa::path(get, path = "/api/admin/helpdesk/hr", tag = "helpdesk", responses((status = 200, body = HrStatus)))]
async fn hr_status(State(core): State<Core>, user: CurrentUser) -> ApiResult<Json<HrStatus>> {
    can_view(&user)?;
    Ok(Json(status(&core, &user).await?))
}

/// Сохранить настройки кадровых событий.
#[utoipa::path(put, path = "/api/admin/helpdesk/hr", tag = "helpdesk", request_body = HrSettings,
    responses((status = 200, body = HrStatus)))]
async fn put_hr_settings(
    State(core): State<Core>,
    user: CurrentUser,
    Json(b): Json<HrSettings>,
) -> ApiResult<Json<HrStatus>> {
    user.require(&MANAGE)?;
    b.validate().map_err(|m| ApiError::bad_request("invalid_settings", m))?;
    let before: HrSettings = settings::load(&core.db).await?;
    let mut tx = core.db.begin().await?;
    settings::save(&mut *tx, &b, Some(user.user_id)).await?;
    audit::record(
        &mut *tx,
        &user.actor,
        Entry::new("hr.settings", Source::Portal).details(json!({"changes": audit::diff(&json!(before), &json!(b))})),
    )
    .await?;
    hr::enqueue(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(status(&core, &user).await?))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct HrKeyInput {
    pub name: String,
    /// Срок: от 1 до 730 дней.
    pub days: i32,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct HrKeyCreated {
    pub id: Uuid,
    /// Показывается один раз.
    pub key: String,
}

/// Выпустить ключ кадровой системы: только подавать события.
#[utoipa::path(post, path = "/api/admin/helpdesk/hr/keys", tag = "helpdesk", request_body = HrKeyInput,
    responses((status = 201, body = HrKeyCreated)))]
async fn create_hr_key(
    State(core): State<Core>,
    user: CurrentUser,
    Json(b): Json<HrKeyInput>,
) -> ApiResult<(StatusCode, Json<HrKeyCreated>)> {
    user.require(&MANAGE)?;
    let name = b.name.trim();
    if name.is_empty() || name.chars().count() > 100 || !(1..=730).contains(&b.days) {
        return Err(ApiError::bad_request("invalid_key", "Укажите название ключа (до 100 знаков) и срок до 730 дней."));
    }
    let key = format!("{PREFIX}{}", random_token(32).map_err(ApiError::internal)?);
    let mut tx = core.db.begin().await?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO hr_keys (name, key_hash, created_by, expires_at)
         VALUES ($1, $2, $3, now() + make_interval(days => $4)) RETURNING id",
    )
    .bind(name)
    .bind(sha256(key.as_bytes()))
    .bind(user.user_id)
    .bind(b.days)
    .fetch_one(&mut *tx)
    .await?;
    audit::record(
        &mut *tx,
        &user.actor,
        Entry::new("hr.key.create", Source::Portal).object("hr_key", id).details(json!({"name": name, "days": b.days})),
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(HrKeyCreated { id, key })))
}

/// Отозвать ключ кадровой системы.
#[utoipa::path(delete, path = "/api/admin/helpdesk/hr/keys/{id}", tag = "helpdesk", params(("id" = Uuid, Path)),
    responses((status = 204)))]
async fn revoke_hr_key(State(core): State<Core>, user: CurrentUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    user.require(&MANAGE)?;
    let mut tx = core.db.begin().await?;
    let name: Option<String> =
        sqlx::query_scalar("UPDATE hr_keys SET revoked_at = now() WHERE id = $1 AND revoked_at IS NULL RETURNING name")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let name = name.ok_or(ApiError::NotFound)?;
    let entry = Entry::new("hr.key.revoke", Source::Portal).object("hr_key", id).details(json!({"name": name}));
    audit::record(&mut *tx, &user.actor, entry).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ------------------------------------------------------------------ Журнал и разбор

#[derive(Debug, Deserialize, IntoParams)]
pub struct HrFilter {
    /// `hire`, `dismissal`, `transfer`.
    pub kind: Option<String>,
    /// `new`, `review`, `held`, `ticket`, `cancelled`, `dismissed`.
    pub status: Option<String>,
    /// По умолчанию 50, не больше 200.
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct HrEvents {
    pub items: Vec<HrEvent>,
    pub total: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct HrEvent {
    pub id: Uuid,
    pub event_id: String,
    pub kind: String,
    pub status: String,
    pub employee_id: String,
    pub name: String,
    pub department: String,
    pub position: String,
    pub room: String,
    pub manager_id: String,
    pub date: String,
    pub end_date: String,
    /// Почему ждёт разбора.
    pub reason: Option<String>,
    /// Причину снимает подтверждение.
    pub needs_confirm: bool,
    /// Пришло после начала изменений в AD: `cancelled` или `changed`.
    pub late: Option<String>,
    /// `api`, `csv`.
    pub source: String,
    pub person_id: Option<Uuid>,
    pub person_name: Option<String>,
    pub ticket_number: Option<i64>,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    pub received_at: OffsetDateTime,
}

#[derive(sqlx::FromRow)]
struct EventRow {
    id: Uuid,
    event_id: String,
    kind: String,
    status: String,
    employee_id: String,
    data: Value,
    reason: Option<String>,
    needs_confirm: bool,
    late: Option<Value>,
    source: String,
    person_id: Option<Uuid>,
    person_name: Option<String>,
    ticket_number: Option<i64>,
    received_at: OffsetDateTime,
}

/// Журнал кадровых событий: сначала ждущие человека, затем новые сверху.
#[utoipa::path(get, path = "/api/admin/helpdesk/hr/events", tag = "helpdesk", params(HrFilter),
    responses((status = 200, body = HrEvents)))]
async fn list_hr_events(
    State(core): State<Core>,
    user: CurrentUser,
    Query(f): Query<HrFilter>,
) -> ApiResult<Json<HrEvents>> {
    can_view(&user)?;
    let given = |s: Option<String>| s.filter(|s| !s.is_empty());
    let (kind, status) = (given(f.kind), given(f.status));
    let total: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM hr_events WHERE ($1::text IS NULL OR kind = $1) AND ($2::text IS NULL OR status = $2)",
    )
    .bind(&kind)
    .bind(&status)
    .fetch_one(&core.db)
    .await?;
    let rows: Vec<EventRow> = sqlx::query_as(
        "SELECT e.id, e.event_id, e.kind, e.status, e.employee_id, e.data, e.reason, e.needs_confirm, e.late, e.source,
                p.id AS person_id, nullif(trim(concat_ws(' ', p.last_name, p.first_name)), '') AS person_name,
                t.number AS ticket_number, e.received_at
           FROM hr_events e LEFT JOIN hr_employees h ON h.employee_id = e.employee_id
           LEFT JOIN persons p ON p.id = coalesce(e.person_id, h.person_id) LEFT JOIN tickets t ON t.id = e.ticket_id
          WHERE ($1::text IS NULL OR e.kind = $1) AND ($2::text IS NULL OR e.status = $2)
          ORDER BY (e.status IN ('review', 'held')) DESC, e.received_at DESC, e.id DESC LIMIT $3 OFFSET $4",
    )
    .bind(&kind)
    .bind(&status)
    .bind(f.limit.unwrap_or(50).clamp(1, 200))
    .bind(f.offset.unwrap_or(0).max(0))
    .fetch_all(&core.db)
    .await?;
    let mut items = Vec::with_capacity(rows.len());
    for r in rows {
        let d: Data = serde_json::from_value(r.data).map_err(ApiError::internal)?;
        items.push(HrEvent {
            id: r.id,
            event_id: r.event_id,
            kind: r.kind,
            status: r.status,
            employee_id: r.employee_id,
            name: d.name(),
            department: d.department,
            position: d.position,
            room: d.room,
            manager_id: d.manager_id,
            date: d.date,
            end_date: d.end_date,
            reason: r.reason.map(|s| l10n::tr(&s).into_owned()),
            needs_confirm: r.needs_confirm,
            late: r.late.map(|l| if l.get("cancelled").is_some() { "cancelled" } else { "changed" }.to_string()),
            source: r.source,
            person_id: r.person_id,
            person_name: r.person_name,
            ticket_number: r.ticket_number,
            received_at: r.received_at,
        });
    }
    Ok(Json(HrEvents { items, total }))
}

/// Разбор события; всё пусто — проверить ещё раз.
#[derive(Debug, Deserialize, ToSchema)]
pub struct HrResolve {
    /// Чей это табельный номер (увольнение, перевод).
    #[serde(default)]
    pub person_id: Option<Uuid>,
    /// Руководитель (приём, перевод).
    #[serde(default)]
    pub manager_id: Option<Uuid>,
    /// Подтвердить показанную причину.
    #[serde(default)]
    pub confirm: bool,
}

/// Разобрать событие: указать сотрудника, руководителя или подтвердить сомнение. Заявку создаст следующая проверка.
#[utoipa::path(post, path = "/api/admin/helpdesk/hr/events/{id}/resolve", tag = "helpdesk", params(("id" = Uuid, Path)),
    request_body = HrResolve, responses((status = 204)))]
async fn resolve_hr_event(
    State(core): State<Core>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
    Json(b): Json<HrResolve>,
) -> ApiResult<StatusCode> {
    user.require(&EVENTS)?;
    let mut tx = core.db.begin().await?;
    let row: Option<(String, String, Value, Option<String>, bool)> = sqlx::query_as(
        "SELECT kind, employee_id, data, reason, needs_confirm FROM hr_events
          WHERE id = $1 AND status = 'review' FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let (kind, employee, data, reason, needs_confirm) = row.ok_or(ApiError::NotFound)?;
    let d: Data = serde_json::from_value(data).map_err(ApiError::internal)?;
    if (kind == "hire" && b.person_id.is_some()) || (kind == "dismissal" && b.manager_id.is_some()) {
        return Err(ApiError::bad_request("invalid_resolve", "Этому событию такой выбор не нужен."));
    }
    let mut links = Vec::new();
    for (number, person) in [(&employee, b.person_id), (&d.manager_id, b.manager_id)] {
        let Some(person) = person else { continue };
        let found: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM persons WHERE id = $1 AND NOT is_archived)")
            .bind(person)
            .fetch_one(&mut *tx)
            .await?;
        if !found {
            return Err(ApiError::bad_request("invalid_resolve", "Сотрудник не найден или в архиве."));
        }
        if number.is_empty() {
            continue;
        }
        let before: Option<Uuid> = sqlx::query_scalar("SELECT person_id FROM hr_employees WHERE employee_id = $1")
            .bind(number)
            .fetch_optional(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO hr_employees (employee_id, person_id, linked_by) VALUES ($1, $2, $3)
             ON CONFLICT (employee_id) DO UPDATE SET person_id = EXCLUDED.person_id, linked_by = EXCLUDED.linked_by,
                                                     linked_at = now()",
        )
        .bind(number)
        .bind(person)
        .bind(user.user_id)
        .execute(&mut *tx)
        .await?;
        links.push(json!({"before": before, "after": person}));
    }
    let confirmed = reason.filter(|_| b.confirm && needs_confirm);
    sqlx::query(
        "UPDATE hr_events SET status = 'new', reason = NULL, needs_confirm = false,
                manager_person_id = coalesce($2, manager_person_id),
                confirmed = CASE WHEN $3 THEN '{}' ELSE confirmed END || array_remove(ARRAY[$4::text], NULL),
                involved = CASE WHEN $5 = ANY(involved) THEN involved ELSE involved || $5::uuid END
          WHERE id = $1",
    )
    .bind(id)
    .bind(b.manager_id)
    // Другой сотрудник — прежние подтверждения не про него.
    .bind(b.person_id.is_some())
    .bind(&confirmed)
    .bind(user.user_id)
    .execute(&mut *tx)
    .await?;
    audit::record(
        &mut *tx,
        &user.actor,
        Entry::new("hr.event.resolve", Source::Portal).object("hr_event", id).details(
            json!({"kind": kind, "person": b.person_id, "manager": b.manager_id, "links": links, "confirmed": confirmed}),
        ),
    )
    .await?;
    hr::enqueue(&mut tx).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Разобрано без заявки.
#[utoipa::path(post, path = "/api/admin/helpdesk/hr/events/{id}/dismiss", tag = "helpdesk", params(("id" = Uuid, Path)),
    responses((status = 204)))]
async fn dismiss_hr_event(State(core): State<Core>, user: CurrentUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    user.require(&EVENTS)?;
    let mut tx = core.db.begin().await?;
    let kind: Option<String> = sqlx::query_scalar(
        "UPDATE hr_events SET status = 'dismissed', queued_at = CASE WHEN status <> 'held' THEN queued_at END,
                updated_at = now() WHERE id = $1 AND status IN ('review', 'held')
         RETURNING kind",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let kind = kind.ok_or(ApiError::NotFound)?;
    let entry = Entry::new("hr.event.dismiss", Source::Portal).object("hr_event", id).details(json!({"kind": kind}));
    audit::record(&mut *tx, &user.actor, entry).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct HrRelease {
    /// `hire`, `dismissal`, `transfer`.
    pub kind: String,
    /// Сколько событий подтвердил человек; на сервере другое число — отказ `held_changed`.
    pub count: usize,
}

/// Подтвердить все события вида, остановленные защитой от лавины: по ним создадутся заявки.
#[utoipa::path(post, path = "/api/admin/helpdesk/hr/events/release", tag = "helpdesk", request_body = HrRelease,
    responses((status = 204), (status = 400, body = pult_core::error::ErrorBody)))]
async fn release_hr_events(
    State(core): State<Core>,
    user: CurrentUser,
    Json(b): Json<HrRelease>,
) -> ApiResult<StatusCode> {
    user.require(&MANAGE)?;
    let mut tx = core.db.begin().await?;
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE hr_events SET status = 'new', released_at = now(),
                involved = CASE WHEN $2 = ANY(involved) THEN involved ELSE involved || $2::uuid END
          WHERE kind = $1 AND status = 'held' RETURNING id",
    )
    .bind(&b.kind)
    .bind(user.user_id)
    .fetch_all(&mut *tx)
    .await?;
    if ids.len() != b.count || ids.is_empty() {
        let n = ids.len();
        return Err(ApiError::bad_request("held_changed", format!("Ждущих событий теперь {n}: подтвердите заново.")));
    }
    let details = json!({"kind": b.kind, "count": ids.len(), "events": ids});
    audit::record(&mut *tx, &user.actor, Entry::new("hr.event.release", Source::Portal).details(details)).await?;
    hr::enqueue(&mut tx).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
