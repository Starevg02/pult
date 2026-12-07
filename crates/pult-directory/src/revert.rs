//! Откат операций каталога (ADR-0007, этап 5). «Вернуть» создаёт обратную операцию со ссылкой на исходную
//! (`reverts`) и основанием «Откат операции №N». Обратная операция — обычная операция своего вида: те же
//! проверки права (на обратный вид), области, служебных и привилегированных учёток и согласования.
//!
//! - Обратимы: добавление ↔ удаление из группы, включение ↔ отключение, правка атрибутов и флагов (вернуть
//!   «было»), перенос (обратно; возврат из архива — обратно в архивную OU, право `directory.user.restore`),
//!   увольнение (возврат уволенного `user.reinstate`), возврат уволенного (новое увольнение — через
//!   согласование), создание учётки (отключением), создание группы (удалением: только пустой и неиспользуемой,
//!   через согласование), изменение группы.
//! - Необратимы: сброс пароля, разблокировка, удаление группы.
//! - Неуспешная или частично выполненная операция: возвращается только сделанное (по «было/стало»,
//!   у увольнения — по ходу выполнения).
//! - Группа (создание, изменение) сверяется по `objectGUID`: удалённая и созданная заново с тем же DN — другая.
//! - Группы ресурсов «Запроса доступа» возврат уволенного не восстанавливает: доступ запрашивают заново.
//! - Объект изменили вне Pult (сейчас в AD не то, что «стало»): ответ с различиями и их хешем, откат — только
//!   повторным запросом с этим хешем в `confirm`. Различия изменились — показываются заново.
//! - Двойной откат запрещён (уникальный индекс по `reverts` у ждущих, выполняемых и выполненных); откат отката —
//!   обычная операция.

use crate::{
    group_ops::{GroupDeleteRequest, GroupUpdateRequest},
    offboard::{MoveSpec, OffboardSpec, ReinstateSpec, ReinstateSteps},
    ops::{self, Expiry, FlagsInput, Kind, NewOperation, OperationView, Params, Requester, Target},
    perm,
    zones::DirectorySettings,
};
use pult_ad::{AccountState, DcPool, relocate::split_rdn};
use pult_core::{
    ApiError, ApiResult, Core, CurrentUser,
    audit::{self, Entry, Source},
    l10n::tr,
    settings,
};
use pult_people::domain;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

/// Индекс «одна ждущая, выполняемая или выполненная обратная операция на исходную».
pub const REVERTS_ACTIVE: &str = "directory_operations_reverts_active";

const ALREADY_REVERTED: &str = "Эту операцию уже откатывают или откатили.";

/// Второй откат той же операции.
pub(crate) fn already_reverted() -> ApiError {
    ApiError::bad_request("already_reverted", ALREADY_REVERTED)
}

/// У операции есть обратная: ждёт, выполняется или выполнена.
pub(crate) async fn is_reverted(db: impl sqlx::PgExecutor<'_>, op: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM directory_operations WHERE reverts = $1 AND status <> 'failed')")
        .bind(op)
        .fetch_one(db)
        .await
}

/// Исходная операция отката, какой её прочитал запрос: обратная составлена по этому снимку.
#[derive(Debug, Clone)]
pub(crate) struct Original {
    pub id: Uuid,
    attempt: i32,
    finished_at: Option<OffsetDateTime>,
    /// `objectGUID` группы исходной операции: откат меняет только её.
    group_guid: Option<String>,
}

/// Перед записью обратной операции: исходная заперта, завершена и та же, что в снимке (её не «повторили» между
/// чтением и записью: обратная вернула бы не то, что сделано).
pub(crate) async fn lock_original(tx: &mut sqlx::PgConnection, reverts: Option<&Original>) -> ApiResult<()> {
    let Some(o) = reverts else { return Ok(()) };
    let (status, attempt, finished_at): (String, i32, Option<OffsetDateTime>) =
        sqlx::query_as("SELECT status, attempt, finished_at FROM directory_operations WHERE id = $1 FOR UPDATE")
            .bind(o.id)
            .fetch_one(tx)
            .await?;
    if !matches!(status.as_str(), "done" | "failed") {
        return Err(not_finished());
    }
    if attempt != o.attempt || finished_at != o.finished_at {
        return Err(ApiError::bad_request(
            "operation_changed",
            "Операция изменилась, пока готовился откат, — повторите запрос.",
        ));
    }
    Ok(())
}

/// Группа с этим DN — та самая, с которой работала исходная операция (сверка по `objectGUID`).
pub(crate) fn same_group(reverts: Option<&Original>, guid: &str) -> ApiResult<()> {
    let Some(o) = reverts else { return Ok(()) };
    if o.group_guid.as_deref().is_some_and(|g| !g.is_empty() && g.eq_ignore_ascii_case(guid)) {
        return Ok(());
    }
    Err(ApiError::bad_request(
        "group_replaced",
        "Группа заменена: в AD под этим именем уже другая группа (другой objectGUID) — откат её не тронет.",
    ))
}

fn not_finished() -> ApiError {
    ApiError::bad_request("not_finished", "Операция ещё не завершена — вернуть можно завершённую.")
}

fn key_taken() -> ApiError {
    ApiError::bad_request("invalid_operation", "Этот ключ идемпотентности уже занят другой операцией.")
}

fn not_revertible(m: &str) -> ApiError {
    ApiError::bad_request("not_revertible", m.to_string())
}

fn nothing(m: &str) -> ApiError {
    ApiError::bad_request("nothing_to_revert", m.to_string())
}

/// Запрос отката.
#[derive(Debug, Deserialize, ToSchema)]
pub struct RevertInput {
    /// Комментарий к основанию (необязательно); основание — «Откат операции №N».
    #[serde(default)]
    pub comment: String,
    /// Заявка-основание; не указана — заявка исходной операции.
    pub ticket_number: Option<i64>,
    /// Один ключ на одно намерение: повтор запроса не создаёт вторую обратную операцию.
    pub idempotency_key: String,
    /// Объект изменили вне Pult: всё равно вернуть. Значение — `drift_hash` показанных различий; изменились —
    /// ответ с новыми различиями.
    #[serde(default)]
    pub confirm: Option<String>,
}

/// Расхождение: что операция сделала («стало») и что в AD сейчас.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct RevertDrift {
    pub field: String,
    pub expected: String,
    pub actual: String,
}

/// Итог запроса отката.
#[derive(Debug, Serialize, ToSchema)]
pub struct RevertOutcome {
    /// Обратная операция; пусто — объект изменили вне Pult: повторите запрос с `confirm` = `drift_hash`.
    pub operation: Option<OperationView>,
    /// Чем текущее состояние в AD отличается от «стало» исходной операции.
    pub drift: Vec<RevertDrift>,
    /// Хеш различий — для подтверждения; различий нет — пусто.
    pub drift_hash: Option<String>,
    /// Чего откат не вернёт (например, доступы, забранные при увольнении).
    pub notes: Vec<String>,
}

/// Исходная операция.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct Orig {
    pub id: Uuid,
    pub number: i64,
    pub kind: String,
    pub status: String,
    pub approval: Option<String>,
    pub changed: Option<bool>,
    pub account_id: Option<Uuid>,
    pub target_dn: String,
    pub group_dn: Option<String>,
    pub params: Option<Value>,
    pub before: Option<Value>,
    pub after: Option<Value>,
    pub ticket_id: Option<Uuid>,
    pub created_dn: Option<String>,
    pub created_guid: Option<String>,
    pub requested_by: Option<Uuid>,
    pub attempt: i32,
    pub finished_at: Option<OffsetDateTime>,
}

/// Обратная операция.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Reverse {
    /// Операция с учёткой (через [`ops::request_revert`]).
    Account {
        kind: Kind,
        account: Uuid,
        group: Option<String>,
        params: Box<Params>,
    },
    GroupUpdate {
        dn: String,
        description: Option<String>,
        managed_by: Option<String>,
    },
    GroupDelete {
        dn: String,
    },
}

/// Что исходная операция оставила в AD («стало»): с этим сверяется текущее состояние.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Check {
    Enabled(bool),
    InGroup(String, bool),
    Attr(String, String),
    NeverExpires(bool),
    MustChange(bool),
    /// Срок действия (RFC 3339); `None` — бессрочно.
    Expires(Option<String>),
    /// Учётка в этой OU.
    Parent(String),
    GroupDescription(String),
    GroupOwner(String),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Plan {
    pub reverse: Reverse,
    pub checks: Vec<Check>,
    /// Учётка уже в этой OU — переносить обратно нечего (перенос не состоялся).
    pub nothing_if_parent: Option<String>,
    /// Чего откат не вернёт.
    pub notes: Vec<String>,
}

fn get<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    v.and_then(|v| v.get(key))
}

fn get_bool(v: Option<&Value>, key: &str) -> Option<bool> {
    get(v, key).and_then(Value::as_bool)
}

fn get_str(v: Option<&Value>, key: &str) -> String {
    get(v, key).and_then(Value::as_str).unwrap_or_default().to_string()
}

/// Атрибут из «было/стало» (имена — без учёта регистра); не заполнен — пусто.
fn attr_of(state: Option<&Value>, name: &str) -> String {
    get(state, "attributes")
        .and_then(Value::as_object)
        .and_then(|m| m.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)))
        .and_then(|(_, v)| v.as_str())
        .unwrap_or_default()
        .to_string()
}

fn in_groups(state: Option<&Value>, group: &str) -> bool {
    get(state, "groups")
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().filter_map(Value::as_str).any(|g| pult_ad::dn::same_dn(g, group)))
}

/// Родительская OU DN.
fn parent_of(dn: &str) -> String {
    split_rdn(dn).map(|(_, p)| p.to_string()).unwrap_or_default()
}

/// Обратная операция и что сверить. `account` — учётка операции (у созданной — найденная по `objectGUID`);
/// `access` — группы ресурсов «Запроса доступа» (возврат уволенного их не восстанавливает).
pub(crate) fn plan(o: &Orig, account: Option<Uuid>, s: &DirectorySettings, access: &[String]) -> ApiResult<Plan> {
    let kind = Kind::parse(&o.kind).ok_or_else(|| ApiError::internal(format!("неизвестная операция {}", o.kind)))?;
    match kind {
        Kind::ResetPassword => {
            return Err(not_revertible("Сброс пароля не отменить: прежний пароль нигде не хранится."));
        }
        Kind::Unlock => {
            return Err(not_revertible("Разблокировку не отменить: блокировку ставит сам AD после неверных паролей."));
        }
        Kind::GroupDelete => {
            return Err(not_revertible(
                "Удалённую группу не вернуть: у новой группы будет другой SID, доступы по старому не восстановятся.",
            ));
        }
        _ => {}
    }
    if o.approval.as_deref() == Some("rejected") {
        return Err(nothing("Операция отклонена при согласовании — в AD ничего не менялось."));
    }
    if !matches!(o.status.as_str(), "done" | "failed") {
        return Err(not_finished());
    }
    // Создание, увольнение и возврат продолжаются повтором: «не менял» последний запуск, а сделанное раньше видно
    // по `created_guid` и ходу выполнения.
    if o.status == "done"
        && o.changed == Some(false)
        && !matches!(kind, Kind::Create | Kind::GroupCreate | Kind::Offboard | Kind::Reinstate)
    {
        return Err(nothing("Операция ничего не меняла в AD («уже было так») — возвращать нечего."));
    }
    let params: Params = match &o.params {
        Some(v) => serde_json::from_value(v.clone()).map_err(ApiError::internal)?,
        None => Params::default(),
    };
    let (before, after) = (o.before.as_ref(), o.after.as_ref());
    let wrote = || {
        if before.is_none() || after.is_none() {
            Err(nothing("Операция не дошла до записи в AD — возвращать нечего."))
        } else {
            Ok(())
        }
    };
    let unchanged = || nothing("Операция ничего не изменила в AD — возвращать нечего.");
    let account = || account.ok_or_else(|| ApiError::bad_request("no_account", "У операции нет учётки AD."));
    let simple = |kind: Kind, account: Uuid, group: Option<String>, params: Params, checks: Vec<Check>| Plan {
        reverse: Reverse::Account { kind, account, group, params: Box::new(params) },
        checks,
        nothing_if_parent: None,
        notes: Vec::new(),
    };
    Ok(match kind {
        Kind::AddMember | Kind::RemoveMember => {
            wrote()?;
            let g = o.group_dn.clone().unwrap_or_default();
            let (was, now) = (in_groups(before, &g), in_groups(after, &g));
            if was == now {
                return Err(unchanged());
            }
            let back = if was { Kind::AddMember } else { Kind::RemoveMember };
            simple(back, account()?, Some(g.clone()), Params::default(), vec![Check::InGroup(g, now)])
        }
        Kind::Enable | Kind::Disable => {
            wrote()?;
            let (was, now) = (get_bool(before, "enabled"), get_bool(after, "enabled"));
            let (Some(was), Some(now)) = (was, now) else { return Err(unchanged()) };
            if was == now {
                return Err(unchanged());
            }
            let back = if was { Kind::Enable } else { Kind::Disable };
            simple(back, account()?, None, Params::default(), vec![Check::Enabled(now)])
        }
        Kind::Update => {
            wrote()?;
            let mut attributes = BTreeMap::new();
            let mut checks = Vec::new();
            for name in params.attributes.keys() {
                let (was, now) = (attr_of(before, name), attr_of(after, name));
                if was != now {
                    attributes.insert(name.clone(), was);
                    checks.push(Check::Attr(name.clone(), now));
                }
            }
            if attributes.is_empty() {
                return Err(unchanged());
            }
            simple(Kind::Update, account()?, None, Params { attributes, ..Default::default() }, checks)
        }
        Kind::SetFlags => {
            wrote()?;
            let asked = params.flags.unwrap_or_default();
            let mut back = FlagsInput::default();
            let mut checks = Vec::new();
            if asked.password_never_expires.is_some() {
                let (was, now) =
                    (get_bool(before, "password_never_expires"), get_bool(after, "password_never_expires"));
                if let (Some(was), Some(now)) = (was, now)
                    && was != now
                {
                    back.password_never_expires = Some(was);
                    checks.push(Check::NeverExpires(now));
                }
            }
            if asked.must_change_password.is_some() {
                let (was, now) = (get_bool(before, "must_change_password"), get_bool(after, "must_change_password"));
                if let (Some(was), Some(now)) = (was, now)
                    && was != now
                {
                    back.must_change_password = Some(was);
                    checks.push(Check::MustChange(now));
                }
            }
            if asked.account_expires.is_some() {
                let expiry = |v: Option<&Value>| get(v, "account_expires").and_then(Value::as_str).map(str::to_string);
                let (was, now) = (expiry(before), expiry(after));
                if was != now {
                    let at = match &was {
                        Some(t) => Some(
                            OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339)
                                .map_err(ApiError::internal)?,
                        ),
                        None => None,
                    };
                    back.account_expires = Some(Expiry { at });
                    checks.push(Check::Expires(now));
                }
            }
            if checks.is_empty() {
                return Err(unchanged());
            }
            simple(Kind::SetFlags, account()?, None, Params { flags: Some(back), ..Default::default() }, checks)
        }
        // Созданная учётка откатывается отключением (удаления учётки в Pult нет).
        Kind::Create => {
            if o.created_guid.is_none() {
                return Err(nothing("Учётка не создана — возвращать нечего."));
            }
            let Some(account) = account().ok() else {
                return Err(ApiError::bad_request(
                    "no_account",
                    "Созданной учётки ещё нет в справочнике Pult: дождитесь синхронизации или отключите её в AD вручную.",
                ));
            };
            // Неудавшееся создание оставляет учётку отключённой — это не расхождение.
            let checks = if o.status == "done" { vec![Check::Enabled(true)] } else { Vec::new() };
            simple(Kind::Disable, account, None, Params::default(), checks)
        }
        Kind::Move => {
            let m = params.move_to.clone().unwrap_or_default();
            // AD отклонил перенос (или до записи не дошло): в AD ничего не менялось.
            if o.status == "failed" && after.is_none() && m.started_from.is_empty() {
                return Err(nothing("Перенос не дошёл до AD — возвращать нечего."));
            }
            // Откуда перенос начался на самом деле; у прежних операций — DN при запросе.
            let from = if m.started_from.is_empty() { &m.from_dn } else { &m.started_from };
            if from.is_empty() {
                return Err(nothing("Перенос не дошёл до AD — возвращать нечего."));
            }
            let back_ou = parent_of(from);
            // Возврат из архива откатывается переносом обратно в архивную OU.
            let to_archive = s.in_archive(from);
            Plan {
                reverse: Reverse::Account {
                    kind: Kind::Move,
                    account: account()?,
                    group: None,
                    params: Box::new(Params {
                        move_to: Some(MoveSpec { to_ou: back_ou.clone(), to_archive, ..Default::default() }),
                        ..Default::default()
                    }),
                },
                checks: vec![Check::Parent(m.to_ou)],
                nothing_if_parent: Some(back_ou),
                notes: Vec::new(),
            }
        }
        // Увольнение — по ходу выполнения: только то, что сделано.
        Kind::Offboard => {
            let spec = params.offboard.clone().unwrap_or_default();
            let d = &spec.done;
            // Доступ по ресурсам «Запроса доступа» — только новым запросом (его решает владелец ресурса); группы
            // вне нынешней области Pult не возвращает (их вернёт администратор).
            let (by_access, rest): (Vec<String>, Vec<String>) =
                d.removed.iter().cloned().partition(|g| access.iter().any(|a| pult_ad::dn::same_dn(a, g)));
            let (groups, outside): (Vec<String>, Vec<String>) = rest.into_iter().partition(|g| s.group_allowed(g));
            let r = ReinstateSpec {
                guid: spec.guid.clone(),
                to_ou: if d.moved { parent_of(&spec.from_dn) } else { String::new() },
                enable: d.disabled && d.enabled_before == Some(true),
                groups,
                description: d.described.then(|| d.description_before.clone().unwrap_or_default()),
                done: ReinstateSteps {
                    skipped: outside.iter().chain(&by_access).cloned().collect(),
                    access: by_access.clone(),
                    ..Default::default()
                },
                ..Default::default()
            };
            if r.to_ou.is_empty() && !r.enable && r.groups.is_empty() && r.description.is_none() {
                return Err(nothing("Увольнение не сделало ничего, что Pult может вернуть."));
            }
            let mut checks = Vec::new();
            if d.moved {
                checks.push(Check::Parent(spec.archive_ou.clone()));
            }
            if d.disabled {
                checks.push(Check::Enabled(false));
            }
            if d.described {
                checks.push(Check::Attr("description".into(), spec.description.clone()));
            }
            for g in &r.groups {
                checks.push(Check::InGroup(g.clone(), false));
            }
            let mut p =
                simple(Kind::Reinstate, account()?, None, Params { reinstate: Some(r), ..Default::default() }, checks);
            if !outside.is_empty() {
                p.notes.push(
                    tr(&format!("Группы вне области Pult не возвращаются: {}.", outside.join("; "))).into_owned(),
                );
            }
            if !by_access.is_empty() {
                p.notes.push(
                    tr(&format!(
                        "Группы ресурсов «Запроса доступа» не возвращаются — запросите доступ заново: {}.",
                        by_access.join("; ")
                    ))
                    .into_owned(),
                );
            }
            p
        }
        // Откат возврата — обычное увольнение (через согласование).
        Kind::Reinstate => {
            let r = params.reinstate.clone().unwrap_or_default();
            let d = &r.done;
            if !d.moved && !d.described && d.added.is_empty() && !d.enabled {
                return Err(nothing("Возврат ничего не успел изменить — возвращать нечего."));
            }
            let mut checks = Vec::new();
            if d.moved {
                checks.push(Check::Parent(r.to_ou.clone()));
            }
            if d.enabled {
                checks.push(Check::Enabled(true));
            }
            let offboard = OffboardSpec::default();
            simple(Kind::Offboard, account()?, None, Params { offboard: Some(offboard), ..Default::default() }, checks)
        }
        Kind::GroupCreate => {
            if o.created_guid.is_none() {
                return Err(nothing("Группа не создана — возвращать нечего."));
            }
            let dn = o.created_dn.clone().unwrap_or_else(|| o.target_dn.clone());
            let mut checks = Vec::new();
            if after.is_some() {
                checks.push(Check::GroupDescription(get_str(after, "description")));
                checks.push(Check::GroupOwner(get_str(after, "managed_by")));
            }
            Plan { reverse: Reverse::GroupDelete { dn }, checks, nothing_if_parent: None, notes: Vec::new() }
        }
        Kind::GroupUpdate => {
            wrote()?;
            let change = params.group_change.clone().unwrap_or_default();
            let mut description = None;
            let mut managed_by = None;
            let mut checks = Vec::new();
            if change.description.is_some() {
                let (was, now) = (get_str(before, "description"), get_str(after, "description"));
                if was != now {
                    description = Some(was);
                    checks.push(Check::GroupDescription(now));
                }
            }
            if change.managed_by.is_some() {
                let (was, now) = (get_str(before, "managed_by"), get_str(after, "managed_by"));
                if !pult_ad::dn::same_dn(&was, &now) {
                    managed_by = Some(was);
                    checks.push(Check::GroupOwner(now));
                }
            }
            if checks.is_empty() {
                return Err(unchanged());
            }
            let dn = match get_str(after, "dn") {
                d if d.is_empty() => o.target_dn.clone(),
                d => d,
            };
            Plan {
                reverse: Reverse::GroupUpdate { dn, description, managed_by },
                checks,
                nothing_if_parent: None,
                notes: Vec::new(),
            }
        }
        Kind::ResetPassword | Kind::Unlock | Kind::GroupDelete => unreachable!("необратимые отсеяны выше"),
    })
}

fn yes_no(v: bool) -> String {
    tr(if v { "да" } else { "нет" }).into_owned()
}

fn or_dash(v: &str) -> String {
    if v.is_empty() { "—".to_string() } else { v.to_string() }
}

/// Расхождения с «стало» по текущему состоянию учётки.
pub(crate) fn account_drift(checks: &[Check], st: &AccountState) -> Vec<RevertDrift> {
    let cur = ops::state_json(st);
    let mut out = Vec::new();
    let mut push = |field: String, expected: String, actual: String| {
        if expected != actual {
            out.push(RevertDrift { field, expected, actual });
        }
    };
    for c in checks {
        match c {
            Check::Enabled(v) => {
                let label = |on: bool| tr(if on { "включена" } else { "отключена" }).into_owned();
                push(tr("Учётка").into_owned(), label(*v), label(st.is_enabled()));
            }
            Check::InGroup(g, v) => {
                let label = |on: bool| tr(if on { "в группе" } else { "не в группе" }).into_owned();
                push(tr(&format!("Группа {g}")).into_owned(), label(*v), label(st.in_group(g)));
            }
            Check::Attr(k, v) => {
                push(tr(&format!("Атрибут {k}")).into_owned(), or_dash(v), or_dash(st.attr(k)));
            }
            Check::NeverExpires(v) => {
                push(tr("Пароль не истекает").into_owned(), yes_no(*v), yes_no(st.password_never_expires()));
            }
            Check::MustChange(v) => {
                push(tr("Сменить пароль при входе").into_owned(), yes_no(*v), yes_no(st.pwd_last_set == 0));
            }
            Check::Expires(v) => {
                let now = cur.get("account_expires").and_then(Value::as_str).map(str::to_string);
                let label = |t: &Option<String>| t.clone().unwrap_or_else(|| tr("бессрочно").into_owned());
                push(tr("Срок действия учётки").into_owned(), label(v), label(&now));
            }
            Check::Parent(ou) => {
                let parent = parent_of(&st.dn);
                if !pult_ad::dn::same_dn(&parent, ou) {
                    push(tr("OU учётки").into_owned(), ou.clone(), parent);
                }
            }
            Check::GroupDescription(_) | Check::GroupOwner(_) => {}
        }
    }
    out
}

/// Расхождения с «стало» по текущему состоянию группы.
pub(crate) fn group_drift(checks: &[Check], g: &pult_ad::GroupState) -> Vec<RevertDrift> {
    let mut out = Vec::new();
    for c in checks {
        match c {
            Check::GroupDescription(v) if *v != g.description => out.push(RevertDrift {
                field: tr("Описание группы").into_owned(),
                expected: or_dash(v),
                actual: or_dash(&g.description),
            }),
            Check::GroupOwner(v) if !pult_ad::dn::same_dn(v, &g.managed_by) => out.push(RevertDrift {
                field: tr("Владелец группы").into_owned(),
                expected: or_dash(v),
                actual: or_dash(&g.managed_by),
            }),
            _ => {}
        }
    }
    out
}

/// Хеш различий: подтверждение действует только на то, что показано.
fn drift_hash(op: Uuid, drift: &[RevertDrift]) -> ApiResult<Option<String>> {
    if drift.is_empty() {
        return Ok(None);
    }
    let data = serde_json::to_vec(&(op, drift)).map_err(ApiError::internal)?;
    Ok(Some(pult_core::crypto::sha256(&data).iter().map(|b| format!("{b:02x}")).collect()))
}

/// `objectGUID` группы исходной операции.
fn group_guid(o: &Orig) -> Option<String> {
    match Kind::parse(&o.kind)? {
        Kind::GroupCreate => o.created_guid.clone(),
        Kind::GroupUpdate => Some(get_str(get(o.params.as_ref(), "group_target"), "guid")),
        _ => None,
    }
}

/// Право работать с заявками (модуль Helpdesk): только с ним можно указать заявку-основание.
const TICKET_WORK: &str = "helpdesk.ticket.work";

const ORIG: &str =
    "SELECT id, number, kind, status, approval, changed, account_id, target_dn, group_dn, params, before,
        after, ticket_id, created_dn, created_guid, requested_by, attempt, finished_at FROM directory_operations WHERE id = $1";

fn no_group() -> ApiError {
    ApiError::bad_request("no_group", "Группы нет в AD.")
}

fn privileged_refused(g: &pult_ad::GroupState) -> ApiResult<()> {
    if g.privileged {
        return Err(ApiError::bad_request("protected_group", pult_ad::write::PRIVILEGED_GROUP_CHANGE));
    }
    Ok(())
}

/// Группы, привязанные к ресурсам «Запроса доступа».
pub(crate) async fn access_groups(db: &sqlx::PgPool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT DISTINCT group_dn FROM access_resources WHERE coalesce(group_dn, '') <> ''")
        .fetch_all(db)
        .await
}

/// Пул чтения каталога.
async fn reader(core: &Core, who: &CurrentUser) -> ApiResult<DcPool> {
    let Some(dom) = domain::current(&core.db).await? else {
        return Err(ApiError::bad_request("ad_not_configured", "Домен AD не настроен."));
    };
    DcPool::new(dom.to_config(core)?).map_err(|e| crate::group_mirror::ad_error(who, e))
}

/// Запросить откат операции `op`.
pub async fn request(core: &Core, who: &CurrentUser, op: Uuid, b: RevertInput) -> ApiResult<RevertOutcome> {
    if !pult_core::org::module_enabled(core, pult_core::org::Gated::Directory).await {
        return Err(ApiError::NotFound);
    }
    let Some(o) = sqlx::query_as::<_, Orig>(ORIG).bind(op).fetch_optional(&core.db).await? else {
        return Err(ApiError::NotFound);
    };
    // Видит операцию — запросивший или с правом видеть операции каталога.
    if o.requested_by != Some(who.user_id) && !who.grants.has(&perm::VIEW) {
        return Err(ApiError::NotFound);
    }
    let key = b.idempotency_key.trim();
    if !(8..=200).contains(&key.chars().count()) {
        return Err(ApiError::bad_request("invalid_operation", "Ключ идемпотентности — от 8 до 200 символов."));
    }
    if key.starts_with(ops::ROBOT_KEY_PREFIX) {
        return Err(ApiError::bad_request("invalid_operation", "Такой ключ идемпотентности зарезервирован."));
    }
    // Повтор того же запроса — та же обратная операция.
    if let Some(v) = ops::existing(core, Requester::User(who), key).await? {
        if v.reverts != Some(op) {
            return Err(key_taken());
        }
        return Ok(RevertOutcome {
            operation: Some(v.localized()),
            drift: Vec::new(),
            drift_hash: None,
            notes: Vec::new(),
        });
    }
    if is_reverted(&core.db, op).await? {
        return Err(already_reverted());
    }
    let s: DirectorySettings = settings::load(&core.db).await?;
    // Учётка операции; у созданной — по objectGUID, если связь ещё не записана.
    let account = match (o.account_id, &o.created_guid) {
        (Some(a), _) => Some(a),
        (None, Some(g)) if o.kind == Kind::Create.code() => {
            sqlx::query_scalar("SELECT id FROM ad_accounts WHERE object_guid::text = lower($1) AND NOT is_missing")
                .bind(g)
                .fetch_optional(&core.db)
                .await?
        }
        _ => None,
    };
    let access = access_groups(&core.db).await?;
    let mut plan = plan(&o, account, &s, &access)?;
    let original = Original { id: o.id, attempt: o.attempt, finished_at: o.finished_at, group_guid: group_guid(&o) };
    // Право и область обратной операции — до чтения AD (без права ничего не узнать о состоянии объекта).
    let catalog: Option<(String, String)> = match account {
        Some(a) => {
            sqlx::query_as("SELECT dn, object_guid::text FROM ad_accounts WHERE id = $1")
                .bind(a)
                .fetch_optional(&core.db)
                .await?
        }
        None => None,
    };
    match &plan.reverse {
        Reverse::Account { kind, account, group, params } => {
            let Some((dn, _)) = &catalog else {
                return Err(ApiError::bad_request("no_account", "Учётки нет в справочнике Pult."));
            };
            ops::authorize(&who.grants, &s, *kind, dn, group.as_deref(), params)?;
            // Свою и служебную учётку операция не тронет — и различий по ней не показывать.
            if ops::is_own(&core.db, who.user_id, *account).await? {
                return Err(ApiError::Forbidden);
            }
            if ops::is_service(&core.db, *account, dn).await? {
                return Err(ApiError::bad_request("service_account", ops::SERVICE_ACCOUNT));
            }
        }
        Reverse::GroupUpdate { dn, .. } | Reverse::GroupDelete { dn } => {
            who.require(&perm::GROUP_MANAGE)?;
            if !s.in_group_ou(dn) {
                return Err(ApiError::Forbidden);
            }
        }
    }
    // Текущее состояние в AD: привилегированные и компьютеры — отказ; расхождения с «стало».
    let pool = reader(core, who).await?;
    let drift = match &mut plan.reverse {
        Reverse::Account { kind, group, params, .. } => {
            let (_, guid) = catalog.clone().unwrap_or_default();
            let located = pool.account_by_guid(&guid).await.map_err(|e| crate::group_mirror::ad_error(who, e))?;
            let Some(l) = located else {
                return Err(ApiError::bad_request("no_account", "Учётки нет в AD."));
            };
            if l.computer {
                return Err(ApiError::bad_request("computer_account", pult_ad::relocate::COMPUTER));
            }
            let st = pool.account_state(&l.dn).await.map_err(|e| crate::group_mirror::ad_error(who, e))?;
            let Some(st) = st else {
                return Err(ApiError::bad_request("no_account", "Учётки нет в AD."));
            };
            if st.protected || l.protected {
                return Err(ApiError::bad_request("protected_account", pult_ad::write::PROTECTED));
            }
            // Состав привилегированной группы Pult не меняет и не раскрывает.
            if let Some(g) = group {
                let g = pool.group_state(g, None).await.map_err(|e| crate::group_mirror::ad_error(who, e))?;
                privileged_refused(g.as_ref().ok_or_else(no_group)?)?;
            }
            if let Some(back) = &plan.nothing_if_parent
                && pult_ad::dn::same_dn(&parent_of(&st.dn), back)
            {
                return Err(nothing("Учётка уже в исходной OU — переносить обратно нечего."));
            }
            if *kind == Kind::Reinstate
                && let Some(r) = params.reinstate.as_mut()
            {
                r.from_dn = st.dn.clone();
                if r.guid.is_empty() {
                    r.guid = guid.clone();
                }
            }
            account_drift(&plan.checks, &st)
        }
        Reverse::GroupUpdate { dn, .. } | Reverse::GroupDelete { dn } => {
            let g = pool.group_state(dn, None).await.map_err(|e| crate::group_mirror::ad_error(who, e))?;
            let g = g.ok_or_else(no_group)?;
            same_group(Some(&original), &g.guid)?;
            privileged_refused(&g)?;
            group_drift(&plan.checks, &g)
        }
    };
    let mut notes = std::mem::take(&mut plan.notes);
    if let Reverse::Account { kind: Kind::Reinstate, account, params, .. } = &mut plan.reverse {
        let revoked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM access_requests r JOIN persons p ON p.id = r.person_id
              WHERE p.ad_account_id = $1 AND r.revoke_reason = 'offboard'",
        )
        .bind(*account)
        .fetch_one(&core.db)
        .await?;
        if let Some(r) = params.reinstate.as_mut() {
            r.revoked_access = revoked;
        }
        if revoked > 0 {
            notes.push(
                tr(&format!(
                    "Доступы, забранные при увольнении ({revoked}), не возвращаются: запросите их заново через «Запрос доступа»."
                ))
                .into_owned(),
            );
        }
    }
    let hash = drift_hash(o.id, &drift)?;
    if hash.is_some() && b.confirm != hash {
        return Ok(RevertOutcome { operation: None, drift, drift_hash: hash, notes });
    }
    // Заявка: указанная или заявка исходной операции — только с правом работать с заявками, иначе без заявки.
    let tickets = who.grants.is_superadmin() || who.grants.permissions.contains(TICKET_WORK);
    let ticket_id = match b.ticket_number {
        Some(n) => {
            if !tickets {
                return Err(ApiError::Forbidden);
            }
            Some(
                sqlx::query_scalar::<_, Uuid>("SELECT id FROM tickets WHERE number = $1")
                    .bind(n)
                    .fetch_optional(&core.db)
                    .await?
                    .ok_or_else(|| ApiError::bad_request("invalid_operation", "Заявка не найдена."))?,
            )
        }
        None => o.ticket_id.filter(|_| tickets),
    };
    let ticket_number: Option<i64> = match ticket_id {
        Some(t) => {
            sqlx::query_scalar("SELECT number FROM tickets WHERE id = $1").bind(t).fetch_optional(&core.db).await?
        }
        None => None,
    };
    let lang = pult_core::l10n::default_lang(&core.db).await;
    let mut basis = pult_core::l10n::tr_to(lang, &format!("Откат операции №{}", o.number)).into_owned();
    let comment: String = b.comment.trim().chars().take(1500).collect();
    if !comment.is_empty() {
        basis = format!("{basis}: {comment}");
    }
    let view = match plan.reverse.clone() {
        Reverse::Account { kind, account, group, params } => {
            let n = NewOperation {
                kind,
                target: Target::Account(account),
                group_dn: group,
                params: *params,
                basis: basis.clone(),
                ticket_id,
                checklist_item_id: None,
                idempotency_key: key.to_string(),
                own_allowed: false,
            };
            ops::request_revert(core, who, n, &original).await?
        }
        Reverse::GroupUpdate { dn, description, managed_by } => {
            let r = GroupUpdateRequest {
                dn,
                description,
                managed_by,
                basis: basis.clone(),
                ticket_number,
                idempotency_key: key.to_string(),
                confirm: true,
            };
            crate::group_ops::request_update_as(core, who, r, Some(&original)).await?
        }
        Reverse::GroupDelete { dn } => {
            let r = GroupDeleteRequest {
                dn,
                basis: basis.clone(),
                ticket_number,
                idempotency_key: key.to_string(),
                confirm: true,
            };
            crate::group_ops::request_delete_as(core, who, r, Some(&original)).await?
        }
    };
    // Ключ уже был занят этим же пользователем под другую операцию — это не откат.
    if view.reverts != Some(op) {
        return Err(key_taken());
    }
    audit::record(
        &core.db,
        &who.actor,
        Entry::new("directory.operation.revert_requested", Source::Portal).object("directory_operation", op).details(
            json!({
                "operation": o.id,
                "number": o.number,
                "revert": view.id,
                "revert_kind": view.kind,
                "drift": drift.iter().map(|d| json!({"field": d.field, "expected": d.expected, "actual": d.actual}))
                    .collect::<Vec<_>>(),
                "confirmed": hash.is_some(),
                "notes": notes,
                "basis": basis,
            }),
        ),
    )
    .await?;
    Ok(RevertOutcome { operation: Some(view.localized()), drift, drift_hash: None, notes })
}

pub mod api {
    use super::*;
    use axum::{
        Json,
        extract::{Path, State},
    };

    /// Откатить операцию («Вернуть»): обратная операция с теми же проверками. Объект изменили вне Pult — ответ
    /// с расхождениями без операции; повторите с `confirm` = `drift_hash` из ответа.
    #[utoipa::path(post, path = "/api/directory/operations/{id}/revert", tag = "directory",
        params(("id" = Uuid, Path)), request_body = RevertInput, responses((status = 200, body = RevertOutcome)))]
    pub(crate) async fn revert_operation(
        State(core): State<Core>,
        user: CurrentUser,
        Path(id): Path<Uuid>,
        Json(b): Json<RevertInput>,
    ) -> ApiResult<Json<RevertOutcome>> {
        Ok(Json(request(&core, &user, id, b).await?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn orig(kind: &str, before: Value, after: Value, params: Option<Value>) -> Orig {
        Orig {
            id: Uuid::nil(),
            number: 7,
            kind: kind.into(),
            status: "done".into(),
            approval: None,
            changed: Some(true),
            account_id: Some(Uuid::nil()),
            target_dn: "CN=Иванов,OU=Users,DC=x".into(),
            group_dn: None,
            params,
            before: Some(before),
            after: Some(after),
            ticket_id: None,
            created_dn: None,
            created_guid: None,
            requested_by: None,
            attempt: 0,
            finished_at: None,
        }
    }

    fn settings() -> DirectorySettings {
        DirectorySettings {
            user_ous: vec!["OU=Users,DC=x".into()],
            groups: vec!["CN=a,DC=x".into()],
            archive_ou: "OU=Fired,DC=x".into(),
            ..Default::default()
        }
    }

    fn reverse_kind(p: &Plan) -> Kind {
        match &p.reverse {
            Reverse::Account { kind, .. } => *kind,
            Reverse::GroupDelete { .. } => Kind::GroupDelete,
            Reverse::GroupUpdate { .. } => Kind::GroupUpdate,
        }
    }

    #[test]
    fn irreversible_and_nothing() {
        let s = settings();
        for k in ["user.reset_password", "user.unlock", "group.delete"] {
            let e = plan(&orig(k, json!({}), json!({}), None), Some(Uuid::nil()), &s, &[]).unwrap_err();
            assert!(matches!(e, ApiError::BadRequest { code: "not_revertible", .. }), "{k}");
        }
        let mut o = orig("user.enable", json!({"enabled": true}), json!({"enabled": true}), None);
        o.changed = Some(false);
        assert!(matches!(
            plan(&o, Some(Uuid::nil()), &s, &[]),
            Err(ApiError::BadRequest { code: "nothing_to_revert", .. })
        ));
        let mut o = orig("user.enable", json!({}), json!({}), None);
        o.status = "queued".into();
        assert!(matches!(plan(&o, Some(Uuid::nil()), &s, &[]), Err(ApiError::BadRequest { code: "not_finished", .. })));
        // Неуспешная без записи в AD — нечего.
        let mut o = orig("user.disable", json!({}), json!({}), None);
        (o.status, o.before, o.after) = ("failed".into(), None, None);
        assert!(matches!(
            plan(&o, Some(Uuid::nil()), &s, &[]),
            Err(ApiError::BadRequest { code: "nothing_to_revert", .. })
        ));
    }

    #[test]
    fn reverse_kinds() {
        let s = settings();
        let g = "CN=Склад,OU=Groups,DC=x";
        let mut o = orig("group.add_member", json!({"groups": []}), json!({"groups": [g]}), None);
        o.group_dn = Some(g.into());
        let p = plan(&o, Some(Uuid::nil()), &s, &[]).unwrap();
        assert_eq!(reverse_kind(&p), Kind::RemoveMember);
        assert_eq!(p.checks, vec![Check::InGroup(g.into(), true)]);
        let p = plan(
            &orig("user.disable", json!({"enabled": true}), json!({"enabled": false}), None),
            Some(Uuid::nil()),
            &s,
            &[],
        )
        .unwrap();
        assert_eq!((reverse_kind(&p), p.checks), (Kind::Enable, vec![Check::Enabled(false)]));
        // Правка: вернуть «было», только изменённые атрибуты; незаполненный — очистить.
        let o = orig(
            "user.update",
            json!({"attributes": {"title": "Кладовщик"}}),
            json!({"attributes": {"title": "Старший кладовщик", "department": "Склад"}}),
            Some(json!({"attributes": {"title": "Старший кладовщик", "department": "Склад"}})),
        );
        let p = plan(&o, Some(Uuid::nil()), &s, &[]).unwrap();
        let Reverse::Account { params, .. } = &p.reverse else { panic!() };
        assert_eq!(params.attributes.get("title").map(String::as_str), Some("Кладовщик"));
        assert_eq!(params.attributes.get("department").map(String::as_str), Some(""));
        // Флаги: срок действия — назад к бессрочному.
        let o = orig(
            "user.set_flags",
            json!({"account_expires": null, "password_never_expires": false}),
            json!({"account_expires": "2027-01-01T00:00:00Z", "password_never_expires": false}),
            Some(json!({"flags": {"account_expires": {"at": "2027-01-01T00:00:00Z"}}})),
        );
        let p = plan(&o, Some(Uuid::nil()), &s, &[]).unwrap();
        let Reverse::Account { params, .. } = &p.reverse else { panic!() };
        assert_eq!(params.flags.and_then(|f| f.account_expires), Some(Expiry { at: None }));
        // Отклонённый перенос возвращать нечего; оборвавшийся (известно, откуда начал) — можно.
        for (started, ok) in [("", false), ("CN=Иванов,OU=Users,DC=x", true)] {
            let spec = json!({"move_to": {"to_ou": "OU=New,DC=x", "from_dn": "CN=Иванов,OU=Users,DC=x", "guid": "g",
                                          "started_from": started}});
            let mut o = orig("user.move", json!({}), json!({}), Some(spec));
            (o.status, o.before, o.after) = ("failed".into(), None, None);
            assert_eq!(plan(&o, Some(Uuid::nil()), &s, &[]).is_ok(), ok, "{started:?}");
        }
        // Возврат из архива откатывается переносом в архив.
        let o = orig(
            "user.move",
            json!({"dn": "CN=Иванов,OU=Fired,DC=x"}),
            json!({"dn": "CN=Иванов,OU=Users,DC=x"}),
            Some(json!({"move_to": {"to_ou": "OU=Users,DC=x", "from_dn": "CN=Иванов,OU=Fired,DC=x", "guid": "g"}})),
        );
        let p = plan(&o, Some(Uuid::nil()), &s, &[]).unwrap();
        let Reverse::Account { params, .. } = &p.reverse else { panic!() };
        let m = params.move_to.clone().unwrap();
        assert!(m.to_archive && m.to_ou == "OU=Fired,DC=x", "{m:?}");
        assert_eq!(p.nothing_if_parent.as_deref(), Some("OU=Fired,DC=x"));
    }

    #[test]
    fn partial_offboard_returns_only_done() {
        let s = settings();
        let o = orig(
            "user.offboard",
            json!({}),
            json!({}),
            Some(json!({"offboard": {"date": "2026-12-01", "guid": "g", "from_dn": "CN=Иванов,OU=Users,DC=x",
                "archive_ou": "OU=Fired,DC=x", "description": "Уволен 01.12.2026",
                "done": {"enabled_before": true, "disabled": true, "groups": ["CN=a,DC=x", "CN=b,DC=x"],
                         "removed": ["CN=a,DC=x", "CN=c,DC=y"], "described": false, "moved": false}}})),
        );
        let mut o = o;
        o.status = "failed".into();
        let p = plan(&o, Some(Uuid::nil()), &s, &[]).unwrap();
        let Reverse::Account { kind, params, .. } = &p.reverse else { panic!() };
        let r = params.reinstate.clone().unwrap();
        assert_eq!(*kind, Kind::Reinstate);
        assert!(r.enable && r.to_ou.is_empty() && r.description.is_none(), "{r:?}");
        // Группа вне нынешней области не возвращается — об этом в примечании.
        assert_eq!(r.groups, vec!["CN=a,DC=x".to_string()]);
        assert_eq!(p.notes.len(), 1, "{:?}", p.notes);
        assert!(p.checks.contains(&Check::InGroup("CN=a,DC=x".into(), false)));
        assert_eq!(p.checks.iter().filter(|c| matches!(c, Check::InGroup(..))).count(), 1, "{:?}", p.checks);
        assert_eq!(r.done.skipped, vec!["CN=c,DC=y".to_string()]);
        // Группа ресурса «Запроса доступа» — только новым запросом.
        let p = plan(&o, Some(Uuid::nil()), &s, &["cn=a, dc=x".into()]).unwrap();
        let Reverse::Account { params, .. } = &p.reverse else { panic!() };
        let r = params.reinstate.clone().unwrap();
        assert!(r.groups.is_empty() && r.done.access == vec!["CN=a,DC=x".to_string()], "{r:?}");
        assert_eq!((r.done.skipped.len(), p.notes.len()), (2, 2), "{:?}", p.notes);
        // Завершено повтором, который сам ничего не менял, — сделанное раньше возвращается.
        (o.status, o.changed) = ("done".into(), Some(false));
        assert_eq!(reverse_kind(&plan(&o, Some(Uuid::nil()), &s, &[]).unwrap()), Kind::Reinstate);
    }

    #[test]
    fn group_is_matched_by_guid() {
        let mut o = orig("group.create", json!({}), json!({}), None);
        let s = settings();
        assert!(plan(&o, None, &s, &[]).is_err(), "без objectGUID созданной группы откатывать нечего");
        o.created_guid = Some("ABC".into());
        assert!(plan(&o, None, &s, &[]).is_ok());
        let original = |o: &Orig| Original { id: o.id, attempt: 0, finished_at: None, group_guid: group_guid(o) };
        assert!(same_group(Some(&original(&o)), "abc").is_ok());
        assert!(matches!(
            same_group(Some(&original(&o)), "abd"),
            Err(ApiError::BadRequest { code: "group_replaced", .. })
        ));
        let o = orig("group.update", json!({}), json!({}), Some(json!({"group_target": {"guid": "g1", "sam": "a"}})));
        assert!(same_group(Some(&original(&o)), "g1").is_ok());
        assert!(same_group(Some(&original(&orig("group.update", json!({}), json!({}), None))), "").is_err());
        assert!(same_group(None, "x").is_ok(), "обычная операция, не откат");
    }

    #[test]
    fn confirmation_is_bound_to_drift() {
        let d = |actual: &str| vec![RevertDrift { field: "f".into(), expected: "a".into(), actual: actual.into() }];
        assert_eq!(drift_hash(Uuid::nil(), &[]).unwrap(), None);
        let h = drift_hash(Uuid::nil(), &d("b")).unwrap();
        assert!(h.is_some() && h == drift_hash(Uuid::nil(), &d("b")).unwrap());
        assert_ne!(h, drift_hash(Uuid::nil(), &d("c")).unwrap());
    }

    #[test]
    fn drift_lists_differences() {
        let st = AccountState {
            dn: "CN=Иванов,OU=Users,DC=x".into(),
            user_account_control: 514,
            lockout_time: 0,
            pwd_last_set: 1,
            last_logon: 0,
            member_of: vec!["CN=a,DC=x".into()],
            protected: false,
            account_expires: 0,
            attributes: BTreeMap::new(),
        };
        let d = account_drift(
            &[Check::Enabled(true), Check::InGroup("cn=a, dc=x".into(), true), Check::Parent("OU=Users,DC=x".into())],
            &st,
        );
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!((d[0].expected.as_str(), d[0].actual.as_str()), ("включена", "отключена"));
    }
}
