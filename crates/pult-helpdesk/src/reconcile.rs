//! Сверка доступа (ADR-0008, этап Р4): у кого доступ к ресурсу есть в AD, но не выдан через Pult.
//!
//! - AD только читается: прямые участники группы ресурса — так же, как робот проверяет выдачу.
//! - Выдано через Pult — выполненный запрос доступа к этой группе или операция каталога (профиль учётки, «Добавить
//!   в группу»), после которой Pult из группы не убирал. Выдача и отзыв, которые идут прямо сейчас, — не расхождение.
//! - Вложенные группы не раскрываются: отчёт показывает, сколько таких участников и какие.
//! - Группу не удалось прочитать — «не проверено», а не «расхождений нет»: остаётся прежний список со своей датой.
//! - Владелец получает уведомление, только когда набор расхождений изменился.

use crate::{access, robot, triggers::TriggerSettings};
use axum::{
    Json,
    extract::{FromRef, Path, State},
};
use pult_core::{
    ApiError, ApiResult, Core, CurrentUser,
    audit::{self, Actor, Entry, Source},
    notify, settings,
};
use pult_directory::{
    group_mirror::{GroupReader, Membership, dn_key as key},
    zones::same_dn,
};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use std::collections::{HashMap, HashSet};
use time::OffsetDateTime;
use utoipa::ToSchema;
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

/// Раз в сутки: проверяются ресурсы, которым пора (неудавшиеся — каждый раз).
pub const JOB: &str = "helpdesk.access_reconcile";
const LOCK: i64 = 7_231_041;
/// Сколько имён участников-не-учёток показать.
const OTHER_NAMES: usize = 20;
const NOTIFY_KIND: &str = "helpdesk.access_reconcile";
/// Ручная проверка ресурса — не чаще раза в столько секунд.
const MANUAL_EVERY: u32 = 60;

#[derive(sqlx::FromRow)]
struct Res {
    id: Uuid,
    group_dn: String,
}

/// Сверить ресурсы, которым пора. Возвращает, сколько проверено.
pub async fn tick(core: &Core) -> ApiResult<usize> {
    let s: TriggerSettings = settings::load(&core.db).await?;
    if !s.reconcile || pult_people::domain::current(&core.db).await?.is_none() {
        return Ok(0);
    }
    let mut lock = core.db.begin().await?;
    let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)").bind(LOCK).fetch_one(&mut *lock).await?;
    if !got {
        return Ok(0);
    }
    let res = due(core, s.reconcile_days).await;
    lock.rollback().await?;
    res
}

async fn due(core: &Core, days: i32) -> ApiResult<usize> {
    // Запас полдня: задача суточная, её время плавает.
    let list: Vec<Res> = sqlx::query_as(
        "SELECT r.id, r.group_dn FROM access_resources r LEFT JOIN access_reconciliations c ON c.resource_id = r.id
          WHERE r.is_active AND r.group_dn IS NOT NULL AND r.kind = ANY($1)
            AND (c.resource_id IS NULL OR c.status = 'unchecked' OR c.group_dn <> r.group_dn
                 OR c.attempt_at < now() - make_interval(days => $2) + interval '12 hours')
          ORDER BY c.attempt_at NULLS FIRST, r.name",
    )
    .bind(robot::GROUP_KINDS)
    .bind(days)
    .fetch_all(&core.db)
    .await?;
    if list.is_empty() {
        // Прошлая проверка могла оборваться между записью итога и уведомлением.
        tell_owners(core).await?;
        return Ok(0);
    }
    let reader = GroupReader::new(core).await?;
    let known = accounts(core).await?;
    let mut down = false;
    let mut unchecked = 0;
    for r in &list {
        // Связи с доменом нет — остальные группы не ждём.
        let read_at = now(core).await?;
        let got = if down { Membership::Unchecked("unavailable") } else { reader.members(&r.group_dn).await };
        down |= matches!(got, Membership::Unchecked("unavailable"));
        unchecked += usize::from(matches!(got, Membership::Unchecked(_)));
        store(core, r, got, read_at, &known).await?;
    }
    tell_owners(core).await?;
    audit::record(
        &core.db,
        &Actor::system(),
        Entry::new("access.reconcile", Source::Job).details(json!({"resources": list.len(), "unchecked": unchecked})),
    )
    .await?;
    Ok(list.len())
}

/// Время базы: по нему видно, какие операции закончились уже после чтения группы.
async fn now(core: &Core) -> ApiResult<OffsetDateTime> {
    Ok(sqlx::query_scalar("SELECT now()").fetch_one(&core.db).await?)
}

/// Записать итог проверки ресурса; `read_at` — время перед чтением группы.
async fn store(
    core: &Core,
    r: &Res,
    got: Membership,
    read_at: OffsetDateTime,
    known: &HashMap<String, Uuid>,
) -> ApiResult<()> {
    let mut tx = core.db.begin().await?;
    // Группу ресурса сменили: прежний список к ней не относится, даже если новая не прочитана.
    let moved = sqlx::query(
        "UPDATE access_reconciliations SET group_dn = $2, checked_at = NULL, others = 0, other_names = '{}'
          WHERE resource_id = $1 AND group_dn <> $2",
    )
    .bind(r.id)
    .bind(&r.group_dn)
    .execute(&mut *tx)
    .await?;
    if moved.rows_affected() > 0 {
        sqlx::query("DELETE FROM access_reconciliation_items WHERE resource_id = $1")
            .bind(r.id)
            .execute(&mut *tx)
            .await?;
    }
    let members = match got {
        Membership::Direct(m) => m,
        Membership::Unchecked(why) => {
            sqlx::query(
                "INSERT INTO access_reconciliations (resource_id, status, reason, group_dn) VALUES ($1, 'unchecked', $2, $3)
                 ON CONFLICT (resource_id) DO UPDATE SET status = 'unchecked', reason = EXCLUDED.reason, attempt_at = now()",
            )
            .bind(r.id)
            .bind(why)
            .bind(&r.group_dn)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(());
        }
    };
    let mut others: Vec<&String> = members.iter().filter(|m| !known.contains_key(&key(m))).collect();
    others.sort_unstable();
    let ids: Vec<Uuid> = members.iter().filter_map(|m| known.get(&key(m)).copied()).collect();
    let granted = granted(&mut tx, &ids, &r.group_dn, read_at).await?;
    let extra: Vec<Uuid> = ids.into_iter().filter(|a| !granted.contains(a)).collect();
    sqlx::query(
        "INSERT INTO access_reconciliations (resource_id, status, group_dn, checked_at, others, other_names)
         VALUES ($1, 'ok', $2, now(), $3, $4)
         ON CONFLICT (resource_id) DO UPDATE SET status = 'ok', reason = NULL, group_dn = EXCLUDED.group_dn,
             attempt_at = now(), checked_at = now(), others = EXCLUDED.others, other_names = EXCLUDED.other_names",
    )
    .bind(r.id)
    .bind(&r.group_dn)
    .bind(i32::try_from(others.len()).unwrap_or(i32::MAX))
    .bind(others.iter().take(OTHER_NAMES).map(|d| access::group_label(d)).collect::<Vec<_>>())
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM access_reconciliation_items WHERE resource_id = $1 AND account_id <> ALL($2)")
        .bind(r.id)
        .bind(&extra)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO access_reconciliation_items (resource_id, account_id) SELECT $1, unnest($2::uuid[])
         ON CONFLICT DO NOTHING",
    )
    .bind(r.id)
    .bind(&extra)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Учётки справочника: ключ DN → учётка. Одна карта на весь проход.
async fn accounts(core: &Core) -> ApiResult<HashMap<String, Uuid>> {
    let rows: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id, dn FROM ad_accounts WHERE NOT is_missing").fetch_all(&core.db).await?;
    Ok(rows.into_iter().map(|(id, dn)| (key(&dn), id)).collect())
}

/// Кому из учёток доступ к группе выдан через Pult или выдаётся сейчас. Отзыв, который закончился уже после чтения
/// группы (`read_at`), не считается: в прочитанном списке учётка ещё есть.
async fn granted(
    tx: &mut Transaction<'_, Postgres>,
    ids: &[Uuid],
    group: &str,
    read_at: OffsetDateTime,
) -> ApiResult<HashSet<Uuid>> {
    // Группа запроса — та, в которую добавили (у ресурса она могла смениться). Пока доступ забирают, запрос — `done`.
    let requests: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT p.ad_account_id, coalesce(q.granted_group_dn, r.group_dn)
           FROM access_requests q JOIN persons p ON p.id = q.person_id JOIN access_resources r ON r.id = q.resource_id
          WHERE (q.status = 'done' OR (q.status = 'approved' AND q.pending = 'grant')
                 OR (q.status = 'revoked' AND q.revoked_at >= $2))
            AND p.ad_account_id = ANY($1) AND coalesce(q.granted_group_dn, r.group_dn) IS NOT NULL",
    )
    .bind(ids)
    .bind(read_at)
    .fetch_all(&mut **tx)
    .await?;
    let mut out: HashSet<Uuid> = requests.into_iter().filter(|(_, g)| same_dn(g, group)).map(|(a, _)| a).collect();
    type Op = (Uuid, String, Option<String>, Option<Value>);
    let ops: Vec<Op> = sqlx::query_as(
        "SELECT account_id, kind, group_dn, after->'groups' FROM directory_operations
          WHERE account_id = ANY($1)
            AND ((status = 'done' AND (kind IN ('group.add_member', 'user.create', 'user.reinstate')
                                       OR (kind IN ('group.remove_member', 'user.offboard') AND finished_at < $2)))
                 OR (status IN ('queued', 'running') AND kind = 'group.add_member'))
          ORDER BY finished_at NULLS LAST, number",
    )
    .bind(ids)
    .bind(read_at)
    .fetch_all(&mut **tx)
    .await?;
    // Последняя операция Pult с этой группой: добавил или убрал.
    let mut last: HashMap<Uuid, bool> = HashMap::new();
    for (account, kind, dn, groups) in ops {
        let same = dn.is_some_and(|d| same_dn(&d, group));
        let listed = || {
            let list = groups.as_ref().and_then(Value::as_array);
            list.is_some_and(|l| l.iter().filter_map(Value::as_str).any(|g| same_dn(g, group)))
        };
        match kind.as_str() {
            "group.add_member" if same => last.insert(account, true),
            "group.remove_member" if same => last.insert(account, false),
            "user.offboard" => last.insert(account, false),
            "user.create" | "user.reinstate" if listed() => last.insert(account, true),
            _ => None,
        };
    }
    out.extend(last.into_iter().filter(|(_, added)| *added).map(|(a, _)| a));
    Ok(out)
}

/// Владельцам — одно уведомление на всех их ресурсы, набор расхождений которых изменился.
async fn tell_owners(core: &Core) -> ApiResult<()> {
    let mut tx = core.db.begin().await?;
    // Расхождений нет — отметка снимается: появятся снова — это новость.
    sqlx::query(
        "UPDATE access_reconciliations c SET notified_key = NULL
          WHERE c.status = 'ok' AND notified_key IS NOT NULL
            AND NOT EXISTS (SELECT 1 FROM access_reconciliation_items i WHERE i.resource_id = c.resource_id)",
    )
    .execute(&mut *tx)
    .await?;
    // Отметка хранит и владельца: новый владелец узнает о том же наборе. Некого уведомить — отметка не ставится.
    let changed: Vec<(Uuid, i64)> = sqlx::query_as(
        "WITH cur AS (
             SELECT c.resource_id, r.owner_id, count(*) AS n,
                    md5(r.owner_id::text || string_agg(i.account_id::text, ',' ORDER BY i.account_id)) AS k
               FROM access_reconciliations c JOIN access_resources r ON r.id = c.resource_id AND r.is_active
               JOIN access_reconciliation_items i ON i.resource_id = c.resource_id
              WHERE c.status = 'ok' AND EXISTS (SELECT 1 FROM users u WHERE u.person_id = r.owner_id AND u.is_active)
              GROUP BY c.resource_id, r.owner_id)
         UPDATE access_reconciliations c SET notified_key = cur.k FROM cur
          WHERE cur.resource_id = c.resource_id AND c.notified_key IS DISTINCT FROM cur.k
         RETURNING cur.owner_id, cur.n",
    )
    .fetch_all(&mut *tx)
    .await?;
    let mut owners: HashMap<Uuid, (i64, i64)> = HashMap::new();
    for (owner, n) in changed {
        let e = owners.entry(owner).or_default();
        *e = (e.0 + 1, e.1 + n);
    }
    for (owner, (resources, count)) in owners {
        let users: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM users WHERE person_id = $1 AND is_active")
            .bind(owner)
            .fetch_all(&mut *tx)
            .await?;
        for u in users {
            notify::notify(&mut *tx, u, NOTIFY_KIND, json!({"resources": resources, "count": count})).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

// ------------------------------------------------------------------ API

pub fn routes<S>() -> OpenApiRouter<S>
where
    S: Clone + Send + Sync + 'static,
    Core: FromRef<S>,
{
    OpenApiRouter::new().routes(routes!(reconciliation)).routes(routes!(check_resource))
}

/// У кого доступ есть в AD, но не выдан через Pult.
#[derive(Debug, Serialize, sqlx::FromRow, ToSchema)]
pub struct ReconcileItem {
    #[serde(skip)]
    resource_id: Uuid,
    pub login: String,
    pub person_id: Option<Uuid>,
    pub person_name: Option<String>,
    pub department: Option<String>,
    /// Учётка включена.
    pub enabled: bool,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    pub first_seen_at: OffsetDateTime,
}

#[derive(Debug, Serialize, sqlx::FromRow, ToSchema)]
pub struct Reconciliation {
    pub resource_id: Uuid,
    pub resource_name: String,
    pub owner_name: Option<String>,
    /// `ok`, `unchecked` (группу не удалось прочитать) или `never` (ещё не проверяли).
    pub status: String,
    /// Почему не проверено: `unavailable`, `not_found`, `privileged`, `too_many`, `error`.
    pub reason: Option<String>,
    /// Последняя удачная проверка: список — на это время.
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub checked_at: Option<OffsetDateTime>,
    /// Участники группы — не учётки справочника (вложенные группы, компьютеры): их состав не раскрыт.
    pub others: i32,
    pub other_names: Vec<String>,
    #[sqlx(skip)]
    pub items: Vec<ReconcileItem>,
}

async fn views(core: &Core, owner: Option<Uuid>, resource: Option<Uuid>) -> ApiResult<Vec<Reconciliation>> {
    let mut rows: Vec<Reconciliation> = sqlx::query_as(
        "SELECT r.id AS resource_id, r.name AS resource_name,
                nullif(trim(concat_ws(' ', o.last_name, o.first_name)), '') AS owner_name,
                coalesce(c.status, 'never') AS status, c.reason, c.checked_at, coalesce(c.others, 0) AS others,
                coalesce(c.other_names, '{}') AS other_names
           FROM access_resources r JOIN persons o ON o.id = r.owner_id
           LEFT JOIN access_reconciliations c ON c.resource_id = r.id AND c.group_dn = r.group_dn
          WHERE r.is_active AND r.group_dn IS NOT NULL AND r.kind = ANY($1)
            AND ($2::uuid IS NULL OR r.owner_id = $2) AND ($3::uuid IS NULL OR r.id = $3)
          ORDER BY lower(r.name)",
    )
    .bind(robot::GROUP_KINDS)
    .bind(owner)
    .bind(resource)
    .fetch_all(&core.db)
    .await?;
    // Группу ресурса сменили — прежний список к ней не относится.
    let ids: Vec<Uuid> = rows.iter().filter(|r| r.checked_at.is_some()).map(|r| r.resource_id).collect();
    let items: Vec<ReconcileItem> = sqlx::query_as(
        "SELECT i.resource_id, a.sam_account_name AS login, p.id AS person_id,
                coalesce(nullif(trim(concat_ws(' ', p.last_name, p.first_name)), ''), a.display_name) AS person_name,
                d.name AS department, a.is_enabled AND NOT a.is_missing AS enabled, i.first_seen_at
           FROM access_reconciliation_items i JOIN ad_accounts a ON a.id = i.account_id
           LEFT JOIN persons p ON p.ad_account_id = a.id LEFT JOIN departments d ON d.id = p.department_id
          WHERE i.resource_id = ANY($1) ORDER BY person_name NULLS LAST, login",
    )
    .bind(&ids)
    .fetch_all(&core.db)
    .await?;
    let at: HashMap<Uuid, usize> = rows.iter().enumerate().map(|(i, r)| (r.resource_id, i)).collect();
    for it in items {
        if let Some(r) = at.get(&it.resource_id).and_then(|i| rows.get_mut(*i)) {
            r.items.push(it);
        }
    }
    Ok(rows)
}

/// Сверка доступа: владельцу — его ресурсы, ведущему каталог ресурсов — все.
#[utoipa::path(get, path = "/api/helpdesk/access/reconciliation", tag = "helpdesk", responses((status = 200, body = Vec<Reconciliation>)))]
async fn reconciliation(State(core): State<Core>, user: CurrentUser) -> ApiResult<Json<Vec<Reconciliation>>> {
    if user.grants.has(&access::RESOURCES) {
        return Ok(Json(views(&core, None, None).await?));
    }
    let Some(person) = user.person_id else { return Ok(Json(Vec::new())) };
    let on: TriggerSettings = settings::load(&core.db).await?;
    // Сверка выключена и не проводилась — владельцу показывать нечего.
    let mut rows = views(&core, Some(person), None).await?;
    rows.retain(|r| on.reconcile || r.status != "never");
    Ok(Json(rows))
}

/// Проверить ресурс сейчас (AD только читается).
#[utoipa::path(post, path = "/api/helpdesk/access/reconciliation/{id}", tag = "helpdesk", params(("id" = Uuid, Path)),
    responses((status = 200, body = Reconciliation)))]
async fn check_resource(
    State(core): State<Core>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Reconciliation>> {
    user.require(&access::RESOURCES)?;
    let r: Res = sqlx::query_as(
        "SELECT id, group_dn FROM access_resources WHERE id = $1 AND is_active AND group_dn IS NOT NULL AND kind = ANY($2)",
    )
    .bind(id)
    .bind(robot::GROUP_KINDS)
    .fetch_optional(&core.db)
    .await?
    .ok_or(ApiError::NotFound)?;
    let soon =
        |message: &str| ApiError::TooManyRequests { message: message.into(), retry_after_secs: MANUAL_EVERY.into() };
    let mut lock = core.db.begin().await?;
    let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)").bind(LOCK).fetch_one(&mut *lock).await?;
    if !got {
        return Err(soon("Сверка доступа уже идёт. Повторите через минуту."));
    }
    let recent: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM access_reconciliations
                         WHERE resource_id = $1 AND group_dn = $2 AND attempt_at > now() - make_interval(secs => $3))",
    )
    .bind(id)
    .bind(&r.group_dn)
    .bind(f64::from(MANUAL_EVERY))
    .fetch_one(&mut *lock)
    .await?;
    if recent {
        return Err(soon("Ресурс только что проверили. Повторите через минуту."));
    }
    let known = accounts(&core).await?;
    let read_at = now(&core).await?;
    let got = GroupReader::new(&core).await?.members(&r.group_dn).await;
    store(&core, &r, got, read_at, &known).await?;
    tell_owners(&core).await?;
    lock.rollback().await?;
    audit::record(&core.db, &user.actor, Entry::new("access.reconcile", Source::Portal).object("access_resource", id))
        .await?;
    views(&core, None, Some(id)).await?.into_iter().next().map(Json).ok_or(ApiError::NotFound)
}
