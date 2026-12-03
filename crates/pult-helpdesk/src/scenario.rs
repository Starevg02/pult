//! Сценарии робота исполнения (ADR-0008, этап Р2): «сценарий → шаги».
//!
//! - Сценарий — фиксированный набор шагов без кода ([`StepKind`]): операции AD (создать учётку по профилю,
//!   включить, отключить, срок действия, атрибуты, группы), выдать и забрать доступ (механизм Р1), согласование,
//!   пункт чек-листа, уведомление, ожидание даты, проверка ПК по инвентаризации, решение заявки. Параметры —
//!   поля заявки, поля формы каталога услуг или константы; типы проверяются при сохранении ([`validate`]).
//! - Запуск (вручную, шаблоном заявки, формой каталога услуг, правилом) закрепляет версию шагов.
//! - Робот действует от имени человека: запустившего вручную, автора версии (автозапуск) или нажавшего
//!   «Продолжить» — в пределах пересечения прав роли «Робот» и прав этого человека; область и согласования —
//!   те же, что у людей.
//! - Каждый шаг — своя задача очереди [`STEP_JOB`] со своим ключом (`scenario-step:<шаг>:<попытка>`); шаг
//!   захватывается из `queued` под блокировкой очереди робота, повторная доставка ничего не повторяет.
//!   Ожидания (согласование, пункт чек-листа, дата, операция AD) задачу не держат: шаг продолжает событие или
//!   расписание [`JOB`].
//! - Ошибка останавливает сценарий: инженер видит «что сделано / что нет» и нажимает «Продолжить» (с места
//!   остановки, сделанное не повторяется) или «Отменить сценарий». «Остановить робота» замораживает и очередь
//!   сценариев; лимит шагов в час — общий с выдачей доступа. Шаг больше порога объектов ждёт своего согласования.
//! - Типовые сценарии (Р3: приём, увольнение, перевод, временная учётка) поставляются миграцией с кодом
//!   (`scenarios.code`) и правятся как любые другие. Для них: шаг с условием (`when` — поле формы заполнено),
//!   цель «новая учётка» (`ticket.new_account` — созданная шагом этого запуска), профиль из поля формы (по
//!   названию профиля или подразделения), шаги «Изменить карточку» (`ad.update`), «Сменить профиль»
//!   (`ad.change_profile`) и «Принтеры кабинета» (`access.room_printers`).

use crate::{
    access,
    notify::{self, Msg},
    perm,
    robot::{self, RobotSettings, Step},
    tickets::{self, FormField, NewComment, T, Who},
};
use axum::{
    Json,
    extract::{FromRef, Path, State},
    http::{StatusCode, header},
};
use pult_core::{
    ApiError, ApiResult, Core, CurrentUser, Permission,
    audit::{self, Actor, Entry, Source as AuditSource},
    l10n::{self, Lang, tr_to},
    rbac::{self, ROLE_ENGINEER, ROLE_SUPERADMIN},
    settings,
};
use pult_directory::{
    create::{self as dir_create, CreateUserRequest, NewUserInput},
    ops::{self, Expiry, FlagsInput, Kind, NewOperation, Params, Target},
};
use pult_jobs::NewJob;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use std::collections::BTreeMap;
use time::{Date, OffsetDateTime};
use utoipa::ToSchema;
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

/// Разбор очереди сценариев и ожиданий: раз в минуту и сразу после события.
pub const JOB: &str = "helpdesk.scenario";
/// Один шаг сценария (`{"step", "attempt"}`) или проверка итога шага (`{"check"}`).
pub const STEP_JOB: &str = "helpdesk.scenario_step";

pub const MANAGE: Permission = Permission {
    code: "helpdesk.scenario.manage",
    description: "Настраивать сценарии робота: шаги, параметры, запуск шаблоном, формой и правилом",
    default_roles: &[ROLE_SUPERADMIN],
};

pub const RUN: Permission = Permission {
    code: "helpdesk.scenario.run",
    description: "Запускать сценарии робота в заявке, продолжать и отменять их",
    default_roles: &[ROLE_ENGINEER, ROLE_SUPERADMIN],
};

const MAX_STEPS: usize = 50;
/// Групп, ресурсов, атрибутов в одном шаге — не больше.
const MAX_LIST: usize = 50;
/// Ключи операций каталога шагов: `robot:scn:<шаг>:<место>:<попытка>`; место — номер операции, у смены профиля —
/// вид и группа ([`group_slot`]).
const KEY_PREFIX: &str = "robot:scn:";
const BATCH: usize = 50;

// ------------------------------------------------------------------ Шаги и параметры

/// Вид шага. Операции каталога — коды `ad.*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    CreateUser,
    /// Перенос учётки в другую OU (этап 4).
    Move,
    /// Увольнение в AD: отключить, убрать из групп, описание, архивная OU (этап 4; всегда через согласование).
    Offboard,
    Enable,
    Disable,
    AccountExpires,
    SetAttributes,
    /// Карточка учётки при переводе: подразделение, должность, кабинет, руководитель (Р3).
    Update,
    /// Сменить профиль: убрать из групп прежнего профиля, добавить в группы нового (Р3).
    ChangeProfile,
    AddGroups,
    RemoveGroups,
    Grant,
    Revoke,
    /// Принтеры кабинета: ресурсы-группы — выдачей доступа, остальные — пунктом чек-листа инженеру (Р3).
    RoomPrinters,
    Approval,
    Checklist,
    Notify,
    WaitDate,
    Inventory,
    Resolve,
}

/// Тип параметра.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Ty {
    /// Строка.
    Text,
    /// Текст с подстановками `{{ticket.number}}`, `{{field.<ключ>}}`…
    Template,
    /// Сотрудник справочника (идентификатор).
    Person,
    /// Дата `ГГГГ-ММ-ДД`.
    Date,
    /// Целое число (дни).
    Int,
    Bool,
    /// Профиль учётки AD.
    Profile,
    /// Ресурс доступа.
    Resource,
    /// Список ресурсов доступа.
    Resources,
    /// Список DN групп AD.
    Groups,
    /// Атрибут → значение (с подстановками).
    Attributes,
    /// Один из вариантов.
    Choice,
}

#[derive(Debug, Clone, Copy)]
pub struct ParamSpec {
    pub name: &'static str,
    pub ty: Ty,
    pub required: bool,
    pub choices: &'static [&'static str],
}

const fn p(name: &'static str, ty: Ty, required: bool) -> ParamSpec {
    ParamSpec { name, ty, required, choices: &[] }
}

const fn choice(name: &'static str, required: bool, choices: &'static [&'static str]) -> ParamSpec {
    ParamSpec { name, ty: Ty::Choice, required, choices }
}

const PERSON: ParamSpec = p("person", Ty::Person, true);

impl StepKind {
    pub const ALL: [Self; 20] = [
        Self::CreateUser,
        Self::Move,
        Self::Offboard,
        Self::Enable,
        Self::Disable,
        Self::AccountExpires,
        Self::SetAttributes,
        Self::Update,
        Self::ChangeProfile,
        Self::AddGroups,
        Self::RemoveGroups,
        Self::Grant,
        Self::Revoke,
        Self::RoomPrinters,
        Self::Approval,
        Self::Checklist,
        Self::Notify,
        Self::WaitDate,
        Self::Inventory,
        Self::Resolve,
    ];

    pub fn code(self) -> &'static str {
        match self {
            Self::CreateUser => "ad.create_user",
            Self::Move => "ad.move",
            Self::Offboard => "ad.offboard",
            Self::Enable => "ad.enable",
            Self::Disable => "ad.disable",
            Self::AccountExpires => "ad.account_expires",
            Self::SetAttributes => "ad.set_attributes",
            Self::Update => "ad.update",
            Self::ChangeProfile => "ad.change_profile",
            Self::AddGroups => "ad.add_groups",
            Self::RemoveGroups => "ad.remove_groups",
            Self::Grant => "access.grant",
            Self::Revoke => "access.revoke",
            Self::RoomPrinters => "access.room_printers",
            Self::Approval => "approval",
            Self::Checklist => "checklist",
            Self::Notify => "notify",
            Self::WaitDate => "wait_date",
            Self::Inventory => "inventory_check",
            Self::Resolve => "resolve",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.code() == s)
    }

    /// Операция каталога шага.
    pub fn ad_kind(self) -> Option<Kind> {
        match self {
            Self::CreateUser => Some(Kind::Create),
            Self::Move => Some(Kind::Move),
            Self::Offboard => Some(Kind::Offboard),
            Self::Enable => Some(Kind::Enable),
            Self::Disable => Some(Kind::Disable),
            Self::AccountExpires => Some(Kind::SetFlags),
            Self::SetAttributes | Self::Update => Some(Kind::Update),
            // Смена профиля — добавление и удаление из групп: права обоих проверяет предпросмотр.
            Self::ChangeProfile => Some(Kind::AddMember),
            Self::AddGroups => Some(Kind::AddMember),
            Self::RemoveGroups => Some(Kind::RemoveMember),
            _ => None,
        }
    }

    pub fn params(self) -> &'static [ParamSpec] {
        const CREATE: &[ParamSpec] = &[
            p("last_name", Ty::Text, true),
            p("first_name", Ty::Text, true),
            p("middle_name", Ty::Text, false),
            p("profile", Ty::Profile, true),
            p("login", Ty::Text, false),
            p("person", Ty::Person, false),
        ];
        const ONLY_PERSON: &[ParamSpec] = &[PERSON];
        // Перенос: OU (DN) — из разрешённых для переноса; увольнение: дата для описания (пусто — сегодня).
        const MOVE: &[ParamSpec] = &[PERSON, p("ou", Ty::Text, true)];
        const OFFBOARD: &[ParamSpec] = &[PERSON, p("date", Ty::Date, false)];
        // Срок: дата (со смещением в днях: «последний рабочий день» + 1) или явное «Убрать срок» (`never`);
        // пустая дата — ошибка шага, а не бессрочная учётка.
        const EXPIRES: &[ParamSpec] =
            &[PERSON, p("date", Ty::Date, false), p("offset_days", Ty::Int, false), p("never", Ty::Bool, false)];
        const ATTRS: &[ParamSpec] = &[PERSON, p("attributes", Ty::Attributes, true)];
        // Карточка: пустые значения не пишутся (не очищают атрибут); руководитель — сотрудник с учёткой AD;
        // подразделение не задано — из подразделения профиля `profile` (если оно у профиля указано).
        const UPDATE: &[ParamSpec] = &[
            PERSON,
            p("department", Ty::Text, false),
            p("profile", Ty::Profile, false),
            p("position", Ty::Text, false),
            p("office", Ty::Text, false),
            p("manager", Ty::Person, false),
        ];
        // Прежний профиль не задан — по подразделению и должности сотрудника в справочнике.
        const PROFILE: &[ParamSpec] = &[PERSON, p("profile", Ty::Profile, true), p("old_profile", Ty::Profile, false)];
        const GROUPS: &[ParamSpec] = &[PERSON, p("groups", Ty::Groups, true)];
        // Выдача — всегда после согласования владельцем ресурса; срок — до этой даты (робот заберёт сам).
        const GRANT: &[ParamSpec] = &[PERSON, p("resources", Ty::Resources, true), p("until", Ty::Date, false)];
        // Без ресурсов — выданное по этой заявке; `all` — всё, что выдано сотруднику.
        const REVOKE: &[ParamSpec] = &[PERSON, p("resources", Ty::Resources, false), p("all", Ty::Bool, false)];
        // Сотрудник не задан или без учётки в справочнике — все принтеры кабинета пунктом чек-листа.
        const PRINTERS: &[ParamSpec] = &[p("person", Ty::Person, false), p("room", Ty::Text, true)];
        const APPROVAL: &[ParamSpec] = &[
            choice("approver", true, &["manager", "resource_owner", "engineer"]),
            p("manager", Ty::Person, false),
            p("resource", Ty::Resource, false),
            p("text", Ty::Template, false),
        ];
        const CHECKLIST: &[ParamSpec] = &[p("title", Ty::Template, true), p("password", Ty::Bool, false)];
        const NOTIFY: &[ParamSpec] = &[
            choice("to", true, &["requester", "manager", "assignee", "role"]),
            p("manager", Ty::Person, false),
            p("role", Ty::Text, false),
            p("text", Ty::Template, true),
        ];
        const WAIT: &[ParamSpec] = &[p("date", Ty::Date, false), p("offset_days", Ty::Int, false)];
        const INVENTORY: &[ParamSpec] =
            &[PERSON, choice("what", true, &["printers", "shortcuts"]), p("resources", Ty::Resources, false)];
        const RESOLVE: &[ParamSpec] = &[p("text", Ty::Template, false), p("closure_code", Ty::Text, false)];
        match self {
            Self::CreateUser => CREATE,
            Self::Move => MOVE,
            Self::Offboard => OFFBOARD,
            Self::Enable | Self::Disable => ONLY_PERSON,
            Self::AccountExpires => EXPIRES,
            Self::SetAttributes => ATTRS,
            Self::Update => UPDATE,
            Self::ChangeProfile => PROFILE,
            Self::AddGroups | Self::RemoveGroups => GROUPS,
            Self::Grant => GRANT,
            Self::Revoke => REVOKE,
            Self::RoomPrinters => PRINTERS,
            Self::Approval => APPROVAL,
            Self::Checklist => CHECKLIST,
            Self::Notify => NOTIFY,
            Self::WaitDate => WAIT,
            Self::Inventory => INVENTORY,
            Self::Resolve => RESOLVE,
        }
    }
}

/// Откуда значение параметра.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "from", rename_all = "snake_case")]
pub enum Source {
    /// Константа: строка, число, флаг, список или объект — по типу параметра.
    Const {
        #[schema(value_type = Object)]
        value: Value,
    },
    /// Поле формы категории сценария (`form_answers`).
    Field { key: String },
    /// Поле заявки: `requester`, `room`, `title`, `number`, `created`.
    Ticket { key: String },
}

/// Шаг в версии сценария.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct StepDef {
    /// Вид шага: `ad.create_user`, `ad.move`, `ad.offboard`, `ad.enable`, `ad.disable`, `ad.account_expires`,
    /// `ad.set_attributes`, `ad.update`, `ad.change_profile`, `ad.add_groups`, `ad.remove_groups`, `access.grant`,
    /// `access.revoke`, `access.room_printers`, `approval`, `checklist`, `notify`, `wait_date`, `inventory_check`,
    /// `resolve`.
    pub kind: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    #[schema(value_type = Object)]
    pub params: BTreeMap<String, Source>,
    /// Условие: ключ поля формы — шаг выполняется, только если поле заполнено (у флажка — «да»); иначе он
    /// пропускается. У согласования условия нет.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
}

/// Новая учётка: созданная шагом «Создать учётку AD» этого запуска (раньше текущего шага).
const NEW_ACCOUNT: &str = "new_account";

/// Поля заявки и их типы (как у полей формы).
const TICKET_KEYS: &[(&str, &str)] = &[
    ("requester", "person"),
    ("room", "text"),
    ("title", "text"),
    ("number", "text"),
    ("created", "date"),
    (NEW_ACCOUNT, "person"),
];

/// Параметры шага «Изменить карточку» и атрибуты AD (`user.update`, белый список `EDITABLE_ATTRS`).
const UPDATE_ATTRS: &[(&str, &str)] = &[
    ("department", "department"),
    ("position", "title"),
    ("office", "physicalDeliveryOfficeName"),
    ("manager", "manager"),
];

/// Подходит ли поле формы (или заявки) типа `field` параметру типа `ty`.
fn fits(field: &str, ty: Ty) -> bool {
    match ty {
        Ty::Text | Ty::Template => matches!(field, "text" | "select" | "date"),
        Ty::Person => field == "person",
        Ty::Date => field == "date",
        Ty::Bool => field == "bool",
        // Профиль из поля формы — по названию профиля или подразделения.
        Ty::Profile => matches!(field, "text" | "select"),
        _ => false,
    }
}

/// Шаги, у которых сотрудник может быть «новой учёткой» этого запуска.
fn takes_new_account(kind: StepKind) -> bool {
    matches!(
        kind,
        StepKind::Enable
            | StepKind::Disable
            | StepKind::AccountExpires
            | StepKind::SetAttributes
            | StepKind::Update
            | StepKind::ChangeProfile
            | StepKind::AddGroups
            | StepKind::RemoveGroups
            | StepKind::Grant
            | StepKind::Revoke
            | StepKind::RoomPrinters
    )
}

fn is_new_account(src: Option<&Source>) -> bool {
    matches!(src, Some(Source::Ticket { key }) if key == NEW_ACCOUNT)
}

/// Дата `ГГГГ-ММ-ДД`.
pub fn parse_date(s: &str) -> Option<Date> {
    Date::parse(s.trim(), time::macros::format_description!("[year]-[month]-[day]")).ok()
}

fn is_uuid(v: &Value) -> bool {
    v.as_str().is_some_and(|s| Uuid::parse_str(s.trim()).is_ok())
}

fn check_const(spec: &ParamSpec, v: &Value) -> Result<(), String> {
    let list = |v: &Value, item: &dyn Fn(&Value) -> bool| {
        v.as_array().is_some_and(|a| (1..=MAX_LIST).contains(&a.len()) && a.iter().all(item))
    };
    let ok = match spec.ty {
        Ty::Text | Ty::Template => v.as_str().is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= 2000),
        Ty::Person | Ty::Profile | Ty::Resource => is_uuid(v),
        Ty::Date => v.as_str().and_then(parse_date).is_some(),
        Ty::Int => v.as_i64().is_some_and(|n| (-3650..=3650).contains(&n)),
        Ty::Bool => v.is_boolean(),
        Ty::Resources => list(v, &is_uuid),
        Ty::Groups => list(v, &|x| x.as_str().is_some_and(pult_directory::zones::is_dn)),
        Ty::Attributes => v.as_object().is_some_and(|m| {
            (1..=MAX_LIST).contains(&m.len())
                && m.iter().all(|(k, x)| !k.trim().is_empty() && x.as_str().is_some_and(|s| s.chars().count() <= 1000))
        }),
        Ty::Choice => v.as_str().is_some_and(|s| spec.choices.contains(&s)),
    };
    if ok { Ok(()) } else { Err(format!("неверное значение параметра «{}».", spec.name)) }
}

/// Подстановки шаблона: имена между `{{` и `}}`.
fn placeholders(t: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = t;
    while let Some(a) = rest.find("{{") {
        let after = &rest[a + 2..];
        let Some(b) = after.find("}}") else { break };
        out.push(after[..b].trim());
        rest = &after[b + 2..];
    }
    out
}

/// Подставить значения в шаблон; неизвестная подстановка — пусто.
pub fn render(t: &str, vars: &BTreeMap<String, String>) -> String {
    let mut out = String::new();
    let mut rest = t;
    while let Some(a) = rest.find("{{") {
        let after = &rest[a + 2..];
        let Some(b) = after.find("}}") else { break };
        out.push_str(&rest[..a]);
        out.push_str(vars.get(after[..b].trim()).map(String::as_str).unwrap_or(""));
        rest = &after[b + 2..];
    }
    out.push_str(rest);
    out
}

fn check_template(t: &str, form: &[FormField]) -> Result<(), String> {
    for name in placeholders(t) {
        let known = matches!(name, "ticket.number" | "ticket.title" | "ticket.requester" | "ticket.room" | "scenario")
            || name.strip_prefix("field.").is_some_and(|k| form.iter().any(|f| f.key == k));
        if !known {
            return Err(format!("неизвестная подстановка «{name}»."));
        }
    }
    Ok(())
}

fn check_source(spec: &ParamSpec, src: &Source, form: &[FormField]) -> Result<(), String> {
    match src {
        Source::Const { value } => {
            check_const(spec, value)?;
            match spec.ty {
                Ty::Template => check_template(value.as_str().unwrap_or_default(), form),
                Ty::Attributes => value
                    .as_object()
                    .into_iter()
                    .flatten()
                    .try_for_each(|(_, v)| check_template(v.as_str().unwrap_or_default(), form)),
                _ => Ok(()),
            }
        }
        Source::Field { key } => {
            let Some(f) = form.iter().find(|f| f.key == *key) else {
                return Err(format!("поля формы «{key}» нет в категории сценария."));
            };
            if fits(&f.kind, spec.ty) {
                Ok(())
            } else {
                Err(format!("поле «{}» не подходит параметру «{}» по типу.", f.label, spec.name))
            }
        }
        Source::Ticket { key } => {
            let Some((_, kind)) = TICKET_KEYS.iter().find(|(k, _)| k == key) else {
                return Err(format!("неизвестное поле заявки «{key}»."));
            };
            if fits(kind, spec.ty) {
                Ok(())
            } else {
                Err(format!("поле заявки «{key}» не подходит параметру «{}» по типу.", spec.name))
            }
        }
    }
}

fn const_str<'a>(d: &'a StepDef, name: &str) -> Option<&'a str> {
    match d.params.get(name) {
        Some(Source::Const { value }) => value.as_str(),
        _ => None,
    }
}

/// Параметры, которые задаются только значением: кому уведомление и его текст, руководитель и роль. Иначе
/// заявитель через форму выбирал бы, кто согласует и кому уйдёт письмо. Исключение — руководитель
/// согласования: его можно взять из поля формы «Сотрудник» (не из заявки), но такое согласование не заменяет
/// согласования второго инженера или руководителя-значения перед шагами AD с целью из формы.
fn const_only(kind: StepKind, name: &str) -> bool {
    matches!(
        (kind, name),
        (StepKind::Notify, "to" | "manager" | "role" | "text")
            | (StepKind::Approval, "approver" | "resource")
            | (StepKind::AccountExpires, "never")
            | (StepKind::Revoke, "all")
    )
}

/// Шаг меняет AD или доступ.
fn writes(kind: StepKind) -> bool {
    kind.ad_kind().is_some() || matches!(kind, StepKind::Grant | StepKind::Revoke | StepKind::RoomPrinters)
}

/// Значения шага берутся из формы или заявки — их выбирает заявитель. «Новая учётка» — не выбор заявителя:
/// это учётка, которую создал сам запуск.
fn from_input(d: &StepDef) -> bool {
    d.params.values().any(|s| !matches!(s, Source::Const { .. }) && !is_new_account(Some(s)))
}

/// Согласование, после которого можно менять AD по значениям из формы: второй инженер или руководитель,
/// заданный значением (руководитель из формы — выбор заявителя).
fn gate(kind: StepKind, d: &StepDef) -> bool {
    kind == StepKind::Approval
        && match const_str(d, "approver") {
            Some("engineer") => true,
            Some("manager") => matches!(d.params.get("manager"), Some(Source::Const { .. })),
            _ => false,
        }
}

/// Выдача доступа самому заявителю (остальное — значения): решение всё равно за владельцем ресурса.
fn requester_grant(kind: StepKind, d: &StepDef) -> bool {
    kind == StepKind::Grant
        && d.params.iter().all(|(k, s)| match (k.as_str(), s) {
            ("person", Source::Ticket { key }) => key == "requester",
            (_, Source::Const { .. }) => true,
            _ => false,
        })
}

/// Проверка шагов при сохранении: виды, параметры, типы источников (поля формы `form` — из категории
/// сценария), подстановки, зависимости между параметрами.
pub fn validate(steps: &[StepDef], form: &[FormField]) -> Result<(), String> {
    if steps.is_empty() {
        return Err("Добавьте хотя бы один шаг.".into());
    }
    if steps.len() > MAX_STEPS {
        return Err("В сценарии не больше 50 шагов.".into());
    }
    let mut created = false;
    // Раньше стоит согласование второго инженера или руководителя (заданного значением).
    let mut approved = false;
    for (i, d) in steps.iter().enumerate() {
        let n = i + 1;
        let Some(kind) = StepKind::parse(&d.kind) else {
            return Err(format!("Шаг {n}: неизвестный вид шага «{}».", d.kind));
        };
        if d.title.chars().count() > 200 {
            return Err(format!("Шаг {n}: название — не длиннее 200 символов."));
        }
        let specs = kind.params();
        if let Some(extra) = d.params.keys().find(|k| !specs.iter().any(|s| s.name == k.as_str())) {
            return Err(format!("Шаг {n}: лишний параметр «{extra}»."));
        }
        for spec in specs {
            match d.params.get(spec.name) {
                None if spec.required => return Err(format!("Шаг {n}: укажите параметр «{}».", spec.name)),
                None => {}
                Some(Source::Field { .. } | Source::Ticket { .. }) if const_only(kind, spec.name) => {
                    return Err(format!(
                        "Шаг {n}: параметр «{}» задаётся только значением, не полем формы или заявки.",
                        spec.name
                    ));
                }
                // Руководитель согласования — значением или полем формы, не из заявки (заявитель — не согласующий).
                Some(Source::Ticket { .. }) if kind == StepKind::Approval && spec.name == "manager" => {
                    return Err(format!(
                        "Шаг {n}: параметр «manager» задаётся только значением или полем формы «Сотрудник», не полем заявки."
                    ));
                }
                Some(src) if is_new_account(Some(src)) => {
                    if spec.name != "person" || !takes_new_account(kind) {
                        return Err(format!("Шаг {n}: «новая учётка» не подходит параметру «{}».", spec.name));
                    }
                    if !created {
                        return Err(format!(
                            "Шаг {n}: «новая учётка» — учётка, созданная шагом «Создать учётку AD»: поставьте его раньше."
                        ));
                    }
                }
                Some(src) => check_source(spec, src, form).map_err(|e| format!("Шаг {n}: {e}"))?,
            }
        }
        if let Some(key) = &d.when {
            if kind == StepKind::Approval {
                return Err(format!("Шаг {n}: у согласования условия нет — оно выполняется всегда."));
            }
            if !form.iter().any(|f| f.key == *key && f.kind != "person") {
                return Err(format!("Шаг {n}: условие — поле формы категории сценария (не «Сотрудник»), «{key}» нет."));
            }
        }
        if writes(kind) && from_input(d) && !requester_grant(kind, d) && !approved {
            return Err(format!(
                "Шаг {n}: сотрудник или значения шага берутся из формы или заявки — поставьте раньше шаг «Согласование» (второй инженер или руководитель, заданный значением). Без него заявитель сам выбирал бы, чью учётку или доступ менять."
            ));
        }
        approved |= gate(kind, d);
        let has = |name: &str| d.params.contains_key(name);
        let missing = match kind {
            StepKind::Approval => match const_str(d, "approver") {
                Some("manager") if !has("manager") => Some("manager"),
                Some("resource_owner") if !has("resource") => Some("resource"),
                _ => None,
            },
            StepKind::Notify => match const_str(d, "to") {
                Some("manager") if !has("manager") => Some("manager"),
                Some("role") if !has("role") => Some("role"),
                _ => None,
            },
            _ => None,
        };
        if let Some(m) = missing {
            return Err(format!("Шаг {n}: укажите параметр «{m}»."));
        }
        if kind == StepKind::WaitDate && !has("date") && !has("offset_days") {
            return Err(format!("Шаг {n}: укажите дату или смещение в днях."));
        }
        if kind == StepKind::Update && !UPDATE_ATTRS.iter().any(|(k, _)| has(k)) && !has("profile") {
            return Err(format!("Шаг {n}: укажите, что изменить: подразделение, должность, кабинет или руководителя."));
        }
        if kind == StepKind::AccountExpires {
            let never = matches!(d.params.get("never"), Some(Source::Const { value: Value::Bool(true) }));
            match (has("date"), never) {
                (false, false) => return Err(format!("Шаг {n}: укажите дату или выберите «Убрать срок».")),
                (true, true) => return Err(format!("Шаг {n}: либо дата, либо «Убрать срок» — не вместе.")),
                _ => {}
            }
        }
        if kind == StepKind::Checklist
            && matches!(d.params.get("password"), Some(Source::Const { value: Value::Bool(true) }))
            && !created
        {
            return Err(format!(
                "Шаг {n}: пароль новой учётки выдаётся после шага «Создать учётку AD» — поставьте его раньше."
            ));
        }
        if kind == StepKind::Revoke
            && has("resources")
            && matches!(d.params.get("all"), Some(Source::Const { value: Value::Bool(true) }))
        {
            return Err(format!("Шаг {n}: либо список ресурсов, либо «Весь выданный доступ» — не вместе."));
        }
        created |= kind == StepKind::CreateUser;
    }
    Ok(())
}

/// Перед первым шагом, который меняет AD или доступ, есть согласование ([`gate`]): такой сценарий может запускать
/// триггер.
pub(crate) fn gated(steps: &[StepDef]) -> bool {
    let mut approved = false;
    for d in steps {
        let Some(kind) = StepKind::parse(&d.kind) else { return false };
        if writes(kind) && !approved {
            return false;
        }
        approved |= gate(kind, d);
    }
    true
}

/// Шаг затрагивает больше объектов, чем порог: нужно отдельное согласование.
pub fn exceeds(objects: usize, threshold: u32) -> bool {
    threshold > 0 && objects > threshold as usize
}

/// Константы-ссылки шагов (профили, ресурсы, сотрудники) есть в базе.
async fn check_refs(db: &PgPool, steps: &[StepDef]) -> ApiResult<Result<(), String>> {
    let mut profiles = Vec::new();
    let mut resources = Vec::new();
    let mut persons = Vec::new();
    for d in steps {
        let Some(kind) = StepKind::parse(&d.kind) else { continue };
        for spec in kind.params() {
            let Some(Source::Const { value }) = d.params.get(spec.name) else { continue };
            let ids = |v: &Value| -> Vec<Uuid> {
                match v {
                    Value::Array(a) => a.iter().filter_map(|x| x.as_str()?.trim().parse().ok()).collect(),
                    Value::String(s) => s.trim().parse().ok().into_iter().collect(),
                    _ => Vec::new(),
                }
            };
            match spec.ty {
                Ty::Profile => profiles.extend(ids(value)),
                Ty::Resource | Ty::Resources => resources.extend(ids(value)),
                Ty::Person => persons.extend(ids(value)),
                _ => {}
            }
        }
    }
    let missing = |table: &'static str, ids: &[Uuid]| {
        let sql = format!("SELECT count(DISTINCT id) FROM {table} WHERE id = ANY($1)"); // SAFE: имя таблицы — литерал ниже
        let ids = {
            let mut v = ids.to_vec();
            v.sort_unstable();
            v.dedup();
            v
        };
        async move {
            let n: i64 = sqlx::query_scalar(&sql).bind(&ids).fetch_one(db).await?;
            Ok::<bool, sqlx::Error>(n != ids.len() as i64)
        }
    };
    if missing("directory_profiles", &profiles).await? {
        return Ok(Err("Профиль учётки из шага не найден.".into()));
    }
    if missing("access_resources", &resources).await? {
        return Ok(Err("Ресурс доступа из шага не найден.".into()));
    }
    if missing("persons", &persons).await? {
        return Ok(Err("Сотрудник из шага не найден.".into()));
    }
    Ok(Ok(()))
}

/// Поля формы категории сценария.
async fn form_of(db: &PgPool, category: Option<Uuid>) -> ApiResult<Vec<FormField>> {
    let Some(c) = category else { return Ok(Vec::new()) };
    let v: Option<Value> = sqlx::query_scalar("SELECT form_schema FROM ticket_categories WHERE id = $1")
        .bind(c)
        .fetch_optional(db)
        .await?;
    let Some(v) = v else {
        return Err(ApiError::bad_request("invalid_scenario", "Категория не найдена."));
    };
    Ok(serde_json::from_value(v).unwrap_or_default())
}

/// Ключи полей формы категории заявки (категории нет или она удалена — пусто).
async fn form_keys(db: &PgPool, category: Option<Uuid>) -> ApiResult<Vec<String>> {
    let Some(c) = category else { return Ok(Vec::new()) };
    let v: Option<Value> = sqlx::query_scalar("SELECT form_schema FROM ticket_categories WHERE id = $1")
        .bind(c)
        .fetch_optional(db)
        .await?;
    let form: Vec<FormField> = v.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
    Ok(form.into_iter().map(|f| f.key).collect())
}

/// Условие шага `when`: поля нет в форме категории заявки — ошибка шага (заявка другой категории или форму
/// изменили), а не тихий пропуск.
fn condition_error(key: &str) -> String {
    format!("Условие шага — поле формы «{key}», а в форме категории заявки его нет.")
}

/// Операция смены профиля, сохранённая при первом выполнении шага: при повторе список берётся отсюда.
#[derive(Serialize, Deserialize)]
struct SavedOp {
    kind: Kind,
    group: String,
}

/// Сохранённый список операций смены профиля и пояснения к нему (если шаг уже выполнялся).
fn saved_profile(st: &StepRow) -> Option<(Vec<SavedOp>, Vec<String>)> {
    let r = st.result.as_ref()?;
    let ops: Vec<SavedOp> = serde_json::from_value(r.get("ops")?.clone()).ok()?;
    let notes: Vec<String> = r.get("notes").and_then(|n| serde_json::from_value(n.clone()).ok()).unwrap_or_default();
    Some((ops, notes))
}

// ------------------------------------------------------------------ Значения параметров по заявке

#[derive(sqlx::FromRow)]
struct TicketCtx {
    id: Uuid,
    number: i64,
    title: String,
    requester_id: Option<Uuid>,
    requester_user_id: Option<Uuid>,
    contact_room: Option<String>,
    form_answers: Value,
    created_at: OffsetDateTime,
    category_id: Option<Uuid>,
}

async fn ticket_ctx(ex: impl sqlx::PgExecutor<'_>, id: Uuid) -> Result<TicketCtx, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, number, title, requester_id, requester_user_id, contact_room,
                coalesce(form_answers, '{}'::jsonb) AS form_answers, created_at, category_id
           FROM tickets WHERE id = $1",
    )
    .bind(id)
    .fetch_one(ex)
    .await
}

/// Значения параметров шага по заявке.
struct Resolver<'a> {
    t: &'a TicketCtx,
    vars: BTreeMap<String, String>,
    /// Часовой пояс Helpdesk: даты `ГГГГ-ММ-ДД` — полночь по нему.
    tz: String,
    /// Запуск и позиция шага (при выполнении): по ним находится «новая учётка». В предпросмотре — пусто.
    run: Option<(Uuid, i32)>,
    /// Шаг «Весь выданный доступ»: запросы, состав которых закреплён при согласовании.
    frozen: Option<Vec<Uuid>>,
}

impl<'a> Resolver<'a> {
    async fn new(db: &PgPool, t: &'a TicketCtx, scenario: &str) -> Result<Self, sqlx::Error> {
        let cfg: crate::settings::HelpdeskSettings = settings::load(db).await?;
        let requester: Option<String> = sqlx::query_scalar(
            "SELECT nullif(trim(concat_ws(' ', last_name, first_name, middle_name)), '') FROM persons WHERE id = $1",
        )
        .bind(t.requester_id)
        .fetch_optional(db)
        .await?
        .flatten();
        let mut vars = BTreeMap::new();
        vars.insert("ticket.number".into(), t.number.to_string());
        vars.insert("ticket.title".into(), t.title.clone());
        vars.insert("ticket.requester".into(), requester.unwrap_or_default());
        vars.insert("ticket.room".into(), t.contact_room.clone().unwrap_or_default());
        vars.insert("scenario".into(), scenario.to_string());
        if let Value::Object(m) = &t.form_answers {
            for (k, v) in m {
                let s = match v {
                    Value::String(s) => s.clone(),
                    Value::Bool(b) => b.to_string(),
                    Value::Null => String::new(),
                    other => other.to_string(),
                };
                vars.insert(format!("field.{k}"), s);
            }
        }
        // Поле «Сотрудник» в тексте — ФИО, а не идентификатор: согласующий видит, кого касается шаг.
        let ids: Vec<Uuid> =
            vars.iter().filter(|(k, _)| k.starts_with("field.")).filter_map(|(_, v)| v.trim().parse().ok()).collect();
        if !ids.is_empty() {
            let names: Vec<(Uuid, String)> = sqlx::query_as(
                "SELECT id, trim(concat_ws(' ', last_name, first_name, middle_name)) FROM persons
                  WHERE id = ANY($1) AND trim(concat_ws(' ', last_name, first_name, middle_name)) <> ''",
            )
            .bind(&ids)
            .fetch_all(db)
            .await?;
            for (_, v) in vars.iter_mut().filter(|(k, _)| k.starts_with("field.")) {
                if let Some((_, n)) = names.iter().find(|(id, _)| v.trim().parse::<Uuid>().ok() == Some(*id)) {
                    *v = n.clone();
                }
            }
        }
        Ok(Self { t, vars, tz: cfg.timezone, run: None, frozen: None })
    }

    /// Поле формы `key` заполнено (у флажка — «да»): условие шага.
    fn filled(&self, key: &str) -> bool {
        match self.t.form_answers.get(key) {
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) => !s.trim().is_empty(),
            Some(Value::Null) | None => false,
            Some(_) => true,
        }
    }

    fn value(&self, src: &Source) -> Option<Value> {
        let v = match src {
            Source::Const { value } => Some(value.clone()),
            Source::Field { key } => self.t.form_answers.get(key).cloned(),
            Source::Ticket { key } => match key.as_str() {
                "requester" => self.t.requester_id.map(|u| json!(u)),
                "room" => self.t.contact_room.clone().map(Value::String),
                "title" => Some(json!(self.t.title)),
                "number" => Some(json!(self.t.number.to_string())),
                "created" => Some(json!(self.t.created_at.date().to_string())),
                _ => None,
            },
        };
        v.filter(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()))
    }
}

/// Параметры шага со значениями.
struct P<'a> {
    defs: &'a BTreeMap<String, Source>,
    r: &'a Resolver<'a>,
}

fn missing(name: &str) -> String {
    format!("Не заполнен параметр «{name}».")
}

impl P<'_> {
    fn raw(&self, name: &str) -> Option<Value> {
        self.defs.get(name).and_then(|s| self.r.value(s))
    }

    fn text(&self, name: &str) -> Option<String> {
        self.raw(name).map(|v| match v {
            Value::String(s) => s.trim().to_string(),
            other => other.to_string(),
        })
    }

    fn req_text(&self, name: &str) -> Result<String, String> {
        self.text(name).ok_or_else(|| missing(name))
    }

    fn template(&self, name: &str) -> Option<String> {
        self.text(name).map(|t| render(&t, &self.r.vars)).filter(|t| !t.trim().is_empty())
    }

    fn id(&self, name: &str) -> Result<Option<Uuid>, String> {
        match self.text(name) {
            None => Ok(None),
            Some(s) => s.parse().map(Some).map_err(|_| format!("Неверное значение параметра «{name}».")),
        }
    }

    fn req_id(&self, name: &str) -> Result<Uuid, String> {
        self.id(name)?.ok_or_else(|| missing(name))
    }

    fn ids(&self, name: &str) -> Vec<Uuid> {
        match self.raw(name) {
            Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_str()?.trim().parse().ok()).collect(),
            Some(Value::String(s)) => s.trim().parse().ok().into_iter().collect(),
            _ => Vec::new(),
        }
    }

    fn strings(&self, name: &str) -> Vec<String> {
        match self.raw(name) {
            Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(|s| s.trim().to_string())).collect(),
            _ => Vec::new(),
        }
    }

    fn date(&self, name: &str) -> Result<Option<Date>, String> {
        match self.text(name) {
            None => Ok(None),
            Some(s) => parse_date(&s).map(Some).ok_or_else(|| format!("Неверная дата в параметре «{name}»: {s}")),
        }
    }

    fn int(&self, name: &str) -> Option<i64> {
        self.raw(name).and_then(|v| v.as_i64())
    }

    fn flag(&self, name: &str) -> bool {
        self.raw(name).and_then(|v| v.as_bool()).unwrap_or(false)
    }

    fn attributes(&self, name: &str) -> BTreeMap<String, String> {
        match self.raw(name) {
            Some(Value::Object(m)) => m
                .iter()
                .map(|(k, v)| (k.trim().to_string(), render(v.as_str().unwrap_or_default(), &self.r.vars)))
                .collect(),
            _ => BTreeMap::new(),
        }
    }

    /// Чью учётку меняет шаг: сотрудника или «новую учётку» этого запуска.
    async fn subject(&self, db: &PgPool, name: &str) -> ApiResult<Result<Subject, String>> {
        if !is_new_account(self.defs.get(name)) {
            return Ok(match self.id(name) {
                Ok(Some(p)) => Ok(Subject::Person(p)),
                Ok(None) => Err(missing(name)),
                Err(e) => Err(e),
            });
        }
        let Some((run, position)) = self.r.run else { return Ok(Ok(Subject::New)) };
        // Учётка последнего выполненного создания раньше этого шага (связь с каталогом — сразу после создания).
        let row: Option<Option<Uuid>> = sqlx::query_scalar(
            "SELECT o.account_id FROM scenario_run_steps s
               JOIN directory_operations o ON o.robot AND o.idempotency_key = 'robot:scn:' || s.id::text || ':0:0'
              WHERE s.run_id = $1 AND s.kind = 'ad.create_user' AND s.position < $2 AND s.status = 'done'
                AND o.status = 'done'
              ORDER BY s.position DESC LIMIT 1",
        )
        .bind(run)
        .bind(position)
        .fetch_optional(db)
        .await?;
        Ok(match row {
            None => Err("Новой учётки нет: шаг «Создать учётку AD» этого запуска её не создал.".into()),
            Some(None) => {
                Err("Новая учётка ещё не появилась в справочнике: дождитесь синхронизации AD и нажмите «Продолжить»."
                    .into())
            }
            Some(Some(a)) => Ok(Subject::Account(a)),
        })
    }

    /// Сотрудник справочника шага: новая учётка — сотрудник, с которым она связана (может не быть).
    async fn person_of(&self, db: &PgPool, name: &str) -> ApiResult<Result<Option<Uuid>, String>> {
        let s = match self.subject(db, name).await? {
            Ok(s) => s,
            Err(e) => return Ok(Err(e)),
        };
        Ok(Ok(match s {
            Subject::Person(p) => Some(p),
            Subject::Account(a) => {
                sqlx::query_scalar("SELECT id FROM persons WHERE ad_account_id = $1 AND NOT is_archived LIMIT 1")
                    .bind(a)
                    .fetch_optional(db)
                    .await?
            }
            Subject::New => None,
        }))
    }

    /// Профиль учётки: значение — идентификатор; из поля формы — название профиля или подразделения.
    async fn profile(&self, db: &PgPool, name: &str) -> ApiResult<Result<Option<Uuid>, String>> {
        let Some(v) = self.text(name) else { return Ok(Ok(None)) };
        find_profile(db, &v).await.map(|r| r.map(Some))
    }
}

/// Профиль по значению: идентификатор, название включённого профиля или подразделение (если у него один
/// включённый профиль).
async fn find_profile(db: &PgPool, v: &str) -> ApiResult<Result<Uuid, String>> {
    let v = v.trim();
    if let Ok(id) = v.parse::<Uuid>() {
        return Ok(Ok(id));
    }
    let by_name: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM directory_profiles WHERE is_active AND lower(trim(name)) = lower($1) LIMIT 1",
    )
    .bind(v)
    .fetch_optional(db)
    .await?;
    if let Some(id) = by_name {
        return Ok(Ok(id));
    }
    let by_department: Vec<Uuid> = sqlx::query_scalar(
        "SELECT p.id FROM directory_profiles p JOIN departments d ON d.id = p.department_id
          WHERE p.is_active AND lower(trim(d.name)) = lower($1) ORDER BY p.sort, p.name LIMIT 2",
    )
    .bind(v)
    .fetch_all(db)
    .await?;
    Ok(match by_department.as_slice() {
        [one] => Ok(*one),
        [] => Err(format!("Профиль учётки «{v}» не найден: укажите название профиля или подразделения.")),
        _ => Err(format!("У подразделения «{v}» несколько профилей учётки: укажите название профиля.")),
    })
}

/// Прежний профиль сотрудника: по его подразделению и должности в справочнике (точное совпадение должности —
/// раньше профиля всего подразделения).
async fn profile_of_person(db: &PgPool, person: Uuid) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT pr.id FROM persons p JOIN directory_profiles pr ON pr.department_id = p.department_id
          WHERE p.id = $1 AND (pr.position_id IS NULL OR pr.position_id = p.position_id)
          ORDER BY (pr.position_id IS NOT NULL) DESC, pr.is_active DESC, pr.sort, pr.name LIMIT 1",
    )
    .bind(person)
    .fetch_optional(db)
    .await
}

/// Чья учётка: сотрудника справочника, учётка AD напрямую («новая учётка» запуска) или ещё не созданная (только
/// в предпросмотре).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Subject {
    Person(Uuid),
    Account(Uuid),
    New,
}

/// Операция каталога шага.
struct OpPlan {
    kind: Kind,
    subject: Subject,
    group: Option<String>,
    params: Params,
}

#[derive(sqlx::FromRow, Clone)]
struct Res {
    id: Uuid,
    name: String,
    owner_id: Uuid,
    is_active: bool,
}

/// Что сделает шаг: вычисляется по заявке без записи — для выполнения и для предпросмотра.
enum Plan {
    Ops(Vec<OpPlan>),
    /// Смена профиля: операции групп и пояснение (прежний профиль, чего нет).
    Profile {
        ops: Vec<OpPlan>,
        notes: Vec<String>,
    },
    Create(Box<NewUserInput>),
    /// `person` пусто — только в предпросмотре («новая учётка» ещё не создана).
    Grant {
        person: Option<Uuid>,
        resources: Vec<Res>,
        until: Option<OffsetDateTime>,
    },
    /// `person` пусто — у новой учётки нет сотрудника в справочнике: выданного через Pult у неё нет.
    Revoke {
        person: Option<Uuid>,
        resources: Vec<Uuid>,
        /// «Весь выданный доступ»: ровно эти запросы.
        requests: Option<Vec<Uuid>>,
        found: Vec<String>,
    },
    /// Принтеры кабинета: ресурсы-группы — выдачей доступа (`grant`), остальные — строками пункта чек-листа.
    Printers {
        person: Option<Uuid>,
        room: String,
        grant: Vec<Res>,
        manual: Vec<String>,
    },
    Approval {
        approver: String,
        person: Option<Uuid>,
        text: Option<String>,
    },
    Checklist {
        title: String,
        password: bool,
    },
    Notify {
        to: String,
        person: Option<Uuid>,
        role: Option<String>,
        text: String,
    },
    Wait {
        until: OffsetDateTime,
    },
    Inventory {
        person: Uuid,
        what: String,
        resources: Vec<Uuid>,
    },
    Resolve {
        text: Option<String>,
        closure_code: Option<String>,
    },
}

impl Plan {
    /// Сколько объектов затрагивает шаг (для порога массового шага).
    fn objects(&self) -> usize {
        match self {
            Plan::Ops(ops) | Plan::Profile { ops, .. } => ops.len(),
            Plan::Grant { resources, .. } => resources.len(),
            Plan::Revoke { found, .. } => found.len(),
            Plan::Printers { grant, .. } => grant.len(),
            _ => 1,
        }
    }

    /// Шаг меняет AD или доступ — считается в порог массовости.
    fn counts(&self) -> bool {
        matches!(
            self,
            Plan::Ops(_)
                | Plan::Profile { .. }
                | Plan::Create(_)
                | Plan::Grant { .. }
                | Plan::Revoke { .. }
                | Plan::Printers { .. }
        )
    }
}

/// Какие выданные доступы забирает шаг: `$1` — сотрудник, `$2` — ресурсы (пусто — все), `$3` — заявка. Без
/// списка ресурсов — только выданное по этой заявке.
/// `$4` — «Весь выданный доступ»: ровно эти запросы.
const REVOKE_SCOPE: &str = "q.person_id = $1
       AND CASE WHEN $4::uuid[] IS NOT NULL THEN q.id = ANY($4)
                WHEN cardinality($2::uuid[]) = 0 THEN q.ticket_id = $3 ELSE q.resource_id = ANY($2) END";

const APPROVAL_TEXT: &str = "Нужно согласование шага сценария.";
pub(crate) const NOT_GATED: &str =
    "В сценарии нет согласования инженером или руководителем перед изменением AD или доступа.";

const OUT_OF_RANGE: &str = "Дата вне допустимого диапазона.";

/// Полночь даты `d` плюс `days` дней в часовом поясе `tz`. Дата вне разумного диапазона — ошибка шага.
async fn local_day(db: &PgPool, tz: &str, d: Date, days: i64) -> ApiResult<Result<OffsetDateTime, String>> {
    let Some(d) = d.checked_add(time::Duration::days(days)).filter(|d| (1970..=9000).contains(&d.year())) else {
        return Ok(Err(OUT_OF_RANGE.into()));
    };
    let at: OffsetDateTime =
        sqlx::query_scalar("SELECT $1::date::timestamp AT TIME ZONE $2").bind(d).bind(tz).fetch_one(db).await?;
    Ok(Ok(at))
}

async fn resources(db: &PgPool, ids: &[Uuid]) -> ApiResult<Result<Vec<Res>, String>> {
    let rows: Vec<Res> =
        sqlx::query_as("SELECT id, name, owner_id, is_active FROM access_resources WHERE id = ANY($1) ORDER BY name")
            .bind(ids)
            .fetch_all(db)
            .await?;
    if rows.len() != ids.len() {
        return Ok(Err("Ресурс доступа из шага не найден.".into()));
    }
    if let Some(r) = rows.iter().find(|r| !r.is_active) {
        return Ok(Err(format!("Ресурс «{}» выключен.", r.name)));
    }
    Ok(Ok(rows))
}

/// План шага. Внешняя ошибка — системная; внутренняя — параметры (шаг остановится с этим текстом).
async fn plan(db: &PgPool, kind: StepKind, p: &P<'_>) -> ApiResult<Result<Plan, String>> {
    macro_rules! try_p {
        ($e:expr) => {
            match $e {
                Ok(v) => v,
                Err(m) => return Ok(Err(m)),
            }
        };
    }
    let op =
        |kind: Kind, subject: Subject, group: Option<String>, params: Params| OpPlan { kind, subject, group, params };
    Ok(Ok(match kind {
        StepKind::CreateUser => {
            let profile_id = try_p!(try_p!(p.profile(db, "profile").await?).ok_or_else(|| missing("profile")));
            let Some(profile) = pult_directory::profiles::active_by_id(db, profile_id).await? else {
                return Ok(Err("Профиль учётки не найден или выключен.".into()));
            };
            if profile.ou.trim().is_empty() {
                return Ok(Err(format!("В профиле «{}» не указана OU.", profile.name)));
            }
            Plan::Create(Box::new(NewUserInput {
                last_name: try_p!(p.req_text("last_name")),
                first_name: try_p!(p.req_text("first_name")),
                middle_name: p.text("middle_name").unwrap_or_default(),
                ou: profile.ou,
                upn_suffix: Some(profile.upn_suffix).filter(|s| !s.trim().is_empty()),
                login: p.text("login"),
                groups: profile.groups,
                attributes: profile.attributes,
                profile_id: Some(profile_id),
                person_id: try_p!(p.id("person")),
            }))
        }
        StepKind::Move => {
            let to_ou = try_p!(p.req_text("ou"));
            let params = Params {
                move_to: Some(pult_directory::offboard::MoveSpec { to_ou, ..Default::default() }),
                ..Default::default()
            };
            Plan::Ops(vec![op(Kind::Move, Subject::Person(try_p!(p.req_id("person"))), None, params)])
        }
        StepKind::Offboard => {
            let date = try_p!(p.date("date")).map(|d| d.to_string()).unwrap_or_default();
            let params = Params {
                offboard: Some(pult_directory::offboard::OffboardSpec { date, ..Default::default() }),
                ..Default::default()
            };
            Plan::Ops(vec![op(Kind::Offboard, Subject::Person(try_p!(p.req_id("person"))), None, params)])
        }
        StepKind::Enable | StepKind::Disable => {
            let k = if kind == StepKind::Enable { Kind::Enable } else { Kind::Disable };
            Plan::Ops(vec![op(k, try_p!(p.subject(db, "person").await?), None, Params::default())])
        }
        StepKind::AccountExpires => {
            let at = if p.flag("never") {
                None
            } else {
                let d = try_p!(try_p!(p.date("date")).ok_or_else(|| missing("date")));
                Some(try_p!(local_day(db, &p.r.tz, d, p.int("offset_days").unwrap_or(0)).await?))
            };
            let flags = FlagsInput { account_expires: Some(Expiry { at }), ..Default::default() };
            let params = Params { flags: Some(flags), ..Default::default() };
            Plan::Ops(vec![op(Kind::SetFlags, try_p!(p.subject(db, "person").await?), None, params)])
        }
        StepKind::SetAttributes => {
            let attributes = p.attributes("attributes");
            if attributes.is_empty() {
                return Ok(Err(missing("attributes")));
            }
            let params = Params { attributes, ..Default::default() };
            Plan::Ops(vec![op(Kind::Update, try_p!(p.subject(db, "person").await?), None, params)])
        }
        StepKind::Update => {
            let subject = try_p!(p.subject(db, "person").await?);
            // Подразделение профиля — если подразделение не задано явно.
            let profile_department: Option<String> = match try_p!(p.profile(db, "profile").await?) {
                Some(id) => sqlx::query_scalar(
                    "SELECT nullif(trim(d.name), '') FROM directory_profiles p JOIN departments d ON d.id = p.department_id
                      WHERE p.id = $1",
                )
                .bind(id)
                .fetch_optional(db)
                .await?
                .flatten(),
                None => None,
            };
            // Пустые значения (незаполненные поля формы) не пишутся: перевод меняет только то, что указано.
            let mut attributes = BTreeMap::new();
            for (param, attr) in UPDATE_ATTRS {
                let value = if *param == "department" {
                    let Some(v) = p.text("department").or_else(|| profile_department.clone()) else { continue };
                    v
                } else if *param == "manager" {
                    let Some(m) = try_p!(p.id("manager")) else { continue };
                    let dn: Option<String> = sqlx::query_scalar(
                        "SELECT a.dn FROM persons p JOIN ad_accounts a ON a.id = p.ad_account_id
                          WHERE p.id = $1 AND NOT a.is_missing",
                    )
                    .bind(m)
                    .fetch_optional(db)
                    .await?;
                    try_p!(
                        dn.ok_or_else(|| "У руководителя нет учётки AD: укажите руководителя с учёткой.".to_string())
                    )
                } else {
                    let Some(v) = p.text(param) else { continue };
                    v
                };
                attributes.insert((*attr).to_string(), value);
            }
            if attributes.is_empty() {
                Plan::Ops(Vec::new())
            } else {
                Plan::Ops(vec![op(Kind::Update, subject, None, Params { attributes, ..Default::default() })])
            }
        }
        StepKind::ChangeProfile => {
            let subject = try_p!(p.subject(db, "person").await?);
            let to_id = try_p!(try_p!(p.profile(db, "profile").await?).ok_or_else(|| missing("profile")));
            let Some(to) = pult_directory::profiles::active_by_id(db, to_id).await? else {
                return Ok(Err("Профиль учётки не найден или выключен.".into()));
            };
            let mut notes = Vec::new();
            let explicit = try_p!(p.profile(db, "old_profile").await?);
            let from_id = match explicit {
                Some(id) => Some(id),
                None => match try_p!(p.person_of(db, "person").await?) {
                    Some(person) => profile_of_person(db, person).await?,
                    None => None,
                },
            };
            // В справочнике уже новое подразделение: по нему прежний профиль не узнать, а «менять нечего» оставило
            // бы учётку в группах прежнего профиля.
            if explicit.is_none() && from_id == Some(to_id) {
                return Ok(Err(format!(
                    "Прежний профиль не определить: по справочнику у сотрудника уже новый профиль «{}». Верните в справочнике прежнее подразделение сотрудника и нажмите «Продолжить» или отмените сценарий и укажите прежнее подразделение в новой заявке.",
                    to.name
                )));
            }
            let from: Option<(String, Vec<String>)> = match from_id {
                Some(id) => {
                    sqlx::query_as("SELECT name, groups FROM directory_profiles WHERE id = $1")
                        .bind(id)
                        .fetch_optional(db)
                        .await?
                }
                None => None,
            };
            let same = |a: &str, list: &[String]| list.iter().any(|b| pult_directory::zones::same_dn(a, b));
            let mut ops = Vec::new();
            let labels = |list: &[String]| -> String {
                if list.is_empty() {
                    "—".to_string()
                } else {
                    list.iter().map(|g| crate::access::group_label(g)).collect::<Vec<_>>().join(", ")
                }
            };
            match &from {
                Some((name, old)) => {
                    notes.push(format!("Профиль: «{name}» → «{}».", to.name));
                    notes.push(format!("Группы профиля «{}»: {}.", name, labels(old)));
                    for g in old.iter().filter(|g| !same(g, &to.groups)) {
                        ops.push(op(Kind::RemoveMember, subject, Some(g.clone()), Params::default()));
                    }
                }
                None => notes.push(format!(
                    "Профиль: → «{}». Прежний профиль не найден: группы прежнего профиля не убираются — проверьте вручную.",
                    to.name
                )),
            }
            notes.push(format!("Группы профиля «{}»: {}.", to.name, labels(&to.groups)));
            let old: &[String] = from.as_ref().map(|(_, g)| g.as_slice()).unwrap_or_default();
            for g in to.groups.iter().filter(|g| !same(g, old)) {
                ops.push(op(Kind::AddMember, subject, Some(g.clone()), Params::default()));
            }
            Plan::Profile { ops, notes }
        }
        StepKind::AddGroups | StepKind::RemoveGroups => {
            let subject = try_p!(p.subject(db, "person").await?);
            let k = if kind == StepKind::AddGroups { Kind::AddMember } else { Kind::RemoveMember };
            let groups = p.strings("groups");
            if groups.is_empty() {
                return Ok(Err(missing("groups")));
            }
            Plan::Ops(groups.into_iter().map(|g| op(k, subject, Some(g), Params::default())).collect())
        }
        StepKind::Grant => {
            let subject = try_p!(p.subject(db, "person").await?);
            let person = try_p!(p.person_of(db, "person").await?);
            if person.is_none() && subject != Subject::New {
                return Ok(Err(
                    "Новая учётка не связана с сотрудником справочника: доступ выдаётся сотруднику. Укажите сотрудника в шаге «Создать учётку AD» или выдайте доступ вручную.".into()
                ));
            }
            let ids = p.ids("resources");
            if ids.is_empty() {
                return Ok(Err(missing("resources")));
            }
            let resources = try_p!(resources(db, &ids).await?);
            let until = match try_p!(p.date("until")) {
                Some(d) => Some(try_p!(local_day(db, &p.r.tz, d, 0).await?)),
                None if p.defs.contains_key("until") => return Ok(Err(missing("until"))),
                None => None,
            };
            if let Some(u) = until
                && access::check_until(Some(u), OffsetDateTime::now_utc()).is_err()
            {
                return Ok(Err("Срок доступа — в будущем и не дальше 5 лет.".into()));
            }
            Plan::Grant { person, resources, until }
        }
        StepKind::Revoke => {
            // Без списка ресурсов — только выданное по этой заявке (в том числе этим запуском), не всё выданное
            // сотруднику.
            let person = try_p!(p.person_of(db, "person").await?);
            let ids = p.ids("resources");
            // «Весь выданный доступ» — то, что видел согласующий; согласования не было — выданное сейчас.
            let requests = match (p.flag("all"), &p.r.frozen) {
                (false, _) => None,
                (true, Some(f)) => Some(f.clone()),
                (true, None) => Some(
                    sqlx::query_scalar("SELECT id FROM access_requests WHERE person_id = $1 AND status = 'done'")
                        .bind(person)
                        .fetch_all(db)
                        .await?,
                ),
            };
            let found: Vec<String> = match person {
                Some(person) => {
                    sqlx::query_scalar(&format!(
                        "SELECT r.name FROM access_requests q JOIN access_resources r ON r.id = q.resource_id
                          WHERE {REVOKE_SCOPE} AND q.status = 'done' ORDER BY r.name" // SAFE: константа
                    ))
                    .bind(person)
                    .bind(&ids)
                    .bind(p.r.t.id)
                    .bind(&requests)
                    .fetch_all(db)
                    .await?
                }
                None => Vec::new(),
            };
            Plan::Revoke { person, resources: ids, requests, found }
        }
        StepKind::RoomPrinters => {
            let room = try_p!(p.req_text("room"));
            let person = if p.defs.contains_key("person") { try_p!(p.person_of(db, "person").await?) } else { None };
            let (grant, manual) = room_printers(db, p.r.t.id, &room, person.is_some()).await?;
            Plan::Printers { person, room, grant, manual }
        }
        StepKind::Approval => {
            let approver = try_p!(p.req_text("approver"));
            let person = match approver.as_str() {
                "manager" => Some(try_p!(p.req_id("manager"))),
                "resource_owner" => {
                    let r = try_p!(p.req_id("resource"));
                    let owner: Option<Uuid> = sqlx::query_scalar("SELECT owner_id FROM access_resources WHERE id = $1")
                        .bind(r)
                        .fetch_optional(db)
                        .await?;
                    Some(try_p!(owner.ok_or_else(|| "Ресурс доступа из шага не найден.".to_string())))
                }
                _ => None,
            };
            if person.is_some() && person == p.r.t.requester_id {
                return Ok(Err("Согласующий совпадает с заявителем: сам себе он не согласует.".into()));
            }
            Plan::Approval { approver, person, text: p.template("text") }
        }
        StepKind::Checklist => {
            let title = try_p!(p.template("title").ok_or_else(|| missing("title")));
            Plan::Checklist { title: title.chars().take(300).collect(), password: p.flag("password") }
        }
        StepKind::Notify => {
            let to = try_p!(p.req_text("to"));
            let person = if to == "manager" { Some(try_p!(p.req_id("manager"))) } else { None };
            let role = if to == "role" { Some(try_p!(p.req_text("role"))) } else { None };
            let text = try_p!(p.template("text").ok_or_else(|| missing("text")));
            Plan::Notify { to, person, role, text }
        }
        StepKind::WaitDate => {
            let offset = p.int("offset_days").unwrap_or(0);
            let until = match try_p!(p.date("date")) {
                Some(d) => try_p!(local_day(db, &p.r.tz, d, offset).await?),
                None if p.defs.contains_key("date") => return Ok(Err(missing("date"))),
                None => try_p!(
                    OffsetDateTime::now_utc()
                        .checked_add(time::Duration::days(offset))
                        .ok_or_else(|| OUT_OF_RANGE.to_string())
                ),
            };
            Plan::Wait { until }
        }
        StepKind::Inventory => Plan::Inventory {
            person: try_p!(p.req_id("person")),
            what: try_p!(p.req_text("what")),
            resources: p.ids("resources"),
        },
        StepKind::Resolve => Plan::Resolve { text: p.template("text"), closure_code: p.text("closure_code") },
    }))
}

/// Принтеры кабинета из «Оборудования» (площадка заявки или без площадки): с группой AD, которая заведена
/// включённым ресурсом доступа, — выдаются доступом (если `by_access`: сотрудник известен); остальные — строки
/// «модель (IP)» для пункта чек-листа инженеру (путь 1 плана, до принт-сервера).
async fn room_printers(db: &PgPool, ticket: Uuid, room: &str, by_access: bool) -> ApiResult<(Vec<Res>, Vec<String>)> {
    type Row = (String, Option<String>, Option<String>, Option<Uuid>);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT a.name, nullif(trim(a.attributes->>'model'), ''), nullif(trim(a.attributes->>'ip'), ''),
                (SELECT r.id FROM access_resources r
                  WHERE r.is_active AND r.group_dn IS NOT NULL
                    AND lower(r.group_dn) = lower(trim(a.attributes->>'group_dn'))
                  ORDER BY r.created_at LIMIT 1)
           FROM assets a JOIN asset_types ty ON ty.id = a.type_id AND ty.code = $1
           JOIN tickets t ON t.id = $3
          WHERE lower(trim(a.room)) = lower(trim($2)) AND a.status <> 'retired'
            AND (t.site_id IS NULL OR a.site_id IS NULL OR a.site_id = t.site_id)
          ORDER BY a.name LIMIT 20",
    )
    .bind(crate::printers::TYPE_CODE)
    .bind(room)
    .bind(ticket)
    .fetch_all(db)
    .await?;
    let mut ids = Vec::new();
    let mut manual = Vec::new();
    for (name, model, ip, resource) in rows {
        match resource {
            Some(r) if by_access => ids.push(r),
            _ => {
                let m = model.unwrap_or(name);
                manual.push(match ip {
                    Some(ip) => format!("{m} ({ip})"),
                    None => m,
                });
            }
        }
    }
    ids.sort_unstable();
    ids.dedup();
    let grant: Vec<Res> =
        sqlx::query_as("SELECT id, name, owner_id, is_active FROM access_resources WHERE id = ANY($1) ORDER BY name")
            .bind(&ids)
            .fetch_all(db)
            .await?;
    Ok((grant, manual))
}

/// Описание плана для предпросмотра и ленты.
async fn describe(db: &PgPool, pl: &Plan) -> ApiResult<Vec<String>> {
    let person = |id: Uuid| async move {
        let n: Option<String> = sqlx::query_scalar(
            "SELECT nullif(trim(concat_ws(' ', last_name, first_name, middle_name)), '') FROM persons WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(db)
        .await?
        .flatten();
        Ok::<String, sqlx::Error>(n.unwrap_or_else(|| id.to_string()))
    };
    let subject = |s: Subject| async move {
        Ok::<String, sqlx::Error>(match s {
            Subject::Person(id) => person(id).await?,
            Subject::Account(id) => {
                let login: Option<String> =
                    sqlx::query_scalar("SELECT sam_account_name FROM ad_accounts WHERE id = $1")
                        .bind(id)
                        .fetch_optional(db)
                        .await?;
                format!("новая учётка {}", login.unwrap_or_default()).trim().to_string()
            }
            Subject::New => "новая учётка".to_string(),
        })
    };
    let ops_lines = |ops: &'_ [OpPlan]| {
        let ops: Vec<(Kind, Subject, Option<String>, Params)> =
            ops.iter().map(|o| (o.kind, o.subject, o.group.clone(), o.params.clone())).collect();
        async move {
            let mut out = Vec::new();
            for (kind, s, group, params) in ops {
                let who = subject(s).await?;
                out.push(match (kind, &group) {
                    (Kind::AddMember, Some(g)) => format!("{who}: добавить в группу {g}"),
                    (Kind::RemoveMember, Some(g)) => format!("{who}: убрать из группы {g}"),
                    (Kind::Enable, _) => format!("{who}: включить учётку"),
                    (Kind::Move, _) => format!(
                        "{who}: перенести учётку в OU {}",
                        params.move_to.as_ref().map(|m| m.to_ou.as_str()).unwrap_or_default()
                    ),
                    (Kind::Offboard, _) => format!(
                        "{who}: уволить в AD — отключить, убрать из групп, записать описание, перенести в архивную OU (после согласования вторым человеком)"
                    ),
                    (Kind::Disable, _) => format!("{who}: отключить учётку"),
                    (Kind::SetFlags, _) => match params.flags.and_then(|f| f.account_expires).and_then(|e| e.at) {
                        Some(at) => format!("{who}: учётка не действует с {}", at.date()),
                        None => format!("{who}: учётка бессрочная"),
                    },
                    _ => {
                        let a: Vec<String> = params.attributes.iter().map(|(k, v)| format!("{k} = {v}")).collect();
                        format!("{who}: атрибуты {}", a.join(", "))
                    }
                });
            }
            Ok::<Vec<String>, sqlx::Error>(out)
        }
    };
    Ok(match pl {
        Plan::Ops(ops) if ops.is_empty() => vec!["Менять нечего: значения не заполнены.".to_string()],
        Plan::Ops(ops) => ops_lines(ops).await?,
        Plan::Profile { ops, notes } => {
            let mut out = notes.clone();
            if ops.is_empty() {
                out.push("Группы профилей совпадают — менять нечего.".to_string());
            }
            out.extend(ops_lines(ops).await?);
            out
        }
        Plan::Create(inp) => {
            let name = format!("{} {} {}", inp.last_name, inp.first_name, inp.middle_name);
            let mut out = vec![format!("Создать учётку: {}, OU {}", name.trim(), inp.ou)];
            let profile: Option<String> = match inp.profile_id {
                Some(id) => {
                    sqlx::query_scalar("SELECT name FROM directory_profiles WHERE id = $1")
                        .bind(id)
                        .fetch_optional(db)
                        .await?
                }
                None => None,
            };
            let groups = if inp.groups.is_empty() {
                "—".to_string()
            } else {
                inp.groups.iter().map(|g| crate::access::group_label(g)).collect::<Vec<_>>().join(", ")
            };
            out.push(match profile {
                Some(p) => format!("Профиль «{p}», группы: {groups}"),
                None => format!("Группы: {groups}"),
            });
            out
        }
        Plan::Grant { person: p, resources, until } => {
            let who = match p {
                Some(p) => person(*p).await?,
                None => "новая учётка".to_string(),
            };
            resources
                .iter()
                .map(|r| match until {
                    Some(u) => {
                        format!("{who}: выдать «{}» до {} после согласования владельцем ресурса", r.name, u.date())
                    }
                    None => format!("{who}: выдать «{}» после согласования владельцем ресурса", r.name),
                })
                .collect()
        }
        Plan::Revoke { person: None, .. } => vec!["Выданного через Pult доступа нет — забирать нечего".to_string()],
        Plan::Revoke { person: Some(p), found, .. } => {
            let who = person(*p).await?;
            if found.is_empty() {
                vec![format!("{who}: выданного доступа нет — забирать нечего")]
            } else {
                found.iter().map(|n| format!("{who}: забрать «{n}»")).collect()
            }
        }
        Plan::Printers { person: p, room, grant, manual } => {
            let mut out = Vec::new();
            if grant.is_empty() && manual.is_empty() {
                out.push(format!("Кабинет {room}: в «Оборудовании» принтеров нет"));
            }
            if let Some(p) = p {
                let who = person(*p).await?;
                out.extend(
                    grant.iter().map(|r| format!("{who}: выдать принтер «{}» после согласования владельцем", r.name)),
                );
            }
            if !manual.is_empty() {
                out.push(format!("Пункт чек-листа: Подключить принтеры (кабинет {room}): {}", manual.join("; ")));
            }
            out
        }
        Plan::Approval { approver, person: p, text } => {
            let mut out = vec![match (approver.as_str(), p) {
                ("manager", Some(id)) => format!("Согласует руководитель: {}", person(*id).await?),
                ("resource_owner", Some(id)) => format!("Согласует владелец ресурса: {}", person(*id).await?),
                _ => "Согласует второй инженер (не запустивший сценарий)".to_string(),
            }];
            out.extend(text.clone());
            out
        }
        Plan::Checklist { title, password } => {
            let mut out = vec![format!("Пункт чек-листа: {title}")];
            if *password {
                out.push("Исполнитель пункта один раз увидит временный пароль новой учётки.".into());
            }
            out
        }
        Plan::Notify { to, person: p, role, text } => {
            let whom = match (to.as_str(), p, role) {
                ("manager", Some(id), _) => person(*id).await?,
                ("role", _, Some(r)) => format!("роль {r}"),
                ("assignee", _, _) => "исполнитель заявки".to_string(),
                _ => "заявитель".to_string(),
            };
            vec![format!("Уведомить: {whom}"), text.clone()]
        }
        Plan::Wait { until } => vec![format!("Ждать до {}", until.date())],
        Plan::Inventory { person: p, what, .. } => {
            let who = person(*p).await?;
            if what == "printers" {
                vec![format!("{who}: проверить принтеры на ПК по инвентаризации")]
            } else {
                vec![format!("{who}: проверить ярлыки папок на ПК по инвентаризации")]
            }
        }
        Plan::Resolve { text, closure_code } => {
            let mut out = vec!["Решить заявку, когда все пункты чек-листа закрыты".to_string()];
            out.extend(closure_code.as_ref().map(|c| format!("Код закрытия: {c}")));
            out.extend(text.clone());
            out
        }
    })
}

// ------------------------------------------------------------------ Запуск

/// Запустить сценарий в заявке: закрепить текущую версию шагов, первый шаг — в очередь.
/// `acting` — от чьего имени робот (пусто — автор версии). `None` — тот же сценарий в заявке уже идёт.
pub(crate) async fn start(
    tx: &mut Transaction<'_, Postgres>,
    t: &T,
    scenario: Uuid,
    source: &str,
    started_by: Option<Uuid>,
    acting: Option<Uuid>,
) -> ApiResult<Option<Uuid>> {
    type Row = (String, bool, i32, Value, Option<Uuid>);
    let row: Option<Row> = sqlx::query_as(
        "SELECT c.name, c.is_active, c.version, v.steps, v.created_by
           FROM scenarios c JOIN scenario_versions v ON v.scenario_id = c.id AND v.version = c.version
          WHERE c.id = $1",
    )
    .bind(scenario)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((name, active, version, steps, author)) = row else {
        return Err(ApiError::bad_request("scenario_not_found", "Сценарий не найден."));
    };
    if !active {
        return Err(ApiError::bad_request("scenario_inactive", "Сценарий выключен."));
    }
    let Some(acting) = acting.or(author) else {
        return Err(ApiError::bad_request(
            "scenario_no_author",
            "У версии сценария нет автора: сохраните сценарий заново.",
        ));
    };
    let active: bool = sqlx::query_scalar("SELECT coalesce((SELECT is_active FROM users WHERE id = $1), false)")
        .bind(acting)
        .fetch_one(&mut **tx)
        .await?;
    if !active {
        return Err(ApiError::bad_request(
            "scenario_author_inactive",
            "Пользователь, от имени которого действует сценарий (автор версии), отключён: сохраните сценарий заново.",
        ));
    }
    // Вручную и по кадровому событию (сменилась дата) — не второй незавершённый запуск; шаблоном, формой и правилом — вообще не повторно: правило по
    // изменённой заявке не перезапускает выполненный или отменённый сценарий.
    let again: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM scenario_runs WHERE ticket_id = $1 AND scenario_id = $2
                         AND ($3 OR status IN ('running', 'waiting', 'stopped')))",
    )
    .bind(t.id)
    .bind(scenario)
    .bind(!matches!(source, "manual" | "hr"))
    .fetch_one(&mut **tx)
    .await?;
    if again {
        return Ok(None);
    }
    let steps: Vec<StepDef> = serde_json::from_value(steps).map_err(ApiError::internal)?;
    // Сценарий могли изменить после проверки триггера: решает версия, которая запускается.
    if matches!(source, "trigger" | "hr") && !gated(&steps) {
        return Err(ApiError::bad_request("scenario_not_gated", NOT_GATED));
    }
    let run: Uuid = sqlx::query_scalar(
        "INSERT INTO scenario_runs (scenario_id, version, ticket_id, source, started_by, acting_user, current_step)
         VALUES ($1, $2, $3, $4, $5, $6, 1) RETURNING id",
    )
    .bind(scenario)
    .bind(version)
    .bind(t.id)
    .bind(source)
    .bind(started_by)
    .bind(acting)
    .fetch_one(&mut **tx)
    .await?;
    for (i, d) in steps.iter().enumerate() {
        let first = i == 0;
        sqlx::query(
            "INSERT INTO scenario_run_steps (run_id, position, kind, title, params, status, attempt, run_if)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(run)
        .bind(i as i32 + 1)
        .bind(&d.kind)
        .bind(d.title.trim())
        .bind(json!(d.params))
        .bind(if first { "queued" } else { "pending" })
        .bind(i32::from(first))
        .bind(&d.when)
        .execute(&mut **tx)
        .await?;
    }
    let lang = lang_tx(tx).await?;
    let text = format!("Запущен сценарий «{name}» (версия {version}), шагов: {}.", steps.len());
    say(tx, t.id, lang, &tr_to(lang, &text)).await?;
    tickets::event(tx, t.id, started_by, "scenario", Value::Null, json!({"scenario": name, "status": "started"}))
        .await?;
    let source_kind = if started_by.is_some() { AuditSource::Portal } else { AuditSource::Job };
    audit::record(
        &mut **tx,
        &Actor { user_id: started_by, on_behalf_of: Some(acting), ..Actor::default() },
        Entry::new("helpdesk.scenario.start", source_kind)
            .object("scenario_run", run)
            .details(json!({"scenario": scenario, "version": version, "ticket": t.number, "source": source})),
    )
    .await?;
    dispatch_soon(&mut **tx, &format!("scenario-dispatch:{run}:start")).await?;
    Ok(Some(run))
}

/// Язык записей в ленте — язык установки.
async fn lang_tx(tx: &mut Transaction<'_, Postgres>) -> ApiResult<Lang> {
    let s: pult_core::settings::LocaleSettings = settings::load(&mut **tx).await?;
    Ok(Lang::parse(&s.default_locale))
}

/// Запуск без человека (шаблон, форма, правило): от имени автора версии. Отказ (сценарий выключен, автор
/// отключён) не мешает созданию заявки: он виден в заявке, в журнале аудита и колокольчиком исполнителю.
pub(crate) async fn start_auto(
    tx: &mut Transaction<'_, Postgres>,
    t: &T,
    scenario: Uuid,
    source: &str,
) -> ApiResult<()> {
    let mut sp = sqlx::Acquire::begin(&mut **tx).await?;
    let e = match start(&mut sp, t, scenario, source, None, None).await {
        Ok(_) => {
            sp.commit().await?;
            return Ok(());
        }
        Err(e) => e,
    };
    sp.rollback().await?;
    if transient(&e) {
        return Err(e);
    }
    tracing::warn!(ticket = t.number, %scenario, error = %e, "сценарий не запущен");
    let name: String = sqlx::query_scalar("SELECT coalesce((SELECT name FROM scenarios WHERE id = $1), '')")
        .bind(scenario)
        .fetch_one(&mut **tx)
        .await?;
    let lang = lang_tx(tx).await?;
    let reason = tr_to(lang, &error_text(&e)).into_owned();
    let line = tr_to(lang, &format!("Сценарий «{name}» не запущен: {reason}")).into_owned();
    say(tx, t.id, lang, &line).await?;
    audit::record(
        &mut **tx,
        &Actor::system(),
        Entry::new("helpdesk.scenario.start_refused", AuditSource::Job)
            .object("scenario", scenario)
            .details(json!({"ticket": t.number, "source": source, "error": e.to_string()})),
    )
    .await?;
    if let Some(u) = t.assignee_id {
        notify::bell(tx, u, "helpdesk.scenario", t).await?;
    }
    Ok(())
}

/// Сценарии шаблона и формы каталога услуг — при создании заявки.
pub(crate) async fn auto_start(tx: &mut Transaction<'_, Postgres>, t: &T, template: Option<Uuid>) -> ApiResult<()> {
    let mut list: Vec<(Uuid, &str)> = Vec::new();
    if let Some(tpl) = template {
        let s: Option<Uuid> = sqlx::query_scalar("SELECT scenario_id FROM ticket_templates WHERE id = $1")
            .bind(tpl)
            .fetch_optional(&mut **tx)
            .await?
            .flatten();
        list.extend(s.map(|s| (s, "template")));
    }
    if let Some(c) = t.category_id {
        let s: Option<Uuid> = sqlx::query_scalar("SELECT scenario_id FROM ticket_categories WHERE id = $1")
            .bind(c)
            .fetch_optional(&mut **tx)
            .await?
            .flatten();
        if let Some(s) = s.filter(|s| !list.iter().any(|(x, _)| x == s)) {
            list.push((s, "form"));
        }
    }
    for (s, src) in list {
        start_auto(tx, t, s, src).await?;
    }
    Ok(())
}

/// Связать сценарий с шаблоном или категорией может только тот, кто настраивает сценарии: сценарий действует
/// от имени своего автора.
pub(crate) async fn check_link(
    core: &Core,
    user: &CurrentUser,
    before: Option<Uuid>,
    after: Option<Uuid>,
) -> ApiResult<()> {
    let Some(s) = after.filter(|a| Some(*a) != before) else { return Ok(()) };
    user.require(&MANAGE)?;
    let ok: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM scenarios WHERE id = $1 AND is_active)")
        .bind(s)
        .fetch_one(&core.db)
        .await?;
    if !ok {
        return Err(ApiError::bad_request("scenario_not_found", "Сценарий не найден или выключен."));
    }
    Ok(())
}

async fn dispatch_soon(ex: impl sqlx::PgExecutor<'_>, key: &str) -> ApiResult<()> {
    pult_jobs::enqueue(ex, &NewJob::new(JOB, json!({})).idempotency_key(key)).await.map_err(ApiError::internal)?;
    Ok(())
}

async fn enqueue_check(ex: impl sqlx::PgExecutor<'_>, step: Uuid) -> ApiResult<()> {
    pult_jobs::enqueue(ex, &NewJob::new(STEP_JOB, json!({"check": step}))).await.map_err(ApiError::internal)?;
    Ok(())
}

// ------------------------------------------------------------------ События

/// Итог операции каталога: если она — шаг сценария, шаг проверит итог своей задачей.
pub(crate) async fn on_operation(tx: &mut Transaction<'_, Postgres>, key: &str) -> ApiResult<()> {
    let Some(rest) = key.strip_prefix(KEY_PREFIX) else { return Ok(()) };
    let Some(step) = rest.split(':').next().and_then(|s| s.parse::<Uuid>().ok()) else { return Ok(()) };
    enqueue_check(&mut **tx, step).await
}

/// Итог шага выдачи (или отказ владельца) по запросу доступа шага сценария.
pub(crate) async fn on_access(tx: &mut Transaction<'_, Postgres>, req: Uuid) -> ApiResult<()> {
    let row: Option<(Option<Uuid>, Option<Uuid>)> =
        sqlx::query_as("SELECT scenario_step_id, revoke_step_id FROM access_requests WHERE id = $1")
            .bind(req)
            .fetch_optional(&mut **tx)
            .await?;
    for s in row.into_iter().flat_map(|(a, b)| [a, b]).flatten() {
        enqueue_check(&mut **tx, s).await?;
    }
    Ok(())
}

/// Пункт чек-листа выполнен: шаг «пункт», «проверка ПК» или «решить заявку» идёт дальше.
pub(crate) async fn on_item_done(tx: &mut Transaction<'_, Postgres>, item: Uuid) -> ApiResult<()> {
    let steps: Vec<Uuid> = sqlx::query_scalar(
        "SELECT s.id FROM scenario_run_steps s
          WHERE s.status = 'waiting'
            AND (s.checklist_item_id = $1
                 OR (s.kind = 'resolve' AND s.run_id IN (SELECT r.id FROM scenario_runs r
                       JOIN ticket_checklist_items i ON i.ticket_id = r.ticket_id WHERE i.id = $1)))",
    )
    .bind(item)
    .fetch_all(&mut **tx)
    .await?;
    for s in steps {
        enqueue_check(&mut **tx, s).await?;
    }
    Ok(())
}

// ------------------------------------------------------------------ Очередь

/// Шаг `running` дольше этого без своей задачи, операций каталога и выдачи — завис (задача потерялась).
const STUCK_MINUTES: i32 = 30;

/// Проход: ожидания, срок которых настал, зависшие шаги и шаги из очереди (если робот не остановлен и лимит не
/// исчерпан). Ошибка одного шага не мешает остальным. Возвращает число начатых шагов.
pub async fn tick(core: &Core) -> ApiResult<usize> {
    let due: Vec<Uuid> = sqlx::query_scalar(
        "SELECT s.id FROM scenario_run_steps s JOIN scenario_runs r ON r.id = s.run_id
          WHERE s.status = 'waiting' AND r.status IN ('running', 'waiting')
            AND ((s.kind = 'wait_date' AND s.wait_until <= now())
                 OR s.kind = 'resolve'
                 OR (s.kind IN ('checklist', 'inventory_check', 'access.room_printers') AND s.approval IS NULL
                     AND (s.checklist_item_id IS NULL
                          OR EXISTS (SELECT 1 FROM ticket_checklist_items i
                                      WHERE i.id = s.checklist_item_id AND i.done_at IS NOT NULL))))
          ORDER BY s.wait_until NULLS LAST LIMIT 200",
    )
    .fetch_all(&core.db)
    .await?;
    for s in due {
        if let Err(e) = check_step(core, s).await {
            tracing::warn!(step = %s, error = %e, "сценарии: проверка шага не удалась, остальные идут дальше");
        }
    }
    let stuck: Vec<(Uuid, i32)> = sqlx::query_as(
        "SELECT s.id, s.attempt FROM scenario_run_steps s JOIN scenario_runs r ON r.id = s.run_id
          WHERE s.status = 'running' AND r.status IN ('running', 'waiting')
            AND s.started_at < now() - make_interval(mins => $2)
            AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.kind = $1 AND j.status IN ('queued', 'running')
                             AND (j.payload->>'step' = s.id::text OR j.payload->>'check' = s.id::text))
            AND NOT EXISTS (SELECT 1 FROM directory_operations o
                             WHERE o.robot AND o.idempotency_key LIKE 'robot:scn:' || s.id::text || ':%'
                               AND o.status NOT IN ('done', 'failed'))
            AND NOT EXISTS (SELECT 1 FROM access_requests q
                             WHERE (q.scenario_step_id = s.id OR q.revoke_step_id = s.id)
                               AND (q.status IN ('new', 'pending') OR q.pending IS NOT NULL))
          LIMIT 50",
    )
    .bind(STEP_JOB)
    .bind(STUCK_MINUTES)
    .fetch_all(&core.db)
    .await?;
    if !stuck.is_empty() {
        let lang = l10n::default_lang(&core.db).await;
        for (id, attempt) in stuck {
            let msg =
                tr_to(lang, "шаг завис: его задача не выполняется. Нажмите «Продолжить» — сделанное не повторится.");
            if let Err(e) = fail_now(core, id, attempt, msg.into_owned(), lang).await {
                tracing::warn!(step = %id, error = %e, "сценарии: зависший шаг не остановлен");
            }
        }
    }
    let mut n = 0;
    while n < BATCH {
        match dispatch_one(core).await {
            Ok(true) => n += 1,
            Ok(false) => break,
            Err(e) => {
                tracing::warn!(error = %e, "сценарии: шаг не начат");
                break;
            }
        }
    }
    Ok(n)
}

/// Захватить шаг из очереди (`queued` → `running`) и поставить его задачу. Под блокировкой очереди робота:
/// «Остановить робота» действует сразу, лимит в час — общий с выдачей доступа.
async fn dispatch_one(core: &Core) -> ApiResult<bool> {
    let mut tx = core.db.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)").bind(robot::LOCK).execute(&mut *tx).await?;
    let s: RobotSettings = settings::load(&mut *tx).await?;
    if s.stopped {
        return Ok(false);
    }
    let limit_ok = robot::used_last_hour(&mut *tx).await? < i64::from(s.max_per_hour);
    let row: Option<(Uuid, i32)> = sqlx::query_as(
        "SELECT s.id, s.attempt FROM scenario_run_steps s JOIN scenario_runs r ON r.id = s.run_id
          WHERE s.status = 'queued' AND r.status = 'running'
            AND ($1 OR (s.kind NOT LIKE 'ad.%' AND s.kind NOT LIKE 'access.%'))
          ORDER BY r.created_at, s.position LIMIT 1 FOR UPDATE OF s SKIP LOCKED",
    )
    .bind(limit_ok)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id, attempt)) = row else {
        if !limit_ok {
            tracing::info!(limit = s.max_per_hour, "сценарии: лимит операций робота в час исчерпан, очередь ждёт");
        }
        return Ok(false);
    };
    sqlx::query("UPDATE scenario_run_steps SET status = 'running', started_at = now(), error = NULL WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    pult_jobs::enqueue(
        &mut *tx,
        &NewJob::new(STEP_JOB, json!({"step": id, "attempt": attempt}))
            .idempotency_key(format!("scenario-step:{id}:{attempt}")),
    )
    .await
    .map_err(ApiError::internal)?;
    tx.commit().await?;
    Ok(true)
}

/// Задача [`STEP_JOB`]: выполнить шаг или проверить его итог. `last` — последняя попытка задачи: временная
/// ошибка (нет связи с AD или базой) тогда останавливает шаг, а не оставляет его «выполняется» навсегда.
pub async fn run_job(core: &Core, payload: &Value, last: bool) -> ApiResult<()> {
    let id = |k: &str| payload.get(k).and_then(Value::as_str).and_then(|s| s.parse::<Uuid>().ok());
    if let Some(step) = id("check") {
        return check_step(core, step).await;
    }
    let (Some(step), Some(attempt)) = (id("step"), payload.get("attempt").and_then(Value::as_i64)) else {
        return Ok(());
    };
    let attempt = attempt as i32;
    match run_step(core, step, attempt).await {
        Err(e) if last && transient(&e) => {
            tracing::warn!(%step, error = %e, "сценарии: попытки шага исчерпаны");
            let lang = l10n::default_lang(&core.db).await;
            let msg = tr_to(
                lang,
                "нет связи с каталогом AD или базой: попытки исчерпаны. Нажмите «Продолжить», когда связь появится.",
            );
            fail_now(core, step, attempt, msg.into_owned(), lang).await
        }
        r => r,
    }
}

#[derive(sqlx::FromRow, Clone)]
struct StepRow {
    id: Uuid,
    run_id: Uuid,
    position: i32,
    kind: String,
    title: String,
    params: Value,
    status: String,
    attempt: i32,
    approval: Option<String>,
    approver_kind: Option<String>,
    checklist_item_id: Option<Uuid>,
    wait_until: Option<OffsetDateTime>,
    result: Option<Value>,
    run_if: Option<String>,
    ticket_id: Uuid,
    acting_user: Uuid,
    started_by: Option<Uuid>,
    run_status: String,
    /// Чем запущен сценарий: `manual`, `template`, `form`, `rule`, `trigger`.
    source: String,
    scenario_name: String,
}

const STEP_SQL: &str = "SELECT s.id, s.run_id, s.position, s.kind, s.title, s.params, s.status, s.attempt, s.approval,
        s.approver_kind, s.checklist_item_id, s.wait_until, s.result, s.run_if, r.ticket_id, r.acting_user, r.started_by,
        r.status AS run_status, r.source, c.name AS scenario_name
   FROM scenario_run_steps s JOIN scenario_runs r ON r.id = s.run_id JOIN scenarios c ON c.id = r.scenario_id";

/// Заблокировать шаг. Порядок везде один: сначала запуск, потом шаг.
async fn lock_step(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<Option<StepRow>, sqlx::Error> {
    sqlx::query(
        "SELECT r.id FROM scenario_runs r WHERE r.id = (SELECT run_id FROM scenario_run_steps WHERE id = $1) FOR UPDATE",
    )
    .bind(id)
    .execute(&mut **tx)
    .await?;
    sqlx::query_as(&format!("{STEP_SQL} WHERE s.id = $1 FOR UPDATE OF s")) // SAFE: константа
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
}

impl StepRow {
    fn kind(&self) -> Option<StepKind> {
        StepKind::parse(&self.kind)
    }

    fn label(&self) -> String {
        if self.title.trim().is_empty() { self.kind.clone() } else { self.title.clone() }
    }

    fn expected(&self) -> usize {
        self.result.as_ref().and_then(|r| r.get("expected")).and_then(Value::as_u64).unwrap_or(0) as usize
    }

    fn active(&self) -> bool {
        matches!(self.status.as_str(), "running" | "waiting")
    }

    /// Закреплённый состав «Весь выданный доступ».
    fn frozen(&self) -> Option<Vec<Uuid>> {
        frozen(self.result.as_ref())
    }

    /// Шаг выполняется этой попыткой, запуск не отменён и не остановлен.
    fn current(&self, attempt: i32) -> bool {
        self.status == "running" && self.attempt == attempt && matches!(self.run_status.as_str(), "running" | "waiting")
    }
}

fn frozen(result: Option<&Value>) -> Option<Vec<Uuid>> {
    serde_json::from_value(result?.get("revoke")?.clone()).ok()
}

/// Закрепить состав шагов «Весь выданный доступ» запуска с позиции `from`: согласующий видит, что заберут, а
/// выданное позже останется. Уже закреплённое не меняется. Возвращает текст для согласования.
async fn freeze_revokes(db: &PgPool, run: Uuid, from: i32, r: &Resolver<'_>, lang: Lang) -> ApiResult<String> {
    type Row = (Uuid, Value, Option<Value>, Option<String>);
    let steps: Vec<Row> = sqlx::query_as(
        "SELECT id, params, result, run_if FROM scenario_run_steps
          WHERE run_id = $1 AND position >= $2 AND kind = 'access.revoke' AND status NOT IN ('done', 'skipped')
          ORDER BY position",
    )
    .bind(run)
    .bind(from)
    .fetch_all(db)
    .await?;
    let mut out = String::new();
    for (id, params, result, when) in steps {
        let defs: BTreeMap<String, Source> = serde_json::from_value(params).unwrap_or_default();
        let p = P { defs: &defs, r };
        if !p.flag("all") || when.is_some_and(|k| !r.filled(&k)) {
            continue;
        }
        let ids = match (frozen(result.as_ref()), p.person_of(db, "person").await?) {
            (Some(ids), _) => ids,
            (None, Ok(Some(person))) => {
                let ids: Vec<Uuid> =
                    sqlx::query_scalar("SELECT id FROM access_requests WHERE person_id = $1 AND status = 'done'")
                        .bind(person)
                        .fetch_all(db)
                        .await?;
                sqlx::query(
                    "UPDATE scenario_run_steps
                        SET result = coalesce(result, '{}'::jsonb) || jsonb_build_object('revoke', $2::jsonb) WHERE id = $1",
                )
                .bind(id)
                .bind(json!(ids))
                .execute(db)
                .await?;
                ids
            }
            (None, _) => continue,
        };
        let names: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT r.name FROM access_requests q JOIN access_resources r ON r.id = q.resource_id
              WHERE q.id = ANY($1) ORDER BY r.name",
        )
        .bind(&ids)
        .fetch_all(db)
        .await?;
        out.push(' ');
        out.push_str(&if names.is_empty() {
            tr_to(lang, "Выданного через Pult доступа нет.").into_owned()
        } else {
            tr_to(lang, &format!("Будет забран доступ: {}.", names.join(", "))).into_owned()
        });
    }
    Ok(out)
}

/// Ошибка, при которой шаг повторит задача: AD или база недоступны.
fn transient(e: &ApiError) -> bool {
    matches!(e, ApiError::Unavailable { .. } | ApiError::Internal(_))
}

fn error_text(e: &ApiError) -> String {
    match e {
        ApiError::Forbidden => {
            "Отказано: у роли «Робот» или у того, от чьего имени действует сценарий, нет права на это действие, либо объект вне разрешённой области, либо это его собственная учётка.".into()
        }
        ApiError::NotFound => "Каталог AD выключен или объект не найден.".into(),
        other => other.to_string(),
    }
}

/// Можно ли делать следующее действие шага. Под блокировкой запуска и шага: шаг выполняется этой попыткой,
/// запуск не отменён. «Остановить робота» (и исчерпанный лимит операций в час, `limit`) возвращают шаг в очередь
/// новой попыткой: он продолжится, когда робота запустят, а сделанное найдётся по ключам.
async fn may_go(core: &Core, id: Uuid, attempt: i32, limit: bool) -> ApiResult<bool> {
    let mut tx = core.db.begin().await?;
    let Some(st) = lock_step(&mut tx, id).await?.filter(|s| s.current(attempt)) else { return Ok(false) };
    let s: RobotSettings = settings::load(&mut *tx).await?;
    let limited = limit && robot::used_last_hour(&mut *tx).await? >= i64::from(s.max_per_hour);
    if !s.stopped && !limited {
        return Ok(true);
    }
    sqlx::query("UPDATE scenario_run_steps SET status = 'queued', attempt = attempt + 1 WHERE id = $1")
        .bind(st.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(false)
}

/// Объекты (операции AD, ресурсы) шагов запуска до `position` после последнего согласованного массового шага —
/// порог считается на весь запуск, его не обойти, разбив шаг на несколько.
async fn run_objects(db: &PgPool, run: Uuid, position: i32) -> ApiResult<usize> {
    let n: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum((s.result->>'expected')::int), 0) FROM scenario_run_steps s
          WHERE s.run_id = $1 AND s.position < $2 AND (s.kind LIKE 'ad.%' OR s.kind LIKE 'access.%')
            AND s.position > coalesce((SELECT max(m.position) FROM scenario_run_steps m
                                        WHERE m.run_id = $1 AND m.position < $2 AND m.approver_kind = 'mass'
                                          AND m.approval = 'approved'), 0)",
    )
    .bind(run)
    .bind(position)
    .fetch_one(db)
    .await?;
    Ok(n.max(0) as usize)
}

/// Выполнить шаг (задача [`STEP_JOB`]). Повторная доставка той же попытки ничего не повторяет: шаг уже не
/// `running` с этой попыткой, а операции каталога и запросы доступа находятся по своим ключам.
async fn run_step(core: &Core, id: Uuid, attempt: i32) -> ApiResult<()> {
    let lang = l10n::default_lang(&core.db).await;
    if !may_go(core, id, attempt, false).await? {
        return Ok(());
    }
    let st: Option<StepRow> =
        sqlx::query_as(&format!("{STEP_SQL} WHERE s.id = $1")).bind(id).fetch_optional(&core.db).await?; // SAFE: константа
    let Some(st) = st.filter(|s| s.current(attempt)) else { return Ok(()) };
    let Some(kind) = st.kind() else {
        return fail_now(core, id, attempt, format!("Неизвестный вид шага «{}».", st.kind), lang).await;
    };
    let t = ticket_ctx(&core.db, st.ticket_id).await?;
    let defs: BTreeMap<String, Source> = serde_json::from_value(st.params.clone()).unwrap_or_default();
    let mut r = Resolver::new(&core.db, &t, &st.scenario_name).await?;
    r.run = Some((st.run_id, st.position));
    // Условие шага (у согласования его нет — защита в глубину): поля нет в форме категории заявки — ошибка;
    // поле не заполнено — шаг пропускается.
    let condition = st.run_if.as_deref().filter(|_| kind != StepKind::Approval);
    if let Some(key) = condition
        && !form_keys(&core.db, t.category_id).await?.iter().any(|k| k == key)
    {
        return fail_now(core, id, attempt, tr_to(lang, &condition_error(key)).into_owned(), lang).await;
    }
    if let Some(key) = condition.filter(|k| !r.filled(k)) {
        let mut tx = core.db.begin().await?;
        if let Some(st) = lock_step(&mut tx, id).await?.filter(|s| s.current(attempt)) {
            let text = tr_to(lang, &format!("пропущен: поле формы «{key}» не заполнено.")).into_owned();
            finish(&mut tx, &st, Done::Skipped { text }, lang).await?;
        }
        tx.commit().await?;
        return Ok(());
    }
    // Событие, по которому создана заявка, ещё верно? Между заявкой и согласованием учётку могли продлить.
    let hr = st.source == "hr";
    let holds = match st.source.as_str() {
        "trigger" if writes(kind) => crate::triggers::fact_holds(core, st.run_id).await?,
        "hr" if writes(kind) => crate::hr::holds(core, st.run_id).await?,
        _ => true,
    };
    if !holds {
        let mut tx = core.db.begin().await?;
        if lock_step(&mut tx, id).await?.is_some_and(|s| s.current(attempt)) {
            abandon(&mut tx, st.run_id, lang, hr).await?;
        }
        tx.commit().await?;
        return Ok(());
    }
    r.frozen = st.frozen();
    let p = P { defs: &defs, r: &r };
    // Смена профиля при повторе — список операций первого выполнения: профили и справочник могли измениться,
    // а сделанное найдётся по ключам (вид и группа).
    let saved = if kind == StepKind::ChangeProfile { saved_profile(&st) } else { None };
    let pl = match saved {
        Some((list, notes)) => p.subject(&core.db, "person").await?.map(|subject| Plan::Profile {
            ops: list
                .into_iter()
                .map(|o| OpPlan { kind: o.kind, subject, group: Some(o.group), params: Params::default() })
                .collect(),
            notes,
        }),
        None => plan(&core.db, kind, &p).await?,
    };
    let pl = match pl {
        Ok(pl) => pl,
        Err(msg) => return fail_now(core, id, attempt, tr_to(lang, &msg).into_owned(), lang).await,
    };
    // Менять нечего (значения не заполнены, группы профилей совпадают) — шаг выполнен без операций.
    let nothing = match &pl {
        Plan::Ops(ops) if ops.is_empty() => Some("менять нечего: значения не заполнены."),
        Plan::Profile { ops, .. } if ops.is_empty() => Some("группы профилей совпадают — менять нечего."),
        _ => None,
    };
    if let Some(text) = nothing {
        let mut tx = core.db.begin().await?;
        if let Some(st) = lock_step(&mut tx, id).await?.filter(|s| s.current(attempt)) {
            let mut text = tr_to(lang, text).into_owned();
            if let Plan::Profile { notes, .. } = &pl {
                text = format!(
                    "{} {text}",
                    notes.iter().map(|n| tr_to(lang, n).into_owned()).collect::<Vec<_>>().join(" ")
                );
            }
            finish(&mut tx, &st, Done::Ok { text, result: None }, lang).await?;
        }
        tx.commit().await?;
        return Ok(());
    }
    let s: RobotSettings = settings::load(&core.db).await?;
    if pl.counts() && st.approval.as_deref() != Some("approved") {
        let before = run_objects(&core.db, st.run_id, st.position).await?;
        let total = before + pl.objects();
        if exceeds(total, s.mass_threshold) {
            let list = match kind {
                StepKind::Revoke => freeze_revokes(&core.db, st.run_id, st.position, &r, lang).await?,
                _ => String::new(),
            };
            let ex = excluded(&core.db, &st, &t, &r).await?;
            return ask_mass(core, &st, attempt, pl.objects(), before, &list, &ex, lang).await;
        }
    }
    let basis = format!("Заявка #{}: сценарий «{}», шаг {} «{}».", t.number, st.scenario_name, st.position, st.label());
    let basis = tr_to(lang, &basis).into_owned();
    match pl {
        Plan::Ops(list) => run_ops(core, &st, &t, list, false, basis, lang).await,
        Plan::Profile { ops, notes } => {
            let notes: Vec<String> = notes.iter().map(|n| tr_to(lang, n).into_owned()).collect();
            let saved: Vec<SavedOp> =
                ops.iter().filter_map(|o| Some(SavedOp { kind: o.kind, group: o.group.clone()? })).collect();
            sqlx::query(
                "UPDATE scenario_run_steps
                    SET result = coalesce(result, '{}'::jsonb) || jsonb_build_object('notes', $2::text[], 'ops', $3::jsonb)
                  WHERE id = $1",
            )
            .bind(st.id)
            .bind(&notes)
            .bind(json!(saved))
            .execute(&core.db)
            .await?;
            run_ops(core, &st, &t, ops, true, basis, lang).await
        }
        Plan::Create(inp) => run_create(core, &st, &t, *inp, basis, lang).await,
        mut other => {
            let mut ex = Vec::new();
            if let Plan::Approval { text, .. } = &mut other {
                ex = excluded(&core.db, &st, &t, &r).await?;
                let list = freeze_revokes(&core.db, st.run_id, st.position, &r, lang).await?;
                if !list.is_empty() {
                    let body = text.take().unwrap_or_else(|| tr_to(lang, APPROVAL_TEXT).into_owned());
                    *text = Some(body + &list);
                }
            }
            let mut tx = core.db.begin().await?;
            let Some(st) = lock_step(&mut tx, id).await?.filter(|s| s.current(attempt)) else {
                return Ok(());
            };
            run_local(core, &mut tx, &st, other, &ex, lang).await?;
            tx.commit().await?;
            Ok(())
        }
    }
}

/// Кто не согласует шаг запуска: заявитель, запустивший, тот, от чьего имени действует робот, и пользователи
/// сотрудников, которых касаются шаги запуска.
async fn excluded(db: &PgPool, st: &StepRow, t: &TicketCtx, r: &Resolver<'_>) -> ApiResult<Vec<Uuid>> {
    let mut persons: Vec<Uuid> = t.requester_id.into_iter().collect();
    let all: Vec<Value> = sqlx::query_scalar("SELECT params FROM scenario_run_steps WHERE run_id = $1")
        .bind(st.run_id)
        .fetch_all(db)
        .await?;
    for v in all {
        let defs: BTreeMap<String, Source> = serde_json::from_value(v).unwrap_or_default();
        if let Ok(Some(p)) = (P { defs: &defs, r }).id("person") {
            persons.push(p);
        }
    }
    let mut users: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM users WHERE person_id = ANY($1)").bind(&persons).fetch_all(db).await?;
    users.extend(t.requester_user_id);
    users.extend(st.started_by);
    // Кто подавал и разбирал кадровое событие заявки.
    let involved: Vec<Uuid> = sqlx::query_scalar("SELECT unnest(involved) FROM hr_events WHERE ticket_id = $1")
        .bind(st.ticket_id)
        .fetch_all(db)
        .await?;
    users.extend(involved);
    users.push(st.acting_user);
    users.sort_unstable();
    users.dedup();
    Ok(users)
}

/// Место операции смены профиля в ключе: вид и группа, а не номер в списке — ключ не зависит от порядка.
/// FNV-1a нормализованного DN: в ключе нет `:` и символов шаблона LIKE.
fn group_slot(kind: Kind, group: &str) -> String {
    let norm: String = group.split(',').map(|p| p.trim().to_lowercase()).collect::<Vec<_>>().join(",");
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in norm.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{}{h:016x}", if kind == Kind::RemoveMember { "r" } else { "a" })
}

/// Шаг, которому принадлежит операция каталога с этим ключом.
pub(crate) fn step_of(key: &str) -> Option<Uuid> {
    key.strip_prefix(KEY_PREFIX)?.split(':').next()?.parse().ok()
}

/// Неудавшаяся (не отклонённая) операция шага на этом месте — последняя по времени.
async fn failed_op(db: &PgPool, step: Uuid, i: &str) -> ApiResult<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM directory_operations
          WHERE robot AND idempotency_key LIKE $1 AND status = 'failed' AND approval IS DISTINCT FROM 'rejected'
          ORDER BY created_at DESC LIMIT 1",
    )
    .bind(format!("{KEY_PREFIX}{step}:{i}:%"))
    .fetch_optional(db)
    .await?)
}

/// Операция шага на этом месте уже выполнена или ещё выполняется (какой-либо попыткой): новую не ставить.
async fn index_taken(db: &PgPool, step: Uuid, i: &str) -> ApiResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM directory_operations
                         WHERE robot AND idempotency_key LIKE $1 AND status <> 'failed')",
    )
    .bind(format!("{KEY_PREFIX}{step}:{i}:%"))
    .fetch_one(db)
    .await?)
}

/// Операции каталога шага: каждая — со своим ключом; сделанные и идущие с прежних попыток не повторяются.
/// Место в ключе — номер операции, а при `by_group` (смена профиля) — вид и группа.
/// Перед каждой — проверка «робот не остановлен, лимит не исчерпан, шаг не отменён».
async fn run_ops(
    core: &Core,
    st: &StepRow,
    t: &TicketCtx,
    list: Vec<OpPlan>,
    by_group: bool,
    basis: String,
    lang: Lang,
) -> ApiResult<()> {
    set_expected(&core.db, st.id, list.len()).await?;
    for (i, o) in list.into_iter().enumerate() {
        let i = match (&o.group, by_group) {
            (Some(g), true) => group_slot(o.kind, g),
            _ => i.to_string(),
        };
        if index_taken(&core.db, st.id, &i).await? {
            continue;
        }
        if !may_go(core, st.id, st.attempt, true).await? {
            return Ok(());
        }
        // Перенос и увольнение после ошибки продолжаются той же операцией (сделанные шаги, согласование).
        if matches!(o.kind, Kind::Move | Kind::Offboard)
            && let Some(op) = failed_op(&core.db, st.id, &i).await?
        {
            match dir_create::retry_robot(core, st.acting_user, op).await {
                Ok(_) => continue,
                Err(e) if transient(&e) => return Err(e),
                Err(e) => {
                    return fail_now(core, st.id, st.attempt, tr_to(lang, &error_text(&e)).into_owned(), lang).await;
                }
            }
        }
        let target = match o.subject {
            Subject::Person(p) => Target::Person(p),
            Subject::Account(a) => Target::Account(a),
            // Только в предпросмотре: при выполнении «новая учётка» уже найдена.
            Subject::New => {
                let msg = tr_to(lang, "Новой учётки нет: шаг «Создать учётку AD» этого запуска её не создал.");
                return fail_now(core, st.id, st.attempt, msg.into_owned(), lang).await;
            }
        };
        let n = NewOperation {
            kind: o.kind,
            target,
            group_dn: o.group,
            params: o.params,
            basis: basis.clone(),
            ticket_id: Some(t.id),
            checklist_item_id: None,
            idempotency_key: format!("{KEY_PREFIX}{}:{i}:{}", st.id, st.attempt),
            own_allowed: false,
        };
        match ops::request_robot_for(core, st.acting_user, n).await {
            Ok(_) => {}
            Err(e) if transient(&e) => return Err(e),
            Err(e) => return fail_now(core, st.id, st.attempt, tr_to(lang, &error_text(&e)).into_owned(), lang).await,
        }
    }
    // Итоги, которые уже есть (повтор с тем же ключом), — сразу.
    enqueue_check(&core.db, st.id).await
}

/// Создание учётки: одна операция на шаг; «Продолжить» после ошибки повторяет её (с места остановки).
async fn run_create(
    core: &Core,
    st: &StepRow,
    t: &TicketCtx,
    inp: NewUserInput,
    basis: String,
    lang: Lang,
) -> ApiResult<()> {
    set_expected(&core.db, st.id, 1).await?;
    let key = format!("{KEY_PREFIX}{}:0:0", st.id);
    let existing: Option<(Uuid, String, Option<String>)> =
        sqlx::query_as("SELECT id, status, approval FROM directory_operations WHERE idempotency_key = $1")
            .bind(&key)
            .fetch_optional(&core.db)
            .await?;
    let retry = matches!(&existing, Some((_, status, approval)) if status == "failed" && approval.as_deref() != Some("rejected"));
    if (existing.is_none() || retry) && !may_go(core, st.id, st.attempt, true).await? {
        return Ok(());
    }
    let r = match existing {
        Some((op, _, _)) if retry => dir_create::retry_robot(core, st.acting_user, op).await.map(|_| ()),
        Some(_) => Ok(()),
        None => {
            let req = CreateUserRequest {
                user: inp,
                basis,
                ticket_number: Some(t.number),
                checklist_item_id: None,
                idempotency_key: key,
                confirm: true,
            };
            dir_create::request_robot(core, st.acting_user, req).await.map(|_| ())
        }
    };
    match r {
        Ok(()) => enqueue_check(&core.db, st.id).await,
        Err(e) if transient(&e) => Err(e),
        Err(e) => fail_now(core, st.id, st.attempt, tr_to(lang, &error_text(&e)).into_owned(), lang).await,
    }
}

async fn set_expected(db: &PgPool, step: Uuid, n: usize) -> ApiResult<()> {
    sqlx::query(
        "UPDATE scenario_run_steps SET result = coalesce(result, '{}'::jsonb) || jsonb_build_object('expected', $2::int)
          WHERE id = $1",
    )
    .bind(step)
    .bind(n as i32)
    .execute(db)
    .await?;
    Ok(())
}

/// Остановить шаг с ошибкой (своей транзакцией): только если он всё ещё выполняется этой попыткой.
async fn fail_now(core: &Core, id: Uuid, attempt: i32, msg: String, lang: Lang) -> ApiResult<()> {
    let mut tx = core.db.begin().await?;
    if let Some(st) = lock_step(&mut tx, id).await?.filter(|s| s.current(attempt)) {
        finish(&mut tx, &st, Done::Failed { error: msg, terminal: false }, lang).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Массовый шаг (порог — на шаг и на весь запуск): ждёт отдельного согласования второго инженера.
/// `list` — что затронет (для отзыва — ресурсы).
#[allow(clippy::too_many_arguments)]
async fn ask_mass(
    core: &Core,
    st: &StepRow,
    attempt: i32,
    n: usize,
    before: usize,
    list: &str,
    excluded: &[Uuid],
    lang: Lang,
) -> ApiResult<()> {
    let mut tx = core.db.begin().await?;
    let Some(st) = lock_step(&mut tx, st.id).await?.filter(|s| s.current(attempt)) else {
        return Ok(());
    };
    // Объекты шага — в порог запуска, даже пока он ждёт.
    sqlx::query(
        "UPDATE scenario_run_steps SET result = coalesce(result, '{}'::jsonb) || jsonb_build_object('expected', $2::int)
          WHERE id = $1",
    )
    .bind(st.id)
    .bind(n as i32)
    .execute(&mut *tx)
    .await?;
    let text = if before > 0 {
        format!(
            "Шаг затрагивает объектов: {n}, вместе с прежними шагами запуска — {} — больше порога, нужно согласование второго инженера.",
            before + n
        )
    } else {
        format!("Шаг затрагивает объектов: {n} — больше порога, нужно согласование второго инженера.")
    };
    let text = tr_to(lang, &text).into_owned() + list;
    wait_approval(&mut tx, &st, "mass", None, &text, excluded, lang).await?;
    tx.commit().await?;
    Ok(())
}

// ------------------------------------------------------------------ Шаги без операций каталога

/// Шаг, который выполняется в одной транзакции с захватом шага: выдача и отзыв (через очередь Р1),
/// согласование, пункт чек-листа, уведомление, ожидание, проверка ПК, решение заявки.
async fn run_local(
    core: &Core,
    tx: &mut Transaction<'_, Postgres>,
    st: &StepRow,
    pl: Plan,
    excluded: &[Uuid],
    lang: Lang,
) -> ApiResult<()> {
    match pl {
        Plan::Grant { person: Some(person), resources, until } => {
            ask_grants(tx, st, person, &resources, until).await?;
            let result = json!({"expected": resources.len()});
            set_waiting(tx, st, None, None, result).await?;
            enqueue_check(&mut **tx, st.id).await
        }
        Plan::Grant { person: None, .. } => {
            let error = tr_to(lang, "Новая учётка не связана с сотрудником справочника: доступ выдаётся сотруднику. Укажите сотрудника в шаге «Создать учётку AD» или выдайте доступ вручную.").into_owned();
            finish(tx, st, Done::Failed { error, terminal: false }, lang).await
        }
        Plan::Revoke { person: Some(person), resources, requests, .. } => {
            revoke(tx, st, person, &resources, requests.as_deref(), lang).await
        }
        Plan::Revoke { person: None, .. } => {
            let text = tr_to(lang, "выданного доступа нет — забирать нечего.").into_owned();
            finish(tx, st, Done::Ok { text, result: None }, lang).await
        }
        Plan::Printers { person, room, grant, manual } => printers(tx, st, person, &room, &grant, &manual, lang).await,
        Plan::Approval { approver, person, text } => {
            let body = text.unwrap_or_else(|| tr_to(lang, APPROVAL_TEXT).into_owned());
            wait_approval(tx, st, &approver, person, &body, excluded, lang).await
        }
        Plan::Checklist { title, password } => {
            let item = add_item(tx, st, &title).await?;
            set_waiting(tx, st, Some(item), None, json!({"password": password})).await
        }
        Plan::Notify { to, person, role, text } => {
            let n = send_notice(tx, st, &to, person, role.as_deref(), &text).await?;
            let text = if n == 0 {
                tr_to(lang, "уведомление не отправлено: получателей нет (проверьте, кому оно адресовано).").into_owned()
            } else {
                tr_to(lang, &format!("уведомление отправлено, получателей: {n}.")).into_owned()
            };
            finish(tx, st, Done::Ok { text, result: Some(json!({"sent": n})) }, lang).await
        }
        Plan::Wait { until } => {
            if until <= OffsetDateTime::now_utc() {
                let text = tr_to(lang, "дата наступила.").into_owned();
                return finish(tx, st, Done::Ok { text, result: None }, lang).await;
            }
            set_waiting(tx, st, None, Some(until), json!({})).await?;
            let text = tr_to(lang, &format!("ждёт до {}.", until.date())).into_owned();
            say(tx, st.ticket_id, lang, &step_line(st, lang, &text)).await
        }
        Plan::Inventory { person, what, resources } => inventory(core, tx, st, person, &what, &resources, lang).await,
        Plan::Resolve { text, closure_code } => {
            set_waiting(tx, st, None, None, json!({"text": text, "closure_code": closure_code})).await?;
            enqueue_check(&mut **tx, st.id).await
        }
        Plan::Ops(_) | Plan::Profile { .. } | Plan::Create(_) => Ok(()),
    }
}

/// Принтеры кабинета: ресурсы-группы — запросами доступа (согласует владелец, выдаёт робот), остальные — пунктом
/// чек-листа «Подключить принтеры: …» инженеру. Шаг ждёт и пункт, и выдачу.
#[allow(clippy::too_many_arguments)]
async fn printers(
    tx: &mut Transaction<'_, Postgres>,
    st: &StepRow,
    person: Option<Uuid>,
    room: &str,
    grant: &[Res],
    manual: &[String],
    lang: Lang,
) -> ApiResult<()> {
    let grant: &[Res] = if person.is_some() { grant } else { &[] };
    if grant.is_empty() && manual.is_empty() {
        let text = tr_to(lang, &format!("в кабинете {room} принтеров в «Оборудовании» нет.")).into_owned();
        return finish(tx, st, Done::Ok { text, result: None }, lang).await;
    }
    if let Some(p) = person
        && !grant.is_empty()
    {
        ask_grants(tx, st, p, grant, None).await?;
    }
    // «Продолжить» (например, после неудачной выдачи) не добавляет второй такой же пункт: пункт шага, если он ещё
    // есть в заявке, остаётся тем же.
    let existing: Option<Uuid> = match st.checklist_item_id {
        Some(item) => {
            sqlx::query_scalar("SELECT id FROM ticket_checklist_items WHERE id = $1 AND ticket_id = $2")
                .bind(item)
                .bind(st.ticket_id)
                .fetch_optional(&mut **tx)
                .await?
        }
        None => None,
    };
    let item = if manual.is_empty() {
        None
    } else if existing.is_some() {
        existing
    } else {
        let title = tr_to(lang, &format!("Подключить принтеры (кабинет {room}): {}", manual.join("; "))).into_owned();
        Some(add_item(tx, st, &title).await?)
    };
    set_waiting(tx, st, item, None, json!({"expected": grant.len(), "printers": manual})).await?;
    enqueue_check(&mut **tx, st.id).await
}

/// Шаг ждёт события (пункт, дата, решение заявки): задача отпущена, сценарий — «ждёт».
async fn set_waiting(
    tx: &mut Transaction<'_, Postgres>,
    st: &StepRow,
    item: Option<Uuid>,
    until: Option<OffsetDateTime>,
    result: Value,
) -> ApiResult<()> {
    sqlx::query(
        "UPDATE scenario_run_steps SET status = 'waiting', checklist_item_id = coalesce($2, checklist_item_id),
                wait_until = $3, result = coalesce(result, '{}'::jsonb) || $4
          WHERE id = $1",
    )
    .bind(st.id)
    .bind(item)
    .bind(until)
    .bind(result)
    .execute(&mut **tx)
    .await?;
    sqlx::query("UPDATE scenario_runs SET status = 'waiting' WHERE id = $1 AND status = 'running'")
        .bind(st.run_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Выдать доступ механизмом Р1: запрос доступа шага, согласование владельцем ресурса, очередь робота. Шаг
/// ждёт (задачу не держит), итог приходит событием. Повтор («Продолжить») — от имени нажавшего: неудавшаяся
/// выдача ставится заново, запрос со снятым согласованием (ресурс изменили) снова уходит владельцу.
/// `until` — срок доступа: после него робот заберёт доступ сам (владелец может изменить при согласовании).
async fn ask_grants(
    tx: &mut Transaction<'_, Postgres>,
    st: &StepRow,
    person: Uuid,
    resources: &[Res],
    until: Option<OffsetDateTime>,
) -> ApiResult<()> {
    let t: T = sqlx::query_as(&tickets::select_t("WHERE id = $1")).bind(st.ticket_id).fetch_one(&mut **tx).await?;
    let c = notify::ctx_tx(tx).await?;
    for r in resources {
        type Existing = (Uuid, String, Option<String>, Option<String>);
        let ex: Option<Existing> = sqlx::query_as(
            "SELECT id, status, pending, error FROM access_requests
              WHERE scenario_step_id = $1 AND resource_id = $2 FOR UPDATE",
        )
        .bind(st.id)
        .bind(r.id)
        .fetch_optional(&mut **tx)
        .await?;
        match ex {
            None => {
                sqlx::query(
                    "INSERT INTO access_requests (ticket_id, resource_id, person_id, status, approver_id, sent_at,
                                                  scenario_step_id, on_behalf_of, expires_at)
                     VALUES ($1, $2, $3, 'pending', $4, now(), $5, $6, $7)",
                )
                .bind(st.ticket_id)
                .bind(r.id)
                .bind(person)
                .bind(r.owner_id)
                .bind(st.id)
                .bind(st.acting_user)
                .bind(until)
                .execute(&mut **tx)
                .await?;
                access::ask_owner(tx, &t, r.owner_id, &r.name, &c).await?;
            }
            // Выдача не удалась: снова роботу — от имени нажавшего «Продолжить».
            Some((id, status, None, Some(_))) if status == "approved" => {
                sqlx::query("UPDATE access_requests SET on_behalf_of = $2 WHERE id = $1")
                    .bind(id)
                    .bind(st.acting_user)
                    .execute(&mut **tx)
                    .await?;
                robot::queue(tx, id, Step::Grant, None, json!({"scenario": st.scenario_name, "retry": true})).await?;
            }
            // Согласование снято (ресурс изменили) — снова владельцу.
            Some((id, status, _, _)) if status == "new" => {
                sqlx::query(
                    "UPDATE access_requests SET status = 'pending', approver_id = $2, sent_at = now(), on_behalf_of = $3,
                            decided_by = NULL, decided_at = NULL, decision_comment = NULL, error = NULL
                      WHERE id = $1",
                )
                .bind(id)
                .bind(r.owner_id)
                .bind(st.acting_user)
                .execute(&mut **tx)
                .await?;
                access::ask_owner(tx, &t, r.owner_id, &r.name, &c).await?;
            }
            // Ждёт владельца, в очереди робота или выдан — итог придёт событием; отказ владельца — проверка
            // шага завершит сценарий.
            Some((_, status, _, _)) => {
                tracing::debug!(step = %st.id, resource = %r.id, %status, "сценарий: запрос доступа шага уже есть");
            }
        }
    }
    Ok(())
}

/// Забрать доступ механизмом Р1: выданные запросы сотрудника (все или к этим ресурсам) — роботу на отзыв.
async fn revoke(
    tx: &mut Transaction<'_, Postgres>,
    st: &StepRow,
    person: Uuid,
    resources: &[Uuid],
    requests: Option<&[Uuid]>,
    lang: Lang,
) -> ApiResult<()> {
    // «Весь выданный доступ» после согласования: выданное позже не трогается — видно в ленте.
    if let Some(known) = requests {
        let later: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT r.name FROM access_requests q JOIN access_resources r ON r.id = q.resource_id
              WHERE q.person_id = $1 AND q.status = 'done' AND q.id <> ALL($2) ORDER BY r.name",
        )
        .bind(person)
        .bind(known)
        .fetch_all(&mut **tx)
        .await?;
        if !later.is_empty() {
            let text = format!("выдано после запроса согласования и остаётся: {}.", later.join(", "));
            say(tx, st.ticket_id, lang, &step_line(st, lang, &tr_to(lang, &text))).await?;
        }
    }
    let ids: Vec<Uuid> = sqlx::query_scalar(&format!(
        "SELECT q.id FROM access_requests q
          WHERE q.pending IS NULL AND q.status = 'done'
            AND (({REVOKE_SCOPE} AND q.revoke_step_id IS NULL) OR q.revoke_step_id = $5)
          FOR UPDATE" // SAFE: константа
    ))
    .bind(person)
    .bind(resources)
    .bind(st.ticket_id)
    .bind(requests)
    .bind(st.id)
    .fetch_all(&mut **tx)
    .await?;
    for id in &ids {
        sqlx::query(
            "UPDATE access_requests SET revoke_step_id = $2, on_behalf_of = $3, revoke_reason = 'scenario',
                    revoke_requested_by = $3
              WHERE id = $1",
        )
        .bind(id)
        .bind(st.id)
        .bind(st.acting_user)
        .execute(&mut **tx)
        .await?;
        robot::queue(tx, *id, Step::Revoke, Some(st.acting_user), json!({"scenario": st.scenario_name})).await?;
    }
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM access_requests WHERE revoke_step_id = $1")
        .bind(st.id)
        .fetch_one(&mut **tx)
        .await?;
    if total == 0 {
        let text = tr_to(lang, "выданного доступа нет — забирать нечего.").into_owned();
        return finish(tx, st, Done::Ok { text, result: None }, lang).await;
    }
    set_waiting(tx, st, None, None, json!({"expected": total})).await?;
    enqueue_check(&mut **tx, st.id).await
}

/// Пользователи сотрудника справочника.
async fn person_users(tx: &mut Transaction<'_, Postgres>, person: Uuid) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM users WHERE person_id = $1 AND is_active")
        .bind(person)
        .fetch_all(&mut **tx)
        .await
}

/// Инженеры (право работать с заявками), кроме `except`.
async fn engineers(tx: &mut Transaction<'_, Postgres>, except: &[Uuid]) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT DISTINCT u.id FROM users u
           JOIN user_roles ur ON ur.user_id = u.id JOIN roles r ON r.id = ur.role_id
          WHERE u.is_active AND u.id <> ALL($3)
            AND (r.code = $1 OR EXISTS (SELECT 1 FROM role_permissions rp WHERE rp.role_id = r.id AND rp.permission = $2))",
    )
    .bind(ROLE_SUPERADMIN)
    .bind(perm::WORK.code)
    .bind(except)
    .fetch_all(&mut **tx)
    .await
}

/// Шаг ждёт согласования: руководителя, владельца ресурса (`person`) или второго инженера. `kind = mass` —
/// согласование массового шага. Не согласуют `excluded` (заявитель, запустивший, тот, от чьего имени действует
/// робот, сотрудники шагов запуска). Согласовать некому — ошибка шага (не окончательная): «Продолжить», когда
/// согласующий появится.
#[allow(clippy::too_many_arguments)]
async fn wait_approval(
    tx: &mut Transaction<'_, Postgres>,
    st: &StepRow,
    kind: &str,
    person: Option<Uuid>,
    text: &str,
    excluded: &[Uuid],
    lang: Lang,
) -> ApiResult<()> {
    let (users, mail) = match person {
        Some(p) => {
            let mut u = person_users(tx, p).await?;
            u.retain(|x| !excluded.contains(x));
            (u, true)
        }
        // Инженерам — колокольчик: письмо всем инженерам было бы шумом.
        None => (engineers(tx, excluded).await?, false),
    };
    if users.is_empty() {
        let error = if person.is_some() {
            "согласовать некому: у согласующего нет действующей учётки в Pult, либо он сам заявитель, запустивший или сотрудник шагов сценария. Свяжите учётку и нажмите «Продолжить»."
        } else {
            "согласовать некому: нет другого инженера, кроме заявителя, запустившего и того, от чьего имени действует сценарий. Нажмите «Продолжить», когда он появится."
        };
        let error = tr_to(lang, error).into_owned();
        return finish(tx, st, Done::Failed { error, terminal: false }, lang).await;
    }
    sqlx::query(
        "UPDATE scenario_run_steps SET status = 'waiting', approval = 'pending', approver_kind = $2, approver_person = $3,
                approval_excluded = $5, decided_by = NULL, decided_at = NULL, decision_comment = NULL,
                result = coalesce(result, '{}'::jsonb) || jsonb_build_object('approval_text', $4::text)
          WHERE id = $1",
    )
    .bind(st.id)
    .bind(kind)
    .bind(person)
    .bind(text)
    .bind(excluded)
    .execute(&mut **tx)
    .await?;
    sqlx::query("UPDATE scenario_runs SET status = 'waiting' WHERE id = $1 AND status = 'running'")
        .bind(st.run_id)
        .execute(&mut **tx)
        .await?;
    let t: T = sqlx::query_as(&tickets::select_t("WHERE id = $1")).bind(st.ticket_id).fetch_one(&mut **tx).await?;
    let c = notify::ctx_tx(tx).await?;
    for u in users {
        notify::bell(tx, u, "helpdesk.scenario_approval", &t).await?;
        if mail {
            notify::to_user(tx, u, "helpdesk.scenario_approval", &t, &Msg::Scenario { body: text }, &c).await?;
        }
    }
    let line = format!("ждёт согласования. {text}");
    say(tx, st.ticket_id, lang, &step_line(st, lang, &tr_to(lang, &line))).await
}

/// Пункт чек-листа шага: исполнитель — исполнитель заявки (если он инженер).
async fn add_item(tx: &mut Transaction<'_, Postgres>, st: &StepRow, title: &str) -> ApiResult<Uuid> {
    let t: T = sqlx::query_as(&tickets::select_t("WHERE id = $1")).bind(st.ticket_id).fetch_one(&mut **tx).await?;
    let assignee = match t.assignee_id {
        Some(u) if crate::assignment::is_engineer(tx, u).await? && crate::assignment::is_active(tx, u).await? => {
            Some(u)
        }
        _ => None,
    };
    let title: String = title.trim().chars().take(300).collect();
    let item: Uuid = sqlx::query_scalar(
        "INSERT INTO ticket_checklist_items (ticket_id, position, title, is_required, assignee_id)
         VALUES ($1, (SELECT coalesce(max(position), 0) + 1 FROM ticket_checklist_items WHERE ticket_id = $1), $2, true, $3)
         RETURNING id",
    )
    .bind(t.id)
    .bind(&title)
    .bind(assignee)
    .fetch_one(&mut **tx)
    .await?;
    tickets::event(tx, t.id, None, "checklist_added", Value::Null, json!(1)).await?;
    if let Some(a) = assignee.or(t.assignee_id) {
        notify::bell(tx, a, "helpdesk.task_assigned", &t).await?;
    }
    tickets::ping(tx, &t).await?;
    Ok(item)
}

/// Уведомление шага: заявителю (письмо и колокольчик), руководителю, исполнителю заявки или роли.
async fn send_notice(
    tx: &mut Transaction<'_, Postgres>,
    st: &StepRow,
    to: &str,
    person: Option<Uuid>,
    role: Option<&str>,
    text: &str,
) -> ApiResult<usize> {
    let t: T = sqlx::query_as(&tickets::select_t("WHERE id = $1")).bind(st.ticket_id).fetch_one(&mut **tx).await?;
    let c = notify::ctx_tx(tx).await?;
    let m = Msg::Scenario { body: text };
    let users: Vec<Uuid> = match (to, person, role) {
        ("requester", _, _) => {
            notify::to_requester(tx, &t, &m, &c).await?;
            t.requester_user_id.into_iter().collect()
        }
        ("manager", Some(p), _) => person_users(tx, p).await?,
        ("assignee", _, _) => t.assignee_id.into_iter().collect(),
        ("role", _, Some(r)) => {
            sqlx::query_scalar(
                "SELECT DISTINCT u.id FROM users u JOIN user_roles ur ON ur.user_id = u.id
                   JOIN roles r ON r.id = ur.role_id WHERE u.is_active AND r.code = $1",
            )
            .bind(r)
            .fetch_all(&mut **tx)
            .await?
        }
        _ => Vec::new(),
    };
    for u in &users {
        notify::bell(tx, *u, "helpdesk.scenario", &t).await?;
        if to != "requester" {
            notify::to_user(tx, *u, "helpdesk.scenario", &t, &m, &c).await?;
        }
    }
    Ok(if to == "requester" { users.len().max(1) } else { users.len() })
}

/// Проверка ПК по инвентаризации: принтеры или ярлыки папок, выданные этим сценарием. Итог — в ленту;
/// расхождение или нет данных — пункт чек-листа человеку, сценарий ждёт его.
async fn inventory(
    core: &Core,
    tx: &mut Transaction<'_, Postgres>,
    st: &StepRow,
    person: Uuid,
    what: &str,
    resources: &[Uuid],
    lang: Lang,
) -> ApiResult<()> {
    let printers = what == "printers";
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT q.id FROM access_requests q
           JOIN scenario_run_steps s ON s.id = q.scenario_step_id
           JOIN access_resources r ON r.id = q.resource_id
          WHERE s.run_id = $1 AND q.person_id = $2 AND q.status = 'done' AND r.kind = $3
            AND (cardinality($4::uuid[]) = 0 OR q.resource_id = ANY($4))",
    )
    .bind(st.run_id)
    .bind(person)
    .bind(if printers { "printer" } else { "share" })
    .bind(resources)
    .fetch_all(&mut **tx)
    .await?;
    if ids.is_empty() {
        let text = tr_to(lang, "проверять нечего: такой доступ сценарий не выдавал.").into_owned();
        return finish(tx, st, Done::Ok { text, result: None }, lang).await;
    }
    let views = access::views(core, &ids).await?;
    let mut lines = Vec::new();
    let mut all_there = true;
    for v in &views {
        let state = if printers { v.printer_connected } else { v.shortcut_present };
        all_there &= state == Some(true);
        let s = match state {
            Some(true) => tr_to(lang, "есть на ПК"),
            Some(false) => tr_to(lang, "нет на ПК"),
            None => tr_to(lang, "нет данных инвентаризации"),
        };
        lines.push(format!("«{}» — {s}", v.resource_name));
    }
    let list = lines.join("; ");
    if all_there {
        let text = tr_to(lang, &format!("по инвентаризации всё на месте: {list}.")).into_owned();
        return finish(tx, st, Done::Ok { text, result: Some(json!({"inventory": lines})) }, lang).await;
    }
    let title = tr_to(lang, &format!("Проверить на ПК сотрудника: {list}")).into_owned();
    let item = add_item(tx, st, &title).await?;
    set_waiting(tx, st, Some(item), None, json!({"inventory": lines})).await?;
    let text = tr_to(lang, &format!("расхождение с инвентаризацией: {list}. Добавлен пункт чек-листа.")).into_owned();
    say(tx, st.ticket_id, lang, &step_line(st, lang, &text)).await
}

// ------------------------------------------------------------------ Итог шага

enum Done {
    Ok {
        text: String,
        result: Option<Value>,
    },
    /// Условие шага не выполнено: шаг пропущен, сценарий идёт дальше.
    Skipped {
        text: String,
    },
    /// `terminal` — сценарий завершён с ошибкой (отказ в согласовании), иначе остановлен: «Продолжить».
    Failed {
        error: String,
        terminal: bool,
    },
}

/// Комментарий робота в ленте заявки (внутренний).
pub(crate) async fn say(tx: &mut Transaction<'_, Postgres>, ticket: Uuid, lang: Lang, text: &str) -> ApiResult<()> {
    let note = NewComment {
        body: text.to_string(),
        internal: true,
        author_name: Some(tr_to(lang, "Робот").into_owned()),
        source: "system".into(),
        ..Default::default()
    };
    tickets::insert_comment(tx, ticket, &Who::system(), &note).await?;
    Ok(())
}

/// «Сценарий «X», шаг N «…»: …» — для ленты.
fn step_line(st: &StepRow, lang: Lang, text: &str) -> String {
    let line = format!("Сценарий «{}», шаг {} «{}»: {text}", st.scenario_name, st.position, st.label());
    tr_to(lang, &line).into_owned()
}

/// Что сделано и что нет — для остановки.
async fn progress(tx: &mut Transaction<'_, Postgres>, run: Uuid, lang: Lang) -> ApiResult<String> {
    let rows: Vec<(i32, String, String, String)> = sqlx::query_as(
        "SELECT position, title, kind, status FROM scenario_run_steps WHERE run_id = $1 ORDER BY position",
    )
    .bind(run)
    .fetch_all(&mut **tx)
    .await?;
    let name = |(p, t, k, _): &(i32, String, String, String)| {
        format!("{p} «{}»", if t.trim().is_empty() { k.as_str() } else { t.as_str() })
    };
    let done: Vec<String> = rows.iter().filter(|r| r.3 == "done").map(name).collect();
    let rest: Vec<String> = rows.iter().filter(|r| !matches!(r.3.as_str(), "done" | "skipped")).map(name).collect();
    let none = tr_to(lang, "ничего").into_owned();
    let line = format!(
        "Сделано: {}. Не сделано: {}.",
        if done.is_empty() { none.clone() } else { done.join(", ") },
        if rest.is_empty() { none } else { rest.join(", ") }
    );
    Ok(tr_to(lang, &line).into_owned())
}

/// Записать итог шага: выполнен — следующий шаг в очередь (или сценарий выполнен); ошибка — сценарий
/// остановлен (или завершён с ошибкой), инженеру — «что сделано / что нет».
async fn finish(tx: &mut Transaction<'_, Postgres>, st: &StepRow, done: Done, lang: Lang) -> ApiResult<()> {
    let t: T = sqlx::query_as(&tickets::select_t("WHERE id = $1")).bind(st.ticket_id).fetch_one(&mut **tx).await?;
    let done = match done {
        Done::Ok { text, result } => Ok(("done", text, result)),
        Done::Skipped { text } => Ok(("skipped", text, None)),
        Done::Failed { error, terminal } => Err((error, terminal)),
    };
    match done {
        Ok((status, text, result)) => {
            sqlx::query(
                "UPDATE scenario_run_steps SET status = $3, finished_at = now(), error = NULL,
                        result = coalesce(result, '{}'::jsonb) || coalesce($2, '{}'::jsonb)
                  WHERE id = $1",
            )
            .bind(st.id)
            .bind(result)
            .bind(status)
            .execute(&mut **tx)
            .await?;
            say(tx, t.id, lang, &step_line(st, lang, &text)).await?;
            advance(tx, &t, st, lang).await
        }
        Err((error, terminal)) => {
            let error: String = error.chars().take(2000).collect();
            sqlx::query(
                "UPDATE scenario_run_steps SET status = 'failed', finished_at = now(), error = $2 WHERE id = $1",
            )
            .bind(st.id)
            .bind(&error)
            .execute(&mut **tx)
            .await?;
            sqlx::query(
                "UPDATE scenario_runs SET status = $2, error = $3, finished_at = CASE WHEN $4 THEN now() END
                  WHERE id = $1",
            )
            .bind(st.run_id)
            .bind(if terminal { "failed" } else { "stopped" })
            .bind(&error)
            .bind(terminal)
            .execute(&mut **tx)
            .await?;
            let summary = progress(tx, st.run_id, lang).await?;
            let line = if terminal {
                format!(
                    "Сценарий «{}» завершён с ошибкой на шаге {} «{}»: {error} {summary}",
                    st.scenario_name,
                    st.position,
                    st.label()
                )
            } else {
                format!(
                    "Сценарий «{}» остановлен на шаге {} «{}»: {error} {summary} Устраните причину и нажмите «Продолжить» в панели сценария или «Отменить сценарий».",
                    st.scenario_name,
                    st.position,
                    st.label()
                )
            };
            say(tx, t.id, lang, &tr_to(lang, &line)).await?;
            let status = if terminal { "failed" } else { "stopped" };
            tickets::event(
                tx,
                t.id,
                None,
                "scenario",
                Value::Null,
                json!({"scenario": st.scenario_name, "status": status}),
            )
            .await?;
            match t.assignee_id {
                Some(u) => notify::bell(tx, u, "helpdesk.scenario", &t).await?,
                None => {
                    let c = notify::ctx_tx(tx).await?;
                    notify::unassigned_alert(tx, &t, &c).await?;
                }
            }
            tickets::ping(tx, &t).await?;
            Ok(())
        }
    }
}

/// Следующий шаг — в очередь; шагов больше нет — сценарий выполнен.
async fn advance(tx: &mut Transaction<'_, Postgres>, t: &T, st: &StepRow, lang: Lang) -> ApiResult<()> {
    let next: Option<(Uuid, i32)> = sqlx::query_as(
        "SELECT id, position FROM scenario_run_steps WHERE run_id = $1 AND position > $2 AND status = 'pending'
          ORDER BY position LIMIT 1",
    )
    .bind(st.run_id)
    .bind(st.position)
    .fetch_optional(&mut **tx)
    .await?;
    match next {
        Some((id, pos)) => {
            let attempt: i32 = sqlx::query_scalar(
                "UPDATE scenario_run_steps SET status = 'queued', attempt = attempt + 1 WHERE id = $1 RETURNING attempt",
            )
            .bind(id)
            .fetch_one(&mut **tx)
            .await?;
            sqlx::query("UPDATE scenario_runs SET status = 'running', current_step = $2, error = NULL WHERE id = $1")
                .bind(st.run_id)
                .bind(pos)
                .execute(&mut **tx)
                .await?;
            dispatch_soon(&mut **tx, &format!("scenario-dispatch:{id}:{attempt}")).await
        }
        None => {
            sqlx::query("UPDATE scenario_runs SET status = 'done', finished_at = now(), error = NULL WHERE id = $1")
                .bind(st.run_id)
                .execute(&mut **tx)
                .await?;
            let line = format!("Сценарий «{}» выполнен.", st.scenario_name);
            say(tx, t.id, lang, &tr_to(lang, &line)).await?;
            tickets::event(
                tx,
                t.id,
                None,
                "scenario",
                Value::Null,
                json!({"scenario": st.scenario_name, "status": "done"}),
            )
            .await?;
            tickets::ping(tx, t).await?;
            Ok(())
        }
    }
}

// ------------------------------------------------------------------ Проверка итога

/// Задача проверки: итог операций каталога, выдачи, пункта чек-листа, срока, решения заявки.
pub async fn check_step(core: &Core, id: Uuid) -> ApiResult<()> {
    let lang = l10n::default_lang(&core.db).await;
    let mut tx = core.db.begin().await?;
    let Some(st) = lock_step(&mut tx, id).await?.filter(StepRow::active) else { return Ok(()) };
    if st.approval.as_deref() == Some("pending") {
        return Ok(());
    }
    let run: String = sqlx::query_scalar("SELECT status FROM scenario_runs WHERE id = $1")
        .bind(st.run_id)
        .fetch_one(&mut *tx)
        .await?;
    if !matches!(run.as_str(), "running" | "waiting") {
        return Ok(());
    }
    let done = match st.kind() {
        Some(k) if k.ad_kind().is_some() => check_ops(&mut tx, &st, k, lang).await?,
        Some(StepKind::Grant) => check_grant(&mut tx, &st, lang).await?,
        Some(StepKind::Revoke) => check_revoke(&mut tx, &st, lang).await?,
        Some(StepKind::Checklist | StepKind::Inventory) => check_item(&mut tx, &st, lang).await?,
        Some(StepKind::RoomPrinters) => check_printers(&mut tx, &st, lang).await?,
        Some(StepKind::WaitDate) if st.status == "waiting" => st
            .wait_until
            .filter(|w| *w <= OffsetDateTime::now_utc())
            .map(|_| Done::Ok { text: tr_to(lang, "дата наступила.").into_owned(), result: None }),
        Some(StepKind::Resolve) => check_resolve(core, &mut tx, &st, lang).await?,
        _ => None,
    };
    if let Some(d) = done {
        finish(&mut tx, &st, d, lang).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn names(tx: &mut Transaction<'_, Postgres>, users: &[Uuid]) -> ApiResult<Vec<String>> {
    let mut out = Vec::new();
    for u in users {
        if let Some(n) = tickets::user_name(tx, *u).await?
            && !out.contains(&n)
        {
            out.push(n);
        }
    }
    Ok(out)
}

fn with_approvers(lang: Lang, text: String, who: &[String]) -> String {
    if who.is_empty() {
        text
    } else {
        format!("{text} {}", tr_to(lang, &format!("Согласовал: {}.", who.join(", "))))
    }
}

/// Операции каталога шага: все номера выполнены — шаг выполнен; что-то не выполнено и ничего не идёт — ошибка.
async fn check_ops(
    tx: &mut Transaction<'_, Postgres>,
    st: &StepRow,
    kind: StepKind,
    lang: Lang,
) -> ApiResult<Option<Done>> {
    type Row = (String, bool, bool, Option<String>, Option<String>, Option<Uuid>, Option<String>);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT split_part(idempotency_key, ':', 4) AS i, bool_or(status = 'done') AS done,
                bool_or(status NOT IN ('done', 'failed')) AS busy,
                (array_agg(error ORDER BY created_at DESC))[1] AS error,
                (array_agg(approval ORDER BY created_at DESC))[1] AS approval,
                (array_agg(decided_by ORDER BY created_at DESC))[1] AS decided_by,
                (array_agg(params #>> '{create,login}') FILTER (WHERE status = 'done'))[1] AS login
           FROM directory_operations WHERE robot AND idempotency_key LIKE $1 GROUP BY 1",
    )
    .bind(format!("{KEY_PREFIX}{}:%", st.id))
    .fetch_all(&mut **tx)
    .await?;
    let expected = st.expected();
    if expected == 0 {
        return Ok(None);
    }
    let done = rows.iter().filter(|r| r.1).count();
    let approvers: Vec<Uuid> = rows.iter().filter_map(|r| r.5).collect();
    let approvers = names(tx, &approvers).await?;
    if done >= expected {
        let text = match (kind, rows.iter().find_map(|r| r.6.clone())) {
            (StepKind::CreateUser, Some(login)) => tr_to(lang, &format!("учётка {login} создана.")).into_owned(),
            (StepKind::ChangeProfile, _) => profile_report(tx, st, lang).await?,
            _ => tr_to(lang, &format!("выполнено, операций каталога: {done}.")).into_owned(),
        };
        let text = with_approvers(lang, text, &approvers);
        return Ok(Some(Done::Ok { text, result: Some(json!({"done": done})) }));
    }
    if rows.len() < expected || rows.iter().any(|r| !r.1 && r.2) {
        return Ok(None);
    }
    let failed: Vec<&Row> = rows.iter().filter(|r| !r.1).collect();
    let terminal = failed.iter().any(|r| r.4.as_deref() == Some("rejected"));
    let errors: Vec<String> = failed.iter().filter_map(|r| r.3.clone()).collect();
    let error = format!("операция каталога не выполнена: {}", errors.join("; "));
    Ok(Some(Done::Failed { error: tr_to(lang, &error).into_owned(), terminal }))
}

/// Отчёт смены профиля: прежний и новый профиль, из каких групп убрана учётка, в какие добавлена.
async fn profile_report(tx: &mut Transaction<'_, Postgres>, st: &StepRow, lang: Lang) -> ApiResult<String> {
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT kind, group_dn FROM directory_operations
          WHERE robot AND idempotency_key LIKE $1 AND status = 'done' ORDER BY created_at",
    )
    .bind(format!("{KEY_PREFIX}{}:%", st.id))
    .fetch_all(&mut **tx)
    .await?;
    let list = |k: Kind| -> String {
        let v: Vec<String> = rows
            .iter()
            .filter(|(kind, _)| kind == k.code())
            .filter_map(|(_, g)| g.as_deref().map(crate::access::group_label))
            .collect();
        if v.is_empty() { "—".to_string() } else { v.join(", ") }
    };
    let mut out: Vec<String> = st
        .result
        .as_ref()
        .and_then(|r| r.get("notes"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let line = format!("убрана из групп: {}; добавлена в группы: {}.", list(Kind::RemoveMember), list(Kind::AddMember));
    out.push(tr_to(lang, &line).into_owned());
    Ok(out.join(" "))
}

type AccessRow = (String, Option<String>, Option<String>, Option<Uuid>, String);

async fn check_grant(tx: &mut Transaction<'_, Postgres>, st: &StepRow, lang: Lang) -> ApiResult<Option<Done>> {
    let rows: Vec<AccessRow> = sqlx::query_as(
        "SELECT q.status, q.pending, q.error, q.decided_by, r.name
           FROM access_requests q JOIN access_resources r ON r.id = q.resource_id WHERE q.scenario_step_id = $1",
    )
    .bind(st.id)
    .fetch_all(&mut **tx)
    .await?;
    if rows.is_empty() || rows.len() < st.expected() {
        return Ok(None);
    }
    if let Some(r) = rows.iter().find(|r| r.0 == "rejected") {
        // Отказ окончательный: остальные запросы шага снимаются, как при отмене.
        let error = tr_to(lang, &format!("владелец ресурса «{}» отказал в доступе.", r.4)).into_owned();
        let why =
            tr_to(lang, &format!("Сценарий завершён: владелец ресурса «{}» отказал в доступе.", r.4)).into_owned();
        withdraw_grants(tx, &[st.id], &why).await?;
        return Ok(Some(Done::Failed { error, terminal: true }));
    }
    if let Some(r) = rows.iter().find(|r| r.0 == "new") {
        let error = format!(
            "ресурс «{}» изменён администратором: согласование владельца снято. Нажмите «Продолжить» — запрос уйдёт владельцу заново.",
            r.4
        );
        return Ok(Some(Done::Failed { error: tr_to(lang, &error).into_owned(), terminal: false }));
    }
    if let Some(r) = rows.iter().find(|r| r.0 == "approved" && r.1.is_none() && r.2.is_some()) {
        let error = format!("не удалось выдать доступ к «{}»: {}", r.4, r.2.as_deref().unwrap_or_default());
        return Ok(Some(Done::Failed { error: tr_to(lang, &error).into_owned(), terminal: false }));
    }
    if rows.iter().all(|r| r.0 == "done") {
        let list: Vec<String> = rows.iter().map(|r| format!("«{}»", r.4)).collect();
        let approvers: Vec<Uuid> = rows.iter().filter_map(|r| r.3).collect();
        let approvers = names(tx, &approvers).await?;
        let text = tr_to(lang, &format!("доступ выдан: {}.", list.join(", "))).into_owned();
        return Ok(Some(Done::Ok { text: with_approvers(lang, text, &approvers), result: None }));
    }
    Ok(None)
}

async fn check_revoke(tx: &mut Transaction<'_, Postgres>, st: &StepRow, lang: Lang) -> ApiResult<Option<Done>> {
    let rows: Vec<AccessRow> = sqlx::query_as(
        "SELECT q.status, q.pending, q.error, q.decided_by, r.name
           FROM access_requests q JOIN access_resources r ON r.id = q.resource_id WHERE q.revoke_step_id = $1",
    )
    .bind(st.id)
    .fetch_all(&mut **tx)
    .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    if let Some(r) = rows.iter().find(|r| r.0 == "done" && r.1.is_none() && r.2.is_some()) {
        let error = format!("не удалось забрать доступ к «{}»: {}", r.4, r.2.as_deref().unwrap_or_default());
        return Ok(Some(Done::Failed { error: tr_to(lang, &error).into_owned(), terminal: false }));
    }
    if rows.iter().all(|r| r.0 == "revoked") {
        let list: Vec<String> = rows.iter().map(|r| format!("«{}»", r.4)).collect();
        let text = tr_to(lang, &format!("доступ забран: {}.", list.join(", "))).into_owned();
        return Ok(Some(Done::Ok { text, result: None }));
    }
    Ok(None)
}

async fn check_item(tx: &mut Transaction<'_, Postgres>, st: &StepRow, lang: Lang) -> ApiResult<Option<Done>> {
    if st.status != "waiting" {
        return Ok(None);
    }
    let deleted = || Done::Failed {
        error: tr_to(lang, "пункт чек-листа шага удалён.").into_owned(), terminal: false
    };
    let Some(item) = st.checklist_item_id else { return Ok(Some(deleted())) };
    let row: Option<(Option<OffsetDateTime>, Option<Uuid>)> =
        sqlx::query_as("SELECT done_at, done_by FROM ticket_checklist_items WHERE id = $1")
            .bind(item)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(match row {
        None => Some(deleted()),
        Some((Some(_), by)) => {
            let who = match by {
                Some(u) => tickets::user_name(tx, u).await?,
                None => None,
            };
            let text = match who {
                Some(n) => format!("пункт чек-листа выполнил {n}."),
                None => "пункт чек-листа выполнен.".to_string(),
            };
            Some(Done::Ok { text: tr_to(lang, &text).into_owned(), result: None })
        }
        Some((None, _)) => None,
    })
}

/// Принтеры кабинета: пункт чек-листа (если есть) выполнен и выдача принтеров-ресурсов (если есть) завершена.
async fn check_printers(tx: &mut Transaction<'_, Postgres>, st: &StepRow, lang: Lang) -> ApiResult<Option<Done>> {
    if st.status != "waiting" {
        return Ok(None);
    }
    let mut texts = Vec::new();
    if st.checklist_item_id.is_some() {
        match check_item(tx, st, lang).await? {
            Some(Done::Ok { text, .. }) => texts.push(text),
            None => return Ok(None),
            other => return Ok(other),
        }
    }
    if st.expected() > 0 {
        match check_grant(tx, st, lang).await? {
            Some(Done::Ok { text, .. }) => texts.push(text),
            None => return Ok(None),
            other => return Ok(other),
        }
    }
    Ok(Some(Done::Ok { text: texts.join(" "), result: None }))
}

/// «Решить заявку»: когда все пункты чек-листа закрыты (и изменение согласовано), робот решает заявку.
async fn check_resolve(
    core: &Core,
    tx: &mut Transaction<'_, Postgres>,
    st: &StepRow,
    lang: Lang,
) -> ApiResult<Option<Done>> {
    if st.status != "waiting" {
        return Ok(None);
    }
    let open: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ticket_checklist_items WHERE ticket_id = $1 AND done_at IS NULL")
            .bind(st.ticket_id)
            .fetch_one(&mut **tx)
            .await?;
    if open > 0 {
        return Ok(None);
    }
    let mut t: T =
        sqlx::query_as(&tickets::select_t("WHERE id = $1 FOR UPDATE")).bind(st.ticket_id).fetch_one(&mut **tx).await?;
    if !tickets::is_open(&t.status) {
        let text = tr_to(lang, "заявка уже решена или закрыта.").into_owned();
        return Ok(Some(Done::Ok { text, result: None }));
    }
    // Те же проверки, что у решения вручную: чек-лист, согласование изменения, код закрытия.
    if crate::checklist::ensure_done(tx, &t).await.is_err() || crate::itil::ensure_approved(tx, &t).await.is_err() {
        return Ok(None);
    }
    let cfg: crate::settings::HelpdeskSettings = settings::load(&mut **tx).await?;
    // Код из шага; не задан — «Решено», если такой код есть в настройках.
    let wanted = st
        .result
        .as_ref()
        .and_then(|r| r.get("closure_code"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .or_else(|| cfg.close_codes.iter().any(|c| c.code == "solved").then_some("solved"))
        .unwrap_or_default();
    let code = match crate::card::check_close_code(&cfg.close_codes, wanted) {
        Ok(c) => c,
        Err(_) => {
            let error = tr_to(
                lang,
                "в настройках Helpdesk обязателен код закрытия: укажите существующий код в шаге «Решить заявку» (новой версией сценария) или решите заявку вручную.",
            )
            .into_owned();
            return Ok(Some(Done::Failed { error, terminal: false }));
        }
    };
    let close_at = crate::schedule::auto_close_at(&core.db, t.site_id, &cfg).await?;
    let c = notify::ctx_tx(tx).await?;
    let body =
        st.result.as_ref().and_then(|r| r.get("text")).and_then(Value::as_str).map(str::to_string).unwrap_or_else(
            || tr_to(lang, &format!("Заявка решена: сценарий «{}» выполнен.", st.scenario_name)).into_owned(),
        );
    let who = Who::system();
    tickets::resolve_one(tx, &mut t, &who, &body, &[], close_at, &code, &c).await?;
    tickets::resolve_major(tx, &t, &who, &body, close_at, &code, &c).await?;
    Ok(Some(Done::Ok { text: tr_to(lang, "заявка решена.").into_owned(), result: None }))
}

// ------------------------------------------------------------------ «Продолжить», «Отменить», согласование

fn engineer_with(user: &CurrentUser, p: &Permission) -> ApiResult<()> {
    if !user.grants.has(&perm::WORK) {
        return Err(ApiError::Forbidden);
    }
    user.require(p)
}

#[derive(sqlx::FromRow)]
struct RunRow {
    ticket_id: Uuid,
    status: String,
    number: i64,
    name: String,
}

impl RunRow {
    fn active(&self) -> bool {
        matches!(self.status.as_str(), "running" | "waiting" | "stopped")
    }
}

async fn lock_run(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> ApiResult<RunRow> {
    sqlx::query_as(
        "SELECT r.ticket_id, r.status, t.number, c.name FROM scenario_runs r
           JOIN tickets t ON t.id = r.ticket_id JOIN scenarios c ON c.id = r.scenario_id
          WHERE r.id = $1 FOR UPDATE OF r",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(ApiError::NotFound)
}

/// «Продолжить»: остановленный сценарий — с места остановки, от имени нажавшего. Сделанное не повторяется:
/// операции каталога и выдачи, выполненные прежней попыткой, находятся по своим ключам.
pub async fn resume(core: &Core, user: &CurrentUser, run: Uuid) -> ApiResult<()> {
    engineer_with(user, &RUN)?;
    let lang = l10n::default_lang(&core.db).await;
    let mut tx = core.db.begin().await?;
    let r = lock_run(&mut tx, run).await?;
    if r.status != "stopped" {
        return Err(ApiError::bad_request("not_stopped", "Сценарий не остановлен."));
    }
    // Согласование массового шага остаётся, если его дал не нажавший «Продолжить»: дальше робот действует от
    // имени нажавшего, а сам себе он массовый шаг не согласует.
    let step: Option<(Uuid, i32, i32)> = sqlx::query_as(
        "UPDATE scenario_run_steps SET status = 'queued', attempt = attempt + 1, error = NULL, finished_at = NULL,
                approval = CASE WHEN approver_kind = 'mass' AND decided_by IS DISTINCT FROM $2 THEN approval END
          WHERE run_id = $1 AND status = 'failed' RETURNING id, position, attempt",
    )
    .bind(run)
    .bind(user.user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((step, pos, attempt)) = step else {
        return Err(ApiError::bad_request("not_stopped", "Сценарий не остановлен."));
    };
    sqlx::query(
        "UPDATE scenario_runs SET status = 'running', error = NULL, acting_user = $2, current_step = $3 WHERE id = $1",
    )
    .bind(run)
    .bind(user.user_id)
    .bind(pos)
    .execute(&mut *tx)
    .await?;
    let name = tickets::user_name(&mut tx, user.user_id).await?.unwrap_or_default();
    let line = format!("Сценарий «{}» продолжен с шага {pos}: {name}.", r.name);
    say(&mut tx, r.ticket_id, lang, &tr_to(lang, &line)).await?;
    tickets::event(
        &mut tx,
        r.ticket_id,
        Some(user.user_id),
        "scenario",
        Value::Null,
        json!({"scenario": r.name, "status": "resumed"}),
    )
    .await?;
    audit::record(
        &mut *tx,
        &user.actor,
        Entry::new("helpdesk.scenario.resume", AuditSource::Portal)
            .object("scenario_run", run)
            .details(json!({"ticket": r.number, "step": step})),
    )
    .await?;
    dispatch_soon(&mut *tx, &format!("scenario-dispatch:{step}:{attempt}")).await?;
    tx.commit().await?;
    Ok(())
}

/// Снять запросы доступа шагов, которые ещё не начаты: владелец не согласует снятое, робот не выдаст.
async fn withdraw_grants(tx: &mut Transaction<'_, Postgres>, steps: &[Uuid], why: &str) -> ApiResult<()> {
    sqlx::query(
        "UPDATE access_requests SET status = 'rejected', decision_comment = $2, pending = NULL, dispatched_at = NULL
          WHERE scenario_step_id = ANY($1)
            AND (status IN ('new', 'pending') OR (status = 'approved' AND (pending IS NULL OR dispatched_at IS NULL)))",
    )
    .bind(steps)
    .bind(why)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// «Отменить сценарий»: незавершённые шаги отменяются, невыполненные пункты шагов убираются, ожидающие
/// выдачи доступа снимаются, операции AD, которые ещё ждут согласования или очереди, не выполняются. Операции,
/// которые уже выполняются, доходят до конца (их итог — в ленте).
pub async fn cancel(core: &Core, user: &CurrentUser, run: Uuid) -> ApiResult<()> {
    engineer_with(user, &RUN)?;
    let lang = l10n::default_lang(&core.db).await;
    let mut tx = core.db.begin().await?;
    let r = lock_run(&mut tx, run).await?;
    if !r.active() {
        return Err(ApiError::bad_request("not_running", "Сценарий уже завершён."));
    }
    let why = tr_to(lang, "Сценарий отменён.").into_owned();
    withdraw(&mut tx, run, &why, Some(user.user_id)).await?;
    let name = tickets::user_name(&mut tx, user.user_id).await?.unwrap_or_default();
    let line = format!("Сценарий «{}» отменён: {name}.", r.name);
    say(&mut tx, r.ticket_id, lang, &tr_to(lang, &line)).await?;
    tickets::event(
        &mut tx,
        r.ticket_id,
        Some(user.user_id),
        "scenario",
        Value::Null,
        json!({"scenario": r.name, "status": "cancelled"}),
    )
    .await?;
    audit::record(
        &mut *tx,
        &user.actor,
        Entry::new("helpdesk.scenario.cancel", AuditSource::Portal)
            .object("scenario_run", run)
            .details(json!({"ticket": r.number})),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Почему запуск прекращён: событие AD или кадровое (`hr`) больше не верно.
pub(crate) fn gone_reason(hr: bool) -> &'static str {
    if hr {
        "Кадровое событие изменилось, отменено или требует ручного разбора."
    } else {
        "Событие AD больше не актуально."
    }
}

/// Событие, по которому запущен сценарий, больше не верно: запуск прекращается, дальше ничего не меняется.
/// `false` — запуск уже завершён.
pub(crate) async fn abandon(tx: &mut Transaction<'_, Postgres>, run: Uuid, lang: Lang, hr: bool) -> ApiResult<bool> {
    let r = lock_run(tx, run).await?;
    if !r.active() {
        return Ok(false);
    }
    let summary = progress(tx, run, lang).await?;
    let why = tr_to(lang, gone_reason(hr)).into_owned();
    withdraw(tx, run, &why, None).await?;
    let line = if hr {
        format!(
            "Сценарий «{}» прекращён: кадровое событие изменилось, отменено или требует ручного разбора. Дальше ничего не меняется. {summary}",
            r.name
        )
    } else {
        format!(
            "Сценарий «{}» прекращён: событие AD, по которому создана заявка, больше не актуально. Дальше ничего не меняется. {summary}",
            r.name
        )
    };
    say(tx, r.ticket_id, lang, &tr_to(lang, &line)).await?;
    let status = json!({"scenario": r.name, "status": "cancelled"});
    tickets::event(tx, r.ticket_id, None, "scenario", Value::Null, status).await?;
    audit::record(
        &mut **tx,
        &Actor::system(),
        Entry::new("helpdesk.scenario.cancel", AuditSource::Job)
            .object("scenario_run", run)
            .details(json!({"ticket": r.number, "reason": "fact_gone"})),
    )
    .await?;
    let t: T = sqlx::query_as(&tickets::select_t("WHERE id = $1")).bind(r.ticket_id).fetch_one(&mut **tx).await?;
    tickets::ping(tx, &t).await?;
    Ok(true)
}

/// Прекратить запуски заявки по кадровому событию, если они ещё ничего не меняли. Запущенные людьми не трогаются.
/// `None` — уже начали менять AD или доступ (или сценарий выполнен): ничего не прекращается. Иначе — был ли
/// незавершённый запуск.
pub(crate) async fn stop_unwritten(
    tx: &mut Transaction<'_, Postgres>,
    ticket: Uuid,
    lang: Lang,
) -> ApiResult<Option<bool>> {
    let runs: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, status FROM scenario_runs WHERE ticket_id = $1 AND source = 'hr' ORDER BY id FOR UPDATE",
    )
    .bind(ticket)
    .fetch_all(&mut **tx)
    .await?;
    let ids: Vec<Uuid> = runs.iter().map(|(id, _)| *id).collect();
    // Блокировка строк: начнётся ли операция, решается до или после этой транзакции, но не во время.
    let ops: Vec<bool> = sqlx::query_scalar(
        "SELECT o.started_at IS NOT NULL OR o.status IN ('running', 'done') FROM directory_operations o
          WHERE o.robot AND o.idempotency_key LIKE ANY(
                SELECT $2 || s.id || ':%' FROM scenario_run_steps s WHERE s.run_id = ANY($1)) FOR UPDATE",
    )
    .bind(&ids)
    .bind(KEY_PREFIX)
    .fetch_all(&mut **tx)
    .await?;
    let grants: Vec<bool> = sqlx::query_scalar(
        "SELECT q.dispatched_at IS NOT NULL OR q.status IN ('done', 'revoked') FROM access_requests q
          WHERE q.scenario_step_id IN (SELECT id FROM scenario_run_steps WHERE run_id = ANY($1))
             OR (q.revoke_step_id IN (SELECT id FROM scenario_run_steps WHERE run_id = ANY($1))
                 AND (q.dispatched_at IS NOT NULL OR q.status = 'revoked')) FOR UPDATE",
    )
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await?;
    if runs.iter().any(|(_, s)| s == "done") || ops.contains(&true) || grants.contains(&true) {
        return Ok(None);
    }
    let mut stopped = false;
    for id in ids {
        stopped |= abandon(tx, id, lang, true).await?;
    }
    Ok(Some(stopped))
}

/// Снять всё, что запуск ещё не сделал. `by` — кто отменил; пусто — сам Pult.
async fn withdraw(tx: &mut Transaction<'_, Postgres>, run: Uuid, why: &str, by: Option<Uuid>) -> ApiResult<()> {
    sqlx::query("UPDATE scenario_runs SET status = 'cancelled', finished_at = now() WHERE id = $1")
        .bind(run)
        .execute(&mut **tx)
        .await?;
    let items: Vec<Option<Uuid>> = sqlx::query_scalar(
        "UPDATE scenario_run_steps SET status = 'cancelled', finished_at = coalesce(finished_at, now())
          WHERE run_id = $1 AND status IN ('pending', 'queued', 'running', 'waiting', 'failed')
          RETURNING checklist_item_id",
    )
    .bind(run)
    .fetch_all(&mut **tx)
    .await?;
    let items: Vec<Uuid> = items.into_iter().flatten().collect();
    sqlx::query("DELETE FROM ticket_checklist_items WHERE id = ANY($1) AND done_at IS NULL")
        .bind(&items)
        .execute(&mut **tx)
        .await?;
    let steps: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM scenario_run_steps WHERE run_id = $1")
        .bind(run)
        .fetch_all(&mut **tx)
        .await?;
    withdraw_grants(tx, &steps, why).await?;
    // Операции AD запуска, которые ещё не начались (ждут согласования каталога или очереди), не выполняются.
    // Ждущая согласования снимается как отказ отменившего: «ждёт» и «согласование pending» — одно и то же.
    let patterns: Vec<String> = steps.iter().map(|s| format!("{KEY_PREFIX}{s}:%")).collect();
    sqlx::query(
        "UPDATE directory_operations SET status = 'failed', error = $2, finished_at = now(),
                approval = CASE WHEN status = 'approval' THEN 'rejected' ELSE approval END,
                decided_by = CASE WHEN status = 'approval' THEN $3 ELSE decided_by END,
                decided_at = CASE WHEN status = 'approval' THEN now() ELSE decided_at END,
                decision_comment = CASE WHEN status = 'approval' THEN $2 ELSE decision_comment END
          WHERE robot AND status IN ('approval', 'queued') AND idempotency_key LIKE ANY($1)",
    )
    .bind(&patterns)
    .bind(why)
    .bind(by)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE access_requests SET pending = NULL, revoke_step_id = NULL
          WHERE revoke_step_id IN (SELECT id FROM scenario_run_steps WHERE run_id = $1)
            AND pending = 'revoke' AND dispatched_at IS NULL",
    )
    .bind(run)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct StepDecision {
    pub approve: bool,
    pub comment: Option<String>,
}

/// Может ли пользователь решать по шагу: руководитель или владелец — по сотруднику справочника; второй
/// инженер (и массовый шаг) — инженер. Никогда — заявитель, запустивший, тот, от чьего имени действует
/// сценарий, и сотрудники шагов запуска (`excluded`).
fn may_decide(
    work: bool,
    me: (Uuid, Option<Uuid>),
    kind: Option<&str>,
    person: Option<Uuid>,
    excluded: &[Uuid],
) -> bool {
    if excluded.contains(&me.0) {
        return false;
    }
    match kind {
        Some("engineer" | "mass") => work,
        _ => person.is_some() && me.1 == person,
    }
}

/// Решение по согласованию шага. Согласовано — шаг выполнен (массовый — снова в очередь); отказ —
/// сценарий завершён с ошибкой.
pub async fn decide(core: &Core, user: &CurrentUser, step: Uuid, d: StepDecision) -> ApiResult<()> {
    let lang = l10n::default_lang(&core.db).await;
    let comment = d.comment.map(|c| c.trim().chars().take(2000).collect::<String>()).filter(|c| !c.is_empty());
    let mut tx = core.db.begin().await?;
    let Some(st) = lock_step(&mut tx, step).await? else { return Err(ApiError::NotFound) };
    let (person, excluded): (Option<Uuid>, Vec<Uuid>) =
        sqlx::query_as("SELECT approver_person, approval_excluded FROM scenario_run_steps WHERE id = $1")
            .bind(step)
            .fetch_one(&mut *tx)
            .await?;
    if st.approval.as_deref() != Some("pending") || st.status != "waiting" {
        return Err(ApiError::bad_request("not_pending", "Шаг не ждёт согласования."));
    }
    let work = user.grants.has(&perm::WORK);
    if !may_decide(work, (user.user_id, user.person_id), st.approver_kind.as_deref(), person, &excluded) {
        return Err(ApiError::Forbidden);
    }
    sqlx::query(
        "UPDATE scenario_run_steps SET approval = $2, decided_by = $3, decided_at = now(), decision_comment = $4
          WHERE id = $1",
    )
    .bind(step)
    .bind(if d.approve { "approved" } else { "rejected" })
    .bind(user.user_id)
    .bind(&comment)
    .execute(&mut *tx)
    .await?;
    let name = tickets::user_name(&mut tx, user.user_id).await?.unwrap_or_default();
    let note = comment.as_deref().map(|c| format!(" {c}")).unwrap_or_default();
    if !d.approve {
        let error = tr_to(lang, &format!("отказано в согласовании: {name}.{note}")).into_owned();
        finish(&mut tx, &st, Done::Failed { error, terminal: true }, lang).await?;
    } else if st.approver_kind.as_deref() == Some("mass") {
        sqlx::query("UPDATE scenario_run_steps SET status = 'queued', attempt = attempt + 1 WHERE id = $1")
            .bind(step)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE scenario_runs SET status = 'running' WHERE id = $1 AND status = 'waiting'")
            .bind(st.run_id)
            .execute(&mut *tx)
            .await?;
        let line = tr_to(lang, &format!("массовый шаг согласовал {name}.{note}")).into_owned();
        say(&mut tx, st.ticket_id, lang, &step_line(&st, lang, &line)).await?;
        dispatch_soon(&mut *tx, &format!("scenario-dispatch:{step}:mass:{}", st.attempt + 1)).await?;
    } else {
        let text = tr_to(lang, &format!("согласовал {name}.{note}")).into_owned();
        finish(&mut tx, &st, Done::Ok { text, result: None }, lang).await?;
    }
    audit::record(
        &mut *tx,
        &user.actor,
        Entry::new("helpdesk.scenario.decide", AuditSource::Portal)
            .object("scenario_run", st.run_id)
            .details(json!({"step": step, "approve": d.approve, "comment": comment, "kind": st.approver_kind})),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Временный пароль учётки, созданной шагом сценария, — один раз исполнителю пункта «Выдать ПК и пароль»: пока
/// пункт ждёт (не выполнен), запуск идёт, и только исполнителю самого пункта.
pub async fn reveal(core: &Core, user: &CurrentUser, step: Uuid) -> ApiResult<pult_core::Secret> {
    let (op, number) = password_op(&core.db, step, user.user_id).await?.ok_or(ApiError::Forbidden)?;
    ops::reveal_robot(core, &user.actor, op, json!({"ticket": number, "scenario_step": step})).await
}

/// Создание учётки шагом сценария для пункта с паролем `step`: операция, заявка, исполнитель пункта, пароль
/// ещё хранится, уже показан. Только пока пункт ждёт, а запуск идёт.
const PASSWORD_SQL: &str = "SELECT o.id, t.number, i.assignee_id, o.secret IS NOT NULL AS stored,
        o.secret_shown_at IS NOT NULL AS shown
   FROM scenario_run_steps s
   JOIN scenario_runs r ON r.id = s.run_id
   JOIN tickets t ON t.id = r.ticket_id
   JOIN ticket_checklist_items i ON i.id = s.checklist_item_id
   JOIN LATERAL (SELECT c.id FROM scenario_run_steps c WHERE c.run_id = s.run_id AND c.kind = 'ad.create_user'
                  AND c.position < s.position ORDER BY c.position DESC LIMIT 1) c ON true
   JOIN directory_operations o ON o.idempotency_key = 'robot:scn:' || c.id::text || ':0:0'
  WHERE s.id = $1 AND s.kind = 'checklist' AND (s.result->>'password')::boolean IS TRUE
    AND s.status = 'waiting' AND r.status IN ('running', 'waiting') AND i.done_at IS NULL
    AND o.status = 'done' AND o.robot";

type PasswordRow = (Uuid, i64, Option<Uuid>, bool, bool);

/// Операция создания учётки, пароль которой может увидеть `user` по пункту шага `step`, и номер заявки.
async fn password_op(db: &PgPool, step: Uuid, user: Uuid) -> ApiResult<Option<(Uuid, i64)>> {
    let row: Option<PasswordRow> = sqlx::query_as(PASSWORD_SQL).bind(step).fetch_optional(db).await?;
    Ok(row.filter(|r| r.2 == Some(user)).map(|r| (r.0, r.1)))
}

// ------------------------------------------------------------------ Просмотр

#[derive(Debug, Serialize, ToSchema, sqlx::FromRow)]
pub struct StepView {
    pub id: Uuid,
    pub position: i32,
    pub kind: String,
    pub title: String,
    /// `pending`, `queued`, `running`, `waiting`, `done`, `failed`, `skipped`, `cancelled`.
    pub status: String,
    pub attempt: i32,
    /// Согласование шага: `pending`, `approved`, `rejected`.
    pub approval: Option<String>,
    /// `manager`, `resource_owner`, `engineer`, `mass`.
    pub approver_kind: Option<String>,
    pub approver_name: Option<String>,
    pub decided_by_name: Option<String>,
    pub decision_comment: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub wait_until: Option<OffsetDateTime>,
    pub error: Option<String>,
    pub checklist_item_id: Option<Uuid>,
    /// Временный пароль новой учётки ждёт показа — этому пользователю.
    #[sqlx(skip)]
    pub password: bool,
    /// Пароль новой учётки так и не показан и уже стёрт (хранится 14 дней): сбросить вручную.
    #[sqlx(skip)]
    pub password_expired: bool,
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub started_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub finished_at: Option<OffsetDateTime>,
}

#[derive(Debug, Serialize, ToSchema, sqlx::FromRow)]
pub struct RunView {
    pub id: Uuid,
    pub scenario_id: Uuid,
    pub scenario_name: String,
    pub version: i32,
    pub ticket_number: i64,
    pub ticket_title: String,
    /// `running`, `waiting`, `stopped`, `failed`, `done`, `cancelled`.
    pub status: String,
    /// `manual`, `template`, `form`, `rule`.
    pub source: String,
    pub started_by_name: Option<String>,
    /// От чьего имени действует робот.
    pub acting_user_name: Option<String>,
    pub current_step: i32,
    pub error: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub finished_at: Option<OffsetDateTime>,
    #[sqlx(skip)]
    pub steps: Vec<StepView>,
}

const USER_NAME: &str = "(SELECT coalesce(nullif(trim(concat_ws(' ', p.last_name, p.first_name)), ''), a.display_name, a.sam_account_name)
           FROM users u JOIN ad_accounts a ON a.id = u.ad_account_id LEFT JOIN persons p ON p.id = u.person_id WHERE u.id = {})";

fn user_name_sql(col: &str) -> String {
    USER_NAME.replace("{}", col)
}

async fn runs(db: &PgPool, condition: &str, arg: Uuid, viewer: Uuid) -> ApiResult<Vec<RunView>> {
    let sql = format!(
        // SAFE: константы и литералы из кода
        "SELECT r.id, r.scenario_id, c.name AS scenario_name, r.version, t.number AS ticket_number,
                t.title AS ticket_title, r.status, r.source, {} AS started_by_name, {} AS acting_user_name,
                r.current_step, r.error, r.created_at, r.finished_at
           FROM scenario_runs r JOIN scenarios c ON c.id = r.scenario_id JOIN tickets t ON t.id = r.ticket_id
          WHERE {condition} ORDER BY r.created_at",
        user_name_sql("r.started_by"),
        user_name_sql("r.acting_user")
    );
    let mut list: Vec<RunView> = sqlx::query_as(&sql).bind(arg).fetch_all(db).await?;
    for r in &mut list {
        let sql = format!(
            // SAFE: константы
            "SELECT s.id, s.position, s.kind, s.title, s.status, s.attempt, s.approval, s.approver_kind,
                    coalesce(nullif(trim(concat_ws(' ', ap.last_name, ap.first_name)), ''),
                             CASE WHEN s.approver_kind IN ('engineer', 'mass') THEN NULL END) AS approver_name,
                    {} AS decided_by_name, s.decision_comment, s.wait_until, s.error, s.checklist_item_id,
                    s.started_at, s.finished_at
               FROM scenario_run_steps s LEFT JOIN persons ap ON ap.id = s.approver_person
              WHERE s.run_id = $1 ORDER BY s.position",
            user_name_sql("s.decided_by")
        );
        r.steps = sqlx::query_as(&sql).bind(r.id).fetch_all(db).await?;
        for s in &mut r.steps {
            if s.kind == "checklist" && s.status == "waiting" {
                let row: Option<PasswordRow> = sqlx::query_as(PASSWORD_SQL).bind(s.id).fetch_optional(db).await?;
                if let Some((_, _, assignee, stored, shown)) = row {
                    s.password = stored && assignee == Some(viewer);
                    s.password_expired = !stored && !shown;
                }
            }
        }
    }
    Ok(list)
}

/// Предпросмотр шага: что сделает робот по данным заявки (без записи), предупреждения.
#[derive(Debug, Serialize, ToSchema)]
pub struct StepPreview {
    pub position: i32,
    pub kind: String,
    pub title: String,
    pub summary: Vec<String>,
    pub warnings: Vec<String>,
    /// Объектов затрагивает шаг (групп, ресурсов).
    pub objects: usize,
    /// Больше порога — шаг будет ждать отдельного согласования.
    pub mass: bool,
}

/// Предпросмотр шагов по заявке от имени `acting`: те же значения параметров, права и предпросмотр создания
/// учётки, что при выполнении; ничего не пишет. `only` — показать лишь эти позиции (согласующему — его шаг),
/// `viewer` — кто смотрит (по нему считается лимит предпросмотров каталога), `run` — начатый запуск.
#[allow(clippy::too_many_arguments)]
async fn preview_steps(
    core: &Core,
    ticket: Uuid,
    scenario: &str,
    steps: &[StepDef],
    acting: Uuid,
    viewer: Uuid,
    only: Option<&[i32]>,
    run: Option<Uuid>,
) -> ApiResult<Vec<StepPreview>> {
    let lang = l10n::lang();
    let t = ticket_ctx(&core.db, ticket).await?;
    let results: Vec<(i32, Option<Value>)> =
        sqlx::query_as("SELECT position, result FROM scenario_run_steps WHERE run_id = $1")
            .bind(run)
            .fetch_all(&core.db)
            .await?;
    let mut r = Resolver::new(&core.db, &t, scenario).await?;
    let robot_g = rbac::robot_grants(&core.db).await?;
    let user_g = rbac::load_grants(&core.db, acting).await?;
    let g = rbac::robot_grants_for(&core.db, acting).await?;
    let s: RobotSettings = settings::load(&core.db).await?;
    let keys = form_keys(&core.db, t.category_id).await?;
    let mut out = Vec::new();
    for (i, d) in steps.iter().enumerate() {
        let position = i as i32 + 1;
        if only.is_some_and(|o| !o.contains(&position)) {
            continue;
        }
        let mut pv = StepPreview {
            position,
            kind: d.kind.clone(),
            title: d.title.clone(),
            summary: Vec::new(),
            warnings: Vec::new(),
            objects: 0,
            mass: false,
        };
        let Some(kind) = StepKind::parse(&d.kind) else {
            pv.warnings.push(tr_to(lang, &format!("Неизвестный вид шага «{}».", d.kind)).into_owned());
            out.push(pv);
            continue;
        };
        let mut needs: Vec<Kind> = kind.ad_kind().into_iter().collect();
        if kind == StepKind::ChangeProfile {
            needs.push(Kind::RemoveMember);
        }
        for k in needs {
            let code = k.permission().code;
            if !robot_g.has(k.permission()) {
                let w = format!("Роли «Робот» не выдано право {code}: шаг остановится. Выдайте его в «Роли и права».");
                pv.warnings.push(tr_to(lang, &w).into_owned());
            } else if !user_g.has(k.permission()) {
                let w = format!(
                    "У того, от чьего имени действует сценарий, нет права {code}: робот не сделает это за него."
                );
                pv.warnings.push(tr_to(lang, &w).into_owned());
            }
        }
        // Условие: поля нет в форме — шаг остановится; не заполнено — шаг пропустится, считать нечего.
        if let Some(key) = d.when.as_deref().filter(|_| kind != StepKind::Approval) {
            if !keys.iter().any(|k| k == key) {
                pv.warnings.push(tr_to(lang, &condition_error(key)).into_owned());
                out.push(pv);
                continue;
            }
            if !r.filled(key) {
                let line = format!("Условие: поле формы «{key}» не заполнено — шаг будет пропущен.");
                pv.summary.push(tr_to(lang, &line).into_owned());
                out.push(pv);
                continue;
            }
            let line = format!("Условие: поле формы «{key}» заполнено — шаг выполнится.");
            pv.summary.push(tr_to(lang, &line).into_owned());
        }
        r.frozen = results.iter().find(|(n, _)| *n == position).and_then(|(_, v)| frozen(v.as_ref()));
        let p = P { defs: &d.params, r: &r };
        match plan(&core.db, kind, &p).await? {
            Err(m) => pv.warnings.push(tr_to(lang, &m).into_owned()),
            Ok(pl) => {
                pv.summary.extend(describe(&core.db, &pl).await?.into_iter().map(|x| tr_to(lang, &x).into_owned()));
                if let Plan::Create(inp) = &pl {
                    match dir_create::preview_for(core, &g, acting, viewer, inp).await {
                        Ok(c) => {
                            let line = format!("Логин {}, UPN {}, {}", c.login, c.upn, c.dn);
                            pv.summary.push(tr_to(lang, &line).into_owned());
                            if c.requires_approval {
                                pv.summary.push(tr_to(lang, "Создание пойдёт на согласование каталога.").into_owned());
                            }
                        }
                        Err(e) => pv.warnings.push(e.to_string()),
                    }
                }
                pv.objects = pl.objects();
                pv.mass = matches!(
                    pl,
                    Plan::Ops(_)
                        | Plan::Profile { .. }
                        | Plan::Grant { .. }
                        | Plan::Revoke { .. }
                        | Plan::Printers { .. }
                ) && exceeds(pv.objects, s.mass_threshold);
            }
        }
        out.push(pv);
    }
    Ok(out)
}

// ------------------------------------------------------------------ Админка: сценарии

#[derive(Debug, Serialize, ToSchema)]
pub struct Scenario {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    pub category_id: Option<Uuid>,
    pub is_active: bool,
    pub version: i32,
    pub steps: Vec<StepDef>,
    /// Сколько раз запускался.
    pub runs: i64,
    /// Типовой сценарий, поставляемый с Pult (`onboarding`, `offboarding`, `transfer`, `temporary`); пусто — свой.
    pub code: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ScenarioInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Категория каталога услуг: поля её формы — источники параметров.
    pub category_id: Option<Uuid>,
    #[serde(default = "yes")]
    pub is_active: bool,
    pub steps: Vec<StepDef>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ParamInfo {
    pub name: String,
    pub ty: Ty,
    pub required: bool,
    /// Только значение: поле формы или заявки сюда нельзя (получатели, согласующие, текст уведомления).
    pub const_only: bool,
    pub choices: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct StepKindInfo {
    pub kind: String,
    pub params: Vec<ParamInfo>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TicketKey {
    pub key: String,
    /// Тип как у поля формы: `text`, `date`, `person`.
    pub ty: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct NamedRef {
    pub id: Uuid,
    pub name: String,
}

/// Из чего собирается сценарий: виды шагов и параметры, поля заявки, профили учёток, порог массового шага.
#[derive(Debug, Serialize, ToSchema)]
pub struct ScenarioCatalog {
    pub kinds: Vec<StepKindInfo>,
    pub ticket_keys: Vec<TicketKey>,
    pub profiles: Vec<NamedRef>,
    pub mass_threshold: u32,
}

#[derive(sqlx::FromRow)]
struct ScenarioRow {
    id: Uuid,
    name: String,
    description: String,
    category_id: Option<Uuid>,
    is_active: bool,
    version: i32,
    steps: Value,
    runs: i64,
    code: Option<String>,
}

impl ScenarioRow {
    fn view(self) -> Scenario {
        Scenario {
            id: self.id,
            name: self.name,
            description: self.description,
            category_id: self.category_id,
            is_active: self.is_active,
            version: self.version,
            steps: serde_json::from_value(self.steps).unwrap_or_default(),
            runs: self.runs,
            code: self.code,
        }
    }
}

const SCENARIO_SQL: &str = "SELECT c.id, c.name, c.description, c.category_id, c.is_active, c.version, v.steps,
        (SELECT count(*) FROM scenario_runs r WHERE r.scenario_id = c.id) AS runs, c.code
   FROM scenarios c JOIN scenario_versions v ON v.scenario_id = c.id AND v.version = c.version";

async fn checked(core: &Core, b: &ScenarioInput) -> ApiResult<()> {
    let bad = |m: String| ApiError::bad_request("invalid_scenario", m);
    let name = b.name.trim();
    if name.is_empty() || name.chars().count() > 200 {
        return Err(bad("Название — от 1 до 200 символов.".into()));
    }
    if b.description.chars().count() > 2000 {
        return Err(bad("Описание — не длиннее 2000 символов.".into()));
    }
    let form = form_of(&core.db, b.category_id).await?;
    validate(&b.steps, &form).map_err(bad)?;
    check_refs(&core.db, &b.steps).await?.map_err(bad)?;
    Ok(())
}

/// Новая версия с шагами AD или доступа: отдельная запись аудита и уведомление суперадминистраторам —
/// автозапуски идут от имени автора версии.
async fn published(
    tx: &mut Transaction<'_, Postgres>,
    user: &CurrentUser,
    id: Uuid,
    name: &str,
    version: i32,
    steps: &[StepDef],
) -> ApiResult<()> {
    let kinds: Vec<&str> =
        steps.iter().filter(|d| StepKind::parse(&d.kind).is_some_and(writes)).map(|d| d.kind.as_str()).collect();
    if kinds.is_empty() {
        return Ok(());
    }
    audit::record(
        &mut **tx,
        &user.actor,
        Entry::new("helpdesk.scenario.publish", AuditSource::Portal)
            .object("scenario", id)
            .details(json!({"name": name, "version": version, "kinds": kinds})),
    )
    .await?;
    let title = format!("{name} (v{version})");
    pult_core::notify::notify_superadmins(
        &mut **tx,
        "helpdesk.scenario_published",
        json!({"scenario": id, "title": title, "version": version}),
    )
    .await?;
    Ok(())
}

fn name_taken(e: sqlx::Error) -> ApiError {
    match &e {
        sqlx::Error::Database(d) if d.code().as_deref() == Some("23505") => {
            ApiError::bad_request("invalid_scenario", "Сценарий с таким названием уже есть.")
        }
        _ => e.into(),
    }
}

/// Сценарии робота.
#[utoipa::path(get, path = "/api/admin/helpdesk/scenarios", tag = "helpdesk-admin", responses((status = 200, body = Vec<Scenario>)))]
async fn list_scenarios(State(core): State<Core>, user: CurrentUser) -> ApiResult<Json<Vec<Scenario>>> {
    user.require(&MANAGE)?;
    let rows: Vec<ScenarioRow> = sqlx::query_as(&format!("{SCENARIO_SQL} ORDER BY c.name")).fetch_all(&core.db).await?; // SAFE: константа
    Ok(Json(rows.into_iter().map(ScenarioRow::view).collect()))
}

/// Новый сценарий: версия 1, автор — сохранивший (от его имени робот выполняет автозапуски).
#[utoipa::path(post, path = "/api/admin/helpdesk/scenarios", tag = "helpdesk-admin", request_body = ScenarioInput,
    responses((status = 201, body = Scenario)))]
async fn create_scenario(
    State(core): State<Core>,
    user: CurrentUser,
    Json(b): Json<ScenarioInput>,
) -> ApiResult<(StatusCode, Json<Scenario>)> {
    user.require(&MANAGE)?;
    checked(&core, &b).await?;
    let mut tx = core.db.begin().await?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO scenarios (name, description, category_id, is_active) VALUES ($1, $2, $3, $4) RETURNING id",
    )
    .bind(b.name.trim())
    .bind(b.description.trim())
    .bind(b.category_id)
    .bind(b.is_active)
    .fetch_one(&mut *tx)
    .await
    .map_err(name_taken)?;
    sqlx::query("INSERT INTO scenario_versions (scenario_id, version, steps, created_by) VALUES ($1, 1, $2, $3)")
        .bind(id)
        .bind(json!(b.steps))
        .bind(user.user_id)
        .execute(&mut *tx)
        .await?;
    audit::record(
        &mut *tx,
        &user.actor,
        Entry::new("helpdesk.scenario.create", AuditSource::Portal)
            .object("scenario", id)
            .details(json!({"name": b.name.trim(), "version": 1, "is_active": b.is_active, "steps": b.steps})),
    )
    .await?;
    published(&mut tx, &user, id, b.name.trim(), 1, &b.steps).await?;
    tx.commit().await?;
    let row: ScenarioRow =
        sqlx::query_as(&format!("{SCENARIO_SQL} WHERE c.id = $1")).bind(id).fetch_one(&core.db).await?; // SAFE: константа
    Ok((StatusCode::CREATED, Json(row.view())))
}

/// Изменить сценарий. Другие шаги — новая версия (автор — сохранивший); начатые запуски идут по своей.
#[utoipa::path(put, path = "/api/admin/helpdesk/scenarios/{id}", tag = "helpdesk-admin", params(("id" = Uuid, Path)),
    request_body = ScenarioInput, responses((status = 200, body = Scenario)))]
async fn update_scenario(
    State(core): State<Core>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
    Json(b): Json<ScenarioInput>,
) -> ApiResult<Json<Scenario>> {
    user.require(&MANAGE)?;
    checked(&core, &b).await?;
    let mut tx = core.db.begin().await?;
    let cur: Option<(i32, Value, Option<Uuid>)> = sqlx::query_as(
        "SELECT c.version, v.steps, v.created_by FROM scenarios c
           JOIN scenario_versions v ON v.scenario_id = c.id AND v.version = c.version WHERE c.id = $1 FOR UPDATE OF c",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((version, steps, author)) = cur else { return Err(ApiError::NotFound) };
    let before: Vec<StepDef> = serde_json::from_value(steps).unwrap_or_default();
    // У версии нет автора (типовой сценарий из поставки) — сохранение делает новую версию от имени сохранившего:
    // автозапуски пойдут от его имени.
    let changed = before != b.steps || author.is_none();
    let version = if changed {
        let v = version + 1;
        sqlx::query("INSERT INTO scenario_versions (scenario_id, version, steps, created_by) VALUES ($1, $2, $3, $4)")
            .bind(id)
            .bind(v)
            .bind(json!(b.steps))
            .bind(user.user_id)
            .execute(&mut *tx)
            .await?;
        v
    } else {
        version
    };
    sqlx::query(
        "UPDATE scenarios SET name = $2, description = $3, category_id = $4, is_active = $5, version = $6 WHERE id = $1",
    )
    .bind(id)
    .bind(b.name.trim())
    .bind(b.description.trim())
    .bind(b.category_id)
    .bind(b.is_active)
    .bind(version)
    .execute(&mut *tx)
    .await
    .map_err(name_taken)?;
    audit::record(
        &mut *tx,
        &user.actor,
        Entry::new("helpdesk.scenario.update", AuditSource::Portal).object("scenario", id).details(json!({
            "name": b.name.trim(),
            "version": version,
            "is_active": b.is_active,
            // Шаги — только когда появилась новая версия: по ним видно, что именно поменяли.
            "steps": if changed { json!(b.steps) } else { Value::Null },
        })),
    )
    .await?;
    if changed {
        published(&mut tx, &user, id, b.name.trim(), version, &b.steps).await?;
    }
    tx.commit().await?;
    let row: ScenarioRow =
        sqlx::query_as(&format!("{SCENARIO_SQL} WHERE c.id = $1")).bind(id).fetch_one(&core.db).await?; // SAFE: константа
    Ok(Json(row.view()))
}

/// Удалить сценарий, который ни разу не запускался (иначе — выключить).
#[utoipa::path(delete, path = "/api/admin/helpdesk/scenarios/{id}", tag = "helpdesk-admin", params(("id" = Uuid, Path)),
    responses((status = 204)))]
async fn delete_scenario(State(core): State<Core>, user: CurrentUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    user.require(&MANAGE)?;
    let used: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM scenario_runs WHERE scenario_id = $1)")
        .bind(id)
        .fetch_one(&core.db)
        .await?;
    if used {
        return Err(ApiError::bad_request("scenario_used", "Сценарий уже запускался: выключите его вместо удаления."));
    }
    let n = sqlx::query("DELETE FROM scenarios WHERE id = $1").bind(id).execute(&core.db).await?.rows_affected();
    if n == 0 {
        return Err(ApiError::NotFound);
    }
    audit::record(
        &core.db,
        &user.actor,
        Entry::new("helpdesk.scenario.delete", AuditSource::Portal).object("scenario", id),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Виды шагов, параметры, поля заявки и профили — для редактора сценариев.
#[utoipa::path(get, path = "/api/admin/helpdesk/scenarios/catalog", tag = "helpdesk-admin",
    responses((status = 200, body = ScenarioCatalog)))]
async fn scenario_catalog(State(core): State<Core>, user: CurrentUser) -> ApiResult<Json<ScenarioCatalog>> {
    user.require(&MANAGE)?;
    let kinds = StepKind::ALL
        .iter()
        .map(|k| StepKindInfo {
            kind: k.code().to_string(),
            params: k
                .params()
                .iter()
                .map(|p| ParamInfo {
                    name: p.name.to_string(),
                    ty: p.ty,
                    required: p.required,
                    const_only: const_only(*k, p.name),
                    choices: p.choices.iter().map(|c| c.to_string()).collect(),
                })
                .collect(),
        })
        .collect();
    let profiles = pult_directory::profiles::active_list(&core.db)
        .await?
        .into_iter()
        .map(|p| NamedRef { id: p.id, name: p.name })
        .collect();
    let s: RobotSettings = settings::load(&core.db).await?;
    Ok(Json(ScenarioCatalog {
        kinds,
        ticket_keys: TICKET_KEYS.iter().map(|(k, t)| TicketKey { key: k.to_string(), ty: t.to_string() }).collect(),
        profiles,
        mass_threshold: s.mass_threshold,
    }))
}

// ------------------------------------------------------------------ Заявка: запуск и панель

/// Включённые сценарии — для запуска вручную.
#[utoipa::path(get, path = "/api/helpdesk/scenarios", tag = "helpdesk", responses((status = 200, body = Vec<NamedRef>)))]
async fn active_scenarios(State(core): State<Core>, user: CurrentUser) -> ApiResult<Json<Vec<NamedRef>>> {
    engineer_with(&user, &RUN)?;
    let rows: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id, name FROM scenarios WHERE is_active ORDER BY name").fetch_all(&core.db).await?;
    Ok(Json(rows.into_iter().map(|(id, name)| NamedRef { id, name }).collect()))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct PreviewInput {
    /// Заявка, по данным которой считать.
    pub ticket_number: i64,
    /// Сохранённый сценарий (его текущая версия)…
    pub scenario_id: Option<Uuid>,
    /// …или шаги из редактора (тогда нужна и категория).
    pub steps: Option<Vec<StepDef>>,
    pub category_id: Option<Uuid>,
}

/// Предпросмотр перед запуском (или в редакторе): что сделает каждый шаг по данным заявки — без записи.
#[utoipa::path(post, path = "/api/helpdesk/scenarios/preview", tag = "helpdesk", request_body = PreviewInput,
    responses((status = 200, body = Vec<StepPreview>)))]
async fn preview(
    State(core): State<Core>,
    user: CurrentUser,
    Json(b): Json<PreviewInput>,
) -> ApiResult<Json<Vec<StepPreview>>> {
    let t = access::visible(&core, &Who::from_user(&user), b.ticket_number).await?;
    let (name, steps) = match (b.steps, b.scenario_id) {
        (Some(steps), _) => {
            user.require(&MANAGE)?;
            let form = form_of(&core.db, b.category_id).await?;
            validate(&steps, &form).map_err(|m| ApiError::bad_request("invalid_scenario", m))?;
            (String::new(), steps)
        }
        (None, Some(id)) => {
            engineer_with(&user, &RUN)?;
            let row: ScenarioRow = sqlx::query_as(&format!("{SCENARIO_SQL} WHERE c.id = $1")) // SAFE: константа
                .bind(id)
                .fetch_optional(&core.db)
                .await?
                .ok_or(ApiError::NotFound)?;
            let v = row.view();
            (v.name, v.steps)
        }
        (None, None) => return Err(ApiError::bad_request("invalid_scenario", "Укажите сценарий или шаги.")),
    };
    Ok(Json(preview_steps(&core, t.id, &name, &steps, user.user_id, user.user_id, None, None).await?))
}

/// Сценарии заявки: шаги, статусы.
#[utoipa::path(get, path = "/api/helpdesk/tickets/{number}/scenarios", tag = "helpdesk", params(("number" = i64, Path)),
    responses((status = 200, body = Vec<RunView>)))]
async fn ticket_runs(
    State(core): State<Core>,
    user: CurrentUser,
    Path(number): Path<i64>,
) -> ApiResult<Json<Vec<RunView>>> {
    if !user.grants.has(&perm::WORK) {
        return Err(ApiError::Forbidden);
    }
    let t = access::visible(&core, &Who::from_user(&user), number).await?;
    Ok(Json(runs(&core.db, "r.ticket_id = $1", t.id, user.user_id).await?))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct StartInput {
    pub scenario_id: Uuid,
}

/// Запустить сценарий вручную: робот действует от имени запустившего.
#[utoipa::path(post, path = "/api/helpdesk/tickets/{number}/scenarios", tag = "helpdesk", params(("number" = i64, Path)),
    request_body = StartInput, responses((status = 201, body = Vec<RunView>)))]
async fn start_manual(
    State(core): State<Core>,
    user: CurrentUser,
    Path(number): Path<i64>,
    Json(b): Json<StartInput>,
) -> ApiResult<(StatusCode, Json<Vec<RunView>>)> {
    engineer_with(&user, &RUN)?;
    let who = Who::from_user(&user);
    let mut tx = core.db.begin().await?;
    let t = tickets::lock(&mut tx, number, &who).await?;
    if !tickets::is_open(&t.status) {
        return Err(tickets::bad_state("Заявка уже решена или закрыта."));
    }
    if start(&mut tx, &t, b.scenario_id, "manual", Some(user.user_id), Some(user.user_id)).await?.is_none() {
        return Err(ApiError::bad_request("scenario_running", "Этот сценарий в заявке уже идёт."));
    }
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(runs(&core.db, "r.ticket_id = $1", t.id, user.user_id).await?)))
}

/// «Продолжить» остановленный сценарий.
#[utoipa::path(post, path = "/api/helpdesk/scenario-runs/{id}/resume", tag = "helpdesk", params(("id" = Uuid, Path)),
    responses((status = 204)))]
async fn resume_run(State(core): State<Core>, user: CurrentUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    resume(&core, &user, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// «Отменить сценарий».
#[utoipa::path(post, path = "/api/helpdesk/scenario-runs/{id}/cancel", tag = "helpdesk", params(("id" = Uuid, Path)),
    responses((status = 204)))]
async fn cancel_run(State(core): State<Core>, user: CurrentUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    cancel(&core, &user, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Предпросмотр запуска для согласующего: шаги закреплённой версии по данным заявки.
#[utoipa::path(get, path = "/api/helpdesk/scenario-runs/{id}/preview", tag = "helpdesk", params(("id" = Uuid, Path)),
    responses((status = 200, body = Vec<StepPreview>)))]
async fn run_preview(
    State(core): State<Core>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Vec<StepPreview>>> {
    type Row = (Uuid, i64, Uuid, String, Value);
    let row: Option<Row> = sqlx::query_as(
        "SELECT r.ticket_id, t.number, r.acting_user, c.name, v.steps FROM scenario_runs r
           JOIN tickets t ON t.id = r.ticket_id
           JOIN scenarios c ON c.id = r.scenario_id
           JOIN scenario_versions v ON v.scenario_id = r.scenario_id AND v.version = r.version WHERE r.id = $1",
    )
    .bind(id)
    .fetch_optional(&core.db)
    .await?;
    let Some((ticket, number, acting, name, steps)) = row else { return Err(ApiError::NotFound) };
    let steps: Vec<StepDef> = serde_json::from_value(steps).unwrap_or_default();
    if user.grants.has(&perm::WORK) {
        // Инженер, которому видна заявка, видит весь сценарий.
        access::visible(&core, &Who::from_user(&user), number).await?;
        return Ok(Json(preview_steps(&core, ticket, &name, &steps, acting, user.user_id, None, Some(id)).await?));
    }
    // Согласующий-руководитель или владелец ресурса — только шаги, которые ждут его решения.
    let mine: Vec<i32> = sqlx::query_scalar(
        "SELECT position FROM scenario_run_steps
          WHERE run_id = $1 AND approval = 'pending' AND status = 'waiting'
            AND approver_person IS NOT NULL AND approver_person = $2 AND NOT ($3 = ANY(approval_excluded))",
    )
    .bind(id)
    .bind(user.person_id)
    .bind(user.user_id)
    .fetch_all(&core.db)
    .await?;
    if mine.is_empty() {
        return Err(ApiError::Forbidden);
    }
    Ok(Json(preview_steps(&core, ticket, &name, &steps, acting, user.user_id, Some(&mine), Some(id)).await?))
}

/// Согласование шага сценария.
#[derive(Debug, Serialize, ToSchema, sqlx::FromRow)]
pub struct ScenarioApproval {
    pub step_id: Uuid,
    pub run_id: Uuid,
    pub ticket_number: i64,
    pub ticket_title: String,
    pub scenario_name: String,
    pub position: i32,
    pub title: String,
    pub kind: String,
    pub approver_kind: Option<String>,
    pub text: Option<String>,
    pub acting_user_name: Option<String>,
}

/// Шаги сценариев, которые ждут моего согласования.
#[utoipa::path(get, path = "/api/helpdesk/scenario-approvals", tag = "helpdesk",
    responses((status = 200, body = Vec<ScenarioApproval>)))]
async fn my_approvals(State(core): State<Core>, user: CurrentUser) -> ApiResult<Json<Vec<ScenarioApproval>>> {
    let sql = format!(
        // SAFE: константы
        "SELECT s.id AS step_id, s.run_id, t.number AS ticket_number, t.title AS ticket_title, c.name AS scenario_name,
                s.position, s.title, s.kind, s.approver_kind, s.result->>'approval_text' AS text,
                {} AS acting_user_name
           FROM scenario_run_steps s JOIN scenario_runs r ON r.id = s.run_id
           JOIN scenarios c ON c.id = r.scenario_id JOIN tickets t ON t.id = r.ticket_id
          WHERE s.approval = 'pending' AND s.status = 'waiting' AND NOT ($3 = ANY(s.approval_excluded))
            AND ((s.approver_person IS NOT NULL AND s.approver_person = $1)
                 OR (s.approver_kind IN ('engineer', 'mass') AND $2))
          ORDER BY s.started_at LIMIT 200",
        user_name_sql("r.acting_user")
    );
    let rows = sqlx::query_as(&sql)
        .bind(user.person_id)
        .bind(user.grants.has(&perm::WORK))
        .bind(user.user_id)
        .fetch_all(&core.db)
        .await?;
    Ok(Json(rows))
}

/// Решение по согласованию шага.
#[utoipa::path(post, path = "/api/helpdesk/scenario-steps/{id}/decide", tag = "helpdesk", params(("id" = Uuid, Path)),
    request_body = StepDecision, responses((status = 204)))]
async fn decide_step(
    State(core): State<Core>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
    Json(b): Json<StepDecision>,
) -> ApiResult<StatusCode> {
    decide(&core, &user, id, b).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Временный пароль новой учётки — исполнителю пункта «Выдать ПК и пароль», один раз.
#[utoipa::path(post, path = "/api/helpdesk/scenario-steps/{id}/password", tag = "helpdesk", params(("id" = Uuid, Path)),
    responses((status = 200, body = pult_directory::api::TempPassword), (status = 410, body = pult_core::error::ErrorBody)))]
async fn step_password(
    State(core): State<Core>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
) -> ApiResult<([(axum::http::HeaderName, &'static str); 1], Json<pult_directory::api::TempPassword>)> {
    let p = reveal(&core, &user, id).await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(pult_directory::api::TempPassword { password: p.expose().to_string() }),
    ))
}

pub fn routes<S>() -> OpenApiRouter<S>
where
    S: Clone + Send + Sync + 'static,
    Core: FromRef<S>,
{
    OpenApiRouter::new()
        .routes(routes!(list_scenarios, create_scenario))
        .routes(routes!(update_scenario, delete_scenario))
        .routes(routes!(scenario_catalog))
        .routes(routes!(active_scenarios))
        .routes(routes!(preview))
        .routes(routes!(ticket_runs, start_manual))
        .routes(routes!(resume_run))
        .routes(routes!(cancel_run))
        .routes(routes!(run_preview))
        .routes(routes!(my_approvals))
        .routes(routes!(decide_step))
        .routes(routes!(step_password))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(key: &str, kind: &str) -> FormField {
        FormField { key: key.into(), label: key.into(), kind: kind.into(), required: false, options: Vec::new() }
    }

    fn c(v: Value) -> Source {
        Source::Const { value: v }
    }

    fn step(kind: &str, params: &[(&str, Source)]) -> StepDef {
        StepDef {
            kind: kind.into(),
            title: String::new(),
            params: params.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
            when: None,
        }
    }

    const ID: &str = "0190a0a0-0000-7000-8000-000000000001";

    #[test]
    fn kinds_round_trip() {
        for k in StepKind::ALL {
            assert_eq!(StepKind::parse(k.code()), Some(k));
        }
        assert_eq!(StepKind::parse("ad.move"), Some(StepKind::Move));
        assert_eq!(StepKind::parse("ad.delete"), None, "удаления учётки нет");
        assert!(StepKind::ALL.iter().filter(|k| k.code().starts_with("ad.")).all(|k| k.ad_kind().is_some()));
    }

    #[test]
    fn validation_checks_kinds_and_required_params() {
        let form = [field("start", "date"), field("boss", "person"), field("note", "text")];
        assert!(validate(&[], &form).is_err());
        let unknown = validate(&[step("ad.format_disk", &[])], &form).unwrap_err();
        assert!(unknown.contains("неизвестный вид"), "{unknown}");
        let no_person = validate(&[step("ad.enable", &[])], &form).unwrap_err();
        assert!(no_person.contains("person"), "{no_person}");
        let extra = validate(&[step("ad.enable", &[("person", c(json!(ID))), ("x", c(json!(1)))])], &form).unwrap_err();
        assert!(extra.contains("лишний"), "{extra}");
        assert!(validate(&[step("ad.enable", &[("person", c(json!(ID)))])], &form).is_ok());
    }

    #[test]
    fn target_from_input_needs_earlier_approval() {
        let form = [field("who", "person"), field("start", "date")];
        let requester = || Source::Ticket { key: "requester".into() };
        let enable = |src: Source| step("ad.enable", &[("person", src)]);
        // Сотрудник из заявки или формы без согласования — нельзя: заявитель выбирал бы цель сам.
        let e = validate(&[enable(requester())], &form).unwrap_err();
        assert!(e.contains("Согласование"), "{e}");
        let from_field = enable(Source::Field { key: "who".into() });
        assert!(validate(std::slice::from_ref(&from_field), &form).is_err());
        // Согласование ПОСЛЕ шага не помогает.
        let engineer = step("approval", &[("approver", c(json!("engineer")))]);
        assert!(validate(&[from_field.clone(), engineer.clone()], &form).is_err());
        // Согласование второго инженера или руководителя-константы раньше — можно.
        assert!(validate(&[engineer, from_field.clone()], &form).is_ok());
        let manager = step("approval", &[("approver", c(json!("manager"))), ("manager", c(json!(ID)))]);
        assert!(validate(&[manager, from_field.clone()], &form).is_ok());
        // Согласование владельца ресурса — не то: он решает про доступ, а не про учётку.
        let owner = step("approval", &[("approver", c(json!("resource_owner"))), ("resource", c(json!(ID)))]);
        assert!(validate(&[owner, from_field], &form).is_err());
        // Срок из формы — тоже значение заявителя.
        let expires =
            step("ad.account_expires", &[("person", c(json!(ID))), ("date", Source::Field { key: "start".into() })]);
        assert!(validate(&[expires], &form).is_err());
        // Доступ самому заявителю — без согласования: всё равно решает владелец ресурса.
        let grant = |p: Source| step("access.grant", &[("person", p), ("resources", c(json!([ID])))]);
        assert!(validate(&[grant(requester())], &form).is_ok());
        assert!(validate(&[grant(Source::Field { key: "who".into() })], &form).is_err());
        let grant_from_form =
            step("access.grant", &[("person", requester()), ("resources", Source::Field { key: "who".into() })]);
        assert!(validate(&[grant_from_form], &form).is_err());
        // Забрать доступ у заявителя — не выдача: нужно согласование.
        let revoke = step("access.revoke", &[("person", requester())]);
        assert!(validate(&[revoke], &form).is_err());
        // Выдача без согласования владельца больше не задаётся.
        let none = step(
            "access.grant",
            &[("person", c(json!(ID))), ("resources", c(json!([ID]))), ("approval", c(json!("none")))],
        );
        assert!(validate(&[none], &form).unwrap_err().contains("лишний"));
        // Перенос и увольнение: сотрудник или целевая OU из формы/заявки — только после согласования.
        let form = [field("who", "person"), field("where", "text")];
        let ou = || c(json!("OU=Staff,DC=example,DC=com"));
        let move_ou = step("ad.move", &[("person", c(json!(ID))), ("ou", Source::Field { key: "where".into() })]);
        assert!(validate(std::slice::from_ref(&move_ou), &form).unwrap_err().contains("Согласование"));
        let move_person = step("ad.move", &[("person", Source::Field { key: "who".into() }), ("ou", ou())]);
        assert!(validate(std::slice::from_ref(&move_person), &form).is_err());
        assert!(validate(&[step("ad.move", &[("person", c(json!(ID))), ("ou", ou())])], &form).is_ok(), "константы");
        let engineer = step("approval", &[("approver", c(json!("engineer")))]);
        assert!(validate(&[engineer.clone(), move_ou, move_person], &form).is_ok());
        let offboard = step("ad.offboard", &[("person", requester())]);
        assert!(validate(std::slice::from_ref(&offboard), &form).is_err());
        assert!(validate(&[engineer, offboard], &form).is_ok());
    }

    #[test]
    fn const_only_params() {
        let form = [field("boss", "person"), field("note", "text"), field("role", "text")];
        let notify_to = step("notify", &[("to", Source::Field { key: "note".into() }), ("text", c(json!("x")))]);
        assert!(validate(&[notify_to], &form).unwrap_err().contains("только значением"));
        let text = step("notify", &[("to", c(json!("requester"))), ("text", Source::Field { key: "note".into() })]);
        assert!(validate(&[text], &form).unwrap_err().contains("только значением"));
        let manager = step(
            "notify",
            &[("to", c(json!("manager"))), ("manager", Source::Field { key: "boss".into() }), ("text", c(json!("x")))],
        );
        assert!(validate(&[manager], &form).is_err());
        let manager_requester = step(
            "approval",
            &[("approver", c(json!("manager"))), ("manager", Source::Ticket { key: "requester".into() })],
        );
        assert!(validate(&[manager_requester], &form).unwrap_err().contains("только значением"));
    }

    #[test]
    fn account_expires_date_or_never() {
        let form = [field("start", "date")];
        let exp = |p: &[(&str, Source)]| {
            let mut v = vec![("person", c(json!(ID)))];
            v.extend(p.iter().cloned());
            step("ad.account_expires", &v)
        };
        assert!(validate(&[exp(&[])], &form).unwrap_err().contains("Убрать срок"));
        assert!(validate(&[exp(&[("date", c(json!("2027-01-31")))])], &form).is_ok());
        assert!(validate(&[exp(&[("never", c(json!(true)))])], &form).is_ok());
        assert!(validate(&[exp(&[("date", c(json!("2027-01-31"))), ("never", c(json!(true)))])], &form).is_err());
        assert!(validate(&[exp(&[("never", c(json!(false)))])], &form).is_err());
    }

    #[test]
    fn validation_checks_parameter_types() {
        let form = [field("start", "date"), field("boss", "person"), field("note", "text"), field("vip", "bool")];
        // Поле формы — по типу: дата в дату, сотрудник в сотрудника.
        let date_ok = step("wait_date", &[("date", Source::Field { key: "start".into() })]);
        assert!(validate(&[date_ok], &form).is_ok());
        let date_bad = step("wait_date", &[("date", Source::Field { key: "note".into() })]);
        assert!(validate(&[date_bad], &form).unwrap_err().contains("по типу"));
        let person_bad = step("ad.disable", &[("person", Source::Field { key: "start".into() })]);
        assert!(validate(&[person_bad], &form).is_err());
        let no_field = step("ad.disable", &[("person", Source::Field { key: "nope".into() })]);
        assert!(validate(&[no_field], &form).unwrap_err().contains("нет в категории"));
        // Константы: дата, DN групп, ресурсы, вариант.
        assert!(validate(&[step("wait_date", &[("date", c(json!("2026-13-01")))])], &form).is_err());
        assert!(validate(&[step("wait_date", &[("offset_days", c(json!(3)))])], &form).is_ok());
        assert!(validate(&[step("wait_date", &[])], &form).unwrap_err().contains("дату или смещение"));
        let groups = |g: Value| step("ad.add_groups", &[("person", c(json!(ID))), ("groups", c(g))]);
        assert!(validate(&[groups(json!(["CN=Buh,OU=Groups,DC=corp,DC=local"]))], &form).is_ok());
        assert!(validate(&[groups(json!(["Buh"]))], &form).is_err());
        assert!(validate(&[groups(json!([]))], &form).is_err());
        let approval = |a: &str| step("approval", &[("approver", c(json!(a)))]);
        assert!(validate(&[approval("engineer")], &form).is_ok());
        assert!(validate(&[approval("manager")], &form).unwrap_err().contains("manager"));
        assert!(validate(&[approval("boss")], &form).is_err());
        // Руководитель-согласующий из поля формы — можно, но такое согласование не открывает шаги AD с целью
        // из формы: заявитель указал бы согласующим себя.
        let with_manager =
            step("approval", &[("approver", c(json!("manager"))), ("manager", Source::Field { key: "boss".into() })]);
        assert!(validate(std::slice::from_ref(&with_manager), &form).is_ok());
        let disable = step("ad.disable", &[("person", Source::Field { key: "boss".into() })]);
        assert!(validate(&[with_manager.clone(), disable.clone()], &form).unwrap_err().contains("Согласование"));
        let engineer = step("approval", &[("approver", c(json!("engineer")))]);
        assert!(validate(&[with_manager, engineer, disable], &form).is_ok());
        let with_const = step("approval", &[("approver", c(json!("manager"))), ("manager", c(json!(ID)))]);
        assert!(validate(&[with_const], &form).is_ok());
    }

    #[test]
    fn new_account_conditions_and_update() {
        let form = [field("who", "person"), field("end", "date"), field("temp", "bool"), field("dep", "text")];
        let new = || Source::Ticket { key: NEW_ACCOUNT.into() };
        let create = step(
            "ad.create_user",
            &[("last_name", c(json!("Иванов"))), ("first_name", c(json!("Иван"))), ("profile", c(json!(ID)))],
        );
        let expires = step("ad.account_expires", &[("person", new()), ("date", c(json!("2027-01-31")))]);
        // «Новая учётка» — только после создания и только сотрудником шага.
        assert!(validate(std::slice::from_ref(&expires), &form).unwrap_err().contains("раньше"));
        assert!(validate(&[create.clone(), expires.clone()], &form).is_ok(), "не выбор заявителя — без согласования");
        let as_manager = step("ad.update", &[("person", c(json!(ID))), ("manager", new())]);
        assert!(validate(&[create.clone(), as_manager], &form).unwrap_err().contains("не подходит"));
        let notify = step("notify", &[("to", c(json!("requester"))), ("text", c(json!("x")))]);
        // Условие — поле формы, не «Сотрудник»; у согласования условия нет.
        let mut cond = expires.clone();
        cond.when = Some("temp".into());
        assert!(validate(&[create.clone(), cond.clone()], &form).is_ok());
        cond.when = Some("who".into());
        assert!(validate(&[create.clone(), cond.clone()], &form).unwrap_err().contains("условие"));
        cond.when = Some("nope".into());
        assert!(validate(&[create.clone(), cond], &form).is_err());
        let mut approval = step("approval", &[("approver", c(json!("engineer")))]);
        approval.when = Some("temp".into());
        assert!(validate(&[approval, notify], &form).unwrap_err().contains("условия нет"));
        // Изменение атрибутов: хотя бы одно значение; из формы — после согласования.
        let empty = step("ad.update", &[("person", c(json!(ID)))]);
        assert!(validate(&[empty], &form).unwrap_err().contains("что изменить"));
        let dep = step("ad.update", &[("person", c(json!(ID))), ("department", Source::Field { key: "dep".into() })]);
        assert!(validate(std::slice::from_ref(&dep), &form).unwrap_err().contains("Согласование"));
        let engineer = step("approval", &[("approver", c(json!("engineer")))]);
        assert!(validate(&[engineer, dep], &form).is_ok());
        // Смена профиля и принтеры кабинета: значения из формы — тоже после согласования.
        let profile =
            step("ad.change_profile", &[("person", c(json!(ID))), ("profile", Source::Field { key: "dep".into() })]);
        assert!(validate(&[profile], &form).is_err());
        let printers = step("access.room_printers", &[("person", new()), ("room", c(json!("101")))]);
        assert!(validate(&[create, printers], &form).is_ok());
        // Подразделение из профиля — тоже «что изменить».
        let by_profile = step("ad.update", &[("person", c(json!(ID))), ("profile", c(json!(ID)))]);
        assert!(validate(&[by_profile], &form).is_ok());
    }

    #[test]
    fn condition_on_flag() {
        let t = TicketCtx {
            id: Uuid::nil(),
            number: 1,
            title: String::new(),
            requester_id: None,
            requester_user_id: None,
            contact_room: None,
            form_answers: json!({"yes": true, "no": false, "empty": " ", "room": "101", "none": null}),
            created_at: OffsetDateTime::UNIX_EPOCH,
            category_id: None,
        };
        let r = Resolver { t: &t, vars: BTreeMap::new(), tz: "UTC".into(), run: None, frozen: None };
        assert!(r.filled("yes") && r.filled("room"));
        assert!(!r.filled("no") && !r.filled("empty") && !r.filled("none") && !r.filled("missing"));
    }

    #[test]
    fn profile_op_keys_follow_group_not_order() {
        let g = "CN=Склад,OU=Groups,DC=corp,DC=local";
        let add = group_slot(Kind::AddMember, g);
        assert_eq!(add, group_slot(Kind::AddMember, "cn=склад, ou=Groups, dc=corp, dc=local"), "тот же DN");
        assert_ne!(add, group_slot(Kind::RemoveMember, g), "вид — часть ключа");
        assert_ne!(add, group_slot(Kind::AddMember, "CN=Бухгалтерия,OU=Groups,DC=corp,DC=local"));
        assert!(!add.contains([':', '%', '_']), "{add}");
    }

    #[test]
    fn templates_and_password_order() {
        let form = [field("note", "text")];
        let notify = |t: &str| step("notify", &[("to", c(json!("requester"))), ("text", c(json!(t)))]);
        assert!(validate(&[notify("Заявка {{ticket.number}}: {{field.note}}")], &form).is_ok());
        assert!(validate(&[notify("{{field.secret}}")], &form).unwrap_err().contains("подстановка"));
        let pc = step("checklist", &[("title", c(json!("Выдать ПК и пароль"))), ("password", c(json!(true)))]);
        assert!(validate(std::slice::from_ref(&pc), &form).unwrap_err().contains("раньше"));
        let create = step(
            "ad.create_user",
            &[("last_name", c(json!("Иванов"))), ("first_name", c(json!("Иван"))), ("profile", c(json!(ID)))],
        );
        assert!(validate(&[create, pc], &form).is_ok());
    }

    #[test]
    fn substitutions() {
        let vars: BTreeMap<String, String> =
            [("ticket.number".to_string(), "42".to_string()), ("field.start".to_string(), "2026-12-01".to_string())]
                .into();
        assert_eq!(render("#{{ticket.number}} с {{ field.start }}", &vars), "#42 с 2026-12-01");
        assert_eq!(render("{{unknown}}!", &vars), "!");
        assert_eq!(render("без подстановок", &vars), "без подстановок");
        assert_eq!(render("обрыв {{ticket.number", &vars), "обрыв {{ticket.number");
        assert_eq!(placeholders("{{a}} и {{ b }}"), vec!["a", "b"]);
    }

    #[test]
    fn last_attempt_stops_only_on_transient_errors() {
        // Последняя попытка задачи останавливает шаг при временной ошибке; отказ прав и неверные данные шаг
        // останавливают сразу и сами.
        assert!(transient(&ApiError::Internal("db".into())));
        assert!(!transient(&ApiError::Forbidden));
        assert!(!transient(&ApiError::NotFound));
    }

    #[test]
    fn mass_threshold() {
        assert!(!exceeds(10, 10));
        assert!(exceeds(11, 10));
        assert!(!exceeds(1000, 0));
    }

    #[test]
    fn approver_rules() {
        let (acting, me, person) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let others = [acting];
        // Второй инженер — не тот, от чьего имени действует сценарий, не заявитель и не сам сотрудник шага.
        assert!(may_decide(true, (me, None), Some("engineer"), None, &others));
        assert!(!may_decide(false, (me, None), Some("engineer"), None, &others));
        assert!(!may_decide(true, (me, None), Some("mass"), None, &[me]));
        assert!(!may_decide(true, (me, None), Some("engineer"), None, &[acting, me]));
        // Руководитель — только сам сотрудник справочника и тоже не из исключённых.
        assert!(!may_decide(true, (me, None), Some("manager"), Some(person), &others));
        assert!(may_decide(false, (me, Some(person)), Some("manager"), Some(person), &others));
        assert!(!may_decide(false, (me, Some(person)), Some("manager"), Some(person), &[me]));
        assert!(!may_decide(false, (me, Some(person)), Some("resource_owner"), None, &others));
    }
}
