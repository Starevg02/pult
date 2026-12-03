//! Отчёт «Изменения AD» (ADR-0007, этап 5): операции каталога за период — кто, что, с чем, чем кончилось.
//! Фильтры: период (по часовому поясу Helpdesk), кто запросил (сам или робот за него), вид операции, OU
//! (объект внутри OU или сама OU) и заявка. Итоги: выполнено, «уже было так», не удалось, ждёт согласования,
//! отклонено, в работе. Выгрузка CSV — с защитой от формул и только целиком: строк по фильтру больше предела —
//! отказ. Доступ — `directory.report` или `directory.manage`.
//!
//! Ошибки AD — как в журнале операций: в операции хранится текст без диагностики AD (её видит только аудит).

use crate::{ops::Kind, perm};
use axum::{
    Json,
    extract::{Query, State},
    http::header,
    response::{IntoResponse, Response},
};
use pult_ad::dn::{KEY_SEP, key};
use pult_core::{
    ApiError, ApiResult, Core, CurrentUser,
    audit::{self, Entry, Source},
    l10n::tr,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgConnection;
use std::collections::HashMap;
use time::{Date, OffsetDateTime};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

/// Сколько строк попадает в выгрузку; больше — отказ с просьбой сузить период.
pub const EXPORT_LIMIT: usize = 10_000;
/// Самый длинный период отчёта, дней.
const MAX_DAYS: i64 = 731;
/// Период по умолчанию, дней.
const DEFAULT_DAYS: i64 = 30;

#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AdChangesQuery {
    /// Начало периода, ГГГГ-ММ-ДД (по умолчанию — 30 дней назад).
    pub from: Option<String>,
    /// Конец периода включительно, ГГГГ-ММ-ДД (по умолчанию — сегодня).
    pub to: Option<String>,
    /// Кто запросил: id пользователя (сам или робот за него) или `robot` — все операции робота.
    pub requester: Option<String>,
    /// Вид операции (`group.add_member`, `user.offboard`…).
    pub kind: Option<String>,
    /// OU: объект операции внутри неё (или сама OU).
    pub ou: Option<String>,
    /// Номер заявки.
    pub ticket: Option<i64>,
    pub offset: Option<usize>,
    /// Строк на странице, до 500 (по умолчанию 100).
    pub limit: Option<usize>,
}

/// Итоги отчёта.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct AdChangesSummary {
    pub total: usize,
    /// Выполнено и что-то изменило в AD.
    pub done: usize,
    /// Выполнено, но AD не меняли: «уже было так».
    pub unchanged: usize,
    pub failed: usize,
    /// Ждёт согласования.
    pub approval: usize,
    /// Отклонено при согласовании.
    pub rejected: usize,
    /// В очереди или выполняется.
    pub pending: usize,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AdChangeRow {
    pub id: Uuid,
    pub number: i64,
    pub kind: String,
    /// `done`, `unchanged`, `failed`, `approval`, `rejected`, `pending`.
    pub outcome: String,
    /// Объект: логин учётки или имя группы.
    pub login: String,
    /// DN объекта.
    pub dn: String,
    pub group_dn: Option<String>,
    pub ticket_number: Option<i64>,
    pub basis: String,
    /// Кто запросил; у робота — за кого (если за человека).
    pub requested_by: Option<Uuid>,
    pub requested_by_name: Option<String>,
    pub robot: bool,
    pub error: Option<String>,
    /// Это откат операции №…
    pub reverts_number: Option<i64>,
    /// Операцию уже откатывают или откатили.
    pub reverted_by: Option<Uuid>,
    /// Подсказка для кнопки «Вернуть» (как в журнале операций).
    pub revertible: bool,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub finished_at: Option<OffsetDateTime>,
}

/// Кто запрашивал операции за период (для фильтра).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AdChangesRequester {
    pub id: Uuid,
    pub name: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AdChangesReport {
    pub from: String,
    pub to: String,
    pub summary: AdChangesSummary,
    pub rows: Vec<AdChangeRow>,
    /// Строк по фильтру (для страниц).
    pub total: usize,
    pub requesters: Vec<AdChangesRequester>,
}

#[derive(sqlx::FromRow)]
struct Raw {
    id: Uuid,
    number: i64,
    kind: String,
    outcome: String,
    login: String,
    target_dn: String,
    created_dn: Option<String>,
    after_dn: Option<String>,
    group_dn: Option<String>,
    ticket_number: Option<i64>,
    basis: String,
    requested_by: Option<Uuid>,
    on_behalf_of: Option<Uuid>,
    robot: bool,
    error: Option<String>,
    reverts_number: Option<i64>,
    reverted_by: Option<Uuid>,
    revertible: bool,
    created_at: OffsetDateTime,
    finished_at: Option<OffsetDateTime>,
}

/// Итог операции для отчёта. Создание без изменений (учётка уже была) — тоже «выполнено»: так отмечается
/// повтор после сбоя, а не «уже было так»; увольнение и возврат — по ходу выполнения.
const OUTCOME: &str = concat!(
    "CASE WHEN o.approval = 'rejected' THEN 'rejected'
            WHEN o.status = 'approval' THEN 'approval'
            WHEN o.status = 'failed' THEN 'failed'
            WHEN o.status = 'done' AND o.changed = false AND o.kind NOT IN ('user.create', 'group.create')
                 AND NOT ",
    crate::ops::steps_done_sql!(),
    " THEN 'unchanged'
            WHEN o.status = 'done' THEN 'done'
            ELSE 'pending' END"
);

const REVERTIBLE: &str = crate::ops::revertible_sql!();

/// Период: `$1` — с даты, `$2` — по дату включительно, `$3` — часовой пояс.
const PERIOD: &str = "o.created_at >= ($1::date::timestamp AT TIME ZONE $3)
            AND o.created_at < (($2::date + 1)::timestamp AT TIME ZONE $3)";

/// Остальные фильтры: `$4` — вид, `$5` — заявка, `$6` — кто запросил, `$7` — только робот, `$8` — DN объектов
/// внутри OU ([`dns_in_ou`]).
const FILTER: &str = "($4::text IS NULL OR o.kind = $4)
            AND ($5::bigint IS NULL OR o.ticket_id = (SELECT id FROM tickets WHERE number = $5))
            AND ($6::uuid IS NULL OR o.requested_by = $6 OR o.on_behalf_of = $6)
            AND (NOT $7 OR o.robot)
            AND ($8::text[] IS NULL OR o.target_dn IN (SELECT unnest($8::text[]))
                 OR o.created_dn IN (SELECT unnest($8::text[])) OR o.after->>'dn' IN (SELECT unnest($8::text[])))";

fn bad(m: &str) -> ApiError {
    ApiError::bad_request("invalid_report", m.to_string())
}

/// Открыть отчёт может управляющий каталогом или с правом на отчёт.
fn require(who: &CurrentUser) -> ApiResult<()> {
    if who.grants.has(&perm::REPORT) || who.grants.has(&perm::MANAGE) { Ok(()) } else { Err(ApiError::Forbidden) }
}

/// Период: даты проверены, начало не позже конца, не длиннее двух лет.
async fn period(db: &sqlx::PgPool, q: &AdChangesQuery) -> ApiResult<(Date, Date)> {
    let date = |s: &Option<String>| -> ApiResult<Option<Date>> {
        match s.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(None),
            Some(s) => crate::offboard::parse_date(s)
                .map(Some)
                .ok_or_else(|| bad("Дата — ГГГГ-ММ-ДД, между 2000 и 2200 годом.")),
        }
    };
    let (from, to) = (date(&q.from)?, date(&q.to)?);
    let to = match to {
        Some(t) => t,
        None => crate::offboard::today(db).await?,
    };
    let from = from.unwrap_or_else(|| to - time::Duration::days(DEFAULT_DAYS - 1));
    if from > to {
        return Err(bad("Начало периода позже конца."));
    }
    if (to - from).whole_days() >= MAX_DAYS {
        return Err(bad("Период отчёта — не больше двух лет."));
    }
    Ok((from, to))
}

/// DN объектов операций за период внутри OU (или сама OU). Ключ DN ([`pult_ad::dn::key`]) считает только Rust
/// (регистр кириллицы и экранирование — как в AD), отбор строк, итоги и страницы — в SQL по этим DN.
async fn dns_in_ou(db: &mut PgConnection, from: Date, to: Date, tz: &str, ou: &str) -> ApiResult<Vec<String>> {
    // SAFE: в format! — только константа PERIOD; значения — параметры.
    let all: Vec<String> = sqlx::query_scalar(&format!(
        "SELECT DISTINCT d.dn FROM directory_operations o
          CROSS JOIN LATERAL (VALUES (o.target_dn), (o.created_dn), (o.after->>'dn')) d(dn)
          WHERE {PERIOD} AND d.dn <> ''"
    ))
    .bind(from.to_string())
    .bind(to.to_string())
    .bind(tz)
    .fetch_all(db)
    .await?;
    let ou = key(ou);
    let inside = format!("{KEY_SEP}{ou}");
    Ok(all
        .into_iter()
        .filter(|d| {
            let k = key(d);
            k == ou || k.ends_with(&inside)
        })
        .collect())
}

fn summarize(counts: &[(String, i64)]) -> AdChangesSummary {
    let mut s = AdChangesSummary::default();
    for (outcome, n) in counts {
        let n = usize::try_from(*n).unwrap_or_default();
        s.total += n;
        match outcome.as_str() {
            "done" => s.done += n,
            "unchanged" => s.unchanged += n,
            "failed" => s.failed += n,
            "approval" => s.approval += n,
            "rejected" => s.rejected += n,
            _ => s.pending += n,
        }
    }
    s
}

/// Имена пользователей Pult: «Фамилия Имя», иначе имя или логин учётки.
async fn names(db: &mut PgConnection, ids: &[Uuid]) -> Result<HashMap<Uuid, String>, sqlx::Error> {
    let rows: Vec<(Uuid, Option<String>)> = sqlx::query_as(
        "SELECT u.id, coalesce(nullif(trim(concat_ws(' ', p.last_name, p.first_name)), ''), a.display_name,
                a.sam_account_name)
           FROM users u JOIN ad_accounts a ON a.id = u.ad_account_id LEFT JOIN persons p ON p.id = u.person_id
          WHERE u.id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(|(id, n)| (id, n.unwrap_or_default())).collect())
}

/// Отчёт: итоги по фильтру, страница строк (`offset`, `limit`), кто запрашивал.
pub(crate) async fn build(
    core: &Core,
    who: &CurrentUser,
    q: &AdChangesQuery,
    offset: usize,
    limit: usize,
) -> ApiResult<AdChangesReport> {
    if !pult_core::org::module_enabled(core, pult_core::org::Gated::Directory).await {
        return Err(ApiError::NotFound);
    }
    require(who)?;
    let (from, to) = period(&core.db, q).await?;
    let kind = match q.kind.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
        Some(k) => Some(Kind::parse(k).ok_or_else(|| bad("Неизвестный вид операции."))?.code()),
        None => None,
    };
    let (requester, robot_only) = match q.requester.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
        None => (None, false),
        Some("robot") => (None, true),
        Some(r) => (Some(Uuid::parse_str(r).map_err(|_| bad("Неверный идентификатор пользователя."))?), false),
    };
    let ou = q.ou.as_deref().map(str::trim).filter(|o| !o.is_empty());
    if let Some(o) = ou
        && !crate::zones::is_dn(o)
    {
        return Err(bad(&format!("Это не DN: {o}")));
    }
    let tz = crate::offboard::timezone(&core.db).await?;
    // Итоги и строки — по одному снимку: страница и выгрузка не расходятся с итогами.
    let mut tx = core.db.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY").execute(&mut *tx).await?;
    let dns = match ou {
        Some(o) => Some(dns_in_ou(&mut tx, from, to, &tz, o).await?),
        None => None,
    };
    // SAFE: в format! — только константы OUTCOME, PERIOD и FILTER; значения фильтров — параметры.
    let counts: Vec<(String, i64)> = sqlx::query_as(&format!(
        "SELECT x.outcome, count(*) FROM (SELECT {OUTCOME} AS outcome FROM directory_operations o
          WHERE {PERIOD} AND {FILTER}) x GROUP BY x.outcome"
    ))
    .bind(from.to_string())
    .bind(to.to_string())
    .bind(&tz)
    .bind(kind)
    .bind(q.ticket)
    .bind(requester)
    .bind(robot_only)
    .bind(&dns)
    .fetch_all(&mut *tx)
    .await?;
    let summary = summarize(&counts);
    // SAFE: в format! — только константы OUTCOME, REVERTIBLE, PERIOD и FILTER; значения фильтров — параметры.
    let raw: Vec<Raw> = sqlx::query_as(&format!(
        "SELECT o.id, o.number, o.kind, {OUTCOME} AS outcome,
                coalesce(a.sam_account_name, o.params->'create'->>'login', o.params->'group'->>'sam',
                         o.params->'group_target'->>'sam', '') AS login,
                o.target_dn, o.created_dn, o.after->>'dn' AS after_dn, o.group_dn, t.number AS ticket_number,
                o.basis, o.requested_by, o.on_behalf_of, o.robot, o.error,
                (SELECT ro.number FROM directory_operations ro WHERE ro.id = o.reverts) AS reverts_number,
                (SELECT r.id FROM directory_operations r WHERE r.reverts = o.id AND r.status <> 'failed' LIMIT 1)
                  AS reverted_by,
                {REVERTIBLE} AS revertible,
                o.created_at, o.finished_at
           FROM directory_operations o
           LEFT JOIN ad_accounts a ON a.id = o.account_id
           LEFT JOIN tickets t ON t.id = o.ticket_id
          WHERE {PERIOD} AND {FILTER}
          ORDER BY o.created_at DESC, o.number DESC
          LIMIT $9 OFFSET $10"
    ))
    .bind(from.to_string())
    .bind(to.to_string())
    .bind(&tz)
    .bind(kind)
    .bind(q.ticket)
    .bind(requester)
    .bind(robot_only)
    .bind(&dns)
    .bind(i64::try_from(limit).unwrap_or(i64::MAX))
    .bind(i64::try_from(offset).unwrap_or(i64::MAX))
    .fetch_all(&mut *tx)
    .await?;
    // Кто запрашивал за период (человек или тот, за кого действовал робот) — для фильтра, без остальных фильтров.
    // SAFE: в format! — только константа PERIOD; значения — параметры.
    let mut ids: Vec<Uuid> = sqlx::query_scalar(&format!(
        "SELECT DISTINCT coalesce(o.requested_by, o.on_behalf_of) FROM directory_operations o
          WHERE {PERIOD} AND coalesce(o.requested_by, o.on_behalf_of) IS NOT NULL"
    ))
    .bind(from.to_string())
    .bind(to.to_string())
    .bind(&tz)
    .fetch_all(&mut *tx)
    .await?;
    ids.extend(raw.iter().filter_map(|r| r.requested_by.or(r.on_behalf_of)));
    ids.sort_unstable();
    ids.dedup();
    let names = names(&mut tx, &ids).await?;
    tx.commit().await?;
    let robot = tr("Робот").into_owned();
    let rows: Vec<AdChangeRow> = raw
        .into_iter()
        .map(|r| {
            let person = r.requested_by.or(r.on_behalf_of);
            let person_name = person.and_then(|p| names.get(&p).cloned());
            let requested_by_name = match (r.robot, person_name) {
                (true, Some(n)) => Some(format!("{robot} ({n})")),
                (true, None) => Some(robot.clone()),
                (false, n) => n,
            };
            let dn = r.after_dn.clone().filter(|d| !d.is_empty()).or(r.created_dn.clone()).unwrap_or(r.target_dn);
            AdChangeRow {
                id: r.id,
                number: r.number,
                kind: r.kind,
                outcome: r.outcome,
                login: r.login,
                dn,
                group_dn: r.group_dn,
                ticket_number: r.ticket_number,
                basis: tr(&r.basis).into_owned(),
                requested_by: person,
                requested_by_name,
                robot: r.robot,
                error: r.error.map(|e| tr(&e).into_owned()),
                reverts_number: r.reverts_number,
                reverted_by: r.reverted_by,
                revertible: r.revertible,
                created_at: r.created_at,
                finished_at: r.finished_at,
            }
        })
        .collect();
    let mut requesters: Vec<AdChangesRequester> =
        names.into_iter().map(|(id, name)| AdChangesRequester { id, name }).collect();
    requesters.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.id.cmp(&b.id)));
    Ok(AdChangesReport { from: from.to_string(), to: to.to_string(), total: summary.total, summary, rows, requesters })
}

/// Подпись вида операции для выгрузки.
pub fn kind_label(kind: &str) -> &'static str {
    match Kind::parse(kind) {
        Some(Kind::AddMember) => "Добавить в группу",
        Some(Kind::RemoveMember) => "Убрать из группы",
        Some(Kind::Unlock) => "Разблокировать",
        Some(Kind::Enable) => "Включить учётку",
        Some(Kind::Disable) => "Отключить учётку",
        Some(Kind::ResetPassword) => "Сбросить пароль",
        Some(Kind::Update) => "Изменить карточку в AD",
        Some(Kind::SetFlags) => "Флаги учётки",
        Some(Kind::Create) => "Создать учётку AD",
        Some(Kind::GroupCreate) => "Создать группу AD",
        Some(Kind::GroupUpdate) => "Изменить группу AD",
        Some(Kind::GroupDelete) => "Удалить группу AD",
        Some(Kind::Move) => "Переместить",
        Some(Kind::Offboard) => "Уволить",
        Some(Kind::Reinstate) => "Вернуть уволенного",
        None => "Операция",
    }
}

/// Подпись итога для выгрузки.
pub fn outcome_label(outcome: &str) -> &'static str {
    match outcome {
        "done" => "Выполнено",
        "unchanged" => "Уже было так",
        "failed" => "Не удалось",
        "approval" => "Ждёт согласования",
        "rejected" => "Отклонено",
        _ => "В работе",
    }
}

/// CSV (разделитель «;», UTF-8 с BOM): ячейки с защитой от формул ([`pult_core::api::csv_cell`]).
pub fn to_csv(rows: &[AdChangeRow]) -> String {
    let head = [
        "№",
        "Создана",
        "Завершена",
        "Операция",
        "Итог",
        "Объект",
        "DN",
        "Группа",
        "Заявка",
        "Кто запросил",
        "Основание",
        "Ошибка",
        "Откат операции",
    ];
    let cell = pult_core::api::csv_cell;
    let line = |cells: Vec<String>| cells.iter().map(|c| cell(c)).collect::<Vec<_>>().join(";");
    let mut out = String::from("\u{feff}");
    out.push_str(&line(head.iter().map(|h| tr(h).into_owned()).collect()));
    out.push_str("\r\n");
    let ts = |t: OffsetDateTime| t.format(&time::format_description::well_known::Rfc3339).unwrap_or_default();
    for r in rows {
        out.push_str(&line(vec![
            r.number.to_string(),
            ts(r.created_at),
            r.finished_at.map(ts).unwrap_or_default(),
            tr(kind_label(&r.kind)).into_owned(),
            tr(outcome_label(&r.outcome)).into_owned(),
            r.login.clone(),
            r.dn.clone(),
            r.group_dn.clone().unwrap_or_default(),
            r.ticket_number.map(|n| n.to_string()).unwrap_or_default(),
            r.requested_by_name.clone().unwrap_or_default(),
            r.basis.clone(),
            r.error.clone().unwrap_or_default(),
            r.reverts_number.map(|n| n.to_string()).unwrap_or_default(),
        ]));
        out.push_str("\r\n");
    }
    out
}

pub mod api {
    use super::*;

    /// Отчёт «Изменения AD»: операции каталога за период с итогами.
    #[utoipa::path(get, path = "/api/directory/report", tag = "directory", params(AdChangesQuery),
        responses((status = 200, body = AdChangesReport)))]
    pub(crate) async fn ad_changes_report(
        State(core): State<Core>,
        user: CurrentUser,
        Query(q): Query<AdChangesQuery>,
    ) -> ApiResult<Json<AdChangesReport>> {
        let (offset, limit) = (q.offset.unwrap_or(0), q.limit.unwrap_or(100).clamp(1, 500));
        Ok(Json(build(&core, &user, &q, offset, limit).await?))
    }

    /// Выгрузка отчёта «Изменения AD» в CSV (до 10 000 строк; больше — отказ, а не часть строк). Выгрузка попадает в аудит.
    #[utoipa::path(get, path = "/api/directory/report.csv", tag = "directory", params(AdChangesQuery),
        responses((status = 200, content_type = "text/csv")))]
    pub(crate) async fn ad_changes_csv(
        State(core): State<Core>,
        user: CurrentUser,
        Query(q): Query<AdChangesQuery>,
    ) -> Result<Response, ApiError> {
        let r = build(&core, &user, &q, 0, EXPORT_LIMIT).await?;
        if r.total > EXPORT_LIMIT {
            return Err(bad(&format!(
                "В выгрузку попадает до {EXPORT_LIMIT} строк, по фильтру — {}. Сузьте период или фильтр.",
                r.total
            )));
        }
        audit::record(
            &core.db,
            &user.actor,
            Entry::new("directory.report.export", Source::Portal).details(json!({
                "rows": r.rows.len(),
                "from": r.from,
                "to": r.to,
                "kind": q.kind,
                "requester": q.requester,
                "ou": q.ou,
                "ticket": q.ticket,
            })),
        )
        .await?;
        let name = format!("pult-ad-changes-{}-{}.csv", r.from, r.to);
        Ok((
            [
                (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
                (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
                (header::CACHE_CONTROL, "no-store".into()),
            ],
            to_csv(&r.rows),
        )
            .into_response())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(outcome: &str, login: &str) -> AdChangeRow {
        AdChangeRow {
            id: Uuid::nil(),
            number: 1,
            kind: "user.enable".into(),
            outcome: outcome.into(),
            login: login.into(),
            dn: "CN=x,OU=Users,DC=x".into(),
            group_dn: None,
            ticket_number: Some(5),
            basis: "a;b".into(),
            requested_by: None,
            requested_by_name: Some("=HYPERLINK(\"x\")".into()),
            robot: false,
            error: None,
            reverts_number: None,
            reverted_by: None,
            revertible: false,
            created_at: OffsetDateTime::UNIX_EPOCH,
            finished_at: None,
        }
    }

    #[test]
    fn summary_counts_outcomes() {
        let counts = [("done", 2), ("unchanged", 1), ("failed", 1), ("approval", 1), ("rejected", 1), ("pending", 1)];
        let s = summarize(&counts.map(|(o, n)| (o.to_string(), n)));
        assert_eq!(
            s,
            AdChangesSummary { total: 7, done: 2, unchanged: 1, failed: 1, approval: 1, rejected: 1, pending: 1 }
        );
    }

    #[test]
    fn csv_escapes_and_defuses_formulas() {
        let csv = to_csv(&[row("done", "+cmd"), row("failed", "-1"), row("done", "@x"), row("done", "\tx")]);
        assert!(csv.starts_with('\u{feff}'));
        assert!(csv.contains(";'+cmd;"), "{csv}");
        assert!(csv.contains(";'-1;"), "{csv}");
        assert!(csv.contains(";'@x;"), "{csv}");
        assert!(csv.contains(";'\tx;"), "{csv}");
        assert!(csv.contains(";\"a;b\";"), "{csv}");
        assert!(csv.contains("\"'=HYPERLINK(\"\"x\"\")\""), "{csv}");
    }

    #[test]
    fn labels_cover_all_kinds() {
        for k in Kind::ALL {
            assert_ne!(kind_label(k.code()), "Операция", "{}", k.code());
        }
    }
}
