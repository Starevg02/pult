//! Перенос учётки между OU и увольнение (ADR-0007, этап 4).
//!
//! - `user.move` — modifyDN с новым родителем, тот же RDN: из области записи в OU области или OU для создания
//!   учёток. В архивную OU переносит только увольнение; возврат из архива — отдельное право
//!   `directory.user.restore`. Учётка ищется по `objectGUID` (запомнен при запросе): повтор после выполненного
//!   переноса находит её уже на месте и не переносит снова. Имя (CN) занято в целевой OU — отказ, без суффиксов.
//! - `user.offboard` — одна операция из шагов: отключить, убрать из групп области записи (список «до» — в
//!   параметрах и аудите), записать `description` «Уволен ДД.ММ.ГГГГ, заявка #N», перенести в архивную OU.
//!   Всегда через согласование вторым человеком. Каждый запуск сверяет шаги с фактом в AD (учётку могли снова
//!   включить или добавить в группу между запусками) и доделывает недостающее; в параметрах — снимок «до» и
//!   ход выполнения для отчёта. Ошибка на середине — итог «не выполнена» с понятным состоянием, «Повторить»
//!   продолжает. Привилегированную группу внутри области Pult не меняет: она остаётся в отчёте «уберите вручную».
//!   После успеха пользователи Pult уволенного отключаются, сотрудник уходит в архив справочника.
//!
//! - `user.reinstate` — возврат уволенного, обратная операция увольнения (откат, этап 5): по ходу увольнения
//!   переносит из архивной OU в прежнюю, возвращает описание и группы «до» и в конце включает (если была
//!   включена). Порядок такой, чтобы сбой на середине оставлял учётку отключённой. Пользователи Pult и сотрудник
//!   справочника возвращаются тем же механизмом, что при включении учётки в AD; доступы, забранные при увольнении,
//!   не возвращаются — их запрашивают заново.
//!
//! Удаления учётки (`user.delete`) нет: уволенная учётка лежит в архивной OU, удаляет её администратор домена
//! вручную (RSAT), когда истекут сроки хранения.

use crate::{
    group_ops::public_error,
    ops::{self, Finished, Kind, Params},
    perm,
    zones::DirectorySettings,
};
use pult_ad::{
    AccountState, AdError, Change, DcPool, Moved, relocate,
    write::{PRIVILEGED_GROUP_CHANGE, PROTECTED},
};
use pult_core::{
    ApiError, ApiResult, Core,
    audit::{self, Actor, Entry, Source},
    rbac::{self, Grants},
    settings,
};
use pult_people::domain;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use std::collections::BTreeMap;
use time::Date;
use utoipa::ToSchema;
use uuid::Uuid;

/// Действие пункта чек-листа «Уволить в AD»: открывает форму увольнения, пункт выполняется вместе с операцией.
pub const CHECKLIST_ACTION: &str = "directory.offboard";

/// `user.move`: куда перенести учётку.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MoveSpec {
    /// Целевая OU (DN).
    pub to_ou: String,
    /// `objectGUID` учётки (запоминается при запросе): по нему её находит и повтор после переноса.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub guid: String,
    /// DN учётки при запросе.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub from_dn: String,
    /// Откуда операция начала переносить (DN прямо перед записью): по нему повтор после обрыва узнаёт, что
    /// перенос сделан ею самой.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub started_from: String,
    /// Откат возврата из архива: перенос обратно в архивную OU (ставит только откат, право
    /// `directory.user.restore`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub to_archive: bool,
}

/// `user.reinstate`: что вернуть после увольнения (по его ходу выполнения) и что уже сделано.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ReinstateSpec {
    /// `objectGUID` учётки (из увольнения).
    pub guid: String,
    /// DN учётки при запросе возврата.
    #[serde(default)]
    pub from_dn: String,
    /// Куда перенести (OU до увольнения); пусто — увольнение до переноса не дошло.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub to_ou: String,
    /// Включить в конце (до увольнения учётка была включена, увольнение её отключило).
    #[serde(default)]
    pub enable: bool,
    /// Группы, из которых увольнение убрало учётку.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    /// Описание до увольнения; не задано — увольнение описание не писало.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Доступов «Запроса доступа», забранных при увольнении: они не возвращаются.
    #[serde(default)]
    pub revoked_access: i64,
    #[serde(default)]
    pub done: ReinstateSteps,
}

/// Ход возврата: для отчёта и текста ошибки; что делать, каждый запуск решает по факту в AD.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ReinstateSteps {
    #[serde(default)]
    pub moved: bool,
    #[serde(default)]
    pub described: bool,
    /// В какие группы учётка возвращена.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<String>,
    /// Группы, в которые не вернуть: вне области записи, привилегированные или удалённые из AD.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
    /// Из них — группы ресурсов «Запроса доступа»: доступ запрашивают заново.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub access: Vec<String>,
    #[serde(default)]
    pub enabled: bool,
}

/// `user.offboard`: что сделать и что уже сделано.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OffboardSpec {
    /// Дата увольнения `ГГГГ-ММ-ДД`; не указана при запросе — сегодня по часовому поясу Helpdesk.
    #[serde(default)]
    pub date: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub guid: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub from_dn: String,
    /// Архивная OU на момент запроса — её видит согласующий.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub archive_ou: String,
    /// Что записать в `description`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Ход выполнения по шагам.
    #[serde(default)]
    pub done: OffboardSteps,
}

/// Ход увольнения. Флаги — для текста ошибки и отчёта; что делать, каждый запуск решает по факту в AD.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OffboardSteps {
    /// Была ли учётка включена до первого запуска (для аудита «было»).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_before: Option<bool>,
    #[serde(default)]
    pub disabled: bool,
    /// Группы области записи, в которых учётка была (снимок «до», дополняется найденными при повторе);
    /// `null` — ещё не прочитаны.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<Vec<String>>,
    /// Из каких групп уже убрана.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<String>,
    /// Группы вне области записи: Pult их не трогает (видно в отчёте).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<String>,
    /// Привилегированные группы внутри области: Pult их состав не меняет — уберите вручную (в отчёте).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub privileged: Vec<String>,
    #[serde(default)]
    pub described: bool,
    #[serde(default)]
    pub moved: bool,
    /// `description` до записи.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_before: Option<String>,
    /// Руководитель из AD (`manager`): ему — отчёт о выданном.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub manager_dn: String,
}

/// Дата `ГГГГ-ММ-ДД` между 2000 и 2200 годом.
pub fn parse_date(s: &str) -> Option<Date> {
    Date::parse(s.trim(), time::macros::format_description!("[year]-[month]-[day]"))
        .ok()
        .filter(|d| (2000..=2200).contains(&d.year()))
}

/// Текст `description` уволенного: «Уволен ДД.ММ.ГГГГ, заявка #N» (без заявки — «Уволен ДД.ММ.ГГГГ»).
pub fn description(date: Date, ticket: Option<i64>) -> String {
    let d = format!("{:02}.{:02}.{}", date.day(), u8::from(date.month()), date.year());
    match ticket {
        Some(n) => format!("Уволен {d}, заявка #{n}"),
        None => format!("Уволен {d}"),
    }
}

/// Что уже сделано — для текста ошибки: «учётка отключена, из групп убрана: 1 из 3, …».
pub fn progress(d: &OffboardSteps) -> String {
    let mut parts = vec![if d.disabled { "учётка отключена" } else { "учётка не отключена" }.to_string()];
    parts.push(match &d.groups {
        None => "группы не тронуты".to_string(),
        Some(g) if g.is_empty() => "групп области записи не было".to_string(),
        Some(g) => format!("из групп убрана: {} из {}", d.removed.len(), g.len()),
    });
    parts.push(if d.described { "описание записано" } else { "описание не записано" }.to_string());
    parts.push(if d.moved { "перенесена в архивную OU" } else { "не перенесена" }.to_string());
    parts.join(", ")
}

/// Ошибка увольнения на середине: состояние и причина.
fn stopped(d: &OffboardSteps, reason: &str) -> String {
    format!(
        "Увольнение не завершено ({}). Причина: {reason} Нажмите «Повторить» — выполнение продолжится с этого места.",
        progress(d)
    )
}

/// Учётка уже в этой OU.
fn parent_is(dn: &str, ou: &str) -> bool {
    relocate::split_rdn(dn).is_some_and(|(_, p)| pult_ad::dn::same_dn(p, ou))
}

const NO_ARCHIVE: &str =
    "Не задана архивная OU для уволенных («Настройки → Active Directory: изменения») — увольнение недоступно.";
const ALREADY_REQUESTED: &str = "Увольнение этой учётки уже запрошено и не завершено.";
/// Согласование больше не подходит для выполнения.
pub(crate) const STALE_APPROVAL: &str = "Согласование устарело (прошло больше 7 дней или учётку перенесли после \
                                         согласования) — нужно новое согласование: запросите увольнение заново.";
/// Сколько дней согласование увольнения годно для «Повторить».
pub(crate) const APPROVAL_DAYS: i64 = 7;
/// Индекс «одно незавершённое увольнение на учётку».
pub(crate) const OFFBOARD_ACTIVE: &str = "directory_operations_offboard_active";

/// Архивная OU не задана — увольнение недоступно.
pub(crate) fn no_archive() -> ApiError {
    ApiError::bad_request("archive_not_configured", NO_ARCHIVE.to_string())
}

/// Увольнение этой учётки уже ждёт согласования или выполняется.
pub(crate) fn already_requested() -> ApiError {
    ApiError::bad_request("already_requested", ALREADY_REQUESTED.to_string())
}

/// Нарушение индекса [`OFFBOARD_ACTIVE`] (параллельный второй запрос) — `already_requested`; второй откат той
/// же операции — `already_reverted`.
pub(crate) fn map_active(e: sqlx::Error) -> ApiError {
    match &e {
        sqlx::Error::Database(d) if d.code().as_deref() == Some("23505") && d.constraint() == Some(OFFBOARD_ACTIVE) => {
            already_requested()
        }
        sqlx::Error::Database(d)
            if d.code().as_deref() == Some("23505") && d.constraint() == Some(crate::revert::REVERTS_ACTIVE) =>
        {
            crate::revert::already_reverted()
        }
        _ => e.into(),
    }
}
const NO_APPROVER: &str = "Согласовать увольнение некому: нужен второй человек с правом «Увольнять в AD», не запросивший и не сам увольняемый.";
const NO_RIGHT: &str = "У запросившего больше нет права на эту операцию или учётка вне разрешённой области.";

// ------------------------------------------------------------------ Запрос

/// Учётка записи, её пул и служебные учётки Pult (чтения и записи) — их Pult не переносит и не увольняет.
async fn writer_pool(core: &Core) -> ApiResult<(DcPool, Vec<String>)> {
    let Some(dom) = domain::current(&core.db).await? else {
        return Err(ApiError::bad_request("ad_not_configured", "Домен AD не настроен."));
    };
    let Some((writer_dn, sealed)) = ops::writer(&core.db, dom.id).await? else {
        return Err(ApiError::bad_request("writer_not_configured", "Учётка записи в AD не настроена."));
    };
    let service = vec![writer_dn.clone(), dom.bind_dn.clone()];
    let mut cfg = dom.to_config(core)?;
    cfg.bind_dn = writer_dn;
    cfg.bind_password = core.secrets.decrypt(&sealed).map_err(ApiError::internal)?;
    let pool = DcPool::new(cfg).map_err(|e| ApiError::bad_request("ad_not_configured", public_error(&e)))?;
    Ok((pool, service))
}

fn unavailable(e: &AdError) -> ApiError {
    ApiError::Unavailable { code: "ad_unavailable", message: public_error(e) }
}

/// Сегодня по часовому поясу Helpdesk (настройка «Часовой пояс»).
pub(crate) async fn today(db: &sqlx::PgPool) -> Result<Date, sqlx::Error> {
    let tz = timezone(db).await?;
    sqlx::query_scalar("SELECT (now() AT TIME ZONE $1)::date").bind(tz).fetch_one(db).await
}

/// Часовой пояс Helpdesk; неизвестный базе — UTC (то же правило, что в Helpdesk).
pub(crate) async fn timezone(db: &sqlx::PgPool) -> Result<String, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT coalesce((SELECT name FROM pg_timezone_names
                           WHERE name = coalesce((SELECT nullif(value->>'timezone', '') FROM settings
                                                   WHERE key = 'helpdesk'), 'Europe/Moscow') LIMIT 1), 'UTC')",
    )
    .fetch_one(db)
    .await
}

/// Дополнить параметры при запросе: `objectGUID` и DN учётки, архивная OU и описание. Привилегированные и
/// служебные учётки — отказ сразу (их не тронет и выполнение).
pub(crate) async fn prepare(
    core: &Core,
    s: &DirectorySettings,
    kind: Kind,
    account: Uuid,
    dn: &str,
    mut p: Params,
    ticket: Option<Uuid>,
) -> ApiResult<Params> {
    let bad = |code: &'static str, m: &str| ApiError::bad_request(code, m.to_string());
    if kind == Kind::Offboard {
        if s.archive_ou.is_empty() {
            return Err(no_archive());
        }
        if s.in_archive(dn) {
            return Err(bad("already_offboarded", "Учётка уже в архивной OU."));
        }
        let active: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM directory_operations WHERE account_id = $1 AND kind = 'user.offboard'
                             AND status IN ('approval', 'queued', 'running'))",
        )
        .bind(account)
        .fetch_one(&core.db)
        .await?;
        if active {
            return Err(already_requested());
        }
    }
    if let Some(m) = &p.move_to
        && parent_is(dn, &m.to_ou)
    {
        return Err(bad("invalid_operation", "Учётка уже в этой OU."));
    }
    let guid: String = sqlx::query_scalar("SELECT object_guid::text FROM ad_accounts WHERE id = $1")
        .bind(account)
        .fetch_one(&core.db)
        .await?;
    let (pool, service) = writer_pool(core).await?;
    if service.iter().any(|x| pult_ad::dn::same_dn(x, dn)) {
        return Err(bad("service_account", relocate::SERVICE_ACCOUNT));
    }
    // Компьютер (у него тоже objectClass=user) Pult не переносит и не увольняет.
    match pool.account_by_guid(&guid).await.map_err(|e| unavailable(&e))? {
        None => return Err(bad("no_account", "Учётки нет в AD.")),
        Some(l) if l.computer => return Err(bad("computer_account", relocate::COMPUTER)),
        Some(_) => {}
    }
    let state = pool.account_state(dn).await.map_err(|e| unavailable(&e))?;
    let Some(state) = state else {
        return Err(bad("no_account", "Учётки нет в AD."));
    };
    if state.protected {
        return Err(bad("protected_account", PROTECTED));
    }
    if let Some(m) = p.move_to.as_mut() {
        m.guid = guid.clone();
        m.from_dn = dn.to_string();
    }
    if let Some(r) = p.reinstate.as_mut() {
        r.guid = guid.clone();
        if r.from_dn.is_empty() {
            r.from_dn = dn.to_string();
        }
    }
    if let Some(o) = p.offboard.as_mut() {
        let date = match parse_date(&o.date) {
            Some(d) => d,
            None => today(&core.db).await?,
        };
        let number: Option<i64> = match ticket {
            Some(t) => {
                sqlx::query_scalar("SELECT number FROM tickets WHERE id = $1").bind(t).fetch_optional(&core.db).await?
            }
            None => None,
        };
        let lang = pult_core::l10n::default_lang(&core.db).await;
        o.date = date.to_string();
        o.description = pult_core::l10n::tr_to(lang, &description(date, number)).into_owned();
        o.archive_ou = s.archive_ou.clone();
        o.guid = guid;
        o.from_dn = dn.to_string();
        o.done = OffboardSteps::default();
    }
    Ok(p)
}

/// Кто согласует увольнение: активные с правом `directory.user.offboard` (и суперадминистраторы), кроме
/// запросившего и пользователей самой увольняемой учётки.
async fn approvers(
    db: impl sqlx::PgExecutor<'_>,
    except: Option<Uuid>,
    account: Uuid,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT DISTINCT u.id FROM users u
           JOIN user_roles ur ON ur.user_id = u.id JOIN roles r ON r.id = ur.role_id
          WHERE u.is_active AND u.id IS DISTINCT FROM $1 AND u.ad_account_id IS DISTINCT FROM $4
            AND (r.code = $2 OR EXISTS (SELECT 1 FROM role_permissions rp WHERE rp.role_id = r.id AND rp.permission = $3))",
    )
    .bind(except)
    .bind(pult_core::rbac::ROLE_SUPERADMIN)
    .bind(perm::OFFBOARD.code)
    .bind(account)
    .fetch_all(db)
    .await
}

/// Согласовать некому — отказ до записи операции.
pub(crate) async fn check_approvers(core: &Core, requester: Option<Uuid>, account: Uuid) -> ApiResult<()> {
    if approvers(&core.db, requester, account).await?.is_empty() {
        return Err(ApiError::bad_request("no_approver", NO_APPROVER));
    }
    Ok(())
}

/// Увольнение записано и ждёт согласования: уведомить согласующих, аудит.
pub(crate) async fn requested(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    requester: Option<Uuid>,
    account: Uuid,
    p: &Params,
    basis: &str,
) -> ApiResult<()> {
    let login: String = sqlx::query_scalar("SELECT sam_account_name FROM ad_accounts WHERE id = $1")
        .bind(account)
        .fetch_one(&mut **tx)
        .await?;
    let list = approvers(&mut **tx, requester, account).await?;
    if list.is_empty() {
        return Err(ApiError::bad_request("no_approver", NO_APPROVER));
    }
    let note = json!({"title": login, "operation": id, "login": login});
    for u in list {
        pult_core::notify::notify(&mut **tx, u, "directory.offboard_approval", note.clone()).await?;
    }
    let actor = Actor { user_id: requester, ..Actor::default() };
    audit::record(
        &mut **tx,
        &actor,
        Entry::new("directory.user.offboard_requested", Source::Portal)
            .object("ad_account", account)
            .details(json!({"operation": id, "login": login, "basis": basis, "offboard": p.offboard})),
    )
    .await?;
    Ok(())
}

// ------------------------------------------------------------------ Выполнение

const CLAIM: &str = "o.status, o.kind, o.account_id, o.params, o.requested_by, o.robot, o.on_behalf_of, o.basis,
        (SELECT t.number FROM tickets t WHERE t.id = o.ticket_id) AS ticket_number";

#[derive(sqlx::FromRow)]
struct Row {
    status: String,
    kind: String,
    account_id: Option<Uuid>,
    params: Option<Value>,
    requested_by: Option<Uuid>,
    robot: bool,
    on_behalf_of: Option<Uuid>,
    basis: String,
    ticket_number: Option<i64>,
}

struct Claim {
    kind: Kind,
    account: Uuid,
    params: Params,
    requested_by: Option<Uuid>,
    robot: bool,
    on_behalf_of: Option<Uuid>,
    basis: String,
    ticket_number: Option<i64>,
}

/// Причина отказа: текст для людей и, отдельно, диагностика контроллера (только в аудит).
struct Failure {
    msg: String,
    detail: Option<String>,
}

enum Perform {
    Retry(ApiError),
    Failed(Failure),
}

impl From<ApiError> for Perform {
    fn from(e: ApiError) -> Self {
        Self::Retry(e)
    }
}

impl From<sqlx::Error> for Perform {
    fn from(e: sqlx::Error) -> Self {
        Self::Retry(e.into())
    }
}

fn failed(msg: impl Into<String>) -> Perform {
    Perform::Failed(Failure { msg: msg.into(), detail: None })
}

/// Ошибка AD: нет связи — повторить задачу; иначе — отказ (текст без диагностики контроллера).
fn ad_failed(e: AdError) -> Perform {
    match e {
        AdError::Unavailable(_) => {
            Perform::Retry(ApiError::Unavailable { code: "ad_unavailable", message: e.to_string() })
        }
        e => Perform::Failed(Failure { msg: public_error(&e), detail: Some(e.to_string()) }),
    }
}

/// Итог выполнения.
struct Done {
    controller: String,
    before: Value,
    after: AccountState,
    changed: bool,
    verified: bool,
}

/// Выполнить перенос или увольнение (задача `directory.operation`).
pub(crate) async fn execute(core: &Core, op: Uuid, last_attempt: bool) -> ApiResult<Finished> {
    let claimed: Option<Row> = sqlx::query_as(&format!(
        "UPDATE directory_operations o SET status = 'running', started_at = now()
          WHERE o.id = $1 AND o.status = 'queued' RETURNING {CLAIM}" // SAFE: константа CLAIM
    ))
    .bind(op)
    .fetch_optional(&core.db)
    .await?;
    let row = match claimed {
        Some(r) => r,
        None => {
            let cur: Option<Row> =
                sqlx::query_as(&format!("SELECT {CLAIM} FROM directory_operations o WHERE o.id = $1")) // SAFE: константа CLAIM
                    .bind(op)
                    .fetch_optional(&core.db)
                    .await?;
            let Some(cur) = cur else { return Err(ApiError::NotFound) };
            if cur.status != "running" {
                return Ok(Finished { view: ops::view(&core.db, op).await?, fresh: false });
            }
            // Прошлое выполнение оборвалось (аренда истекла): забрать его атомарно — продолжает только тот, чей
            // UPDATE сдвинул started_at. Шаги сверяются с фактом в AD, так что повтор безопасен.
            let taken: Option<Uuid> = sqlx::query_scalar(
                "UPDATE directory_operations SET started_at = now()
                  WHERE id = $1 AND status = 'running' AND started_at <= now() - make_interval(secs => $2)
                  RETURNING id",
            )
            .bind(op)
            .bind(ops::RUNNING_TIMEOUT_SECS)
            .fetch_optional(&core.db)
            .await?;
            if taken.is_none() {
                return ops::still_running(core, op, last_attempt).await;
            }
            cur
        }
    };
    let kind =
        Kind::parse(&row.kind).ok_or_else(|| ApiError::internal(format!("неизвестная операция {}", row.kind)))?;
    let params: Params = match row.params {
        Some(v) => serde_json::from_value(v).map_err(ApiError::internal)?,
        None => Params::default(),
    };
    let mut c = Claim {
        kind,
        account: row.account_id.ok_or_else(|| ApiError::internal("у операции нет учётки"))?,
        params,
        requested_by: row.requested_by,
        robot: row.robot,
        on_behalf_of: row.on_behalf_of,
        basis: row.basis,
        ticket_number: row.ticket_number,
    };
    let r = match kind {
        Kind::Move => perform_move(core, op, &mut c).await,
        Kind::Reinstate => perform_reinstate(core, op, &mut c).await,
        _ => perform_offboard(core, op, &mut c).await,
    };
    match r {
        Ok(done) => finish(core, op, &c, Ok(done)).await,
        Err(Perform::Retry(e)) if last_attempt => {
            tracing::warn!(operation = %op, error = %e, "операция каталога: попытки исчерпаны");
            let lost = "нет связи с контроллерами домена, попытки исчерпаны.";
            let msg = match (&c.params.offboard, &c.params.reinstate) {
                (Some(o), _) => stopped(&o.done, lost),
                (_, Some(r)) => reinstate_stopped(r, lost),
                _ => "Нет связи с контроллерами домена: попытки исчерпаны. Нажмите «Повторить».".to_string(),
            };
            finish(core, op, &c, Err(Failure { msg, detail: Some(e.to_string()) })).await
        }
        Err(Perform::Retry(e)) => {
            // Нет связи с контроллерами: вернуть в очередь — задача повторится и продолжит с места остановки.
            sqlx::query("UPDATE directory_operations SET status = 'queued' WHERE id = $1 AND status = 'running'")
                .bind(op)
                .execute(&core.db)
                .await?;
            Err(e)
        }
        Err(Perform::Failed(f)) => finish(core, op, &c, Err(f)).await,
    }
}

/// Права запросившего сейчас: между запросом и выполнением их могли отозвать.
async fn grants_now(core: &Core, c: &Claim) -> ApiResult<Grants> {
    Ok(match c.requested_by {
        _ if c.robot => match c.on_behalf_of {
            Some(u) => rbac::robot_grants_for(&core.db, u).await?,
            None => rbac::robot_grants(&core.db).await?,
        },
        Some(user) => {
            let active: bool =
                sqlx::query_scalar("SELECT coalesce((SELECT is_active FROM users WHERE id = $1), false)")
                    .bind(user)
                    .fetch_one(&core.db)
                    .await?;
            if active { rbac::load_grants(&core.db, user).await? } else { Grants::default() }
        }
        None => Grants::default(),
    })
}

/// Пул записи для выполнения: ошибка настройки — отказ, а не повтор.
async fn pool_for_job(core: &Core) -> Result<(DcPool, Vec<String>), Perform> {
    writer_pool(core).await.map_err(|e| match e {
        ApiError::BadRequest { message, .. } => failed(message),
        e => Perform::Retry(e),
    })
}

/// Учётка по objectGUID: текущий DN. Компьютер или привилегированная учётка — отказ.
async fn locate(pool: &DcPool, guid: &str) -> Result<String, Perform> {
    match pool.account_by_guid(guid).await {
        Ok(Some(l)) if l.computer => Err(failed(relocate::COMPUTER)),
        Ok(Some(l)) if l.protected => Err(failed(PROTECTED)),
        Ok(Some(l)) => Ok(l.dn),
        Ok(None) => Err(failed(relocate::NOT_FOUND)),
        Err(e) => Err(ad_failed(e)),
    }
}

async fn read(pool: &DcPool, dn: &str) -> Result<AccountState, Perform> {
    match pool.account_state(dn).await {
        Ok(Some(s)) => Ok(s),
        Ok(None) => Err(failed(relocate::NOT_FOUND)),
        Err(e) => Err(ad_failed(e)),
    }
}

/// Запомнить, откуда переносится учётка (только у выполняющейся операции).
async fn save_move(db: &sqlx::PgPool, op: Uuid, c: &mut Claim, from: &str) -> Result<(), Perform> {
    if let Some(m) = &mut c.params.move_to {
        m.started_from = from.to_string();
    }
    sqlx::query(
        "UPDATE directory_operations SET params = jsonb_set(params, '{move_to,started_from}', to_jsonb($2::text))
          WHERE id = $1 AND status = 'running'",
    )
    .bind(op)
    .bind(from)
    .execute(db)
    .await?;
    Ok(())
}

async fn perform_move(core: &Core, op: Uuid, c: &mut Claim) -> Result<Done, Perform> {
    let m = c.params.move_to.clone().ok_or_else(|| failed("нет параметров переноса"))?;
    let grants = grants_now(core, c).await?;
    let s: DirectorySettings = settings::load(&core.db).await?;
    let (pool, service) = pool_for_job(core).await?;
    let current = locate(&pool, &m.guid).await?;
    // Повтор после выполненного переноса: учётка уже на месте — область проверяется по DN при запросе.
    let source = if parent_is(&current, &m.to_ou) { m.from_dn.as_str() } else { current.as_str() };
    if ops::authorize(&grants, &s, Kind::Move, source, None, &c.params).is_err() {
        return Err(failed(NO_RIGHT));
    }
    let there = parent_is(&current, &m.to_ou);
    if !there {
        save_move(&core.db, op, c, &current).await?;
    }
    let moved: Moved = match pool.move_account(&m.guid, &m.to_ou, &service).await {
        Ok(v) => v,
        Err(e) => {
            // AD отказал: переноса не было — если потом учётку перенесут вручную, повтор не припишет его себе, а
            // «Вернуть» не предложат. Код 0 — обрыв связи: перенос мог состояться.
            if !matches!(e, AdError::Unavailable(_) | AdError::Ldap { rc: 0, .. }) {
                save_move(&core.db, op, c, "").await?;
            }
            return Err(ad_failed(e));
        }
    };
    let after = read(&pool, &moved.after).await?;
    let verified = parent_is(&after.dn, &m.to_ou);
    // Уже на месте, а прошлый запуск начинал переносить: перенос сделан им (обрыв до записи итога).
    let resumed = there && !m.started_from.is_empty();
    Ok(Done {
        controller: moved.controller,
        before: json!({"dn": if resumed { m.started_from } else { moved.before }}),
        after,
        changed: moved.moved || resumed,
        verified,
    })
}

/// Запомнить ход выполнения: меняется только `params.offboard.done` и только у выполняющейся операции —
/// остальные параметры не перезаписываются.
async fn save(db: &sqlx::PgPool, op: Uuid, o: &OffboardSpec) -> Result<(), Perform> {
    sqlx::query(
        "UPDATE directory_operations SET params = jsonb_set(params, '{offboard,done}', $2)
          WHERE id = $1 AND status = 'running'",
    )
    .bind(op)
    .bind(serde_json::to_value(&o.done).map_err(ApiError::internal)?)
    .execute(db)
    .await?;
    Ok(())
}

async fn perform_offboard(core: &Core, op: Uuid, c: &mut Claim) -> Result<Done, Perform> {
    let grants = grants_now(core, c).await?;
    let s: DirectorySettings = settings::load(&core.db).await?;
    let mut o = c.params.offboard.clone().ok_or_else(|| failed("нет параметров увольнения"))?;
    let r = offboard_steps(core, op, &grants, &s, &c.params, &mut o).await;
    // Сделанное — в итог операции и в текст ошибки.
    c.params.offboard = Some(o.clone());
    match r {
        Ok(d) => Ok(d),
        Err(Perform::Failed(f)) => Err(Perform::Failed(Failure { msg: stopped(&o.done, &f.msg), detail: f.detail })),
        Err(e) => Err(e),
    }
}

/// Добавить DN в список, если такого (по [`pult_ad::dn::same_dn`]) ещё нет.
fn add_once(list: &mut Vec<String>, dn: &str) -> bool {
    if list.iter().any(|x| pult_ad::dn::same_dn(x, dn)) {
        return false;
    }
    list.push(dn.to_string());
    true
}

fn has(list: &[String], dn: &str) -> bool {
    list.iter().any(|x| pult_ad::dn::same_dn(x, dn))
}

/// Отказ AD «группа привилегированная» при удалении из неё.
fn privileged_refusal(e: &AdError) -> bool {
    matches!(e, AdError::Ldap { rc: 50, text } if text == PRIVILEGED_GROUP_CHANGE)
}

async fn offboard_steps(
    core: &Core,
    op: Uuid,
    grants: &Grants,
    s: &DirectorySettings,
    params: &Params,
    o: &mut OffboardSpec,
) -> Result<Done, Perform> {
    let (pool, service) = pool_for_job(core).await?;
    let mut dn = locate(&pool, &o.guid).await?;
    let archived = parent_is(&dn, &o.archive_ou);
    // Учётку перенесли после согласования (и не в архив) — согласовывали другое: нужно новое согласование.
    if !archived && !pult_ad::dn::same_dn(&dn, &o.from_dn) {
        return Err(failed(STALE_APPROVAL));
    }
    // Уже в архиве (прервалось после переноса): область — по DN при запросе.
    let source = if archived { o.from_dn.as_str() } else { dn.as_str() };
    if ops::authorize(grants, s, Kind::Offboard, source, None, params).is_err() {
        return Err(failed(NO_RIGHT));
    }
    if s.archive_ou.is_empty() || !pult_ad::dn::same_dn(&s.archive_ou, &o.archive_ou) {
        return Err(failed("Архивная OU из запроса больше не разрешена настройками — запросите увольнение заново."));
    }
    if service.iter().any(|x| pult_ad::dn::same_dn(x, &dn)) {
        return Err(failed(relocate::SERVICE_ACCOUNT));
    }
    // Факт в AD на этом запуске: от него, а не от отметок прошлых запусков, зависит, что делать.
    let start = read(&pool, &dn).await?;
    if start.protected {
        return Err(failed(PROTECTED));
    }
    let mut controller = String::new();
    let mut changed = false;
    // Снимок «до» — один раз, на первом запуске.
    if o.done.enabled_before.is_none() {
        o.done.enabled_before = Some(start.is_enabled());
        o.done.manager_dn = start.attr("manager").to_string();
        o.done.description_before = Some(start.attr("description").to_string());
        save(&core.db, op, o).await?;
    }
    // 1. Отключить — и на повторе, если учётку между запусками снова включили.
    if start.is_enabled() {
        let a = pool.apply(&dn, Change::SetEnabled(false)).await.map_err(ad_failed)?;
        if a.after.is_enabled() {
            return Err(failed("Повторное чтение из AD не подтвердило отключение."));
        }
        (controller, changed) = (a.controller, changed | a.changed);
    }
    if !o.done.disabled {
        o.done.disabled = true;
        save(&core.db, op, o).await?;
    }
    // 2. Группы: пересчёт «членство ∩ область записи» на каждом запуске — убирается всё, что осталось или
    // появилось. Снимок «до» дополняется новыми группами; группы вне области — в отчёт, Pult их не трогает.
    let (mine, other): (Vec<String>, Vec<String>) = start.member_of.iter().cloned().partition(|g| s.group_allowed(g));
    let snapshot = o.done.groups.get_or_insert_with(Vec::new);
    let mut noted = false;
    for g in &mine {
        noted |= add_once(snapshot, g);
    }
    for g in &other {
        noted |= add_once(&mut o.done.kept, g);
    }
    if noted || o.done.groups.as_ref().is_some_and(Vec::is_empty) {
        save(&core.db, op, o).await?;
    }
    for g in mine {
        if has(&o.done.privileged, &g) {
            continue;
        }
        let a = match pool.apply(&dn, Change::RemoveFromGroup { group_dn: &g }).await {
            Ok(a) => a,
            // Привилегированная группа (adminCount, вложена в административные): Pult её состав не меняет —
            // в отчёт «уберите вручную», увольнение продолжается.
            Err(e) if privileged_refusal(&e) => {
                add_once(&mut o.done.privileged, &g);
                save(&core.db, op, o).await?;
                continue;
            }
            Err(e) => return Err(ad_failed(e)),
        };
        if a.after.in_group(&g) {
            return Err(failed(format!("Повторное чтение из AD: учётка всё ещё в группе {g}.")));
        }
        if a.changed {
            let mut tx = core.db.begin().await?;
            crate::group_mirror::member_changed(&mut tx, &g, &a.after.dn, false).await?;
            tx.commit().await?;
        }
        (controller, changed) = (a.controller, changed | a.changed);
        add_once(&mut o.done.removed, &g);
        save(&core.db, op, o).await?;
    }
    // 3. Описание — по факту.
    if start.attr("description") != o.description {
        let want = BTreeMap::from([("description".to_string(), o.description.clone())]);
        let a = pool.apply(&dn, Change::SetAttributes(&want)).await.map_err(ad_failed)?;
        if a.after.attr("description") != o.description {
            return Err(failed("Повторное чтение из AD не подтвердило описание."));
        }
        (controller, changed) = (a.controller, changed | a.changed);
    }
    if !o.done.described {
        o.done.described = true;
        save(&core.db, op, o).await?;
    }
    // 4. Перенести в архивную OU.
    if !archived {
        let m = pool.move_account(&o.guid, &o.archive_ou, &service).await.map_err(ad_failed)?;
        (controller, changed) = (m.controller, changed | m.moved);
        dn = m.after;
    }
    if !o.done.moved {
        o.done.moved = true;
        save(&core.db, op, o).await?;
    }
    let after = read(&pool, &dn).await?;
    let verified = !after.is_enabled()
        && parent_is(&after.dn, &o.archive_ou)
        && after.attr("description") == o.description
        && after.member_of.iter().filter(|g| s.group_allowed(g)).all(|g| has(&o.done.privileged, g));
    Ok(Done {
        controller,
        before: json!({"dn": o.from_dn, "enabled": o.done.enabled_before,
                       "groups": o.done.groups, "description": o.done.description_before}),
        after,
        changed,
        verified,
    })
}

/// Запомнить ход возврата (только `params.reinstate.done` и только у выполняющейся операции).
async fn save_reinstate(db: &sqlx::PgPool, op: Uuid, r: &ReinstateSpec) -> Result<(), Perform> {
    sqlx::query(
        "UPDATE directory_operations SET params = jsonb_set(params, '{reinstate,done}', $2)
          WHERE id = $1 AND status = 'running'",
    )
    .bind(op)
    .bind(serde_json::to_value(&r.done).map_err(ApiError::internal)?)
    .execute(db)
    .await?;
    Ok(())
}

/// Что уже сделано при возврате — для текста ошибки.
pub fn reinstate_progress(r: &ReinstateSpec) -> String {
    let d = &r.done;
    let mut parts = Vec::new();
    if !r.to_ou.is_empty() {
        parts.push(if d.moved { "перенесена обратно" } else { "не перенесена" }.to_string());
    }
    if r.description.is_some() {
        parts.push(
            if d.described {
                "описание возвращено"
            } else {
                "описание не возвращено"
            }
            .to_string(),
        );
    }
    if !r.groups.is_empty() {
        parts.push(format!("в группы возвращена: {} из {}", d.added.len(), r.groups.len()));
    }
    if r.enable {
        parts.push(if d.enabled { "учётка включена" } else { "учётка не включена" }.to_string());
    }
    parts.join(", ")
}

/// Отказ AD «группа привилегированная» или «группы нет» при добавлении: группа пропускается (в отчёт).
fn group_skip(e: &AdError) -> bool {
    matches!(e, AdError::Ldap { rc: 50, text } if text == pult_ad::write::PRIVILEGED_GROUP || text == PRIVILEGED_GROUP_CHANGE)
        || matches!(e, AdError::Ldap { rc: 32, .. })
}

/// Возврат не доведён: состояние, причина и что делать (кнопки «Повторить» у возврата нет).
fn reinstate_stopped(r: &ReinstateSpec, reason: &str) -> String {
    format!(
        "Возврат не завершён ({}). Причина: {reason} Учётка остаётся отключённой, пока возврат не доведён: запросите «Вернуть» у увольнения ещё раз.",
        reinstate_progress(r)
    )
}

async fn perform_reinstate(core: &Core, op: Uuid, c: &mut Claim) -> Result<Done, Perform> {
    let grants = grants_now(core, c).await?;
    let s: DirectorySettings = settings::load(&core.db).await?;
    let mut r = c.params.reinstate.clone().ok_or_else(|| failed("нет параметров возврата"))?;
    let res = reinstate_steps(core, op, &grants, &s, &c.params, &mut r).await;
    c.params.reinstate = Some(r.clone());
    match res {
        Ok(d) => Ok(d),
        Err(Perform::Failed(f)) => {
            Err(Perform::Failed(Failure { msg: reinstate_stopped(&r, &f.msg), detail: f.detail }))
        }
        Err(e) => Err(e),
    }
}

async fn reinstate_steps(
    core: &Core,
    op: Uuid,
    grants: &Grants,
    s: &DirectorySettings,
    params: &Params,
    r: &mut ReinstateSpec,
) -> Result<Done, Perform> {
    let (pool, service) = pool_for_job(core).await?;
    let mut dn = locate(&pool, &r.guid).await?;
    let moved_back = !r.to_ou.is_empty() && parent_is(&dn, &r.to_ou);
    // Учётку перенесли после запроса (и не туда, куда возвращаем): запрашивали другое.
    if !moved_back && !pult_ad::dn::same_dn(&dn, &r.from_dn) {
        return Err(failed("Учётку перенесли после запроса возврата — запросите «Вернуть» заново."));
    }
    // Уже на месте (прервалось после переноса): область — по DN при запросе.
    let source = if moved_back { r.from_dn.as_str() } else { dn.as_str() };
    if ops::authorize(grants, s, Kind::Reinstate, source, None, params).is_err() {
        return Err(failed(NO_RIGHT));
    }
    if service.iter().any(|x| pult_ad::dn::same_dn(x, &dn)) {
        return Err(failed(relocate::SERVICE_ACCOUNT));
    }
    let start = read(&pool, &dn).await?;
    if start.protected {
        return Err(failed(PROTECTED));
    }
    // Остался в привилегированной группе (увольнение её не трогает) — включить его значит вернуть администратора
    // домена. Отказ сразу: иначе возврат остановился бы на последнем шаге.
    if r.enable && pool.is_privileged_account(&dn).await.map_err(ad_failed)? {
        return Err(failed(PROTECTED));
    }
    let before = json!({"dn": start.dn, "enabled": start.is_enabled(), "description": start.attr("description"),
                        "groups": start.member_of});
    let mut controller = String::new();
    let mut changed = false;
    // 1. Обратно в прежнюю OU.
    if !r.to_ou.is_empty() && !moved_back {
        let m = pool.move_account(&r.guid, &r.to_ou, &service).await.map_err(ad_failed)?;
        (controller, changed) = (m.controller, changed | m.moved);
        dn = m.after;
    }
    if !r.to_ou.is_empty() && !r.done.moved {
        r.done.moved = true;
        save_reinstate(&core.db, op, r).await?;
    }
    // 2. Описание «до».
    if let Some(want) = r.description.clone() {
        let cur = read(&pool, &dn).await?;
        if cur.attr("description") != want {
            let attrs = BTreeMap::from([("description".to_string(), want.clone())]);
            let a = pool.apply(&dn, Change::SetAttributes(&attrs)).await.map_err(ad_failed)?;
            if a.after.attr("description") != want {
                return Err(failed("Повторное чтение из AD не подтвердило описание."));
            }
            (controller, changed) = (a.controller, changed | a.changed);
        }
        if !r.done.described {
            r.done.described = true;
            save_reinstate(&core.db, op, r).await?;
        }
    }
    // 3. Группы «до»: только из области записи; привилегированные и удалённые — пропустить (в отчёт). Группы,
    // ставшие ресурсами «Запроса доступа» после запроса возврата, — тоже: доступ запрашивают заново.
    let access = crate::revert::access_groups(&core.db).await?;
    for g in r.groups.clone() {
        if has(&r.done.skipped, &g) {
            continue;
        }
        let by_access = has(&access, &g);
        if by_access {
            add_once(&mut r.done.access, &g);
        }
        if by_access || !s.group_allowed(&g) {
            add_once(&mut r.done.skipped, &g);
            save_reinstate(&core.db, op, r).await?;
            continue;
        }
        let a = match pool.apply(&dn, Change::AddToGroup { group_dn: &g }).await {
            Ok(a) => a,
            Err(e) if group_skip(&e) => {
                add_once(&mut r.done.skipped, &g);
                save_reinstate(&core.db, op, r).await?;
                continue;
            }
            Err(e) => return Err(ad_failed(e)),
        };
        if !a.after.in_group(&g) {
            return Err(failed(format!("Повторное чтение из AD: учётки нет в группе {g}.")));
        }
        if a.changed {
            let mut tx = core.db.begin().await?;
            crate::group_mirror::member_changed(&mut tx, &g, &a.after.dn, true).await?;
            tx.commit().await?;
        }
        (controller, changed) = (a.controller, changed | a.changed);
        if add_once(&mut r.done.added, &g) {
            save_reinstate(&core.db, op, r).await?;
        }
    }
    // 4. Включить — последним: сбой на середине оставляет учётку отключённой.
    if r.enable {
        let a = pool.apply(&dn, Change::SetEnabled(true)).await.map_err(ad_failed)?;
        if !a.after.is_enabled() {
            return Err(failed("Повторное чтение из AD не подтвердило включение."));
        }
        (controller, changed) = (a.controller, changed | a.changed);
        if !r.done.enabled {
            r.done.enabled = true;
            save_reinstate(&core.db, op, r).await?;
        }
    }
    let after = read(&pool, &dn).await?;
    let verified = (r.to_ou.is_empty() || parent_is(&after.dn, &r.to_ou))
        && r.description.as_deref().is_none_or(|d| after.attr("description") == d)
        && r.groups.iter().all(|g| has(&r.done.skipped, g) || after.in_group(g))
        && (!r.enable || after.is_enabled());
    Ok(Done { controller, before, after, changed, verified })
}

/// Итог: статус, «было/стало», ход шагов; учётка в справочнике — с новым DN; уволенный — в архив.
async fn finish(core: &Core, op: Uuid, c: &Claim, result: Result<Done, Failure>) -> ApiResult<Finished> {
    let params = serde_json::to_value(&c.params).map_err(ApiError::internal)?;
    let (before, after, changed, verified, error, detail, controller) = match &result {
        Ok(d) => {
            let err = (!d.verified).then(|| "Повторное чтение из AD не подтвердило изменение.".to_string());
            (
                Some(d.before.clone()),
                Some(ops::state_json(&d.after)),
                Some(d.changed),
                Some(d.verified),
                err,
                None,
                Some(d.controller.clone()),
            )
        }
        Err(f) => (None, None, None, None, Some(f.msg.clone()), f.detail.clone(), None),
    };
    let status = if verified == Some(true) { "done" } else { "failed" };
    // Точечная синхронизация: учётка в справочнике с новым DN (вне фильтра синхронизации — хотя бы DN).
    let synced = match &result {
        Ok(d) => match pool_for_job(core).await {
            Ok((pool, _)) => pool.account_by_dn(&d.after.dn).await.ok().flatten(),
            Err(_) => None,
        },
        Err(_) => None,
    };
    let mut tx = core.db.begin().await?;
    let updated = sqlx::query(
        "UPDATE directory_operations SET status = $2, before = $3, after = $4, changed = $5, verified = $6, error = $7,
                params = $8, finished_at = now() WHERE id = $1 AND status IN ('queued', 'running')",
    )
    .bind(op)
    .bind(status)
    .bind(&before)
    .bind(&after)
    .bind(changed)
    .bind(verified)
    .bind(&error)
    .bind(&params)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated == 0 {
        tx.rollback().await?;
        return Ok(Finished { view: ops::view(&core.db, op).await?, fresh: false });
    }
    if let Ok(d) = &result {
        match (&synced, domain::current(&core.db).await?) {
            (Some(acc), Some(dom)) => {
                pult_people::sync::upsert(&mut tx, dom.id, acc).await?;
            }
            _ => {
                sqlx::query("UPDATE ad_accounts SET dn = $2 WHERE id = $1")
                    .bind(c.account)
                    .bind(&d.after.dn)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        ops::store_state(&mut *tx, c.account, &d.after).await?;
        if c.kind == Kind::Offboard && status == "done" {
            // Уволенный: пользователи Pult отключены (сессии закрыты), сотрудник — в архиве справочника.
            pult_people::sync::deactivate(&mut tx, c.account).await?;
        }
        if c.kind == Kind::Reinstate && status == "done" && d.after.is_enabled() {
            // Возвращённый: как при включении учётки в AD — вход в Pult и сотрудник справочника (если в архив его
            // отправило отключение учётки, а не администратор).
            pult_people::sync::reactivate(&mut tx, c.account).await?;
        }
    }
    let actor = Actor { user_id: c.requested_by, ..Actor::default() };
    audit::record(
        &mut *tx,
        &actor,
        Entry::new(c.kind.audit_action(), Source::Job).object("ad_account", c.account).details(json!({
            "operation": op,
            "robot": c.robot,
            "on_behalf_of": c.on_behalf_of,
            "ticket": c.ticket_number,
            "basis": c.basis,
            "params": params,
            "before": before,
            "after": after,
            "changed": changed,
            "verified": verified,
            "controller": controller,
            "error": error,
            "error_detail": detail,
        })),
    )
    .await?;
    tx.commit().await?;
    Ok(Finished { view: ops::view(&core.db, op).await?, fresh: true })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn description_format() {
        let d = parse_date("2026-03-05").unwrap();
        assert_eq!(description(d, Some(42)), "Уволен 05.03.2026, заявка #42");
        assert_eq!(description(d, None), "Уволен 05.03.2026");
        assert!(parse_date("2026-13-01").is_none());
        assert!(parse_date("1999-12-31").is_none(), "вне диапазона");
        assert!(parse_date("05.03.2026").is_none());
        assert_eq!(parse_date(" 2026-03-05 "), Some(d));
    }

    #[test]
    fn progress_text() {
        let mut d = OffboardSteps::default();
        assert_eq!(progress(&d), "учётка не отключена, группы не тронуты, описание не записано, не перенесена");
        d.disabled = true;
        d.groups = Some(vec!["CN=a,DC=x".into(), "CN=b,DC=x".into(), "CN=c,DC=x".into()]);
        d.removed = vec!["CN=a,DC=x".into()];
        assert_eq!(progress(&d), "учётка отключена, из групп убрана: 1 из 3, описание не записано, не перенесена");
        d.groups = Some(Vec::new());
        d.described = true;
        d.moved = true;
        assert_eq!(
            progress(&d),
            "учётка отключена, групп области записи не было, описание записано, перенесена в архивную OU"
        );
        assert!(stopped(&d, "AD отклонил операцию.").contains("Нажмите «Повторить»"));
    }

    #[test]
    fn same_parent() {
        assert!(parent_is("CN=Иванов,OU=Staff,DC=x", "ou=staff, dc=x"));
        assert!(!parent_is("CN=Иванов,OU=Sub,OU=Staff,DC=x", "OU=Staff,DC=x"), "вложенная OU — другая");
        assert!(parent_is(r"CN=Иванов\, Иван,OU=Staff,DC=x", "OU=Staff,DC=x"));
    }

    #[test]
    fn params_round_trip() {
        let p: Params = serde_json::from_value(json!({"move_to": {"to_ou": "OU=A,DC=x"}})).unwrap();
        assert_eq!(p.move_to.as_ref().map(|m| m.to_ou.as_str()), Some("OU=A,DC=x"));
        assert_eq!(serde_json::to_value(&p).unwrap(), json!({"move_to": {"to_ou": "OU=A,DC=x"}}));
        let o: Params = serde_json::from_value(json!({"offboard": {"date": "2026-03-05"}})).unwrap();
        let spec = o.offboard.unwrap();
        assert_eq!((spec.date.as_str(), spec.done.groups.is_none()), ("2026-03-05", true));
    }
}
