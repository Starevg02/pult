//! Кадровые события из внешнего источника (ADR-0008, этап Р5): приём, увольнение, перевод.
//!
//! - Источник сообщает только факт. Сценарий — типовой (по виду события), профиль учётки — по подразделению, заявку
//!   согласуют люди: выбрать сценарий, группы, OU или права источник не может. Названный им руководитель согласует
//!   первым, но второго инженера не заменяет.
//! - Одно событие — одна заявка: ключ события уникален, заявка создаётся в одной транзакции с отметкой о ней.
//! - Сотрудник и руководитель — только по табельному номеру, который связал человек или выполненный приём. По ФИО
//!   никто не подбирается: не нашли или есть сомнения — событие ждёт разбора.
//! - Событие изменили или отменили: пока в AD ничего не менялось, запуск прекращается (и начинается заново с новыми
//!   данными); потом — запись в заявке и уведомление, без отката.
//! - Событий одного вида больше предела за сутки — они ждут администратора.

use crate::{
    scenario,
    settings::HelpdeskSettings,
    tickets::{self, FormField, NewTicket, T, TriggerStart, Who},
    triggers,
};
use pult_core::{
    ApiError, ApiResult, Core,
    audit::{self, Actor, Entry, Source},
    l10n::{self, Lang},
    notify,
    rbac::ROLE_SUPERADMIN,
    settings::{self, SettingsGroup},
};
use pult_directory::{naming::is_format_char, ops};
use pult_jobs::NewJob;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use std::collections::{HashMap, HashSet};
use time::Date;
use utoipa::ToSchema;
use uuid::Uuid;

/// Разбор событий: сразу после приёма и по расписанию.
pub const JOB: &str = "helpdesk.hr_events";
/// Один разбор за раз.
const LOCK: i64 = 7_231_050;
const NOTIFY_REVIEW: &str = "helpdesk.hr_review";
const NOTIFY_HELD: &str = "helpdesk.hr_held";
const NOTIFY_LATE: &str = "helpdesk.hr_late";
const NOTIFY_WAITING: &str = "helpdesk.hr_waiting";
const NOTIFY_KEY: &str = "helpdesk.hr_key_owner";

pub const MAX_CSV_BYTES: usize = 1024 * 1024;
pub const MAX_CSV_ROWS: usize = 1000;
/// Даты событий: насколько раньше и позже сегодняшнего дня.
const DAYS_BACK: i32 = 90;
const DAYS_AHEAD: i32 = 365;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct HrSettings {
    /// Принимать события (API и CSV). По умолчанию выключено.
    pub enabled: bool,
    /// Больше заявок одного вида за сутки — события ждут подтверждения администратора.
    pub max_per_day: i64,
    /// Сколько дней хранить журнал.
    pub retention_days: i32,
}

impl Default for HrSettings {
    fn default() -> Self {
        Self { enabled: false, max_per_day: 10, retention_days: 365 }
    }
}

impl SettingsGroup for HrSettings {
    const KEY: &'static str = "hr_events";
}

impl HrSettings {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if !(1..=1000).contains(&self.max_per_day) {
            return Err("Предел кадровых событий — от 1 до 1000 в сутки.");
        }
        if !(30..=3650).contains(&self.retention_days) {
            return Err("Журнал кадровых событий хранится от 30 до 3650 дней.");
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ Событие

/// Кадровое событие. Лишние поля не читаются и не хранятся.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, ToSchema)]
#[serde(default)]
pub struct HrEventInput {
    /// Ключ события в кадровой системе: повтор не создаёт вторую заявку.
    pub event_id: String,
    /// `hire`, `dismissal`, `transfer`.
    pub kind: String,
    /// Табельный номер.
    pub employee_id: String,
    pub last_name: String,
    pub first_name: String,
    pub middle_name: String,
    /// Подразделение, как в справочнике (приём, перевод).
    pub department: String,
    pub position: String,
    pub room: String,
    /// Табельный номер руководителя (приём, перевод).
    pub manager_id: String,
    /// `ГГГГ-ММ-ДД`: дата выхода, последний рабочий день или дата перевода.
    pub date: String,
    /// Последний рабочий день временного сотрудника.
    pub end_date: String,
    pub temporary: bool,
    /// Событие отменено: достаточно ключа.
    pub cancelled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Hire,
    Dismissal,
    Transfer,
}

impl Kind {
    const ALL: [Kind; 3] = [Kind::Hire, Kind::Dismissal, Kind::Transfer];

    fn code(self) -> &'static str {
        match self {
            Kind::Hire => "hire",
            Kind::Dismissal => "dismissal",
            Kind::Transfer => "transfer",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.code() == s)
    }
}

/// Что хранится: только нужное сценарию.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Data {
    pub last_name: String,
    pub first_name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub middle_name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub department: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub position: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub room: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub manager_id: String,
    pub date: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub end_date: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub temporary: bool,
}

impl Data {
    pub(crate) fn name(&self) -> String {
        text(&format!("{} {} {}", self.last_name, self.first_name, self.middle_name))
    }
}

pub(crate) enum Clean {
    Cancel { event_id: String },
    Event { event_id: String, kind: Kind, employee_id: String, data: Box<Data> },
}

impl Clean {
    pub(crate) fn event_id(&self) -> &str {
        match self {
            Clean::Cancel { event_id } | Clean::Event { event_id, .. } => event_id,
        }
    }
}

fn text(v: &str) -> String {
    v.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn id_like(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.chars().count() <= max
        && s.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '#'))
}

fn name_like(s: &str) -> bool {
    s.chars().count() <= 100 && s.chars().all(|c| c.is_alphabetic() || matches!(c, ' ' | '-' | '\'' | '’' | '.'))
}

/// Проверить событие. `today` — день в часовом поясе Helpdesk.
pub(crate) fn clean(e: &HrEventInput, today: Date) -> Result<Clean, String> {
    let event_id = e.event_id.trim().to_string();
    if !id_like(&event_id, 100) {
        return Err("Ключ события — до 100 букв, цифр и знаков «-_./:#».".into());
    }
    if e.cancelled {
        return Ok(Clean::Cancel { event_id });
    }
    let kind = Kind::parse(e.kind.trim()).ok_or("Вид события — hire, dismissal или transfer.")?;
    let employee_id = e.employee_id.trim().to_string();
    if !id_like(&employee_id, 50) {
        return Err("Табельный номер — до 50 букв, цифр и знаков «-_./:#».".into());
    }
    let mut d = Data {
        last_name: text(&e.last_name),
        first_name: text(&e.first_name),
        middle_name: text(&e.middle_name),
        ..Data::default()
    };
    if d.last_name.is_empty() || d.first_name.is_empty() {
        return Err("Укажите фамилию и имя.".into());
    }
    if ![&d.last_name, &d.first_name, &d.middle_name].into_iter().all(|s| name_like(s)) {
        return Err("В ФИО — только буквы, пробел, дефис, точка и апостроф.".into());
    }
    let day = |v: &str| -> Result<Date, String> {
        let d = scenario::parse_date(v).ok_or("Дата события — в виде ГГГГ-ММ-ДД.")?;
        if !(-i64::from(DAYS_BACK)..=i64::from(DAYS_AHEAD)).contains(&(d - today).whole_days()) {
            return Err(format!("Дата события — не дальше {DAYS_BACK} дней назад и {DAYS_AHEAD} дней вперёд."));
        }
        Ok(d)
    };
    let date = day(&e.date)?;
    d.date = date.to_string();
    if kind != Kind::Dismissal {
        d.department = text(&e.department);
        d.position = text(&e.position);
        d.room = text(&e.room);
        d.manager_id = e.manager_id.trim().to_string();
        if d.department.is_empty() || (kind == Kind::Hire && d.position.is_empty()) {
            return Err("Укажите подразделение и должность.".into());
        }
        if [&d.department, &d.position].into_iter().any(|s| s.chars().count() > 200) || d.room.chars().count() > 50 {
            return Err("Подразделение и должность — до 200 знаков, кабинет — до 50.".into());
        }
        // В ФИО и номерах таких символов нет и так.
        let odd = |c: char| c.is_control() || is_format_char(c);
        if [&d.department, &d.position, &d.room].into_iter().any(|s| s.contains(odd)) {
            return Err("В подразделении, должности или кабинете — управляющие или невидимые символы.".into());
        }
        if !d.manager_id.is_empty() && !id_like(&d.manager_id, 50) {
            return Err("Неверный табельный номер руководителя.".into());
        }
    }
    if kind == Kind::Hire {
        d.temporary = e.temporary;
        if !e.end_date.trim().is_empty() {
            let end = day(&e.end_date)?;
            if end < date {
                return Err("Дата окончания раньше даты выхода.".into());
            }
            d.end_date = end.to_string();
        } else if d.temporary {
            return Err("У временного сотрудника укажите дату окончания.".into());
        }
    }
    Ok(Clean::Event { event_id, kind, employee_id, data: Box::new(d) })
}

pub(crate) async fn today(db: &PgPool) -> ApiResult<Date> {
    let cfg: HelpdeskSettings = settings::load(db).await?;
    Ok(sqlx::query_scalar("SELECT (now() AT TIME ZONE $1)::date").bind(&cfg.timezone).fetch_one(db).await?)
}

// ------------------------------------------------------------------ Приём

/// Итог по событию — источнику. Личных данных и причин разбора здесь нет.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct HrResult {
    pub event_id: String,
    /// `accepted` — принято, `unchanged` — уже было, `updated` — данные заменены, `cancelled` — отменено,
    /// `too_late` — в AD уже начали менять: решит инженер, `conflict` — под этим ключом другое событие,
    /// `not_found` — отменять нечего (придёт позже — заявки не будет), `invalid` — ошибка в данных,
    /// `failed` — сбой на сервере: повторите это событие.
    pub result: String,
    /// Что не так в данных.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Кто подаёт события.
pub(crate) struct Submitter {
    /// Ключ API; пусто — файл.
    pub key: Option<Uuid>,
    /// Создатель ключа или тот, кто загрузил файл: шаги этих заявок согласует не он.
    pub user: Uuid,
    pub actor: Actor,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    event_id: String,
    kind: String,
    employee_id: String,
    data: Value,
    status: String,
    late: Option<Value>,
    ticket_id: Option<Uuid>,
}

const CANCELLED_AGAIN: &str = "Отменённое событие пришло снова.";
const CHANGED_AGAIN: &str = "Разобранное событие изменилось.";
const TICKET_CLOSED: &str = "Событие изменилось, а его заявка уже закрыта: после подтверждения создастся новая.";
const RUN_STOPPED: &str = "Событие изменилось, а сценарий заявки отменил инженер.";

/// События запроса или файла: ключ и что с ним не так.
pub(crate) type Items = Vec<(String, Result<Clean, String>)>;

/// Повтор ключа внутри запроса — ошибка: неясно, какое из событий верное.
pub(crate) fn unique(items: Items) -> Items {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .map(|(id, x)| match x {
            Ok(c) if !seen.insert(c.event_id().to_string()) => (id, Err("Ключ события повторяется.".to_string())),
            x => (id, x),
        })
        .collect()
}

/// Что станет с известным событием: `conflict`, `unchanged`, `cancelled`, `updated` — и новые данные.
fn verdict(row: &Row, c: &Clean) -> (&'static str, Value) {
    let (new, result) = match c {
        Clean::Cancel { .. } => (json!({"cancelled": true}), "cancelled"),
        Clean::Event { kind, employee_id, data, .. } => {
            let same = row.kind == kind.code() && row.employee_id == *employee_id;
            (json!(data), if same { "updated" } else { "conflict" })
        }
    };
    let known = match row.status.as_str() {
        "cancelled" => result == "cancelled",
        _ => *row.late.as_ref().unwrap_or(&row.data) == new,
    };
    (if known && result != "conflict" { "unchanged" } else { result }, new)
}

const ROW: &str = "SELECT id, event_id, kind, employee_id, data, status, late, ticket_id FROM hr_events";

/// Итоги без записи — для предпросмотра файла.
pub(crate) async fn preview(db: &PgPool, items: Items) -> ApiResult<Vec<HrResult>> {
    let ids: Vec<&str> = items.iter().filter_map(|(_, x)| x.as_ref().ok().map(Clean::event_id)).collect();
    let rows: Vec<Row> = sqlx::query_as(&format!("{ROW} WHERE event_id = ANY($1)")) // SAFE: константа
        .bind(&ids)
        .fetch_all(db)
        .await?;
    let known: HashMap<&str, &Row> = rows.iter().map(|r| (r.event_id.as_str(), r)).collect();
    let early: HashSet<String> = sqlx::query_scalar("SELECT event_id FROM hr_cancellations WHERE event_id = ANY($1)")
        .bind(&ids)
        .fetch_all(db)
        .await?
        .into_iter()
        .collect();
    Ok(items
        .iter()
        .map(|(event_id, x)| {
            let (result, message) = match x {
                Err(m) => ("invalid", Some(l10n::tr(m).into_owned())),
                Ok(c) => match (known.get(c.event_id()), c) {
                    (Some(r), _) => (verdict(r, c).0, None),
                    (None, Clean::Cancel { .. }) => ("not_found", None),
                    (None, c) if early.contains(c.event_id()) => ("cancelled", None),
                    (None, _) => ("accepted", None),
                },
            };
            HrResult { event_id: event_id.clone(), result: result.into(), message }
        })
        .collect())
}

/// Принять события: каждое — в своей транзакции, повтор всего запроса безопасен. Сбой на одном не мешает остальным;
/// база недоступна — 503 на весь запрос.
pub(crate) async fn submit(core: &Core, by: &Submitter, items: Items) -> ApiResult<Vec<HrResult>> {
    let lang = l10n::default_lang(&core.db).await;
    let mut out = Vec::with_capacity(items.len());
    let mut counts: HashMap<&'static str, usize> = HashMap::new();
    for (event_id, item) in items {
        let (result, message) = match item {
            Ok(c) => match apply(core, by, &c, lang).await {
                Ok(r) => (r, None),
                Err(x) => {
                    if let Err(e) = sqlx::query("SELECT 1").execute(&core.db).await {
                        tracing::error!(error = %e, "кадровые события: база недоступна");
                        return Err(ApiError::Unavailable {
                            code: "hr_retry",
                            message: "База данных недоступна: повторите запрос целиком.".into(),
                        });
                    }
                    let why = match &x {
                        ApiError::Internal(why) => why.clone(),
                        x => x.to_string(),
                    };
                    tracing::error!(error = %why, "кадровые события: событие не принято");
                    ("failed", Some(l10n::tr("Сбой на сервере: повторите это событие.").into_owned()))
                }
            },
            Err(m) => ("invalid", Some(l10n::tr(&m).into_owned())),
        };
        *counts.entry(result).or_default() += 1;
        out.push(HrResult { event_id, result: result.into(), message });
    }
    let mut tx = core.db.begin().await?;
    // Без ФИО и табельных номеров: журнал аудита хранится дольше событий.
    let source = if by.key.is_some() { Source::Api } else { Source::Portal };
    audit::record(
        &mut *tx,
        &by.actor,
        Entry::new("hr.events.submit", source).details(json!({"key": by.key, "results": counts})),
    )
    .await?;
    enqueue(&mut tx).await?;
    tx.commit().await?;
    Ok(out)
}

pub(crate) async fn enqueue(tx: &mut Transaction<'_, Postgres>) -> ApiResult<()> {
    pult_jobs::enqueue(&mut **tx, &NewJob::new(JOB, json!({}))).await.map_err(ApiError::internal)?;
    Ok(())
}

async fn apply(core: &Core, by: &Submitter, c: &Clean, lang: Lang) -> ApiResult<&'static str> {
    let mut tx = core.db.begin().await?;
    // Событие и его отмена могут прийти одновременно и в любом порядке.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('hr_event:' || $1, 0))")
        .bind(c.event_id())
        .execute(&mut *tx)
        .await?;
    if let Clean::Event { event_id, kind, employee_id, data } = c {
        let early = sqlx::query("DELETE FROM hr_cancellations WHERE event_id = $1")
            .bind(event_id)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            > 0;
        let n = sqlx::query(
            "INSERT INTO hr_events (event_id, kind, employee_id, data, source, key_id, involved, status)
             VALUES ($1, $2, $3, $4, $5, $6, ARRAY[$7::uuid], CASE WHEN $8 THEN 'cancelled' ELSE 'new' END)
             ON CONFLICT (event_id) DO NOTHING",
        )
        .bind(event_id)
        .bind(kind.code())
        .bind(employee_id)
        .bind(json!(data))
        .bind(if by.key.is_some() { "api" } else { "csv" })
        .bind(by.key)
        .bind(by.user)
        .bind(early)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if n > 0 {
            tx.commit().await?;
            return Ok(if early { "cancelled" } else { "accepted" });
        }
    }
    let row: Option<Row> = sqlx::query_as(&format!("{ROW} WHERE event_id = $1 FOR UPDATE")) // SAFE: константа
        .bind(c.event_id())
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row) = row else {
        sqlx::query(
            "INSERT INTO hr_cancellations (event_id) VALUES ($1)
             ON CONFLICT (event_id) DO UPDATE SET received_at = now()",
        )
        .bind(c.event_id())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok("not_found");
    };
    let (result, new) = verdict(&row, c);
    if matches!(result, "conflict" | "unchanged") {
        return Ok(result);
    }
    let cancel = result == "cancelled";
    sqlx::query("UPDATE hr_events SET involved = involved || $2::uuid WHERE id = $1 AND NOT $2 = ANY(involved)")
        .bind(row.id)
        .bind(by.user)
        .execute(&mut *tx)
        .await?;
    let mut review = match row.status.as_str() {
        "cancelled" => Some(CANCELLED_AGAIN),
        "dismissed" => Some(CHANGED_AGAIN),
        _ => None,
    };
    let mut keep = row.ticket_id;
    // Заявка есть: пока ничего не менялось, её запуск прекращается.
    if let Some(ticket) = row.ticket_id {
        let Some(stopped) = scenario::stop_unwritten(&mut tx, ticket, lang).await? else {
            late(&mut tx, &row, &new, ticket, cancel, lang).await?;
            tx.commit().await?;
            return Ok("too_late");
        };
        let open: bool =
            sqlx::query_scalar("SELECT status NOT IN ('resolved', 'closed', 'canceled') FROM tickets WHERE id = $1")
                .bind(ticket)
                .fetch_one(&mut *tx)
                .await?;
        if !open {
            keep = None;
            review = review.or(Some(TICKET_CLOSED));
        } else if cancel {
            let text = "Кадровая система отменила событие. Закройте заявку, если она больше не нужна.";
            scenario::say(&mut tx, ticket, lang, &l10n::tr_to(lang, text)).await?;
        } else if !stopped && row.status == "ticket" {
            review = review.or(Some(RUN_STOPPED));
        }
    }
    if cancel {
        sqlx::query(
            "UPDATE hr_events SET status = 'cancelled', reason = NULL, late = NULL, revision = revision + 1,
                    queued_at = CASE WHEN status <> 'held' THEN queued_at END, updated_at = now() WHERE id = $1",
        )
        .bind(row.id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(result);
    }
    sqlx::query(
        "UPDATE hr_events SET data = $2, late = NULL, revision = revision + 1, status = $3, reason = $4,
                needs_confirm = $4::text IS NOT NULL, ticket_id = $5, confirmed = '{}', released_at = NULL,
                manager_person_id = NULL, queued_at = CASE WHEN status <> 'held' THEN queued_at END, updated_at = now()
          WHERE id = $1",
    )
    .bind(row.id)
    .bind(&new)
    .bind(if review.is_some() { "review" } else { "new" })
    .bind(review)
    .bind(keep)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(result)
}

/// Изменения уже начаты: записать, сообщить, ничего не откатывать.
async fn late(
    tx: &mut Transaction<'_, Postgres>,
    row: &Row,
    new: &Value,
    ticket: Uuid,
    cancel: bool,
    lang: Lang,
) -> ApiResult<()> {
    sqlx::query("UPDATE hr_events SET late = $2, updated_at = now() WHERE id = $1")
        .bind(row.id)
        .bind(new)
        .execute(&mut **tx)
        .await?;
    let line = if cancel {
        "Кадровая система отменила событие, но изменения в AD уже начаты. Ничего не откатывается: решите, что сделать, и отмените сценарий, если он ещё идёт.".to_string()
    } else {
        let d: Data = serde_json::from_value(new.clone()).map_err(ApiError::internal)?;
        format!(
            "Кадровая система изменила событие, но изменения в AD уже начаты. Новые данные (дата {}) не применены: решите, что сделать.",
            d.date
        )
    };
    scenario::say(tx, ticket, lang, &l10n::tr_to(lang, &line)).await?;
    let t: T = sqlx::query_as(&tickets::select_t("WHERE id = $1")).bind(ticket).fetch_one(&mut **tx).await?;
    if let Some(u) = t.assignee_id {
        crate::notify::bell(tx, u, "helpdesk.scenario", &t).await?;
    }
    tickets::ping(tx, &t).await?;
    notify::notify_superadmins(&mut **tx, NOTIFY_LATE, json!({"count": 1})).await?;
    Ok(())
}

// ------------------------------------------------------------------ Разбор

/// Почему событие ждёт человека.
struct Review {
    reason: String,
    /// Достаточно подтвердить; иначе причину нужно устранить.
    confirm: bool,
}

type Assessed = ApiResult<Result<Plan, Review>>;

fn fix(reason: impl Into<String>) -> Assessed {
    Ok(Err(Review { reason: reason.into(), confirm: false }))
}

/// Сомнение: человек его ещё не подтвердил.
fn ask(e: &Event, doubt: bool, reason: &str) -> Option<Assessed> {
    let open = doubt && !e.confirmed.iter().any(|c| c == reason);
    open.then(|| Ok(Err(Review { reason: reason.into(), confirm: true })))
}

#[derive(sqlx::FromRow)]
struct Event {
    id: Uuid,
    kind: String,
    employee_id: String,
    data: Value,
    revision: i32,
    ticket_id: Option<Uuid>,
    confirmed: Vec<String>,
    released: bool,
    manager_person_id: Option<Uuid>,
}

/// Что запустить.
struct Plan {
    scenario: Uuid,
    category: Uuid,
    form: Vec<FormField>,
    answers: Value,
    title: String,
    site: Option<Uuid>,
}

/// Разобрать события, создать заявки.
pub async fn tick(core: &Core) -> ApiResult<()> {
    let mut lock = core.db.begin().await?;
    let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)").bind(LOCK).fetch_one(&mut *lock).await?;
    if !got {
        return Ok(());
    }
    let res = run(core).await;
    lock.rollback().await?;
    res
}

async fn run(core: &Core) -> ApiResult<()> {
    let s: HrSettings = settings::load(&core.db).await?;
    learn(&core.db).await?;
    prune(&core.db, s.retention_days).await?;
    remind(&core.db).await?;
    if !s.enabled {
        return Ok(());
    }
    let todo: Vec<Event> = sqlx::query_as(
        "SELECT id, kind, employee_id, data, revision, ticket_id, confirmed,
                released_at IS NOT NULL AS released, manager_person_id
           FROM hr_events WHERE status = 'new' ORDER BY received_at, id",
    )
    .fetch_all(&core.db)
    .await?;
    let lang = l10n::default_lang(&core.db).await;
    let mut ready: Vec<(Event, Kind, Plan)> = Vec::new();
    let mut review = 0;
    for e in todo {
        let kind = Kind::parse(&e.kind).ok_or(ApiError::NotFound)?;
        match assess(core, &e, kind, lang).await? {
            Ok(p) => ready.push((e, kind, p)),
            Err(r) => review += to_review(&core.db, &e, &r).await?,
        }
    }
    let mut held = 0;
    for kind in Kind::ALL {
        // Новые заявки, которые не пропускал администратор: изменённое событие остаётся в своей.
        let ids: Vec<Uuid> = ready
            .iter()
            .filter(|(e, k, _)| *k == kind && !e.released && e.ticket_id.is_none())
            .map(|(e, _, _)| e.id)
            .collect();
        // Отменённые и разобранные тоже в счёте: заявки по ним уже создавались.
        let recent: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM hr_events WHERE kind = $1 AND released_at IS NULL
                AND queued_at > now() - interval '1 day'",
        )
        .bind(kind.code())
        .fetch_one(&core.db)
        .await?;
        if ids.is_empty() || recent.saturating_add(i64::try_from(ids.len()).unwrap_or(i64::MAX)) <= s.max_per_day {
            continue;
        }
        ready.retain(|(e, _, _)| !ids.contains(&e.id));
        held += sqlx::query(
            "UPDATE hr_events SET status = 'held', queued_at = now() WHERE id = ANY($1) AND status = 'new'",
        )
        .bind(&ids)
        .execute(&core.db)
        .await?
        .rows_affected();
    }
    for (e, _, p) in ready {
        let res = match e.ticket_id {
            Some(t) => restart(core, &e, &p, t, lang).await,
            None => create(core, &e, &p, lang).await,
        };
        let reason = match res {
            Ok(()) => continue,
            Err(x @ ApiError::Unavailable { .. }) => return Err(x),
            Err(ApiError::Internal(x)) => {
                tracing::warn!(event = %e.id, error = %x, "кадровые события: заявка не создана");
                "Внутренняя ошибка: подробности — в журнале сервера.".to_string()
            }
            Err(x) => x.to_string(),
        };
        // Событие успели изменить: у него другая версия, разберёт следующий запуск.
        review += to_review(&core.db, &e, &Review { reason, confirm: false }).await?;
    }
    if review > 0 {
        notify::notify_superadmins(&core.db, NOTIFY_REVIEW, json!({"count": review})).await?;
    }
    if held > 0 {
        tracing::warn!(held, "кадровые события: больше предела — заявки не созданы");
        notify::notify_superadmins(&core.db, NOTIFY_HELD, json!({"count": held})).await?;
    }
    Ok(())
}

async fn to_review(db: &PgPool, e: &Event, r: &Review) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE hr_events SET status = 'review', reason = $3, needs_confirm = $4
          WHERE id = $1 AND revision = $2 AND status = 'new'",
    )
    .bind(e.id)
    .bind(e.revision)
    .bind(&r.reason)
    .bind(r.confirm)
    .execute(db)
    .await?
    .rows_affected())
}

/// Приём выполнен: табельный номер — за учёткой, которую создал сценарий. Связь, которую поставил человек, остаётся:
/// о расхождении — пометка у события и уведомление.
async fn learn(db: &PgPool) -> ApiResult<()> {
    let mut tx = db.begin().await?;
    let clash: Vec<Uuid> = sqlx::query_scalar(
        "WITH made AS (
             UPDATE hr_events e SET person_id = p.id
               FROM scenario_runs r JOIN scenario_run_steps s ON s.run_id = r.id AND s.kind = 'ad.create_user'
               JOIN directory_operations o ON o.idempotency_key = 'robot:scn:' || s.id || ':0:0' AND o.status = 'done'
               JOIN persons p ON p.ad_account_id = o.account_id
              WHERE r.ticket_id = e.ticket_id AND r.source = 'hr' AND e.kind = 'hire' AND e.person_id IS NULL
              RETURNING e.id, e.employee_id, p.id AS person_id),
         links AS (
             INSERT INTO hr_employees (employee_id, person_id)
             SELECT DISTINCT ON (employee_id) employee_id, person_id FROM made ORDER BY employee_id, person_id DESC
             ON CONFLICT (employee_id) DO UPDATE SET person_id = EXCLUDED.person_id, linked_at = now()
              WHERE hr_employees.linked_by IS NULL)
         SELECT m.id FROM made m JOIN hr_employees h USING (employee_id)
          WHERE h.linked_by IS NOT NULL AND h.person_id <> m.person_id",
    )
    .fetch_all(&mut *tx)
    .await?;
    if !clash.is_empty() {
        sqlx::query("UPDATE hr_events SET reason = $2 WHERE id = ANY($1)")
            .bind(&clash)
            .bind("Табельный номер вручную связан с другим сотрудником: новая учётка с ним не связана.")
            .execute(&mut *tx)
            .await?;
        notify::notify_superadmins(&mut *tx, NOTIFY_REVIEW, json!({"count": clash.len()})).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Напоминания: события неделю ждут решения (одно на всех, не чаще раза в неделю); создатель действующего ключа
/// отключён (один раз на ключ: ключ принадлежит интеграции и работает дальше).
async fn remind(db: &PgPool) -> ApiResult<()> {
    let waiting: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM hr_events
          WHERE status IN ('new', 'review', 'held') AND updated_at < now() - interval '7 days'
            AND NOT EXISTS (SELECT 1 FROM notifications WHERE kind = $1 AND created_at > now() - interval '7 days')",
    )
    .bind(NOTIFY_WAITING)
    .fetch_one(db)
    .await?;
    if waiting > 0 {
        notify::notify_superadmins(db, NOTIFY_WAITING, json!({"count": waiting})).await?;
    }
    let mut tx = db.begin().await?;
    let keys = sqlx::query(
        "UPDATE hr_keys k SET owner_alerted_at = now() FROM users u
          WHERE u.id = k.created_by AND NOT u.is_active AND k.owner_alerted_at IS NULL AND k.revoked_at IS NULL
            AND k.expires_at > now()",
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if keys > 0 {
        notify::notify_superadmins(&mut *tx, NOTIFY_KEY, json!({"count": keys})).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Срок хранения. Остаются события, которые ждут решения, с незавершённым сценарием и те, что источник ещё может
/// повторить (по дате).
async fn prune(db: &PgPool, days: i32) -> ApiResult<()> {
    sqlx::query(
        "DELETE FROM hr_events e
          WHERE e.status NOT IN ('new', 'review', 'held') AND e.updated_at < now() - make_interval(days => $1)
            AND greatest((e.data->>'date')::date, (e.late->>'date')::date) < now()::date - $2::int
            AND NOT EXISTS (SELECT 1 FROM scenario_runs r
                             WHERE r.ticket_id = e.ticket_id AND r.status IN ('running', 'waiting', 'stopped'))",
    )
    .bind(days)
    .bind(DAYS_BACK.saturating_add(7))
    .execute(db)
    .await?;
    sqlx::query("DELETE FROM hr_cancellations WHERE received_at < now() - make_interval(days => $1)")
        .bind(days)
        .execute(db)
        .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Person {
    id: Uuid,
    last_name: String,
    first_name: String,
    middle_name: String,
    is_archived: bool,
    site_id: Option<Uuid>,
    has_account: bool,
}

async fn linked(db: &PgPool, employee: &str) -> Result<Option<Person>, sqlx::Error> {
    sqlx::query_as(
        "SELECT p.id, p.last_name, p.first_name,
                coalesce(p.middle_name, '') AS middle_name, p.is_archived, p.site_id, p.ad_account_id IS NOT NULL AS has_account
           FROM hr_employees h JOIN persons p ON p.id = h.person_id WHERE h.employee_id = $1",
    )
    .bind(employee)
    .fetch_optional(db)
    .await
}

/// Служебная или привилегированная учётка, суперадминистратор: сценарий по кадровому событию не запускается.
async fn special(db: &PgPool, person: Uuid) -> ApiResult<bool> {
    let row: Option<(Uuid, String, bool)> = sqlx::query_as(
        "SELECT a.id, a.dn, a.is_protected OR EXISTS (
                SELECT 1 FROM users u JOIN user_roles ur ON ur.user_id = u.id JOIN roles r ON r.id = ur.role_id
                 WHERE (u.person_id = p.id OR u.ad_account_id = a.id) AND r.code = $2)
           FROM persons p JOIN ad_accounts a ON a.id = p.ad_account_id WHERE p.id = $1",
    )
    .bind(person)
    .bind(ROLE_SUPERADMIN)
    .fetch_optional(db)
    .await?;
    Ok(match row {
        Some((_, _, true)) => true,
        Some((id, dn, _)) => ops::is_service(db, id, &dn).await?,
        None => false,
    })
}

fn norm(s: &str) -> String {
    s.trim().to_lowercase().replace('ё', "\u{435}")
}

async fn assess(core: &Core, e: &Event, kind: Kind, lang: Lang) -> Assessed {
    let db = &core.db;
    let d: Data = serde_json::from_value(e.data.clone()).map_err(ApiError::internal)?;
    let twin: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM hr_events o LEFT JOIN tickets t ON t.id = o.ticket_id
                         WHERE o.id <> $1 AND o.kind = $2 AND o.employee_id = $3
                           AND ((o.status IN ('new', 'review', 'held') AND o.id < $1)
                                OR (o.status = 'ticket' AND t.status NOT IN ('resolved', 'closed', 'canceled'))))",
    )
    .bind(e.id)
    .bind(&e.kind)
    .bind(&e.employee_id)
    .fetch_one(db)
    .await?;
    if let Some(r) = ask(e, twin, "По этому табельному номеру уже есть незавершённое событие того же вида.")
    {
        return r;
    }
    let who = linked(db, &e.employee_id).await?;
    let mut person = None;
    if kind == Kind::Hire {
        let linked = "Табельный номер уже связан с сотрудником: подтвердите, что это новый приём.";
        if let Some(r) = ask(e, who.is_some(), linked) {
            return r;
        }
        let namesake: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM persons WHERE NOT is_archived
                AND translate(lower(trim(last_name)), $4, $5) = $1 AND translate(lower(trim(first_name)), $4, $5) = $2
                AND ($3 = '' OR coalesce(trim(middle_name), '') = ''
                     OR translate(lower(trim(middle_name)), $4, $5) = $3))",
        )
        .bind(norm(&d.last_name))
        .bind(norm(&d.first_name))
        .bind(norm(&d.middle_name))
        .bind('ё'.to_string())
        .bind("\u{435}")
        .fetch_one(db)
        .await?;
        let same = "В справочнике уже есть сотрудник с такими ФИО: подтвердите, что это другой человек.";
        if let Some(r) = ask(e, namesake, same) {
            return r;
        }
    } else {
        let Some(p) = who else {
            return fix("Табельный номер не связан с сотрудником: укажите сотрудника.");
        };
        if p.is_archived {
            return fix("Сотрудник в архиве.");
        }
        if !p.has_account {
            return fix("У сотрудника нет учётки AD.");
        }
        if special(db, p.id).await? {
            return fix("Служебная или привилегированная учётка либо суперадминистратор: подайте заявку вручную.");
        }
        let several: bool = sqlx::query_scalar("SELECT count(*) > 1 FROM hr_employees WHERE person_id = $1")
            .bind(p.id)
            .fetch_one(db)
            .await?;
        let other = norm(&p.last_name) != norm(&d.last_name) || norm(&p.first_name) != norm(&d.first_name);
        let name = "Фамилия или имя в событии и в справочнике разные: подтвердите, что это тот же сотрудник.";
        let many = "У сотрудника несколько табельных номеров: подтвердите, что событие касается учётки.";
        if let Some(r) = ask(e, other, name).or_else(|| ask(e, several, many)) {
            return r;
        }
        person = Some(p);
    }
    // Ответы формы типового сценария; должность и кабинет в форме могли убрать, остальное нужно сценарию.
    let mut answers: Vec<(&str, String)> = Vec::new();
    if kind != Kind::Dismissal {
        let manager = match e.manager_person_id {
            Some(id) => Some(id),
            None if d.manager_id.is_empty() => None,
            None => linked(db, &d.manager_id).await?.map(|p| p.id),
        };
        let Some(manager) = manager else {
            return fix("Руководитель не найден: укажите его.");
        };
        let Some(profile) = profile(db, &d.department, &d.position).await? else {
            let dep = &d.department;
            return fix(format!("У подразделения «{dep}» нет одного подходящего профиля учётки: настройте профили."));
        };
        answers.extend([("manager", manager.to_string()), ("profile", profile)]);
        answers.extend([("position", d.position.clone()), ("room", d.room.clone())]);
    }
    if let Some(p) = &person {
        answers.push(("who", p.id.to_string()));
    }
    let (code, date) = match kind {
        Kind::Hire if d.temporary => ("temporary", "start"),
        Kind::Hire => ("onboarding", "start"),
        Kind::Dismissal => ("offboarding", "last_day"),
        Kind::Transfer => ("transfer", "date"),
    };
    answers.push((date, d.date.clone()));
    if kind == Kind::Hire {
        answers.extend([("last_name", d.last_name.clone()), ("first_name", d.first_name.clone())]);
        answers.extend([("middle_name", d.middle_name.clone()), ("end", d.end_date.clone())]);
    }
    answers.retain(|(_, v)| !v.is_empty());
    let scenario: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM scenarios WHERE code = $1").bind(code).fetch_optional(db).await?;
    let Some(scenario) = scenario else {
        return fix("Типовой сценарий этого события удалён.");
    };
    let (category, form) = match triggers::launchable(db, scenario).await {
        Ok(x) => x,
        Err(ApiError::BadRequest { message, .. }) => return fix(message),
        Err(x) => return Err(x),
    };
    let lost = answers.iter().find(|(k, _)| !matches!(*k, "position" | "room") && !form.iter().any(|f| f.key == *k));
    if let Some((key, _)) = lost {
        return fix(format!("В форме категории сценария нет поля «{key}»."));
    }
    // Кого коснётся заявка: у увольнения и перевода — сотрудник справочника, а не ФИО из события.
    let name = match &person {
        Some(p) => text(&format!("{} {} {}", p.last_name, p.first_name, p.middle_name)),
        None => d.name(),
    };
    let title = match kind {
        Kind::Hire => format!("Приём: {name}"),
        Kind::Dismissal => format!("Увольнение: {name}"),
        Kind::Transfer => format!("Перевод: {name}"),
    };
    Ok(Ok(Plan {
        scenario,
        category,
        form,
        answers: answers.into_iter().map(|(k, v)| (k.to_string(), Value::String(v))).collect(),
        title: l10n::tr_to(lang, &title).into_owned(),
        site: person.and_then(|p| p.site_id),
    }))
}

/// Профиль учётки — только по подразделению и должности из справочника: имя профиля источник не задаёт.
/// Точное совпадение должности — раньше профиля всего подразделения; подходящих несколько — ни одного.
async fn profile(db: &PgPool, department: &str, position: &str) -> ApiResult<Option<String>> {
    let all: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT p.name, o.name FROM directory_profiles p JOIN departments d ON d.id = p.department_id
           LEFT JOIN positions o ON o.id = p.position_id
          WHERE p.is_active AND lower(trim(d.name)) = lower($1)",
    )
    .bind(department)
    .fetch_all(db)
    .await?;
    let pick = |f: &dyn Fn(Option<&str>) -> bool| -> Vec<String> {
        all.iter().filter(|(_, o)| f(o.as_deref())).map(|(n, _)| n.clone()).collect()
    };
    let exact = pick(&|o| o.is_some_and(|o| norm(o) == norm(position)));
    let found = if exact.is_empty() { pick(&|o| o.is_none()) } else { exact };
    Ok(<[String; 1]>::try_from(found).ok().map(|[one]| one))
}

async fn create(core: &Core, e: &Event, p: &Plan, lang: Lang) -> ApiResult<()> {
    let text = "Заявку создал кадровый источник. Ничего не изменится, пока шаги сценария не согласованы.";
    tickets::create(
        core,
        &Who { engineer: true, ..Who::system() },
        NewTicket {
            title: p.title.clone(),
            description: l10n::tr_to(lang, text).into_owned(),
            category_id: Some(p.category),
            site_id: p.site,
            channel: "api".into(),
            form_answers: p.answers.clone(),
            trigger: Some(TriggerStart { event: e.id, scenario: p.scenario, by: None, hr: Some(e.revision) }),
            ..Default::default()
        },
    )
    .await?;
    Ok(())
}

/// Событие изменилось до начала изменений: та же заявка, новые ответы формы, сценарий и согласования — заново.
async fn restart(core: &Core, e: &Event, p: &Plan, ticket: Uuid, lang: Lang) -> ApiResult<()> {
    let answers =
        tickets::validate_answers(&p.form, &p.answers).map_err(|m| ApiError::bad_request("invalid_ticket", m))?;
    let mut tx = core.db.begin().await?;
    claim(&mut tx, e.id, e.revision, ticket).await?;
    tickets::check_people(&mut tx, &p.form, &answers).await?;
    let t: Option<T> = sqlx::query_as(&tickets::select_t(
        "WHERE id = $1 AND status NOT IN ('resolved', 'closed', 'canceled') FOR UPDATE",
    ))
    .bind(ticket)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(t) = t else {
        return Err(ApiError::bad_request("ticket_closed", "Заявка события уже закрыта."));
    };
    sqlx::query(
        "UPDATE tickets SET title = $2, form_answers = $3, category_id = $4, version = version + 1 WHERE id = $1",
    )
    .bind(ticket)
    .bind(&p.title)
    .bind(answers)
    .bind(p.category)
    .execute(&mut *tx)
    .await?;
    let text = "Кадровая система изменила событие: данные заявки обновлены, сценарий и согласования — заново.";
    scenario::say(&mut tx, ticket, lang, &l10n::tr_to(lang, text)).await?;
    scenario::start(&mut tx, &t, p.scenario, "hr", None, None).await?;
    tickets::ping(&mut tx, &t).await?;
    tx.commit().await?;
    Ok(())
}

/// Закрыть событие заявкой в транзакции её создания: вторая не создастся, изменённое событие не пройдёт.
pub(crate) async fn claim(
    tx: &mut Transaction<'_, Postgres>,
    event: Uuid,
    revision: i32,
    ticket: Uuid,
) -> ApiResult<()> {
    let n = sqlx::query(
        "UPDATE hr_events e SET status = 'ticket', ticket_id = $3, reason = NULL,
                queued_at = CASE WHEN ticket_id IS DISTINCT FROM $3 THEN now() ELSE queued_at END,
                person_id = CASE WHEN kind <> 'hire' THEN
                    (SELECT h.person_id FROM hr_employees h WHERE h.employee_id = e.employee_id) END
          WHERE id = $1 AND revision = $2 AND status = 'new'",
    )
    .bind(event)
    .bind(revision)
    .bind(ticket)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if n == 0 {
        return Err(ApiError::bad_request("event_changed", "Событие успело измениться."));
    }
    audit::record(
        &mut **tx,
        &Actor::system(),
        Entry::new("hr.event.ticket", Source::Job).details(json!({"event": event, "ticket": ticket})),
    )
    .await?;
    Ok(())
}

/// Событие запуска ещё верно: проверяется перед каждым шагом, который что-то меняет, и перед операцией каталога.
pub(crate) async fn holds(core: &Core, run: Uuid) -> ApiResult<bool> {
    let row: Option<(String, Option<Uuid>)> = sqlx::query_as(
        "SELECT e.kind, (t.form_answers->>'who')::uuid FROM scenario_runs r
           JOIN hr_events e ON e.ticket_id = r.ticket_id JOIN tickets t ON t.id = r.ticket_id
          WHERE r.id = $1 AND r.status IN ('running', 'waiting', 'stopped') AND e.status = 'ticket'",
    )
    .bind(run)
    .fetch_optional(&core.db)
    .await?;
    Ok(match row {
        None => false,
        Some((kind, _)) if kind == Kind::Hire.code() => true,
        Some((_, Some(p))) => !special(&core.db, p).await?,
        Some((_, None)) => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::date;

    const TODAY: Date = date!(2026 - 12 - 01);

    fn hire() -> HrEventInput {
        HrEventInput {
            event_id: "E-1".into(),
            kind: "hire".into(),
            employee_id: "0001".into(),
            last_name: " Иванова ".into(),
            first_name: "Анна-Мария".into(),
            department: "Отдел  продаж".into(),
            position: "Менеджер".into(),
            date: "2026-12-10".into(),
            ..Default::default()
        }
    }

    fn data(e: &HrEventInput) -> Data {
        match clean(e, TODAY) {
            Ok(Clean::Event { data, .. }) => *data,
            _ => panic!("ждали событие"),
        }
    }

    #[test]
    fn off_by_default() {
        let s = HrSettings::default();
        assert!(!s.enabled);
        assert!(s.validate().is_ok());
        assert!(HrSettings { max_per_day: 0, ..s.clone() }.validate().is_err());
        assert!(HrSettings { retention_days: 1, ..s }.validate().is_err());
    }

    #[test]
    fn cleans() {
        let d = data(&hire());
        assert_eq!((d.last_name.as_str(), d.department.as_str()), ("Иванова", "Отдел продаж"));
        // Увольнение хранит только ФИО и дату.
        let d = data(&HrEventInput { kind: "dismissal".into(), room: "101".into(), ..hire() });
        assert_eq!((d.department.as_str(), d.position.as_str(), d.room.as_str()), ("", "", ""));
        let cancel = HrEventInput { event_id: "E-1".into(), cancelled: true, ..Default::default() };
        assert!(matches!(clean(&cancel, TODAY), Ok(Clean::Cancel { .. })));
        // Перевод строки в ячейке таблицы — просто пробел.
        assert_eq!(data(&HrEventInput { department: "Отдел\r\nпродаж".into(), ..hire() }).department, "Отдел продаж");
    }

    #[test]
    fn refuses() {
        let bad = |f: &dyn Fn(&mut HrEventInput)| {
            let mut e = hire();
            f(&mut e);
            assert!(clean(&e, TODAY).is_err(), "{e:?}");
        };
        bad(&|e| e.event_id = String::new());
        bad(&|e| e.event_id = "=cmd|x".into());
        bad(&|e| e.kind = "promotion".into());
        bad(&|e| e.employee_id = String::new());
        bad(&|e| e.last_name = "=HYPERLINK(1)".into());
        bad(&|e| e.date = "10.12.2026".into());
        bad(&|e| e.date = "2020-01-01".into());
        bad(&|e| e.date = "2030-01-01".into());
        bad(&|e| e.department = String::new());
        bad(&|e| e.department = "Отдел\0продаж".into());
        bad(&|e| e.position = "Менеджер\u{202E}".into());
        bad(&|e| e.room = "1\u{7}".into());
        bad(&|e| e.first_name = "Анна\0".into());
        bad(&|e| e.temporary = true);
        bad(&|e| e.end_date = "2026-12-01".into());
    }
}
