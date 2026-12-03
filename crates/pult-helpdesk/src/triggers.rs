//! Триггеры по событиям синхронизации AD (ADR-0008, этап Р4).
//!
//! - События: учётка истекла, давно не входили, сотрудник отключён в AD вручную (а доступ, выданный через Pult,
//!   остался). Молча не делается ничего: событие — строка отчёта или заявка со сценарием, где перед любым шагом
//!   AD стоит согласование.
//! - Один факт — одно событие (уникальный индекс): повторная синхронизация, перезапуск и параллельный запуск
//!   второго не создают. Факт исчез и появился снова — новое событие.
//! - Включение триггера снимает точку отсчёта: всё, что уже так, — история (`baseline`), а не заявки.
//! - Смотрим только после удачной синхронизации. Событий за сутки больше предела — вместо заявок одно
//!   предупреждение администраторам, события ждут решения (`held`).
//! - Сделанное самим Pult, служебные учётки Pult и привилегированные учётки событий не создают.
//!
//! События по датам (выход, увольнение, перевод, конец временного доступа) — шаг сценария «Дождаться даты» и
//! срок запроса доступа ([`crate::robot`]).

use crate::{
    scenario::{self, StepDef},
    settings::HelpdeskSettings,
    tickets::{self, FormField, NewTicket, TriggerStart, Who},
};
use axum::{
    Json,
    extract::{FromRef, Path, Query, State},
    http::StatusCode,
};
use pult_core::{
    ApiError, ApiResult, Core, CurrentUser,
    audit::{self, Actor, Entry, Source},
    l10n::{self, Lang},
    notify,
    settings::{self, SettingsGroup},
};
use pult_directory::{ops, perm};
use pult_jobs::NewJob;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use time::OffsetDateTime;
use utoipa::{IntoParams, ToSchema};
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

/// Разбор событий: по расписанию и сразу после сохранения настроек.
pub const JOB: &str = "helpdesk.ad_triggers";
/// Один разбор за раз.
const LOCK: i64 = 7_231_040;
/// `lastLogonTimestamp` отстаёт от настоящего входа до 14 дней: столько добавляется к порогу.
const LOGON_LAG_DAYS: i32 = 14;
const NOTIFY_REPORT: &str = "helpdesk.ad_events";
const NOTIFY_HELD: &str = "helpdesk.ad_events_held";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Expired,
    Inactive,
    Disabled,
    /// Учётка пропала из выборки синхронизации: удалена в AD или не проходит фильтр. Только отчёт.
    Missing,
}

/// Учётку отключил сам Pult: операция не раньше, чем синхронизация последний раз видела её включённой (с запасом
/// на синхронизацию, начатую до операции), и после неё Pult учётку не включал. Неудавшееся увольнение могло успеть
/// отключить учётку.
const BY_PULT: &str = "EXISTS (SELECT 1 FROM directory_operations o
    WHERE o.account_id = a.id AND o.kind IN ('user.disable', 'user.offboard')
      AND (o.status IN ('queued', 'running', 'done') OR o.kind = 'user.offboard')
      AND coalesce(o.finished_at, now()) >= coalesce(a.enabled_seen_at, '-infinity') - interval '10 minutes'
      AND NOT EXISTS (SELECT 1 FROM directory_operations b
                       WHERE b.account_id = a.id AND b.kind IN ('user.enable', 'user.reinstate') AND b.status = 'done'
                         AND b.finished_at > o.finished_at))";

/// Учётку отключил этот запуск (`$1`): факт изменил сам сценарий, его следующие шаги идут дальше.
const DISABLED_BY_RUN: &str = "EXISTS (SELECT 1 FROM directory_operations o JOIN scenario_run_steps s ON s.run_id = $1
    WHERE o.robot AND o.account_id = a.id AND o.idempotency_key LIKE 'robot:scn:' || s.id || ':%'
      AND o.kind IN ('user.disable', 'user.offboard') AND o.started_at IS NOT NULL)";

/// Срок учётке поставил сценарий, и он сам её отключит (временный сотрудник).
const PLANNED: &str = "EXISTS (SELECT 1 FROM directory_operations o
     JOIN scenario_run_steps s ON s.id::text = split_part(o.idempotency_key, ':', 3)
     JOIN scenario_runs r ON r.id = s.run_id AND r.status IN ('running', 'waiting')
     JOIN scenario_run_steps n ON n.run_id = r.id AND n.kind IN ('ad.disable', 'ad.offboard')
                              AND n.status IN ('pending', 'queued', 'running', 'waiting')
    WHERE o.account_id = a.id AND o.robot AND o.idempotency_key LIKE 'robot:scn:%')";

impl Kind {
    const ALL: [Kind; 4] = [Kind::Expired, Kind::Inactive, Kind::Disabled, Kind::Missing];

    fn code(self) -> &'static str {
        match self {
            Kind::Expired => "expired",
            Kind::Inactive => "inactive",
            Kind::Disabled => "disabled",
            Kind::Missing => "missing",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.code() == s)
    }

    /// Факт есть (`$1` — порог дней).
    fn holds(self) -> &'static str {
        match self {
            Kind::Expired => "a.is_enabled AND a.account_expires_at <= now()",
            // Ни разу не входили — считаем от создания; учётку включили недавно — от включения.
            Kind::Inactive => {
                "a.is_enabled AND greatest(a.last_logon, a.ad_created_at, a.enabled_at) < now() - make_interval(days => $1)"
            }
            Kind::Disabled => "NOT a.is_enabled",
            Kind::Missing => "a.is_missing",
        }
    }

    /// То же по только что прочитанному из AD (`l`; учётки нет — `l.enabled` пусто).
    fn holds_now(self) -> &'static str {
        match self {
            Kind::Expired => "coalesce(l.enabled AND l.expires_at <= now(), false)",
            Kind::Inactive => {
                "coalesce(l.enabled AND greatest(l.last_logon, a.last_logon, a.ad_created_at, a.enabled_at)
                          < now() - make_interval(days => l.days), false)"
            }
            Kind::Disabled => "NOT coalesce(l.enabled, false)",
            Kind::Missing => "false",
        }
    }

    /// Факт изменил сам запуск (`$1`): сдвинул срок истёкшей, включил отключённую.
    fn changed_by_run(self) -> String {
        let kinds = match self {
            Kind::Expired => "'user.set_flags'",
            Kind::Disabled => "'user.enable', 'user.reinstate'",
            Kind::Inactive | Kind::Missing => "''",
        };
        format!(
            "EXISTS (SELECT 1 FROM directory_operations o JOIN scenario_run_steps s ON s.run_id = $1
              WHERE o.robot AND o.account_id = a.id AND o.idempotency_key LIKE 'robot:scn:' || s.id || ':%'
                AND o.kind IN ({kinds}) AND o.status = 'done')"
        )
    }

    /// Почему факта больше нет — для заявки.
    fn gone(self) -> &'static str {
        match self {
            Kind::Expired => "Событие AD больше не актуально: срок учётки изменили или её отключили.",
            Kind::Inactive => "Событие AD больше не актуально: в учётку вошли, её отключили или изменили порог.",
            Kind::Disabled | Kind::Missing => "Событие AD больше не актуально: учётку снова включили.",
        }
    }

    /// Учётка, пропавшая из выборки, — не факт и не его конец: сбой фильтра не закроет события, чтобы потом
    /// завести их заново.
    fn scope(self) -> &'static str {
        match self {
            Kind::Missing => "true",
            _ => "NOT a.is_missing",
        }
    }

    /// Новое событие — ещё и при этом условии.
    fn opens(self) -> String {
        match self {
            Kind::Expired => format!("NOT {PLANNED}"),
            Kind::Inactive => "(a.account_expires_at IS NULL OR a.account_expires_at > now())".into(),
            Kind::Disabled => format!(
                "EXISTS (SELECT 1 FROM access_requests q
                          WHERE q.person_id = p.id AND q.status = 'done' AND q.pending IS NULL)
                 AND NOT {BY_PULT}"
            ),
            // Отключённая и потом пропавшая — уже событие «отключена».
            Kind::Missing => format!("a.is_enabled AND {}", Kind::Disabled.opens()),
        }
    }

    fn since(self) -> &'static str {
        match self {
            Kind::Expired => "a.account_expires_at",
            Kind::Inactive => "a.last_logon",
            Kind::Disabled => "a.disabled_at",
            // Когда пропала, AD не сообщает.
            Kind::Missing => "NULL::timestamptz",
        }
    }
}

// ------------------------------------------------------------------ Настройки

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TriggerMode {
    #[default]
    Off,
    /// Строка в отчёте и уведомление администраторам.
    Report,
    /// Заявка со сценарием: действия — только после согласования.
    Ticket,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct TriggerRule {
    #[serde(default)]
    pub mode: TriggerMode,
    /// Сценарий заявки: перед шагами AD — согласование, в форме его категории — поле «Сотрудник».
    #[serde(default)]
    pub scenario_id: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct TriggerSettings {
    /// Учётка истекла, но не отключена.
    pub expired: TriggerRule,
    /// Не входили `inactive_days` дней.
    pub inactive: TriggerRule,
    pub inactive_days: i32,
    /// Отключён в AD вручную, а доступ, выданный через Pult, остался.
    pub disabled: TriggerRule,
    /// Больше заявок за сутки — вместо них одно предупреждение.
    pub max_per_day: i64,
    /// Сверка: у кого доступ есть в AD, но не выдан через Pult ([`crate::reconcile`]).
    pub reconcile: bool,
    pub reconcile_days: i32,
}

impl Default for TriggerSettings {
    fn default() -> Self {
        Self {
            expired: TriggerRule::default(),
            inactive: TriggerRule::default(),
            inactive_days: 90,
            disabled: TriggerRule::default(),
            max_per_day: 10,
            reconcile: false,
            reconcile_days: 7,
        }
    }
}

impl SettingsGroup for TriggerSettings {
    const KEY: &'static str = "ad_triggers";
}

impl TriggerSettings {
    fn rule(&self, k: Kind) -> &TriggerRule {
        match k {
            Kind::Expired => &self.expired,
            Kind::Inactive => &self.inactive,
            Kind::Disabled | Kind::Missing => &self.disabled,
        }
    }

    /// Событие создаёт заявку (пропавшая учётка — только отчёт).
    fn tickets(&self, k: Kind) -> bool {
        k != Kind::Missing && self.rule(k).mode == TriggerMode::Ticket
    }

    fn validate(&self) -> Result<(), &'static str> {
        if !(14..=3650).contains(&self.inactive_days) {
            return Err("Порог «не входили» — от 14 до 3650 дней.");
        }
        if !(1..=1000).contains(&self.max_per_day) {
            return Err("Предел заявок триггеров — от 1 до 1000 в сутки.");
        }
        if !(1..=90).contains(&self.reconcile_days) {
            return Err("Сверка доступа — раз в 1–90 дней.");
        }
        Ok(())
    }
}

fn no<T>(m: &str) -> ApiResult<T> {
    Err(ApiError::bad_request("invalid_scenario", m))
}

/// Сценарий можно запустить без человека: включён, автор активен, перед шагами AD — согласование, есть своя форма.
/// Категория и поля её формы.
pub(crate) async fn launchable(db: &PgPool, id: Uuid) -> ApiResult<(Uuid, Vec<FormField>)> {
    type Row = (bool, Option<bool>, Value, Option<Uuid>, Option<Value>, Option<String>);
    let row: Option<Row> = sqlx::query_as(
        "SELECT c.is_active, u.is_active, v.steps, k.id, k.form_schema, k.code
           FROM scenarios c JOIN scenario_versions v ON v.scenario_id = c.id AND v.version = c.version
           LEFT JOIN users u ON u.id = v.created_by LEFT JOIN ticket_categories k ON k.id = c.category_id
          WHERE c.id = $1",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    let Some((active, author, steps, category, form, code)) = row else {
        return no("Сценарий не найден.");
    };
    if !active {
        return no("Сценарий выключен.");
    }
    if author != Some(true) {
        return no("У сценария нет автора или он отключён: откройте и сохраните сценарий.");
    }
    let steps: Vec<StepDef> = serde_json::from_value(steps).map_err(ApiError::internal)?;
    if !scenario::gated(&steps) {
        return no(scenario::NOT_GATED);
    }
    let (Some(category), Some(form), true) = (category, form, code.as_deref() != Some(crate::access::CATEGORY)) else {
        return no("У сценария нет своей категории с формой.");
    };
    Ok((category, serde_json::from_value(form).map_err(ApiError::internal)?))
}

/// Сценарий годится триггеру: в форме — «Сотрудник», остальное триггер заполнит сам.
async fn check_scenario(db: &PgPool, id: Uuid) -> ApiResult<(Uuid, Vec<FormField>)> {
    let (category, form) = launchable(db, id).await?;
    let Some(person) = form.iter().position(|f| f.kind == "person") else {
        return no("В форме категории сценария нет поля «Сотрудник».");
    };
    if form.iter().enumerate().any(|(i, f)| f.required && i != person && f.kind != "date") {
        return no("В форме категории сценария есть обязательные поля, которые триггер не заполнит.");
    }
    Ok((category, form))
}

/// Ответы формы: первый «Сотрудник» — чья учётка, обязательные даты — сегодня.
fn answers(form: &[FormField], person: Uuid, today: &str) -> Value {
    let who = form.iter().position(|f| f.kind == "person");
    let mut out = serde_json::Map::new();
    for (i, f) in form.iter().enumerate() {
        if Some(i) == who {
            out.insert(f.key.clone(), json!(person));
        } else if f.kind == "date" && f.required {
            out.insert(f.key.clone(), json!(today));
        }
    }
    Value::Object(out)
}

// ------------------------------------------------------------------ Разбор событий

/// Почему события сейчас не разбираются: данные синхронизации неполные или устарели.
async fn blocked(db: &PgPool) -> ApiResult<Option<&'static str>> {
    let Some(dom) = pult_people::domain::current(db).await? else { return Ok(Some("no_domain")) };
    let (last, fresh, unread): (Option<String>, bool, bool) = sqlx::query_as(
        "SELECT (SELECT status FROM ad_sync_runs WHERE domain_id = d.id AND status <> 'running'
                  ORDER BY started_at DESC LIMIT 1),
                coalesce(d.last_sync_at > now() - interval '1 hour', false),
                EXISTS (SELECT 1 FROM ad_accounts WHERE domain_id = d.id AND NOT is_missing AND facts_at IS NULL)
           FROM ad_domains d WHERE d.id = $1",
    )
    .bind(dom.id)
    .fetch_one(db)
    .await?;
    Ok(match (last.as_deref(), fresh, unread) {
        (Some("ok"), true, false) => None,
        (Some("error"), ..) => Some("sync_failed"),
        (_, _, true) => Some("sync_partial"),
        _ => Some("sync_stale"),
    })
}

#[derive(sqlx::FromRow)]
struct Fact {
    account_id: Uuid,
    dn: String,
    login: String,
    person_id: Option<Uuid>,
    since: Option<OffsetDateTime>,
}

/// Разобрать события. Возвращает, сколько новых.
pub async fn tick(core: &Core) -> ApiResult<usize> {
    // Блокировка — на время транзакции: оборванная задача её не оставит.
    let mut lock = core.db.begin().await?;
    let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)").bind(LOCK).fetch_one(&mut *lock).await?;
    if !got {
        return Ok(0);
    }
    let res = run(core).await;
    lock.rollback().await?;
    res
}

async fn run(core: &Core) -> ApiResult<usize> {
    let s: TriggerSettings = settings::load(&core.db).await?;
    let on: Vec<Kind> = Kind::ALL.into_iter().filter(|k| s.rule(*k).mode != TriggerMode::Off).collect();
    let codes: Vec<&str> = on.iter().map(|k| k.code()).collect();
    // Выключенный триггер: точка отсчёта снимется заново при включении.
    sqlx::query("DELETE FROM ad_trigger_state WHERE kind <> ALL($1)").bind(&codes).execute(&core.db).await?;
    if on.is_empty() {
        return Ok(0);
    }
    if let Some(why) = blocked(&core.db).await? {
        tracing::info!(why, "триггеры AD: синхронизация неполная — события не разбираются");
        return Ok(0);
    }
    let n = detect(core, &s, &on).await?;
    make_tickets(core, &s).await?;
    Ok(n)
}

async fn detect(core: &Core, s: &TriggerSettings, on: &[Kind]) -> ApiResult<usize> {
    let lang = l10n::default_lang(&core.db).await;
    let mut tx = core.db.begin().await?;
    let mut fresh: Vec<(Kind, Fact, &'static str)> = Vec::new();
    for k in on.iter().copied() {
        let days = s.inactive_days.saturating_add(LOGON_LAG_DAYS);
        let gone: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(&format!(
            "UPDATE ad_trigger_events e SET gone_at = now() FROM ad_accounts a
              WHERE a.id = e.account_id AND e.kind = $2 AND e.gone_at IS NULL AND $1::int > 0
                AND {} AND ({}) IS NOT TRUE RETURNING e.account_id, e.ticket_id", // SAFE: константы
            k.scope(),
            k.holds()
        ))
        .bind(days)
        .bind(k.code())
        .fetch_all(&mut *tx)
        .await?;
        for (account, ticket) in gone {
            if let Some(t) = ticket {
                fact_gone(&mut tx, k, account, t, lang).await?;
            }
        }
        let facts: Vec<Fact> = sqlx::query_as(&format!(
            "SELECT a.id AS account_id, a.dn, a.sam_account_name AS login, p.id AS person_id, {} AS since
               FROM ad_accounts a LEFT JOIN persons p ON p.ad_account_id = a.id
              WHERE $1::int > 0 AND {} AND {} AND NOT a.is_protected AND {}
                AND NOT EXISTS (SELECT 1 FROM ad_trigger_events e
                                 WHERE e.kind = $2 AND e.account_id = a.id AND e.gone_at IS NULL)
              ORDER BY a.sam_account_name", // SAFE: константы
            k.since(),
            k.scope(),
            k.holds(),
            k.opens()
        ))
        .bind(days)
        .bind(k.code())
        .fetch_all(&mut *tx)
        .await?;
        let params = if k == Kind::Inactive { json!({"days": s.inactive_days}) } else { json!({}) };
        // Строка не изменилась — точка отсчёта с этими условиями уже снята.
        let baseline = sqlx::query(
            "INSERT INTO ad_trigger_state (kind, params) VALUES ($1, $2)
             ON CONFLICT (kind) DO UPDATE SET params = EXCLUDED.params, baseline_at = now()
              WHERE ad_trigger_state.params <> EXCLUDED.params",
        )
        .bind(k.code())
        .bind(&params)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        let ticket = s.tickets(k);
        for f in facts {
            if ops::is_service(&core.db, f.account_id, &f.dn).await? {
                continue;
            }
            let status = match (baseline, ticket && f.person_id.is_some()) {
                (true, _) => "baseline",
                (_, true) => "new",
                _ => "report",
            };
            fresh.push((k, f, status));
        }
    }
    // Лавина (сбой синхронизации, массовая правка в AD): заявки не создаются, решает администратор.
    let wanted = i64::try_from(fresh.iter().filter(|(_, _, st)| *st == "new").count()).unwrap_or(i64::MAX);
    let recent: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ad_trigger_events
          WHERE status IN ('new', 'ticket', 'held') AND detected_at > now() - interval '1 day'",
    )
    .fetch_one(&mut *tx)
    .await?;
    let hold = recent.saturating_add(wanted) > s.max_per_day;
    let (mut baseline, mut report, mut held) = (0, 0, 0);
    let mut n = 0;
    for (k, f, status) in &fresh {
        let status = if hold && *status == "new" { "held" } else { *status };
        let id: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO ad_trigger_events (kind, account_id, status, since) VALUES ($1, $2, $3, $4)
             ON CONFLICT (kind, account_id) WHERE gone_at IS NULL DO NOTHING RETURNING id",
        )
        .bind(k.code())
        .bind(f.account_id)
        .bind(status)
        .bind(f.since)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(id) = id else { continue };
        match status {
            "baseline" => {
                baseline += 1;
                continue;
            }
            "report" => report += 1,
            "held" => held += 1,
            _ => {}
        }
        n += 1;
        audit::record(
            &mut *tx,
            &Actor::system(),
            Entry::new("directory.trigger.fired", Source::Job)
                .object("ad_account", f.account_id)
                .details(json!({"event": id, "kind": k.code(), "login": f.login, "status": status})),
        )
        .await?;
    }
    if baseline > 0 {
        audit::record(
            &mut *tx,
            &Actor::system(),
            Entry::new("directory.trigger.baseline", Source::Job).details(json!({"count": baseline})),
        )
        .await?;
    }
    if report > 0 {
        notify::notify_superadmins(&mut *tx, NOTIFY_REPORT, json!({"count": report})).await?;
    }
    if held > 0 {
        tracing::warn!(held, "триггеры AD: событий больше предела — заявки не созданы");
        notify::notify_superadmins(&mut *tx, NOTIFY_HELD, json!({"count": held})).await?;
    }
    tx.commit().await?;
    Ok(n)
}

/// Факта больше нет, а заявка по нему есть: сценарий прекращается, в заявке — заметка. Факт изменил сам сценарий —
/// ничего не делаем.
async fn fact_gone(
    tx: &mut Transaction<'_, Postgres>,
    k: Kind,
    account: Uuid,
    ticket: Uuid,
    lang: Lang,
) -> ApiResult<()> {
    let run: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM scenario_runs WHERE ticket_id = $1 AND source = 'trigger' LIMIT 1")
            .bind(ticket)
            .fetch_optional(&mut **tx)
            .await?;
    if let Some(run) = run {
        let own: bool = sqlx::query_scalar(&format!(
            "SELECT ({DISABLED_BY_RUN} AND NOT a.is_enabled) OR {} FROM ad_accounts a WHERE a.id = $2", // SAFE: константы
            k.changed_by_run()
        ))
        .bind(run)
        .bind(account)
        .fetch_one(&mut **tx)
        .await?;
        if own {
            return Ok(());
        }
        scenario::abandon(tx, run, lang, false).await?;
    }
    let open: bool =
        sqlx::query_scalar("SELECT status NOT IN ('resolved', 'closed', 'canceled') FROM tickets WHERE id = $1")
            .bind(ticket)
            .fetch_one(&mut **tx)
            .await?;
    if open {
        scenario::say(tx, ticket, lang, &l10n::tr_to(lang, k.gone())).await?;
    }
    Ok(())
}

/// Событие, по которому запущен сценарий, ещё верно: проверяется по живому AD перед каждым шагом, который что-то
/// меняет. Нет связи с AD — ошибка (шаг повторится), а не «верно».
pub(crate) async fn fact_holds(core: &Core, run: Uuid) -> ApiResult<bool> {
    let row: Option<(Uuid, String, Uuid)> = sqlx::query_as(
        "SELECT e.id, e.kind, e.account_id FROM scenario_runs r JOIN ad_trigger_events e ON e.ticket_id = r.ticket_id
          WHERE r.id = $1 AND r.source = 'trigger'",
    )
    .bind(run)
    .fetch_optional(&core.db)
    .await?;
    let Some((event, kind, account)) = row else { return Ok(false) };
    let kind = Kind::parse(&kind).ok_or(ApiError::NotFound)?;
    let live = ops::live_account(core, account).await.map_err(|e| match e {
        ApiError::BadRequest { code, message } => ApiError::Unavailable { code, message },
        e => e,
    })?;
    let s: TriggerSettings = settings::load(&core.db).await?;
    Ok(sqlx::query_scalar(&format!(
        "WITH l AS (SELECT $3::boolean AS enabled, $4::timestamptz AS expires_at, $5::timestamptz AS last_logon,
                           $6::int AS days)
         SELECT (e.gone_at IS NULL AND {}) OR ({DISABLED_BY_RUN} AND NOT coalesce(l.enabled, false)) OR {}
           FROM ad_trigger_events e JOIN ad_accounts a ON a.id = e.account_id CROSS JOIN l WHERE e.id = $2", // SAFE: константы
        kind.holds_now(),
        kind.changed_by_run()
    ))
    .bind(run)
    .bind(event)
    .bind(live.map(|l| l.enabled))
    .bind(live.and_then(|l| l.expires_at))
    .bind(live.and_then(|l| l.last_logon))
    .bind(s.inactive_days.saturating_add(LOGON_LAG_DAYS))
    .fetch_one(&core.db)
    .await?)
}

/// Операция каталога сценария триггера — последняя проверка факта прямо перед записью: увольнение, например, ждёт
/// ещё и согласования каталога. Факта нет — операция не выполняется, сценарий прекращается.
pub(crate) async fn guard_operation(core: &Core, op: Uuid, last_attempt: bool) -> ApiResult<()> {
    let key: Option<String> = sqlx::query_scalar(
        "SELECT idempotency_key FROM directory_operations WHERE id = $1 AND robot AND status = 'queued'",
    )
    .bind(op)
    .fetch_optional(&core.db)
    .await?;
    let Some(step) = key.and_then(|k| scenario::step_of(&k)) else { return Ok(()) };
    let run: Option<(Uuid, bool)> = sqlx::query_as(
        "SELECT r.id, r.source = 'hr' FROM scenario_run_steps s JOIN scenario_runs r ON r.id = s.run_id
          WHERE s.id = $1 AND r.source IN ('trigger', 'hr')",
    )
    .bind(step)
    .fetch_optional(&core.db)
    .await?;
    let Some((run, hr)) = run else { return Ok(()) };
    let holds = if hr { crate::hr::holds(core, run).await } else { fact_holds(core, run).await };
    let mut gone = false;
    let error = match holds {
        Ok(true) => return Ok(()),
        Ok(false) => {
            gone = true;
            scenario::gone_reason(hr)
        }
        Err(ApiError::Unavailable { .. }) if last_attempt => {
            "Нет связи с контроллерами домена: попытки исчерпаны. Запросите операцию заново."
        }
        Err(e) => return Err(e),
    };
    let lang = l10n::default_lang(&core.db).await;
    let mut tx = core.db.begin().await?;
    if gone {
        scenario::abandon(&mut tx, run, lang, hr).await?;
    }
    sqlx::query(
        "UPDATE directory_operations SET status = 'failed', error = $2, finished_at = now()
          WHERE id = $1 AND status = 'queued'",
    )
    .bind(op)
    .bind(error)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Заявки по новым событиям. Прерванный запуск продолжит следующий: событие остаётся `new`.
async fn make_tickets(core: &Core, s: &TriggerSettings) -> ApiResult<()> {
    let todo: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, kind FROM ad_trigger_events WHERE status = 'new' AND gone_at IS NULL ORDER BY detected_at, id",
    )
    .fetch_all(&core.db)
    .await?;
    let mut failed = 0;
    for (id, kind) in todo {
        let on = Kind::parse(&kind).is_some_and(|k| s.tickets(k));
        let error = if on {
            match create_ticket(core, id, None).await {
                Ok(_) => continue,
                Err(e @ ApiError::Unavailable { .. }) => return Err(e),
                // Своя ошибка события остальные не останавливает и не повторяется: дальше решает администратор.
                // База недоступна — не запишется и отметка ниже, событие останется новым.
                Err(e) => {
                    tracing::warn!(event = %id, error = ?e, "триггеры AD: заявка не создана");
                    Some(match e {
                        ApiError::Internal(_) => "Внутренняя ошибка: подробности — в журнале сервера.".to_string(),
                        e => e.to_string(),
                    })
                }
            }
        } else {
            None
        };
        failed += i64::from(error.is_some());
        sqlx::query("UPDATE ad_trigger_events SET status = 'report', error = $2 WHERE id = $1 AND status = 'new'")
            .bind(id)
            .bind(&error)
            .execute(&core.db)
            .await?;
    }
    if failed > 0 {
        notify::notify_superadmins(&core.db, NOTIFY_REPORT, json!({"count": failed})).await?;
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct EventRow {
    kind: String,
    login: String,
    person_id: Option<Uuid>,
    person_name: Option<String>,
    site_id: Option<Uuid>,
    since: Option<String>,
}

/// Заявка по событию со сценарием триггера. `by` — кто нажал кнопку.
async fn create_ticket(core: &Core, id: Uuid, by: Option<&CurrentUser>) -> ApiResult<i64> {
    let cfg: HelpdeskSettings = settings::load(&core.db).await?;
    let e: EventRow = sqlx::query_as(
        "SELECT e.kind, a.sam_account_name AS login, p.id AS person_id,
                nullif(trim(concat_ws(' ', p.last_name, p.first_name, p.middle_name)), '') AS person_name, p.site_id,
                to_char(e.since AT TIME ZONE $2, 'DD.MM.YYYY') AS since
           FROM ad_trigger_events e JOIN ad_accounts a ON a.id = e.account_id
           LEFT JOIN persons p ON p.ad_account_id = a.id WHERE e.id = $1",
    )
    .bind(id)
    .bind(&cfg.timezone)
    .fetch_optional(&core.db)
    .await?
    .ok_or(ApiError::NotFound)?;
    let kind = Kind::parse(&e.kind).ok_or(ApiError::NotFound)?;
    if kind == Kind::Missing {
        return Err(ApiError::bad_request(
            "report_only",
            "Учётка пропала из выборки AD: такое событие — только отчёт.",
        ));
    }
    let s: TriggerSettings = settings::load(&core.db).await?;
    let Some(scenario) = s.rule(kind).scenario_id else {
        return Err(ApiError::bad_request("no_scenario", "Выберите сценарий этого триггера в настройках."));
    };
    let Some(person) = e.person_id else {
        return Err(ApiError::bad_request("no_person", "Учётка не связана с сотрудником справочника."));
    };
    let (category, form) = check_scenario(&core.db, scenario).await?;
    let today: String = sqlx::query_scalar("SELECT to_char(now() AT TIME ZONE $1, 'YYYY-MM-DD')")
        .bind(&cfg.timezone)
        .fetch_one(&core.db)
        .await?;
    let lang = l10n::default_lang(&core.db).await;
    let tr = |s: &str| l10n::tr_to(lang, s).into_owned();
    let (login, name) = (&e.login, e.person_name.as_deref().unwrap_or(&e.login));
    let title = match kind {
        Kind::Expired => format!("AD: учётка {login} истекла ({name})"),
        Kind::Inactive => format!("AD: учётка {login} давно не используется ({name})"),
        Kind::Disabled | Kind::Missing => format!("AD: учётка {login} отключена, доступ остался ({name})"),
    };
    let mut text = vec![tr(match kind {
        Kind::Expired => "Срок учётки вышел, но она не отключена.",
        Kind::Inactive => "Учёткой давно не пользовались.",
        Kind::Disabled | Kind::Missing => "Учётку отключили в AD, а доступ, выданный через Pult, остался.",
    })];
    text.push(match (kind, &e.since) {
        (Kind::Expired, Some(d)) => tr(&format!("Срок учётки: {d}.")),
        (Kind::Inactive, Some(d)) => tr(&format!("Последний вход: {d} (точность — до 14 дней).")),
        (Kind::Inactive, None) => tr("Последний вход: не было."),
        (_, Some(d)) => tr(&format!("Отключена: {d} (когда это заметил Pult).")),
        (_, None) => tr("Дата неизвестна."),
    });
    text.push(tr("Заявку создал триггер. Ничего не изменится, пока шаги сценария не согласованы."));
    let who = match by {
        Some(u) => Who { engineer: true, actor: u.actor.clone(), source: Source::Portal, ..Who::system() },
        None => Who { engineer: true, ..Who::system() },
    };
    let created = tickets::create(
        core,
        &who,
        NewTicket {
            title: tr(&title),
            description: text.join("\n"),
            category_id: Some(category),
            site_id: e.site_id,
            channel: "monitoring".into(),
            form_answers: answers(&form, person, &today),
            system: true,
            trigger: Some(TriggerStart { event: id, scenario, by: by.map(|u| u.user_id), hr: None }),
            ..Default::default()
        },
    )
    .await?;
    Ok(created.number)
}

/// Закрыть событие заявкой (в транзакции её создания): второй заявки по нему не будет.
pub(crate) async fn claim(tx: &mut Transaction<'_, Postgres>, t: TriggerStart, ticket: Uuid) -> ApiResult<()> {
    let row: Option<(String, Uuid)> = sqlx::query_as(
        "UPDATE ad_trigger_events SET status = 'ticket', ticket_id = $2, error = NULL, decided_by = $3,
                decided_at = CASE WHEN $3::uuid IS NOT NULL THEN now() END
          WHERE id = $1 AND status <> 'ticket' AND gone_at IS NULL RETURNING kind, account_id",
    )
    .bind(t.event)
    .bind(ticket)
    .bind(t.by)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((kind, account)) = row else {
        return Err(ApiError::bad_request("event_closed", "По событию уже есть заявка, или его больше нет."));
    };
    let source = if t.by.is_some() { Source::Portal } else { Source::Job };
    audit::record(
        &mut **tx,
        &Actor { user_id: t.by, ..Actor::default() },
        Entry::new("directory.trigger.ticket", source)
            .object("ad_account", account)
            .details(json!({"event": t.event, "kind": kind, "ticket": ticket, "scenario": t.scenario})),
    )
    .await?;
    Ok(())
}

// ------------------------------------------------------------------ API

pub fn routes<S>() -> OpenApiRouter<S>
where
    S: Clone + Send + Sync + 'static,
    Core: FromRef<S>,
{
    OpenApiRouter::new()
        .routes(routes!(get_triggers, put_triggers))
        .routes(routes!(list_events))
        .routes(routes!(dismiss_events))
        .routes(routes!(event_ticket))
        .routes(routes!(dismiss_event))
}

/// Сценарий для триггера.
#[derive(Debug, Serialize, ToSchema)]
pub struct TriggerScenario {
    pub id: Uuid,
    pub name: String,
    /// Почему не подходит; пусто — подходит.
    pub problem: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TriggerStatus {
    pub settings: TriggerSettings,
    pub scenarios: Vec<TriggerScenario>,
    /// Почему события сейчас не разбираются: `no_domain`, `sync_failed`, `sync_partial`, `sync_stale`.
    pub blocked: Option<String>,
    /// Ждут решения: сработала защита от лавины.
    pub held: i64,
}

fn can_view(user: &CurrentUser) -> ApiResult<()> {
    if user.grants.has(&perm::MANAGE) || user.grants.has(&perm::REPORT) { Ok(()) } else { Err(ApiError::Forbidden) }
}

async fn status(core: &Core) -> ApiResult<TriggerStatus> {
    let names: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id, name FROM scenarios ORDER BY lower(name)").fetch_all(&core.db).await?;
    let mut scenarios = Vec::new();
    for (id, name) in names {
        let problem = match check_scenario(&core.db, id).await {
            Ok(_) => None,
            Err(ApiError::BadRequest { message, .. }) => Some(l10n::tr(&message).into_owned()),
            Err(e) => return Err(e),
        };
        scenarios.push(TriggerScenario { id, name, problem });
    }
    let held = sqlx::query_scalar("SELECT count(*) FROM ad_trigger_events WHERE status = 'held' AND gone_at IS NULL")
        .fetch_one(&core.db)
        .await?;
    Ok(TriggerStatus {
        settings: settings::load(&core.db).await?,
        scenarios,
        blocked: blocked(&core.db).await?.map(str::to_string),
        held,
    })
}

/// Триггеры AD: настройки, подходящие сценарии, состояние.
#[utoipa::path(get, path = "/api/admin/directory/triggers", tag = "directory", responses((status = 200, body = TriggerStatus)))]
async fn get_triggers(State(core): State<Core>, user: CurrentUser) -> ApiResult<Json<TriggerStatus>> {
    can_view(&user)?;
    Ok(Json(status(&core).await?))
}

/// Сохранить настройки триггеров и сверки доступа.
#[utoipa::path(put, path = "/api/admin/directory/triggers", tag = "directory", request_body = TriggerSettings,
    responses((status = 200, body = TriggerStatus)))]
async fn put_triggers(
    State(core): State<Core>,
    user: CurrentUser,
    Json(b): Json<TriggerSettings>,
) -> ApiResult<Json<TriggerStatus>> {
    user.require(&perm::MANAGE)?;
    b.validate().map_err(|m| ApiError::bad_request("invalid_settings", m))?;
    let before: TriggerSettings = settings::load(&core.db).await?;
    for k in Kind::ALL {
        let r = b.rule(k);
        // Сценарий действует от имени своего автора: выбирает его тот, кто настраивает сценарии.
        scenario::check_link(&core, &user, before.rule(k).scenario_id, r.scenario_id).await?;
        match (r.mode, r.scenario_id) {
            (TriggerMode::Ticket, None) => {
                return Err(ApiError::bad_request("no_scenario", "Для заявки выберите сценарий."));
            }
            (TriggerMode::Ticket, Some(id)) => {
                check_scenario(&core.db, id).await?;
            }
            _ => {}
        }
    }
    let mut tx = core.db.begin().await?;
    settings::save(&mut *tx, &b, Some(user.user_id)).await?;
    audit::record(
        &mut *tx,
        &user.actor,
        Entry::new("directory.trigger.settings", Source::Portal)
            .details(json!({"changes": audit::diff(&json!(before), &json!(b))})),
    )
    .await?;
    // Точка отсчёта — сразу, не дожидаясь расписания.
    pult_jobs::enqueue(&mut *tx, &NewJob::new(JOB, json!({}))).await.map_err(ApiError::internal)?;
    tx.commit().await?;
    Ok(Json(status(&core).await?))
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct EventFilter {
    /// `expired`, `inactive`, `disabled`, `missing`.
    pub kind: Option<String>,
    /// `report`, `held`, `ticket`, `dismissed`, `baseline`; пусто — все, кроме `baseline`.
    pub status: Option<String>,
    /// По умолчанию 100, не больше 500.
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// Страница событий.
#[derive(Debug, Serialize, ToSchema)]
pub struct TriggerEvents {
    pub items: Vec<TriggerEvent>,
    /// Всего по фильтру.
    pub total: i64,
    /// Из них ждут решения (`report`, `held`).
    pub open: i64,
    /// Время чтения: «Разобрать все» закроет только события не новее.
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    pub as_of: OffsetDateTime,
}

/// Фильтр событий: `$1` — вид, `$2` — состояние (пусто — все, кроме истории).
const EVENTS: &str = "($1::text IS NULL OR e.kind = $1)
            AND (e.status = $2 OR ($2::text IS NULL AND e.status <> 'baseline'))";

fn given(s: Option<String>) -> Option<String> {
    s.filter(|s| !s.is_empty())
}

#[derive(Debug, Serialize, sqlx::FromRow, ToSchema)]
pub struct TriggerEvent {
    pub id: Uuid,
    /// `expired`, `inactive`, `disabled`, `missing`.
    pub kind: String,
    /// `baseline`, `new`, `report`, `held`, `ticket`, `dismissed`.
    pub status: String,
    pub login: String,
    pub person_id: Option<Uuid>,
    pub person_name: Option<String>,
    /// Срок учётки, последний вход или отключение; пусто — неизвестно (у «не входили» — входов не было).
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub since: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    pub detected_at: OffsetDateTime,
    /// Факта больше нет.
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub gone_at: Option<OffsetDateTime>,
    pub ticket_number: Option<i64>,
    /// Почему вместо заявки — строка отчёта.
    pub error: Option<String>,
    pub decided_by_name: Option<String>,
}

/// События AD, найденные триггерами: сначала ждущие решения, затем новые сверху.
#[utoipa::path(get, path = "/api/admin/directory/triggers/events", tag = "directory", params(EventFilter),
    responses((status = 200, body = TriggerEvents)))]
async fn list_events(
    State(core): State<Core>,
    user: CurrentUser,
    Query(f): Query<EventFilter>,
) -> ApiResult<Json<TriggerEvents>> {
    can_view(&user)?;
    let (kind, status) = (given(f.kind), given(f.status));
    let (total, open, as_of): (i64, i64, OffsetDateTime) = sqlx::query_as(&format!(
        "SELECT count(*), count(*) FILTER (WHERE e.status IN ('report', 'held')), now() FROM ad_trigger_events e
          WHERE {EVENTS}" // SAFE: константа
    ))
    .bind(&kind)
    .bind(&status)
    .fetch_one(&core.db)
    .await?;
    let mut items: Vec<TriggerEvent> = sqlx::query_as(&format!(
        "SELECT e.id, e.kind, e.status, a.sam_account_name AS login, p.id AS person_id,
                nullif(trim(concat_ws(' ', p.last_name, p.first_name)), '') AS person_name, e.since, e.detected_at,
                e.gone_at, t.number AS ticket_number, e.error,
                (SELECT coalesce(nullif(trim(concat_ws(' ', dp.last_name, dp.first_name)), ''), da.sam_account_name)
                   FROM users du LEFT JOIN persons dp ON dp.id = du.person_id
                   LEFT JOIN ad_accounts da ON da.id = du.ad_account_id WHERE du.id = e.decided_by) AS decided_by_name
           FROM ad_trigger_events e JOIN ad_accounts a ON a.id = e.account_id
           LEFT JOIN persons p ON p.ad_account_id = a.id LEFT JOIN tickets t ON t.id = e.ticket_id
          WHERE {EVENTS}
          ORDER BY (e.status = 'held' AND e.gone_at IS NULL) DESC, e.detected_at DESC, a.sam_account_name, e.id
          LIMIT $3 OFFSET $4" // SAFE: константа
    ))
    .bind(&kind)
    .bind(&status)
    .bind(f.limit.unwrap_or(100).clamp(1, 500))
    .bind(f.offset.unwrap_or(0).max(0))
    .fetch_all(&core.db)
    .await?;
    for r in &mut items {
        r.error = r.error.take().map(|e| l10n::tr(&e).into_owned());
    }
    Ok(Json(TriggerEvents { items, total, open, as_of }))
}

/// «Разобрать все»: фильтр списка и время, когда его прочитали.
#[derive(Debug, Deserialize, ToSchema)]
pub struct DismissInput {
    pub kind: Option<String>,
    pub status: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    pub as_of: OffsetDateTime,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Dismissed {
    pub count: u64,
}

/// Разобрать все события фильтра без заявок. Найденное после `as_of` остаётся.
#[utoipa::path(post, path = "/api/admin/directory/triggers/events/dismiss", tag = "directory",
    request_body = DismissInput, responses((status = 200, body = Dismissed)))]
async fn dismiss_events(
    State(core): State<Core>,
    user: CurrentUser,
    Json(b): Json<DismissInput>,
) -> ApiResult<Json<Dismissed>> {
    user.require(&perm::MANAGE)?;
    let (kind, status) = (given(b.kind), given(b.status));
    let mut tx = core.db.begin().await?;
    let ids: Vec<Uuid> = sqlx::query_scalar(&format!(
        "UPDATE ad_trigger_events e SET status = 'dismissed', decided_by = $3, decided_at = now()
          WHERE {EVENTS} AND e.status IN ('report', 'held') AND e.detected_at <= $4 RETURNING e.id" // SAFE: константа
    ))
    .bind(&kind)
    .bind(&status)
    .bind(user.user_id)
    .bind(b.as_of)
    .fetch_all(&mut *tx)
    .await?;
    if !ids.is_empty() {
        audit::record(
            &mut *tx,
            &user.actor,
            Entry::new("directory.trigger.dismiss", Source::Portal)
                .details(json!({"kind": kind, "status": status, "count": ids.len(), "events": ids})),
        )
        .await?;
    }
    tx.commit().await?;
    Ok(Json(Dismissed { count: ids.len() as u64 }))
}

/// Номер созданной заявки.
#[derive(Debug, Serialize, ToSchema)]
pub struct EventTicket {
    pub number: i64,
}

/// Создать заявку по событию вручную: сценарий триггера, шаги — после согласования другим человеком.
#[utoipa::path(post, path = "/api/admin/directory/triggers/events/{id}/ticket", tag = "directory",
    params(("id" = Uuid, Path)), responses((status = 200, body = EventTicket)))]
async fn event_ticket(
    State(core): State<Core>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<EventTicket>> {
    user.require(&perm::MANAGE)?;
    Ok(Json(EventTicket { number: create_ticket(&core, id, Some(&user)).await? }))
}

/// Разобрано без заявки.
#[utoipa::path(post, path = "/api/admin/directory/triggers/events/{id}/dismiss", tag = "directory",
    params(("id" = Uuid, Path)), responses((status = 204)))]
async fn dismiss_event(State(core): State<Core>, user: CurrentUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    user.require(&perm::MANAGE)?;
    let mut tx = core.db.begin().await?;
    let row: Option<(String, Uuid)> = sqlx::query_as(
        "UPDATE ad_trigger_events SET status = 'dismissed', decided_by = $2, decided_at = now()
          WHERE id = $1 AND status IN ('report', 'held') RETURNING kind, account_id",
    )
    .bind(id)
    .bind(user.user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let (kind, account) = row.ok_or(ApiError::NotFound)?;
    audit::record(
        &mut *tx,
        &user.actor,
        Entry::new("directory.trigger.dismiss", Source::Portal)
            .object("ad_account", account)
            .details(json!({"event": id, "kind": kind})),
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(key: &str, kind: &str, required: bool) -> FormField {
        FormField { key: key.into(), label: key.into(), kind: kind.into(), required, options: Vec::new() }
    }

    #[test]
    fn off_by_default() {
        let s = TriggerSettings::default();
        assert!(Kind::ALL.into_iter().all(|k| s.rule(k).mode == TriggerMode::Off) && !s.reconcile);
        assert!(s.validate().is_ok());
        assert!(TriggerSettings { inactive_days: 13, ..s }.validate().is_err());
    }

    #[test]
    fn form_answers() {
        let form = [
            field("who", "person", true),
            field("day", "date", true),
            field("end", "date", false),
            field("boss", "person", false),
        ];
        let p = Uuid::from_u128(7);
        assert_eq!(answers(&form, p, "2026-12-03"), json!({"who": p, "day": "2026-12-03"}));
    }
}
