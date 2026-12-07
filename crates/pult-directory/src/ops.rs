//! Операции каталога (ADR-0002):
//! - [`request`] — проверки (основание, заявка, права, область), ключ идемпотентности, задача в той же транзакции;
//!   [`request_robot`] — то же от имени робота исполнения (ADR-0008): права — роли «Робот», не суперпользователя;
//! - [`execute`] — фоновая задача: снова проверяет права запросившего, пишет учёткой записи, читает результат,
//!   пишет аудит «было/стало»; повторная доставка выполненной операции ничего не делает;
//! - [`reveal`] — временный пароль запросившему, один раз;
//! - [`account_state`] — состояние учётки для карточки заявителя (читается из AD при открытии).

use crate::{JOB, perm, zones::DirectorySettings};
use pult_ad::{
    AccountState, AdError, Change, DcPool, Flags,
    write::{editable_attr, filetime_to_unix},
};
use pult_core::{
    ApiError, ApiResult, Core, CurrentUser, Permission, Secret,
    audit::{self, Actor, Entry, Source},
    rbac::{self, Grants},
    settings,
};
use pult_jobs::NewJob;
use pult_people::domain::{self, AdHandle};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

/// Операция записи. Других нет: произвольного LDAP modify модуль не умеет.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[schema(as = OperationKind)]
pub enum Kind {
    #[serde(rename = "group.add_member")]
    AddMember,
    #[serde(rename = "group.remove_member")]
    RemoveMember,
    #[serde(rename = "user.unlock")]
    Unlock,
    #[serde(rename = "user.enable")]
    Enable,
    #[serde(rename = "user.disable")]
    Disable,
    #[serde(rename = "user.reset_password")]
    ResetPassword,
    #[serde(rename = "user.update")]
    Update,
    #[serde(rename = "user.set_flags")]
    SetFlags,
    #[serde(rename = "user.create")]
    Create,
    #[serde(rename = "group.create")]
    GroupCreate,
    #[serde(rename = "group.update")]
    GroupUpdate,
    #[serde(rename = "group.delete")]
    GroupDelete,
    #[serde(rename = "user.move")]
    Move,
    #[serde(rename = "user.offboard")]
    Offboard,
    /// Возврат уволенного: обратная операция увольнения (только кнопкой «Вернуть»).
    #[serde(rename = "user.reinstate")]
    Reinstate,
}

impl Kind {
    pub const ALL: [Self; 15] = [
        Self::AddMember,
        Self::RemoveMember,
        Self::Unlock,
        Self::Enable,
        Self::Disable,
        Self::ResetPassword,
        Self::Update,
        Self::SetFlags,
        Self::Create,
        Self::GroupCreate,
        Self::GroupUpdate,
        Self::GroupDelete,
        Self::Move,
        Self::Offboard,
        Self::Reinstate,
    ];

    pub fn code(self) -> &'static str {
        match self {
            Self::AddMember => "group.add_member",
            Self::RemoveMember => "group.remove_member",
            Self::Unlock => "user.unlock",
            Self::Enable => "user.enable",
            Self::Disable => "user.disable",
            Self::ResetPassword => "user.reset_password",
            Self::Update => "user.update",
            Self::SetFlags => "user.set_flags",
            Self::Create => "user.create",
            Self::GroupCreate => "group.create",
            Self::GroupUpdate => "group.update",
            Self::GroupDelete => "group.delete",
            Self::Move => "user.move",
            Self::Offboard => "user.offboard",
            Self::Reinstate => "user.reinstate",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.code() == s)
    }

    /// Разрешение, без которого операцию не запросить и не выполнить.
    pub fn permission(self) -> &'static Permission {
        match self {
            Self::AddMember => &perm::ADD_MEMBER,
            Self::RemoveMember => &perm::REMOVE_MEMBER,
            Self::Unlock => &perm::UNLOCK,
            Self::Enable | Self::Disable => &perm::ENABLE,
            Self::ResetPassword => &perm::RESET_PASSWORD,
            Self::Update => &perm::EDIT,
            Self::SetFlags => &perm::FLAGS,
            Self::Create => &perm::CREATE,
            Self::GroupCreate | Self::GroupUpdate | Self::GroupDelete => &perm::GROUP_MANAGE,
            Self::Move => &perm::MOVE,
            Self::Offboard => &perm::OFFBOARD,
            Self::Reinstate => &perm::RESTORE,
        }
    }

    /// Операция над участием в группе: нужна группа из разрешённых.
    pub fn is_group(self) -> bool {
        matches!(self, Self::AddMember | Self::RemoveMember)
    }

    /// Операция над самой группой (создать, изменить, удалить): учётки нет, цель — группа.
    pub fn is_group_object(self) -> bool {
        matches!(self, Self::GroupCreate | Self::GroupUpdate | Self::GroupDelete)
    }

    pub(crate) fn audit_action(self) -> &'static str {
        match self {
            Self::AddMember => "directory.group.add_member",
            Self::RemoveMember => "directory.group.remove_member",
            Self::Unlock => "directory.user.unlock",
            Self::Enable => "directory.user.enable",
            Self::Disable => "directory.user.disable",
            Self::ResetPassword => "directory.user.reset_password",
            Self::Update => "directory.user.update",
            Self::SetFlags => "directory.user.set_flags",
            Self::Create => "directory.user.create",
            Self::GroupCreate => "directory.group.create",
            Self::GroupUpdate => "directory.group.update",
            Self::GroupDelete => "directory.group.delete",
            Self::Move => "directory.user.move",
            Self::Offboard => "directory.user.offboard",
            Self::Reinstate => "directory.user.reinstate",
        }
    }
}

/// Параметры операции: атрибуты (`user.update`), флаги (`user.set_flags`), что создать (`user.create`).
/// У остальных — пусто.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Params {
    /// Атрибут → новое значение; пустая строка — очистить. Имена — из списка, разрешённого в настройках.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attributes: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flags: Option<FlagsInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create: Option<crate::create::CreateSpec>,
    /// `group.create`: что создать.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<crate::group_ops::GroupSpec>,
    /// `group.update`, `group.delete`: какая группа (`objectGUID` при запросе).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_target: Option<crate::group_ops::GroupTarget>,
    /// `group.update`: новое описание и владелец.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_change: Option<crate::group_ops::GroupChangeSpec>,
    /// `user.move`: куда перенести учётку.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_to: Option<crate::offboard::MoveSpec>,
    /// `user.offboard`: дата, описание, архивная OU и ход выполнения по шагам.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offboard: Option<crate::offboard::OffboardSpec>,
    /// `user.reinstate`: что вернуть после увольнения и ход выполнения.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reinstate: Option<crate::offboard::ReinstateSpec>,
}

/// Флаги учётки; не передан — не менять.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FlagsInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_never_expires: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub must_change_password: Option<bool>,
    /// Срок действия учётки: `{"at": null}` — бессрочно.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_expires: Option<Expiry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Expiry {
    /// Момент, с которого учётка не действует (AD: `accountExpires`); `null` — бессрочно. Поле обязательно:
    /// пустой объект — скорее ошибка клиента, чем просьба снять срок.
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub at: Option<OffsetDateTime>,
}

/// Секунды Unix → FILETIME.
fn to_filetime(t: OffsetDateTime) -> u64 {
    u64::try_from(t.unix_timestamp() + 11_644_473_600).unwrap_or(0) * 10_000_000
}

impl FlagsInput {
    fn is_empty(&self) -> bool {
        self.password_never_expires.is_none() && self.must_change_password.is_none() && self.account_expires.is_none()
    }

    fn to_flags(self) -> Flags {
        Flags {
            password_never_expires: self.password_never_expires,
            must_change_password: self.must_change_password,
            account_expires: self.account_expires.map(|e| e.at.map_or(0, to_filetime)),
        }
    }

    /// Повторное чтение показывает то, что просили.
    fn holds(&self, s: &AccountState) -> bool {
        self.password_never_expires.is_none_or(|on| s.password_never_expires() == on)
            && self.must_change_password.is_none_or(|must| (s.pwd_last_set == 0) == must)
            && self.account_expires.is_none_or(|e| s.expires() == e.at.map(to_filetime))
    }
}

impl Params {
    /// Атрибуты стали такими, как просили.
    fn attributes_hold(&self, s: &AccountState) -> bool {
        self.attributes.iter().all(|(k, v)| s.attr(k) == v.trim())
    }
}

/// Право и область — одна проверка для API, кнопок заявки и очереди.
/// Учётку меняют только в разрешённых OU; в разрешённую группу добавляют (и из неё убирают) тоже только
/// учётку из этих OU (иначе через Pult можно было бы дать доступ служебной или чужой учётке);
/// правят только атрибуты, разрешённые в настройках.
pub fn authorize(
    grants: &Grants,
    s: &DirectorySettings,
    kind: Kind,
    target_dn: &str,
    group_dn: Option<&str>,
    params: &Params,
) -> ApiResult<()> {
    // Откат возврата из архива (перенос обратно в архивную OU) — право `directory.user.restore`.
    let to_archive = kind == Kind::Move && params.move_to.as_ref().is_some_and(|m| m.to_archive);
    let need = if to_archive { &perm::RESTORE } else { required_permission(s, kind, target_dn) };
    if !grants.has(need) {
        return Err(ApiError::Forbidden);
    }
    let in_zone = match kind {
        Kind::AddMember | Kind::RemoveMember => {
            group_dn.is_some_and(|g| s.group_allowed(g)) && s.user_allowed(target_dn)
        }
        Kind::Update => {
            s.user_allowed(target_dn)
                && !params.attributes.is_empty()
                && params.attributes.keys().all(|a| s.attribute_allowed(a))
        }
        // Создание: OU из разрешённых для создания (не встроенный контейнер), группы — из разрешённых,
        // атрибуты — из разрешённых для правки. Учётки ещё нет, `target_dn` не участвует.
        Kind::Create => params.create.as_ref().is_some_and(|c| {
            s.create_allowed(&c.ou)
                && pult_ad::dn::within(&c.dn, &c.ou)
                && pult_ad::dn::parts(&c.dn).len() == pult_ad::dn::parts(&c.ou).len() + 1
                && c.groups.iter().all(|g| s.group_allowed(g))
                && c.attributes.keys().all(|a| s.attribute_allowed(a))
        }),
        // Группа: создаётся в OU групп (непосредственно в ней), меняется и удаляется — только внутри OU групп.
        Kind::GroupCreate => params.group.as_ref().is_some_and(|g| {
            s.group_create_allowed(&g.ou)
                && pult_ad::dn::same_dn(&g.dn, target_dn)
                && pult_ad::dn::within(&g.dn, &g.ou)
                && pult_ad::dn::parts(&g.dn).len() == pult_ad::dn::parts(&g.ou).len() + 1
        }),
        Kind::GroupUpdate | Kind::GroupDelete => s.in_group_ou(target_dn),
        // Перенос: откуда — область записи или архив (возврат уволенного, право `directory.user.restore`), куда —
        // OU области или создания; в архив переносит только увольнение.
        // Откат возврата из архива — обратно в архивную OU: только с правом `directory.user.restore`.
        Kind::Move => params.move_to.as_ref().is_some_and(|m| {
            s.move_source_allowed(target_dn)
                && if m.to_archive {
                    !s.archive_ou.is_empty() && pult_ad::dn::same_dn(&m.to_ou, &s.archive_ou)
                } else {
                    s.move_target_allowed(&m.to_ou)
                }
        }),
        // Увольнение: без архивной OU недоступно; повтор после переноса застаёт учётку уже в архиве.
        Kind::Offboard => !s.archive_ou.is_empty() && s.move_source_allowed(target_dn),
        // Возврат уволенного: учётка в области записи или в архиве, куда — OU области или создания, группы — из
        // разрешённых; включить — с правом включать, вернуть в группы — с правом добавлять в группы.
        Kind::Reinstate => params.reinstate.as_ref().is_some_and(|r| {
            s.move_source_allowed(target_dn)
                && (r.to_ou.is_empty() || s.move_target_allowed(&r.to_ou))
                && r.groups.iter().all(|g| s.group_allowed(g))
                && (!r.enable || grants.has(&perm::ENABLE))
                && (r.groups.is_empty() || grants.has(&perm::ADD_MEMBER))
        }),
        _ => s.user_allowed(target_dn),
    };
    if in_zone { Ok(()) } else { Err(ApiError::Forbidden) }
}

/// Какое право нужно на операцию с учёткой `target_dn`: возврат из архивной OU — `directory.user.restore`.
pub fn required_permission(s: &DirectorySettings, kind: Kind, target_dn: &str) -> &'static Permission {
    match kind {
        Kind::Move if s.in_archive(target_dn) => &perm::RESTORE,
        k => k.permission(),
    }
}

/// Привести параметры к виду для записи: имена атрибутов — как в схеме, значения обрезаны и проверены.
/// Лишние параметры у других операций отбрасываются.
pub(crate) async fn normalize(db: &sqlx::PgPool, kind: Kind, p: Params) -> ApiResult<Params> {
    let bad = |m: String| ApiError::bad_request("invalid_operation", m);
    match kind {
        Kind::Update => {
            if p.attributes.is_empty() {
                return Err(bad("Укажите, что изменить.".into()));
            }
            let mut out = BTreeMap::new();
            for (name, value) in p.attributes {
                let Some((attr, max)) = editable_attr(&name) else {
                    return Err(bad(format!("Атрибут {name} нельзя править через Pult.")));
                };
                let mut value = value.trim().to_string();
                if value.chars().any(char::is_control) {
                    return Err(bad(format!("{attr}: недопустимые символы.")));
                }
                if value.chars().count() > max {
                    return Err(bad(format!("{attr}: не длиннее {max} символов.")));
                }
                if attr == "manager" && !value.is_empty() {
                    // DN — как его вернул AD при синхронизации: повторное чтение сравнит его точно.
                    let known: Option<String> = sqlx::query_scalar(
                        "SELECT dn FROM ad_accounts WHERE lower(dn) = lower($1) AND NOT is_missing LIMIT 1",
                    )
                    .bind(&value)
                    .fetch_optional(db)
                    .await?;
                    let Some(dn) = known else {
                        return Err(bad("Руководитель — DN учётки из каталога AD.".into()));
                    };
                    value = dn;
                }
                out.insert(attr.to_string(), value);
            }
            Ok(Params { attributes: out, ..Default::default() })
        }
        Kind::SetFlags => {
            let f = p.flags.filter(|f| !f.is_empty()).ok_or_else(|| bad("Укажите, какие флаги изменить.".into()))?;
            if let Some(Expiry { at: Some(at) }) = f.account_expires
                && !(2000..=2200).contains(&at.year())
            {
                return Err(bad("Срок действия учётки — дата между 2000 и 2200 годом.".into()));
            }
            Ok(Params { flags: Some(f), ..Default::default() })
        }
        Kind::Move => {
            let to = p.move_to.map(|m| m.to_ou.trim().to_string()).filter(|o| !o.is_empty());
            let to = to.ok_or_else(|| bad("Укажите OU, куда перенести учётку.".into()))?;
            if !crate::zones::is_dn(&to) {
                return Err(bad(format!("Это не DN: {to}")));
            }
            let spec = crate::offboard::MoveSpec { to_ou: to, ..Default::default() };
            Ok(Params { move_to: Some(spec), ..Default::default() })
        }
        Kind::Offboard => {
            let date = p.offboard.map(|o| o.date.trim().to_string()).unwrap_or_default();
            if !date.is_empty() && crate::offboard::parse_date(&date).is_none() {
                return Err(bad("Дата увольнения — ГГГГ-ММ-ДД, между 2000 и 2200 годом.".into()));
            }
            let spec = crate::offboard::OffboardSpec { date, ..Default::default() };
            Ok(Params { offboard: Some(spec), ..Default::default() })
        }
        // Что вернуть, решает откат увольнения по его ходу выполнения — не клиент.
        Kind::Reinstate => Err(bad("Возврат уволенного — кнопкой «Вернуть» у операции увольнения.".into())),
        _ => Ok(Params::default()),
    }
}

/// Чью учётку меняем: сотрудника справочника или учётку AD напрямую (новый сотрудник, которого
/// в справочнике ещё нет: отключённая учётка в справочник сама не попадает).
#[derive(Debug, Clone, Copy)]
pub enum Target {
    Person(Uuid),
    Account(Uuid),
}

/// Кто запрашивает операцию: пользователь или робот исполнения (ADR-0008). Робот проходит те же проверки
/// права и области, что человек; его разрешения — у системной роли «Робот».
#[derive(Debug, Clone, Copy)]
pub enum Requester<'a> {
    User(&'a CurrentUser),
    Robot,
    /// Робот сценария от имени человека (ADR-0008, Р2): права — пересечение роли «Робот» и прав этого
    /// пользователя; свою учётку он через робота не меняет.
    RobotFor(Uuid),
}

/// Ключи операций робота: пользователь такой ключ занять не может.
pub const ROBOT_KEY_PREFIX: &str = "robot:";

/// Новая операция: от API, «Выполнить» в запросе доступа или пункта чек-листа.
#[derive(Debug, Clone)]
pub struct NewOperation {
    pub kind: Kind,
    pub target: Target,
    pub group_dn: Option<String>,
    /// Для `user.update` и `user.set_flags`.
    pub params: Params,
    pub basis: String,
    pub ticket_id: Option<Uuid>,
    pub checklist_item_id: Option<Uuid>,
    pub idempotency_key: String,
    /// Можно и свою учётку: только для запроса доступа, согласованного владельцем ресурса.
    pub own_allowed: bool,
}

#[derive(Debug, Clone, Serialize, ToSchema, sqlx::FromRow)]
pub struct OperationView {
    pub id: Uuid,
    pub kind: String,
    /// `approval` (ждёт согласования), `queued`, `running`, `done`, `failed`.
    pub status: String,
    pub person_id: Option<Uuid>,
    pub login: String,
    pub target_dn: String,
    pub group_dn: Option<String>,
    /// Что меняли: атрибуты (`user.update`) или флаги (`user.set_flags`).
    #[schema(value_type = Option<Object>)]
    pub params: Option<Value>,
    pub ticket_number: Option<i64>,
    pub basis: String,
    /// Кто запросил; пусто — робот исполнения.
    pub requested_by: Option<Uuid>,
    pub requested_by_name: Option<String>,
    /// Операцию запросил робот исполнения.
    pub robot: bool,
    /// Состояние учётки до и после: `enabled`, `locked`, `must_change_password`, `password_never_expires`,
    /// `account_expires`, `groups`, `attributes`.
    #[schema(value_type = Option<Object>)]
    pub before: Option<Value>,
    #[schema(value_type = Option<Object>)]
    pub after: Option<Value>,
    /// `false` — уже было так, AD не меняли.
    pub changed: Option<bool>,
    /// Повторное чтение подтвердило результат.
    pub verified: Option<bool>,
    pub error: Option<String>,
    /// Временный пароль ждёт показа запросившему.
    pub has_password: bool,
    /// `user.create`: DN создаваемой учётки (запоминается до записи в AD — повтор продолжает с ним).
    pub created_dn: Option<String>,
    /// Согласование: пусто — не требовалось, `pending`, `approved`, `rejected`.
    pub approval: Option<String>,
    pub decided_by_name: Option<String>,
    pub decision_comment: Option<String>,
    /// `user.create` из карточки сотрудника: ФИО и подразделение сотрудника (их видит согласующий).
    pub for_person_name: Option<String>,
    pub for_person_department: Option<String>,
    /// Учётка операции есть в справочнике (`ad_accounts`). У созданной `false` — ещё не появилась: связь с
    /// сотрудником установит ближайшая синхронизация.
    pub has_account: bool,
    /// Номер операции (для людей: «откат операции №N», отчёт).
    pub number: i64,
    /// Обратная операция: какую операцию она откатывает.
    pub reverts: Option<Uuid>,
    pub reverts_number: Option<i64>,
    /// Операцию уже откатывают или откатили: обратная операция (ждёт, выполняется или выполнена).
    pub reverted_by: Option<Uuid>,
    /// Подсказка для кнопки «Вернуть»: вид обратим, операция завершена и что-то меняла, отката ещё нет.
    /// Права, область и состояние в AD проверяет запрос отката.
    pub revertible: bool,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub finished_at: Option<OffsetDateTime>,
}

/// Увольнение или возврат (операция `o`) что-то сделали — по ходу выполнения, а не по `changed`: операцию могли
/// закончить повтором, который сам уже ничего не менял.
macro_rules! steps_done_sql {
    () => {
        r#"coalesce(CASE o.kind
             WHEN 'user.offboard' THEN o.params #> '{offboard,done}' @> '{"moved": true}'
               OR o.params #> '{offboard,done}' @> '{"described": true}'
               OR o.params #> '{offboard,done}' @> '{"disabled": true, "enabled_before": true}'
               OR coalesce(o.params #> '{offboard,done,removed}', '[]') <> '[]'
             WHEN 'user.reinstate' THEN o.params #> '{reinstate,done}' @> '{"moved": true}'
               OR o.params #> '{reinstate,done}' @> '{"described": true}'
               OR o.params #> '{reinstate,done}' @> '{"enabled": true}'
               OR coalesce(o.params #> '{reinstate,done,added}', '[]') <> '[]'
           END, false)"#
    };
}
pub(crate) use steps_done_sql;

/// Можно ли предложить «Вернуть» (операция `o`): вид обратим, операция завершена и что-то меняла (или неуспешная,
/// но успела что-то сделать), отката ещё нет. Правила — как в [`crate::revert::plan`]; окончательно решает запрос
/// отката.
macro_rules! revertible_sql {
    () => {
        concat!(
            "(o.status IN ('done', 'failed') AND o.approval IS DISTINCT FROM 'rejected'
         AND CASE WHEN o.kind IN ('user.unlock', 'user.reset_password', 'group.delete') THEN false
                  WHEN o.kind IN ('user.create', 'group.create') THEN o.created_guid IS NOT NULL
                  WHEN o.kind IN ('user.offboard', 'user.reinstate') THEN ",
            crate::ops::steps_done_sql!(),
            "
                  WHEN o.status = 'done' THEN o.changed IS DISTINCT FROM false
                  ELSE o.after IS NOT NULL
                       OR (o.kind = 'user.move' AND coalesce(o.params #>> '{move_to,started_from}', '') <> '') END
         AND NOT EXISTS (SELECT 1 FROM directory_operations r WHERE r.reverts = o.id AND r.status <> 'failed'))"
        )
    };
}
pub(crate) use revertible_sql;

const VIEW: &str = concat!(
    "SELECT o.id, o.kind, o.status, coalesce(p.id, o.for_person_id) AS person_id,
        coalesce(a.sam_account_name, o.params->'create'->>'login', o.params->'group'->>'sam',
                 o.params->'group_target'->>'sam', '') AS login, o.target_dn, o.group_dn, o.params,
        t.number AS ticket_number, o.basis, o.requested_by, o.robot,
        (SELECT coalesce(nullif(trim(concat_ws(' ', rp.last_name, rp.first_name)), ''), ra.display_name, ra.sam_account_name)
           FROM users ru JOIN ad_accounts ra ON ra.id = ru.ad_account_id
           LEFT JOIN persons rp ON rp.id = ru.person_id WHERE ru.id = o.requested_by) AS requested_by_name,
        o.before, o.after, o.changed, o.verified, o.error, (o.secret IS NOT NULL) AS has_password, o.created_dn,
        o.approval, o.decision_comment,
        (SELECT coalesce(nullif(trim(concat_ws(' ', dp.last_name, dp.first_name)), ''), da.display_name, da.sam_account_name)
           FROM users du JOIN ad_accounts da ON da.id = du.ad_account_id
           LEFT JOIN persons dp ON dp.id = du.person_id WHERE du.id = o.decided_by) AS decided_by_name,
        (SELECT nullif(trim(concat_ws(' ', fp.last_name, fp.first_name, fp.middle_name)), '')
           FROM persons fp WHERE fp.id = o.for_person_id) AS for_person_name,
        (SELECT fd.name FROM persons fp JOIN departments fd ON fd.id = fp.department_id
          WHERE fp.id = o.for_person_id) AS for_person_department,
        (o.account_id IS NOT NULL) AS has_account,
        o.number, o.reverts, (SELECT ro.number FROM directory_operations ro WHERE ro.id = o.reverts) AS reverts_number,
        (SELECT r.id FROM directory_operations r WHERE r.reverts = o.id AND r.status <> 'failed' LIMIT 1) AS reverted_by,
        ", revertible_sql!(), "
           AS revertible,
        o.created_at, o.finished_at
   FROM directory_operations o
   LEFT JOIN ad_accounts a ON a.id = o.account_id
   LEFT JOIN LATERAL (SELECT id FROM persons WHERE ad_account_id = a.id LIMIT 1) p ON true
   LEFT JOIN tickets t ON t.id = o.ticket_id"
);

/// Выборка операций для списков (`WHERE`/`ORDER BY` добавляет вызывающий).
pub(crate) const VIEW_SQL: &str = VIEW;

pub async fn view(db: &sqlx::PgPool, id: Uuid) -> ApiResult<OperationView> {
    Ok(sqlx::query_as(&format!("{VIEW} WHERE o.id = $1")).bind(id).fetch_one(db).await?) // SAFE: константа VIEW
}

/// Операции заявки — для карточки.
pub async fn for_ticket(db: &sqlx::PgPool, ticket: Uuid) -> ApiResult<Vec<OperationView>> {
    Ok(sqlx::query_as(&format!("{VIEW} WHERE o.ticket_id = $1 ORDER BY o.created_at")) // SAFE: константа VIEW
        .bind(ticket)
        .fetch_all(db)
        .await?)
}

pub(crate) const SERVICE_ACCOUNT: &str = "Это служебная учётка Pult — Pult её не меняет.";

/// Операция меняет учётку: служебную учётку Pult ни одна из них не трогает. Разблокировка — нет (она
/// возвращает Pult доступ, а не меняет права).
fn changes_account(kind: Kind) -> bool {
    !matches!(kind, Kind::Unlock | Kind::Create) && !kind.is_group_object()
}

/// Учётная запись из настроек домена `bind` (DN, UPN, `sAMAccountName` или `ДОМЕН\sam`) — эта учётка.
fn names_account(bind: &str, dn: &str, upn: Option<&str>, sam: &str) -> bool {
    let b = bind.trim();
    if b.is_empty() {
        return false;
    }
    let eq = |x: &str, y: &str| {
        let y = y.trim();
        !y.is_empty() && x.trim().to_lowercase() == y.to_lowercase()
    };
    pult_ad::dn::same_dn(b, dn)
        || upn.is_some_and(|u| eq(b, u))
        || (!b.contains('=') && b.rsplit_once('\\').is_some_and(|(_, s)| eq(s, sam)))
        || b.split_once('@').is_some_and(|(local, _)| eq(local, sam))
        || eq(b, sam)
}

/// Учётка — служебная учётка Pult (чтения или записи) какого-либо домена: по DN, UPN или `sAMAccountName`.
pub async fn is_service(db: &sqlx::PgPool, account: Uuid, dn: &str) -> Result<bool, sqlx::Error> {
    let rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT bind_dn, writer_bind_dn FROM ad_domains").fetch_all(db).await?;
    let names: Option<(Option<String>, String)> =
        sqlx::query_as("SELECT upn, sam_account_name FROM ad_accounts WHERE id = $1")
            .bind(account)
            .fetch_optional(db)
            .await?;
    let (upn, sam) = names.unwrap_or_default();
    let is = |b: &str| names_account(b, dn, upn.as_deref(), &sam);
    Ok(rows.iter().any(|(read, write)| is(read) || write.as_deref().is_some_and(is)))
}

/// Учётка записи текущего домена: DN и зашифрованный пароль.
pub(crate) async fn writer(db: &sqlx::PgPool, domain: Uuid) -> Result<Option<(String, Vec<u8>)>, sqlx::Error> {
    let row: Option<(Option<String>, Option<Vec<u8>>)> =
        sqlx::query_as("SELECT writer_bind_dn, writer_secret FROM ad_domains WHERE id = $1")
            .bind(domain)
            .fetch_optional(db)
            .await?;
    Ok(match row {
        Some((Some(dn), Some(secret))) if !dn.is_empty() => Some((dn, secret)),
        _ => None,
    })
}

/// Запросить операцию. Повтор с тем же ключом от того же пользователя — та же операция.
pub async fn request(core: &Core, who: &CurrentUser, n: NewOperation) -> ApiResult<OperationView> {
    submit(core, Requester::User(who), n, None).await
}

/// Запросить обратную операцию (откат операции `reverts`, [`crate::revert`]): те же проверки права, области,
/// служебных и привилегированных учёток и согласования, что у обычного запроса этого вида.
pub(crate) async fn request_revert(
    core: &Core,
    who: &CurrentUser,
    n: NewOperation,
    reverts: &crate::revert::Original,
) -> ApiResult<OperationView> {
    submit(core, Requester::User(who), n, Some(reverts)).await
}

/// Запросить операцию от имени робота исполнения: права — роли «Робот», область — та же, что у людей.
/// Повтор с тем же ключом — та же операция.
pub async fn request_robot(core: &Core, n: NewOperation) -> ApiResult<OperationView> {
    // Перенос и увольнение робот делает только по сценарию, за человека (`request_robot_for`).
    if matches!(n.kind, Kind::ResetPassword | Kind::Create | Kind::Move | Kind::Offboard | Kind::Reinstate)
        || n.kind.is_group_object()
    {
        // Временный пароль некому показать; создавать учётки и группы робот пока не умеет (ADR-0008, Р2–Р3).
        return Err(ApiError::Forbidden);
    }
    submit(core, Requester::Robot, n, None).await
}

/// Запросить операцию от имени робота сценария, действующего за пользователя `on_behalf`: права — пересечение
/// роли «Робот» и прав этого пользователя (их же проверяет выполнение), область — та же, что у людей.
pub async fn request_robot_for(core: &Core, on_behalf: Uuid, n: NewOperation) -> ApiResult<OperationView> {
    if matches!(n.kind, Kind::ResetPassword | Kind::Create | Kind::Reinstate) || n.kind.is_group_object() {
        return Err(ApiError::Forbidden);
    }
    submit(core, Requester::RobotFor(on_behalf), n, None).await
}

async fn submit(
    core: &Core,
    who: Requester<'_>,
    n: NewOperation,
    reverts: Option<&crate::revert::Original>,
) -> ApiResult<OperationView> {
    // Выключенный каталог не пишет в AD и через заявки (выдача доступа, пункты чек-листа).
    if !pult_core::org::module_enabled(core, pult_core::org::Gated::Directory).await {
        return Err(ApiError::NotFound);
    }
    if n.kind == Kind::Create {
        return Err(ApiError::bad_request("invalid_operation", "Учётка создаётся формой «Создать учётку AD»."));
    }
    if n.kind.is_group_object() {
        return Err(ApiError::bad_request(
            "invalid_operation",
            "Группы создаются, меняются и удаляются на странице «Группы AD».",
        ));
    }
    let key = n.idempotency_key.trim();
    if !(8..=200).contains(&key.chars().count()) {
        return Err(ApiError::bad_request("invalid_operation", "Ключ идемпотентности — от 8 до 200 символов."));
    }
    if matches!(who, Requester::User(_)) && key.starts_with(ROBOT_KEY_PREFIX) {
        return Err(ApiError::bad_request("invalid_operation", "Такой ключ идемпотентности зарезервирован."));
    }
    if let Some(op) = existing(core, who, key).await? {
        return Ok(op);
    }
    let Some(dom) = domain::current(&core.db).await? else {
        return Err(ApiError::bad_request("ad_not_configured", "Домен AD не настроен."));
    };
    if writer(&core.db, dom.id).await?.is_none() {
        return Err(ApiError::bad_request(
            "writer_not_configured",
            "Запись в AD не настроена: укажите учётку записи в разделе «Настройки → Active Directory: изменения».",
        ));
    }
    let basis = n.basis.trim();
    if basis.is_empty() {
        return Err(ApiError::bad_request("invalid_operation", "Укажите основание."));
    }
    if basis.chars().count() > 2000 {
        return Err(ApiError::bad_request("invalid_operation", "Основание — не длиннее 2000 символов."));
    }
    let s: DirectorySettings = settings::load(&core.db).await?;
    if s.require_ticket && n.ticket_id.is_none() {
        return Err(ApiError::bad_request("ticket_required", "Укажите заявку — основание операции."));
    }
    let grants = match who {
        Requester::User(u) => u.grants.clone(),
        Requester::Robot => rbac::robot_grants(&core.db).await?,
        Requester::RobotFor(u) => rbac::robot_grants_for(&core.db, u).await?,
    };
    // Перенос и увольнение читают AD уже при запросе: без права — отказ до любых проверок учётки (одинаковый
    // для всех учёток, без обращения к AD).
    let may = match n.kind {
        Kind::Move => grants.has(&perm::MOVE) || grants.has(&perm::RESTORE),
        Kind::Offboard => grants.has(&perm::OFFBOARD),
        Kind::Reinstate => grants.has(&perm::RESTORE),
        _ => true,
    };
    if !may {
        return Err(ApiError::Forbidden);
    }
    let target: Option<(Uuid, String)> = match n.target {
        Target::Person(p) => {
            sqlx::query_as(
                "SELECT a.id, a.dn FROM persons p JOIN ad_accounts a ON a.id = p.ad_account_id
                  WHERE p.id = $1 AND NOT a.is_missing",
            )
            .bind(p)
            .fetch_optional(&core.db)
            .await?
        }
        Target::Account(a) => {
            sqlx::query_as("SELECT id, dn FROM ad_accounts WHERE id = $1 AND NOT is_missing")
                .bind(a)
                .fetch_optional(&core.db)
                .await?
        }
    };
    let Some((account, dn)) = target else {
        return Err(ApiError::bad_request("no_account", "У сотрудника нет учётки AD."));
    };
    let person_user = match who {
        Requester::User(u) => Some(u.user_id),
        Requester::RobotFor(u) => Some(u),
        Requester::Robot => None,
    };
    if let Some(u) = person_user
        && !n.own_allowed
        && is_own(&core.db, u, account).await?
    {
        // Разделение обязанностей: свою учётку (пароль, группы, включение) меняет коллега, а не сам оператор.
        // Исключение — согласованный владельцем ресурса запрос доступа: решение уже принял другой человек.
        return Err(ApiError::Forbidden);
    }
    let group = if n.kind.is_group() {
        match n.group_dn.as_deref().map(str::trim).filter(|g| !g.is_empty()) {
            Some(g) => Some(g.to_string()),
            None => return Err(ApiError::bad_request("invalid_operation", "Укажите группу.")),
        }
    } else {
        None
    };
    // Откат: возврат уволенного собран сервером по ходу увольнения; перенос обратно в архивную OU — признак
    // `to_archive` (клиент его не передаёт: обычный перенос в архив запрещён).
    let to_archive = reverts.is_some() && n.params.move_to.as_ref().is_some_and(|m| m.to_archive);
    let mut params = match (n.kind, reverts) {
        (Kind::Reinstate, Some(_)) => Params { reinstate: n.params.reinstate, ..Default::default() },
        _ => normalize(&core.db, n.kind, n.params).await?,
    };
    if to_archive && let Some(m) = params.move_to.as_mut() {
        m.to_archive = true;
    }
    if matches!(n.kind, Kind::Move | Kind::Offboard | Kind::Reinstate) {
        if n.kind == Kind::Offboard && s.archive_ou.is_empty() {
            return Err(crate::offboard::no_archive());
        }
        // Право и область — по DN из каталога портала, до чтения AD.
        authorize(&grants, &s, n.kind, &dn, None, &params)?;
        params = crate::offboard::prepare(core, &s, n.kind, account, &dn, params, n.ticket_id).await?;
    }
    authorize(&grants, &s, n.kind, &dn, group.as_deref(), &params)?;
    if changes_account(n.kind) && is_service(&core.db, account, &dn).await? {
        return Err(ApiError::bad_request("service_account", SERVICE_ACCOUNT));
    }
    let (requested_by, robot, on_behalf_of) = match who {
        Requester::User(u) => (Some(u.user_id), false, None),
        Requester::Robot => (None, true, None),
        Requester::RobotFor(u) => (None, true, Some(u)),
    };
    let params_json = matches!(n.kind, Kind::Update | Kind::SetFlags | Kind::Move | Kind::Offboard | Kind::Reinstate)
        .then(|| serde_json::to_value(&params))
        .transpose()
        .map_err(ApiError::internal)?;
    // Увольнение — всегда через согласование вторым человеком (ADR-0007, этап 4).
    let approval = n.kind == Kind::Offboard;
    if approval {
        crate::offboard::check_approvers(core, person_user, account).await?;
    }

    let mut tx = core.db.begin().await?;
    crate::revert::lock_original(&mut tx, reverts).await?;
    let id: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO directory_operations (idempotency_key, kind, account_id, target_dn, group_dn, ticket_id,
                                           checklist_item_id, basis, requested_by, params, robot, on_behalf_of,
                                           status, approval, for_person_id, reverts)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12,
                 CASE WHEN $13 THEN 'approval' ELSE 'queued' END, CASE WHEN $13 THEN 'pending' END,
                 CASE WHEN $13 THEN (SELECT id FROM persons WHERE ad_account_id = $3 LIMIT 1) END, $14)
         ON CONFLICT (idempotency_key) DO NOTHING RETURNING id",
    )
    .bind(key)
    .bind(n.kind.code())
    .bind(account)
    .bind(&dn)
    .bind(&group)
    .bind(n.ticket_id)
    .bind(n.checklist_item_id)
    .bind(basis)
    .bind(requested_by)
    .bind(&params_json)
    .bind(robot)
    .bind(on_behalf_of)
    .bind(approval)
    .bind(reverts.map(|o| o.id))
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::offboard::map_active)?;
    let Some(id) = id else {
        // Тот же ключ успели занять параллельным запросом.
        tx.rollback().await?;
        return existing(core, who, key).await?.ok_or(ApiError::Forbidden);
    };
    if approval {
        crate::offboard::requested(&mut tx, id, person_user, account, &params, basis).await?;
        tx.commit().await?;
        return view(&core.db, id).await;
    }
    pult_jobs::enqueue(
        &mut *tx,
        &NewJob::new(JOB, json!({"operation": id})).idempotency_key(format!("directory:{id}")),
    )
    .await
    .map_err(ApiError::internal)?;
    tx.commit().await?;
    view(&core.db, id).await
}

/// Учётка AD — самого пользователя Pult.
pub(crate) async fn is_own(db: &sqlx::PgPool, user: Uuid, account: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE id = $1 AND ad_account_id = $2)")
        .bind(user)
        .bind(account)
        .fetch_one(db)
        .await
}

/// Операция с этим ключом: своя — вернуть, чужая — отказ (ключ не открывает чужие операции).
pub(crate) async fn existing(core: &Core, who: Requester<'_>, key: &str) -> ApiResult<Option<OperationView>> {
    let row: Option<(Uuid, Option<Uuid>, bool)> =
        sqlx::query_as("SELECT id, requested_by, robot FROM directory_operations WHERE idempotency_key = $1")
            .bind(key)
            .fetch_optional(&core.db)
            .await?;
    let Some((id, by, robot)) = row else { return Ok(None) };
    let own = match who {
        Requester::User(u) => by == Some(u.user_id),
        Requester::Robot | Requester::RobotFor(_) => robot,
    };
    if own { Ok(Some(view(&core.db, id).await?)) } else { Err(ApiError::Forbidden) }
}

/// Итог задачи. `fresh` — операция завершилась именно сейчас (комментарий в заявку пишется один раз).
#[derive(Debug, Clone)]
pub struct Finished {
    pub view: OperationView,
    pub fresh: bool,
}

struct Claimed {
    kind: Kind,
    account: Uuid,
    dn: String,
    group: Option<String>,
    params: Params,
    requested_by: Option<Uuid>,
    robot: bool,
    on_behalf_of: Option<Uuid>,
    basis: String,
    ticket_number: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct ClaimRow {
    status: String,
    kind: String,
    account_id: Option<Uuid>,
    target_dn: String,
    group_dn: Option<String>,
    params: Option<Value>,
    requested_by: Option<Uuid>,
    robot: bool,
    on_behalf_of: Option<Uuid>,
    basis: String,
    number: Option<i64>,
}

/// Состояние учётки для журнала операций и аудита.
pub(crate) fn state_json(s: &AccountState) -> Value {
    json!({
        "dn": s.dn,
        "enabled": s.is_enabled(),
        "locked": s.is_locked(),
        "must_change_password": s.pwd_last_set == 0,
        "password_never_expires": s.password_never_expires(),
        "account_expires": s.expires().and_then(ts).and_then(|t| t.format(&time::format_description::well_known::Rfc3339).ok()),
        "groups": s.member_of,
        "attributes": s.attributes,
    })
}

fn ts(ft: u64) -> Option<OffsetDateTime> {
    filetime_to_unix(ft).and_then(|s| OffsetDateTime::from_unix_timestamp(s).ok())
}

/// Сколько дней хранится временный пароль учётки, созданной роботом: пункт «Выдать ПК и пароль» бывает
/// в день выхода сотрудника, через одну-две недели после заявки.
pub const ROBOT_SECRET_DAYS: i32 = 14;

/// Неполученные временные пароли не хранятся дольше суток, пароли учёток робота — [`ROBOT_SECRET_DAYS`]
/// (вызывается и по расписанию).
pub async fn prune_secrets(db: &sqlx::PgPool) -> Result<u64, sqlx::Error> {
    // Пароль учётки, созданной роботом по сценарию, ждёт пункта «Выдать ПК и пароль» до выхода сотрудника —
    // хранится ROBOT_SECRET_DAYS; остальные — сутки.
    Ok(sqlx::query(
        "UPDATE directory_operations
            SET secret = CASE WHEN finished_at < now() - CASE WHEN robot AND kind = 'user.create'
                                                              THEN make_interval(days => $1) ELSE interval '1 day' END
                              THEN NULL ELSE secret END,
                create_secret = CASE WHEN finished_at < now() - interval '1 day' THEN NULL ELSE create_secret END
          WHERE (secret IS NOT NULL
                 AND finished_at < now() - CASE WHEN robot AND kind = 'user.create'
                                                THEN make_interval(days => $1) ELSE interval '1 day' END)
             OR (create_secret IS NOT NULL AND finished_at < now() - interval '1 day')",
    )
    .bind(ROBOT_SECRET_DAYS)
    .execute(db)
    .await?
    .rows_affected())
}

impl OperationView {
    /// Тексты (ошибка, основание) — на языке запроса.
    pub fn localized(mut self) -> Self {
        self.error = self.error.map(|e| pult_core::l10n::tr(&e).into_owned());
        self.basis = pult_core::l10n::tr(&self.basis).into_owned();
        if self.robot {
            self.requested_by_name = Some(pult_core::l10n::tr("Робот").into_owned());
        }
        self
    }
}

/// Сколько операция может быть «выполняется», пока вторая доставка задачи не сочтёт её прерванной: аренда
/// фоновой задачи (300 с). Раньше прошлое выполнение могло ещё идти — его итог терять нельзя.
pub(crate) const RUNNING_TIMEOUT_SECS: f64 = 300.0;

/// Операция «выполняется» дольше тайм-аута (или не запомнено, когда её взяли): прошлое выполнение оборвалось.
pub(crate) async fn running_expired(db: &sqlx::PgPool, op: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT coalesce(started_at <= now() - make_interval(secs => $2), true) FROM directory_operations WHERE id = $1",
    )
    .bind(op)
    .bind(RUNNING_TIMEOUT_SECS)
    .fetch_one(db)
    .await
}

/// Вторая доставка застала операцию «выполняется» до тайм-аута: не трогать — задача повторится позже и
/// увидит итог настоящего выполнения. На последней попытке — оставить как есть.
pub(crate) async fn still_running(core: &Core, op: Uuid, last_attempt: bool) -> ApiResult<Finished> {
    if last_attempt {
        tracing::warn!(operation = %op, "операция каталога всё ещё выполняется: повторная доставка пропущена");
        return Ok(Finished { view: view(&core.db, op).await?, fresh: false });
    }
    Err(ApiError::Unavailable {
        code: "operation_running", message: "Операция ещё выполняется.".into()
    })
}

/// Выполнить операцию (фоновая задача `directory.operation`). `last_attempt` — попыток задачи больше не
/// будет: тогда нет связи с контроллерами — уже итог «не выполнена», а не возврат в очередь (иначе операция
/// осталась бы «в очереди» навсегда, и повторить её было бы нельзя).
pub async fn execute(core: &Core, op: Uuid, last_attempt: bool) -> ApiResult<Finished> {
    prune_secrets(&core.db).await?;
    let mut tx = core.db.begin().await?;
    let row: Option<ClaimRow> = sqlx::query_as(
        "SELECT o.status, o.kind, o.account_id, o.target_dn, o.group_dn, o.params, o.requested_by, o.robot, o.on_behalf_of,
                o.basis, t.number
           FROM directory_operations o LEFT JOIN tickets t ON t.id = o.ticket_id
          WHERE o.id = $1 FOR UPDATE OF o",
    )
    .bind(op)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(ClaimRow {
        status,
        kind,
        account_id: account,
        target_dn: dn,
        group_dn: group,
        params,
        requested_by,
        robot,
        on_behalf_of,
        basis,
        number: ticket_number,
    }) = row
    else {
        return Err(ApiError::NotFound);
    };
    let kind = Kind::parse(&kind).ok_or_else(|| ApiError::internal(format!("неизвестная операция {kind}")))?;
    if matches!(status.as_str(), "done" | "failed" | "approval") {
        // Повторная доставка задачи: операция уже выполнена (или ещё ждёт согласования) — ничего не делаем.
        tx.commit().await?;
        return Ok(Finished { view: view(&core.db, op).await?, fresh: false });
    }
    if kind == Kind::Create {
        tx.commit().await?;
        return crate::create::execute(core, op, last_attempt).await;
    }
    if kind.is_group_object() {
        tx.commit().await?;
        return crate::group_ops::execute(core, op, last_attempt).await;
    }
    if matches!(kind, Kind::Move | Kind::Offboard | Kind::Reinstate) {
        tx.commit().await?;
        return crate::offboard::execute(core, op, last_attempt).await;
    }
    let account = account.ok_or_else(|| ApiError::internal("у операции нет учётки"))?;
    let params: Params = match params {
        Some(v) => serde_json::from_value(v).map_err(ApiError::internal)?,
        None => Params::default(),
    };
    let c = Claimed { kind, account, dn, group, params, requested_by, robot, on_behalf_of, basis, ticket_number };
    if status == "running" && kind == Kind::ResetPassword {
        tx.commit().await?;
        if !running_expired(&core.db, op).await? {
            return still_running(core, op, last_attempt).await;
        }
        // Прошлая попытка оборвалась на середине: пароль мог смениться, второй раз не сбрасываем.
        let msg = "Выполнение прервалось: пароль мог измениться. Проверьте учётку и запросите сброс заново.";
        return finish(core, op, &c, Err(msg.to_string()), None, None).await;
    }
    sqlx::query("UPDATE directory_operations SET status = 'running', started_at = now() WHERE id = $1")
        .bind(op)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    match perform(core, &c).await {
        Ok((applied, secret)) => finish(core, op, &c, Ok(applied), secret, None).await,
        Err(Perform::Retry(e)) if last_attempt => {
            tracing::warn!(operation = %op, error = %e, "операция каталога: попытки исчерпаны");
            let msg = "Нет связи с контроллерами домена: попытки исчерпаны. Запросите операцию заново.";
            finish(core, op, &c, Err(msg.to_string()), None, Some(e.to_string())).await
        }
        Err(Perform::Retry(e)) => {
            // Нет связи с контроллерами: вернуть в очередь, задача повторится.
            sqlx::query("UPDATE directory_operations SET status = 'queued' WHERE id = $1")
                .bind(op)
                .execute(&core.db)
                .await?;
            Err(e)
        }
        Err(Perform::Failed(msg)) => finish(core, op, &c, Err(msg), None, None).await,
        Err(Perform::FailedAd { msg, detail }) => finish(core, op, &c, Err(msg), None, Some(detail)).await,
    }
}

enum Perform {
    Retry(ApiError),
    Failed(String),
    /// Ошибка AD: текст для операции (его видит каждый, кто видит операцию) и диагностика — только в аудит.
    FailedAd {
        msg: String,
        detail: String,
    },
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

/// Проверить права, записать, прочитать. Пароль (для сброса) — зашифрованный, для показа запросившему.
async fn perform(core: &Core, c: &Claimed) -> Result<(pult_ad::Applied, Option<Vec<u8>>), Perform> {
    // Права проверяются снова: между запросом и выполнением их могли отозвать (или отключить пользователя);
    // у робота — снять разрешение с роли «Робот».
    let grants = match c.requested_by {
        // Робот сценария — в пределах прав того, за кого действует (их тоже могли отозвать).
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
    };
    let s: DirectorySettings = settings::load(&core.db).await?;
    if authorize(&grants, &s, c.kind, &c.dn, c.group.as_deref(), &c.params).is_err() {
        return Err(Perform::Failed(
            "У запросившего больше нет права на эту операцию или учётка вне разрешённой области.".into(),
        ));
    }
    let Some(dom) = domain::current(&core.db).await? else {
        return Err(Perform::Failed("Домен AD не настроен.".into()));
    };
    let Some((writer_dn, sealed)) = writer(&core.db, dom.id).await? else {
        return Err(Perform::Failed("Учётка записи в AD не настроена.".into()));
    };
    // Служебную учётку могли назначить после запроса.
    if changes_account(c.kind) && is_service(&core.db, c.account, &c.dn).await? {
        return Err(Perform::Failed(SERVICE_ACCOUNT.into()));
    }
    let mut cfg = dom.to_config(core)?;
    cfg.bind_dn = writer_dn;
    cfg.bind_password = core.secrets.decrypt(&sealed).map_err(ApiError::internal)?;
    let pool = DcPool::new(cfg)
        .map_err(|e| Perform::FailedAd { msg: crate::group_ops::public_error(&e), detail: e.to_string() })?;
    let password = match c.kind {
        Kind::ResetPassword => Some(temp_password()?),
        _ => None,
    };
    let change = match (c.kind, &password) {
        (Kind::AddMember, _) => Change::AddToGroup { group_dn: c.group.as_deref().unwrap_or_default() },
        (Kind::RemoveMember, _) => Change::RemoveFromGroup { group_dn: c.group.as_deref().unwrap_or_default() },
        (Kind::Update, _) => Change::SetAttributes(&c.params.attributes),
        (Kind::SetFlags, _) => Change::SetFlags(c.params.flags.unwrap_or_default().to_flags()),
        (Kind::Unlock, _) => Change::Unlock,
        (Kind::Enable, _) => Change::SetEnabled(true),
        (Kind::Disable, _) => Change::SetEnabled(false),
        (Kind::ResetPassword, Some(p)) => Change::SetPassword { password: p, must_change: true },
        (Kind::ResetPassword, None) => return Err(Perform::Failed("нет пароля".into())),
        (
            Kind::Create
            | Kind::GroupCreate
            | Kind::GroupUpdate
            | Kind::GroupDelete
            | Kind::Move
            | Kind::Offboard
            | Kind::Reinstate,
            _,
        ) => {
            return Err(Perform::Failed("нет учётки".into()));
        }
    };
    match pool.apply(&c.dn, change).await {
        Ok(a) => {
            let secret = match &password {
                Some(p) => Some(core.secrets.encrypt(p).map_err(ApiError::internal)?),
                None => None,
            };
            Ok((a, secret))
        }
        Err(e @ AdError::Unavailable(_)) => {
            Err(Perform::Retry(ApiError::Unavailable { code: "ad_unavailable", message: e.to_string() }))
        }
        Err(e) => Err(Perform::FailedAd { msg: crate::group_ops::public_error(&e), detail: e.to_string() }),
    }
}

/// Записать итог: состояние до/после, проверку, аудит, состояние учётки в `ad_accounts`.
async fn finish(
    core: &Core,
    op: Uuid,
    c: &Claimed,
    result: Result<pult_ad::Applied, String>,
    secret: Option<Vec<u8>>,
    error_detail: Option<String>,
) -> ApiResult<Finished> {
    let (before, after, changed, verified, error, controller) = match &result {
        Ok(a) => {
            let ok = match c.kind {
                Kind::AddMember => c.group.as_deref().is_some_and(|g| a.after.in_group(g)),
                Kind::RemoveMember => c.group.as_deref().is_some_and(|g| !a.after.in_group(g)),
                Kind::Update => c.params.attributes_hold(&a.after),
                Kind::SetFlags => c.params.flags.is_some_and(|f| f.holds(&a.after)),
                Kind::Unlock => !a.after.is_locked(),
                Kind::Enable => a.after.is_enabled(),
                Kind::Disable => !a.after.is_enabled(),
                Kind::ResetPassword => a.after.pwd_last_set == 0,
                Kind::Create
                | Kind::GroupCreate
                | Kind::GroupUpdate
                | Kind::GroupDelete
                | Kind::Move
                | Kind::Offboard
                | Kind::Reinstate => false,
            };
            let err = (!ok).then(|| "Повторное чтение из AD не подтвердило изменение.".to_string());
            (
                Some(state_json(&a.before)),
                Some(state_json(&a.after)),
                Some(a.changed),
                Some(ok),
                err,
                Some(a.controller.clone()),
            )
        }
        Err(msg) => (None, None, None, None, Some(msg.clone()), None),
    };
    let status = if verified == Some(true) { "done" } else { "failed" };
    // Пароль, который не подтвердился, не показываем.
    let secret = secret.filter(|_| status == "done");
    let mut tx = core.db.begin().await?;
    // Итог пишется один раз: если операцию уже завершил другой исполнитель (задача пережила аренду), его
    // «до» и аудит не затираем вторым прогоном, который увидел бы «уже так».
    let updated = sqlx::query(
        "UPDATE directory_operations SET status = $2, before = $3, after = $4, changed = $5, verified = $6, error = $7,
                secret = $8, finished_at = now() WHERE id = $1 AND status IN ('queued', 'running')",
    )
    .bind(op)
    .bind(status)
    .bind(&before)
    .bind(&after)
    .bind(changed)
    .bind(verified)
    .bind(&error)
    .bind(&secret)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated == 0 {
        tx.rollback().await?;
        return Ok(Finished { view: view(&core.db, op).await?, fresh: false });
    }
    if let Ok(a) = &result {
        store_state(&mut *tx, c.account, &a.after).await?;
        // Состав группы в зеркале — сразу, не дожидаясь открытия группы.
        if verified == Some(true)
            && let Some(g) = &c.group
            && a.changed
        {
            crate::group_mirror::member_changed(&mut tx, g, &a.after.dn, c.kind == Kind::AddMember).await?;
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
            "group": c.group,
            "params": (c.params != Params::default()).then_some(&c.params),
            "before": before,
            "after": after,
            "changed": changed,
            "verified": verified,
            "controller": controller,
            "error": error,
            "error_detail": error_detail,
        })),
    )
    .await?;
    tx.commit().await?;
    Ok(Finished { view: view(&core.db, op).await?, fresh: true })
}

/// Учётка в AD прямо сейчас: для проверки перед записью. В справочник не пишется — отключение и включение
/// должна увидеть синхронизация.
#[derive(Debug, Clone, Copy)]
pub struct LiveAccount {
    pub enabled: bool,
    pub expires_at: Option<OffsetDateTime>,
    pub last_logon: Option<OffsetDateTime>,
}

/// Прочитать учётку из AD по `objectGUID`. Нет такой — `None`; нет связи — ошибка, а не ответ.
pub async fn live_account(core: &Core, account: Uuid) -> ApiResult<Option<LiveAccount>> {
    let Some(dom) = domain::current(&core.db).await? else {
        return Err(ApiError::bad_request("ad_not_configured", "Домен AD не настроен."));
    };
    let guid: String = sqlx::query_scalar("SELECT object_guid::text FROM ad_accounts WHERE id = $1")
        .bind(account)
        .fetch_one(&core.db)
        .await?;
    let pool = DcPool::new(dom.to_config(core)?).map_err(ApiError::internal)?;
    let unavailable = |e: AdError| ApiError::Unavailable { code: "ad_unavailable", message: e.to_string() };
    let Some(l) = pool.account_by_guid(&guid).await.map_err(unavailable)? else { return Ok(None) };
    let st = pool.account_state(&l.dn).await.map_err(unavailable)?;
    Ok(st.map(|s| LiveAccount {
        enabled: s.is_enabled(),
        expires_at: s.expires().and_then(ts),
        last_logon: ts(s.last_logon),
    }))
}

pub(crate) async fn store_state(
    ex: impl sqlx::PgExecutor<'_>,
    account: Uuid,
    s: &AccountState,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE ad_accounts SET user_account_control = $2, is_enabled = $3, lockout_time = $4, pwd_last_set = $5,
                last_logon = greatest(last_logon, $6), state_read_at = now(),
                account_expires_at = $7, is_protected = $8,
                enabled_at = CASE WHEN $3 AND NOT is_enabled THEN now() ELSE enabled_at END,
                disabled_at = CASE WHEN $3 THEN NULL WHEN is_enabled THEN now() ELSE disabled_at END
          WHERE id = $1",
    )
    .bind(account)
    .bind(i32::try_from(s.user_account_control).unwrap_or(i32::MAX))
    .bind(s.is_enabled())
    .bind(ts(s.lockout_time))
    .bind(ts(s.pwd_last_set))
    .bind(ts(s.last_logon))
    .bind(s.expires().and_then(ts))
    .bind(s.protected)
    .execute(ex)
    .await?;
    Ok(())
}

/// Временный пароль: 16 символов, все четыре класса символов (требования сложности AD), без похожих букв.
pub(crate) fn temp_password() -> ApiResult<Secret> {
    use ring::rand::{SecureRandom, SystemRandom};
    const SETS: [&[u8]; 4] = [b"ABCDEFGHJKLMNPQRSTUVWXYZ", b"abcdefghijkmnopqrstuvwxyz", b"23456789", b"!#%+-=?@"];
    let rng = SystemRandom::new();
    // Без смещения: байты за пределами кратного `n` отбрасываются.
    let pick = |n: usize| -> ApiResult<usize> {
        loop {
            let mut b = [0u8; 1];
            rng.fill(&mut b).map_err(|_| ApiError::internal("нет источника случайных чисел"))?;
            let limit = 256 - 256 % n;
            if usize::from(b[0]) < limit {
                return Ok(usize::from(b[0]) % n);
            }
        }
    };
    let all = SETS.concat();
    let mut out = Vec::with_capacity(16);
    for set in SETS {
        out.push(set[pick(set.len())?]);
    }
    while out.len() < 16 {
        out.push(all[pick(all.len())?]);
    }
    for i in (1..out.len()).rev() {
        let j = pick(i + 1)?;
        out.swap(i, j);
    }
    Ok(Secret::new(String::from_utf8(out).map_err(ApiError::internal)?))
}

/// Показать временный пароль запросившему — один раз; потом он стирается.
pub async fn reveal(core: &Core, who: &CurrentUser, op: Uuid) -> ApiResult<Secret> {
    let mut tx = core.db.begin().await?;
    let row: Option<(Option<Uuid>, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT requested_by, secret FROM directory_operations
          WHERE id = $1 AND (finished_at IS NULL OR finished_at >= now() - interval '1 day') FOR UPDATE",
    )
    .bind(op)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((by, secret)) = row else { return Err(ApiError::NotFound) };
    if by != Some(who.user_id) {
        return Err(ApiError::Forbidden);
    }
    let Some(secret) = secret else { return Err(ApiError::Gone) };
    let password = core.secrets.decrypt(&secret).map_err(ApiError::internal)?;
    sqlx::query("UPDATE directory_operations SET secret = NULL, secret_shown_at = now() WHERE id = $1")
        .bind(op)
        .execute(&mut *tx)
        .await?;
    audit::record(
        &mut *tx,
        &who.actor,
        Entry::new("directory.password.shown", Source::Portal).object("directory_operation", op),
    )
    .await?;
    tx.commit().await?;
    Ok(password)
}

/// Временный пароль учётки, созданной роботом сценария, — один раз, исполнителю пункта «Выдать ПК и пароль»
/// (кто это — проверяет вызывающий). Потом он стирается.
pub async fn reveal_robot(
    core: &Core,
    actor: &pult_core::audit::Actor,
    op: Uuid,
    details: serde_json::Value,
) -> ApiResult<Secret> {
    let mut tx = core.db.begin().await?;
    let row: Option<(bool, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT robot, secret FROM directory_operations
          WHERE id = $1 AND (finished_at IS NULL OR finished_at >= now() - make_interval(days => $2)) FOR UPDATE",
    )
    .bind(op)
    .bind(ROBOT_SECRET_DAYS)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((robot, secret)) = row else { return Err(ApiError::NotFound) };
    if !robot {
        return Err(ApiError::Forbidden);
    }
    let Some(secret) = secret else { return Err(ApiError::Gone) };
    let password = core.secrets.decrypt(&secret).map_err(ApiError::internal)?;
    sqlx::query("UPDATE directory_operations SET secret = NULL, secret_shown_at = now() WHERE id = $1")
        .bind(op)
        .execute(&mut *tx)
        .await?;
    audit::record(
        &mut *tx,
        actor,
        Entry::new("directory.password.shown", Source::Portal).object("directory_operation", op).details({
            let mut d = json!({"robot": true});
            if let (Some(m), serde_json::Value::Object(extra)) = (d.as_object_mut(), details) {
                m.extend(extra);
            }
            d
        }),
    )
    .await?;
    tx.commit().await?;
    Ok(password)
}

/// Состояние учётки AD сотрудника — для карточки заявителя.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AccountView {
    pub account_id: Uuid,
    pub login: String,
    pub dn: String,
    pub enabled: bool,
    pub locked: bool,
    /// Сменить пароль при следующем входе.
    pub must_change_password: bool,
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub password_last_set_at: Option<OffsetDateTime>,
    /// Когда истекает пароль; `None` — не истекает (или сменить при входе).
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub password_expires_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_logon_at: Option<OffsetDateTime>,
    /// Прямые группы (DN).
    pub groups: Vec<String>,
    pub password_never_expires: bool,
    /// Срок действия учётки; `None` — бессрочно.
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub account_expires_at: Option<OffsetDateTime>,
    /// Заполненные атрибуты из белого списка (`displayName`, `title`…).
    pub attributes: BTreeMap<String, String>,
    /// Атрибуты, которые разрешено править (настройки).
    pub editable_attributes: Vec<String>,
    /// Группы учётки, из которых её можно убрать (разрешённые).
    pub removable_groups: Vec<String>,
    /// Разрешённые группы, в которых учётки ещё нет.
    pub addable_groups: Vec<String>,
    /// Учётка в архивной OU (уволена): только чтение и возврат переносом.
    pub archived: bool,
    /// Куда можно перенести (`user.move`): OU области записи и OU для создания — кроме текущей. Архивная OU — не
    /// цель переноса (туда переносит увольнение); из архива переносит право `directory.user.restore`.
    pub move_targets: Vec<String>,
    /// Увольнение доступно: задана архивная OU и учётка в области записи.
    pub can_offboard: bool,
}

pub async fn account_state(core: &Core, ad: &AdHandle, person: Uuid) -> ApiResult<AccountView> {
    let row: Option<(Uuid, String, String)> = sqlx::query_as(
        "SELECT a.id, a.dn, a.sam_account_name FROM persons p JOIN ad_accounts a ON a.id = p.ad_account_id WHERE p.id = $1",
    )
    .bind(person)
    .fetch_optional(&core.db)
    .await?;
    let Some((account, dn, login)) = row else {
        return Err(ApiError::bad_request("no_account", "У сотрудника нет учётки AD."));
    };
    let Some((_, pool)) = ad.pool(core).await? else {
        return Err(ApiError::bad_request("ad_not_configured", "Домен AD не настроен."));
    };
    let unavailable = |e: AdError| ApiError::Unavailable { code: "ad_unavailable", message: e.to_string() };
    let Some(st) = pool.account_state(&dn).await.map_err(unavailable)? else {
        return Err(ApiError::bad_request("no_account", "Учётки нет в AD."));
    };
    let max_age = pool.max_password_age().await.ok().flatten();
    store_state(&core.db, account, &st).await?;
    let s: DirectorySettings = settings::load(&core.db).await?;
    let in_zone = s.user_allowed(&st.dn);
    let removable_groups =
        if in_zone { st.member_of.iter().filter(|g| s.group_allowed(g)).cloned().collect() } else { Vec::new() };
    let addable_groups = if in_zone {
        // Явно разрешённые группы и группы из OU групп (зеркало; привилегированные — нет).
        let mut out: Vec<String> = s.groups.iter().filter(|g| !st.in_group(g)).cloned().collect();
        for g in crate::group_mirror::zone_groups(&core.db, &s).await? {
            if !st.in_group(&g) && !out.iter().any(|x| pult_ad::dn::same_dn(x, &g)) {
                out.push(g);
            }
        }
        out
    } else {
        Vec::new()
    };
    let archived = s.in_archive(&st.dn);
    let move_targets = if s.move_source_allowed(&st.dn) {
        let parent = pult_ad::relocate::split_rdn(&st.dn).map(|(_, p)| p.to_string()).unwrap_or_default();
        let mut out: Vec<String> = Vec::new();
        for ou in s.user_ous.iter().chain(&s.create_ous) {
            if !ou.is_empty()
                && s.move_target_allowed(ou)
                && !pult_ad::dn::same_dn(ou, &parent)
                && !out.iter().any(|x| pult_ad::dn::same_dn(x, ou))
            {
                out.push(ou.clone());
            }
        }
        out
    } else {
        Vec::new()
    };
    let can_offboard = in_zone && !s.archive_ou.is_empty();
    let set = ts(st.pwd_last_set);
    let expires = match (set, max_age) {
        (Some(set), Some(age)) if st.user_account_control & pult_ad::write::UAC_DONT_EXPIRE_PASSWORD == 0 => {
            Some(set + time::Duration::seconds(age))
        }
        _ => None,
    };
    sqlx::query("UPDATE ad_accounts SET password_expires_at = $2 WHERE id = $1")
        .bind(account)
        .bind(expires)
        .execute(&core.db)
        .await?;
    Ok(AccountView {
        account_id: account,
        login,
        dn: st.dn.clone(),
        enabled: st.is_enabled(),
        locked: st.is_locked(),
        must_change_password: st.pwd_last_set == 0,
        password_last_set_at: set,
        password_expires_at: expires,
        last_logon_at: ts(st.last_logon),
        password_never_expires: st.password_never_expires(),
        account_expires_at: st.expires().and_then(ts),
        editable_attributes: if in_zone { s.attributes } else { Vec::new() },
        removable_groups,
        addable_groups,
        attributes: st.attributes,
        groups: st.member_of,
        archived,
        move_targets,
        can_offboard,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grants(perms: &[&str]) -> Grants {
        Grants { roles: Default::default(), permissions: perms.iter().map(|p| (*p).to_string()).collect() }
    }

    #[test]
    fn service_account_by_any_name() {
        let dn = "CN=Pult Writer,OU=Service,DC=corp,DC=local";
        let upn = Some("pult-writer@corp.local");
        for bind in [
            "cn=pult writer, ou=Service, dc=corp, dc=local",
            "PULT-WRITER@corp.local",
            "CORP\\pult-writer",
            "pult-writer",
            "pult-writer@CORP",
        ] {
            assert!(names_account(bind, dn, upn, "pult-writer"), "{bind}");
        }
        // UPN учётки не задан — по имени до «@».
        assert!(names_account("pult-writer@corp.local", dn, None, "pult-writer"));
        for bind in ["", "CN=Other,OU=Service,DC=corp,DC=local", "CORP\\other", "other@corp.local", "pult"] {
            assert!(!names_account(bind, dn, upn, "pult-writer"), "{bind}");
        }
        assert!(changes_account(Kind::Update) && changes_account(Kind::AddMember) && changes_account(Kind::Disable));
        assert!(changes_account(Kind::ResetPassword) && changes_account(Kind::Offboard) && changes_account(Kind::Move));
        assert!(
            changes_account(Kind::SetFlags) && changes_account(Kind::Enable) && changes_account(Kind::RemoveMember)
        );
        assert!(!changes_account(Kind::Unlock) && !changes_account(Kind::Create));
    }

    #[test]
    fn permission_and_zone() {
        let s = DirectorySettings {
            user_ous: vec!["OU=Users,DC=x".into()],
            groups: vec!["CN=Buh,OU=Groups,DC=x".into()],
            require_ticket: false,
            attributes: vec!["title".into()],
            ..Default::default()
        };
        let p = Params::default();
        let user = "CN=Ivan,OU=Users,DC=x";
        let g = grants(&["directory.user.unlock", "directory.group.add_member"]);
        assert!(authorize(&g, &s, Kind::Unlock, user, None, &p).is_ok());
        assert!(authorize(&g, &s, Kind::Unlock, "CN=Adm,OU=Admins,DC=x", None, &p).is_err(), "вне OU");
        assert!(authorize(&g, &s, Kind::Enable, user, None, &p).is_err(), "нет разрешения");
        assert!(authorize(&g, &s, Kind::AddMember, user, Some("cn=buh,ou=groups,dc=x"), &p).is_ok());
        assert!(authorize(&g, &s, Kind::AddMember, user, Some("CN=Domain Admins,DC=x"), &p).is_err(), "чужая группа");
        assert!(authorize(&g, &s, Kind::AddMember, user, None, &p).is_err());
        assert!(
            authorize(&g, &s, Kind::AddMember, "CN=svc-backup,OU=Service,DC=x", Some("CN=Buh,OU=Groups,DC=x"), &p)
                .is_err(),
            "в группу — только учётку из разрешённых OU"
        );
        assert!(authorize(&grants(&[]), &DirectorySettings::default(), Kind::Unlock, user, None, &p).is_err());
        // Убрать из группы — та же область, что добавить.
        let g = grants(&["directory.group.remove_member", "directory.user.edit", "directory.user.flags"]);
        assert!(authorize(&g, &s, Kind::RemoveMember, user, Some("CN=Buh,OU=Groups,DC=x"), &p).is_ok());
        assert!(authorize(&g, &s, Kind::RemoveMember, user, Some("CN=Domain Admins,DC=x"), &p).is_err());
        assert!(
            authorize(&g, &s, Kind::AddMember, user, Some("CN=Buh,OU=Groups,DC=x"), &p).is_err(),
            "нет права добавлять"
        );
        // Правка — только разрешённые атрибуты и не пустая.
        let title =
            Params { attributes: BTreeMap::from([("title".into(), "Инженер".into())]), ..Default::default() };
        let dept = Params { attributes: BTreeMap::from([("department".into(), "ИТ".into())]), ..Default::default() };
        assert!(authorize(&g, &s, Kind::Update, user, None, &title).is_ok());
        assert!(authorize(&g, &s, Kind::Update, user, None, &dept).is_err(), "отдел не разрешён в настройках");
        assert!(authorize(&g, &s, Kind::Update, user, None, &p).is_err(), "пустая правка");
        assert!(authorize(&g, &s, Kind::Update, "CN=Adm,OU=Admins,DC=x", None, &title).is_err());
        assert!(authorize(&g, &s, Kind::SetFlags, user, None, &p).is_ok());
        assert!(authorize(&g, &s, Kind::SetFlags, "CN=Adm,OU=Admins,DC=x", None, &p).is_err());
    }

    #[test]
    fn temp_passwords_are_complex_and_different() {
        let a = temp_password().unwrap();
        let b = temp_password().unwrap();
        assert_ne!(a.expose(), b.expose());
        let p = a.expose();
        assert_eq!(p.chars().count(), 16);
        assert!(p.chars().any(|c| c.is_ascii_uppercase()) && p.chars().any(|c| c.is_ascii_lowercase()));
        assert!(p.chars().any(|c| c.is_ascii_digit()) && p.chars().any(|c| "!#%+-=?@".contains(c)));
    }

    #[test]
    fn flags_and_expiry() {
        let at = OffsetDateTime::from_unix_timestamp(1_767_225_600).unwrap();
        assert_eq!(to_filetime(at), 134_116_992_000_000_000);
        let f = FlagsInput { account_expires: Some(Expiry { at: Some(at) }), ..Default::default() };
        assert_eq!(f.to_flags().account_expires, Some(134_116_992_000_000_000));
        let never = FlagsInput { account_expires: Some(Expiry { at: None }), ..Default::default() };
        assert_eq!(never.to_flags().account_expires, Some(0));
        assert!(FlagsInput::default().is_empty());
        let v: Params = serde_json::from_value(json!({"flags": {"account_expires": {"at": null}}})).unwrap();
        assert_eq!(v.flags, Some(never));
        assert_eq!(serde_json::to_value(Params::default()).unwrap(), json!({}));
    }

    #[test]
    fn kinds_round_trip() {
        for k in Kind::ALL {
            assert_eq!(Kind::parse(k.code()), Some(k));
            assert!(k.permission().code.starts_with("directory."));
        }
    }
}
