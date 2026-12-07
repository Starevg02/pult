//! Группы AD — операции `group.create`, `group.update`, `group.delete` (ADR-0007, этап 3).
//!
//! - Где: только в «OU для групп» из настроек (и во вложенных OU), не во встроенных контейнерах. Пусто —
//!   операции с группами недоступны. Привилегированные группы (по SID, `adminCount = 1`, имени и вложенности)
//!   Pult не меняет и не удаляет — проверка в `pult-ad` перед записью.
//! - Право одно на создание, изменение и удаление — `directory.group.manage`.
//! - Создание: тип (безопасность / распространение), область (глобальная / локальная в домене), `cn` и
//!   `sAMAccountName` (уникальны в домене; проверяются при запросе и ещё раз перед записью), описание,
//!   владелец (`managedBy`) — DN учётки или группы из каталога, не привилегированной (проверка в AD при запросе
//!   и перед записью). Согласование — по настройке (по умолчанию нет). `objectGUID` новой группы запоминается
//!   сразу (`created_guid`); если не успели — повтор узнаёт свою группу по DN, `sAMAccountName` и типу.
//! - Изменение: описание и владелец; смена владельца согласуется по той же настройке, что и создание; аудит
//!   «было/стало».
//! - Удаление: только пустой группы (пустоту AD сверяем с зеркалом), не основной ни для кого (`primaryGroupID`)
//!   и не используемой в Pult (ресурс «Запроса доступа», профиль учётки, явно разрешённые группы, ожидающие
//!   операции с составом); всегда через согласование вторым человеком. Корзины AD Pult не требует: полное
//!   описание удалённой группы — в аудите.
//! - Ошибки AD клиенту — без диагностики контроллера (она — в аудите и журнале сервера).
//! - После успеха — точечное обновление зеркала групп (`ad_groups`).

use crate::{
    JOB,
    group_mirror::{self, ad_error},
    ops::{self, Finished, Kind, OperationView, Params, Requester},
    perm,
    zones::DirectorySettings,
};
use pult_ad::{
    AdError, DcPool, GroupChange, GroupState, NewGroup, OwnerCheck, Progress,
    group::{GROUP_TYPE_DOMAIN_LOCAL, GROUP_TYPE_GLOBAL, GROUP_TYPE_UNIVERSAL, group_type_value},
};
use pult_core::{
    ApiError, ApiResult, Core, CurrentUser,
    audit::{self, Actor, Entry, Source},
    l10n,
    rbac::{self, Grants},
    settings,
};
use pult_jobs::NewJob;
use pult_people::domain;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{future::Future, pin::Pin};
use utoipa::ToSchema;
use uuid::Uuid;

/// Тип группы.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GroupCategory {
    #[default]
    Security,
    Distribution,
}

/// Область группы. Создаются только глобальные и локальные в домене.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GroupScope {
    #[default]
    Global,
    DomainLocal,
    Universal,
}

impl GroupScope {
    fn flag(self) -> u32 {
        match self {
            Self::Global => GROUP_TYPE_GLOBAL,
            Self::DomainLocal => GROUP_TYPE_DOMAIN_LOCAL,
            Self::Universal => GROUP_TYPE_UNIVERSAL,
        }
    }
}

/// Тип и область по `groupType` из AD.
pub fn kind_of(group_type: i64) -> (GroupCategory, GroupScope) {
    let g = GroupState { group_type, ..Default::default() };
    let category = if g.is_security() { GroupCategory::Security } else { GroupCategory::Distribution };
    let scope = match g.scope_flag() {
        GROUP_TYPE_DOMAIN_LOCAL => GroupScope::DomainLocal,
        GROUP_TYPE_UNIVERSAL => GroupScope::Universal,
        _ => GroupScope::Global,
    };
    (category, scope)
}

/// `groupType` для записи.
pub fn group_type(category: GroupCategory, scope: GroupScope) -> i32 {
    group_type_value(category == GroupCategory::Security, scope.flag())
}

/// Что создать — `directory_operations.params.group`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GroupSpec {
    pub ou: String,
    pub cn: String,
    pub sam: String,
    /// DN новой группы (`CN=<cn>,<ou>`, с экранированием).
    pub dn: String,
    pub category: GroupCategory,
    pub scope: GroupScope,
    #[serde(default)]
    pub description: String,
    /// DN владельца; пусто — не задан.
    #[serde(default)]
    pub managed_by: String,
}

/// Какую группу менять или удалять: `objectGUID` при запросе (другая группа по тому же DN не тронется).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GroupTarget {
    pub guid: String,
    pub sam: String,
    pub cn: String,
}

/// Новое описание и владелец: не передано — не менять, пусто — очистить.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GroupChangeSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_by: Option<String>,
}

/// Новая группа — форма.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct NewGroupInput {
    /// OU из «OU для групп» (или вложенная).
    pub ou: String,
    /// Имя (`cn`).
    pub name: String,
    /// `sAMAccountName`; пусто — как имя.
    #[serde(default)]
    pub sam: String,
    #[serde(default)]
    pub category: GroupCategory,
    #[serde(default)]
    pub scope: GroupScope,
    #[serde(default)]
    pub description: String,
    /// DN учётки или группы из каталога.
    #[serde(default)]
    pub managed_by: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct GroupCreateRequest {
    pub group: NewGroupInput,
    pub basis: String,
    pub ticket_number: Option<i64>,
    pub idempotency_key: String,
    #[serde(default)]
    pub confirm: bool,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct GroupUpdateRequest {
    pub dn: String,
    /// Не передано — не менять; пусто — очистить.
    pub description: Option<String>,
    pub managed_by: Option<String>,
    pub basis: String,
    pub ticket_number: Option<i64>,
    pub idempotency_key: String,
    #[serde(default)]
    pub confirm: bool,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct GroupDeleteRequest {
    pub dn: String,
    pub basis: String,
    pub ticket_number: Option<i64>,
    pub idempotency_key: String,
    #[serde(default)]
    pub confirm: bool,
}

/// `cn` группы: rangeUpper в схеме AD — 64.
const MAX_CN: usize = 64;
/// `sAMAccountName` группы.
const MAX_SAM: usize = 256;
/// `description`: rangeUpper в схеме AD — 1024.
const MAX_DESCRIPTION: usize = 1024;
/// Символы, которых не может быть в `sAMAccountName`.
const SAM_FORBIDDEN: &str = "\"/\\[]:;|=,+*?<>@";

/// Отказ: согласовать некому. Текст — в каталоге переводов (`l10n/en.tsv`).
pub const NO_GROUP_APPROVER: &str = "Некому согласовать: право управлять группами есть только у вас. Выдайте его второму человеку (удаление группы согласуется всегда).";

fn bad(m: impl Into<String>) -> ApiError {
    ApiError::bad_request("invalid_operation", m)
}

/// Нет связи с контроллерами — в фоновой задаче (текст — в журнал задачи, не клиенту).
fn job_unavailable(e: AdError) -> ApiError {
    ApiError::Unavailable { code: "ad_unavailable", message: e.to_string() }
}

/// Текст ошибки — свой (Pult пишет по-русски), а не диагностика контроллера. Смотрим на начало: в самой
/// диагностике бывает кириллица — DN (`0000208D: NameErr: … best match of: 'OU=Отдел,DC=…'`).
fn own_text(text: &str) -> bool {
    text.split_whitespace().take(2).any(|w| w.starts_with(|c| matches!(c, 'а'..='я' | 'А'..='Я' | 'ё' | 'Ё')))
}

/// Текст ошибки AD для операции (его видит каждый, кто видит операцию): свои тексты Pult — как есть,
/// диагностика контроллера (`0000202B: RefErr…`, имена DC) — общим текстом с кодом; целиком — в аудит.
pub(crate) fn public_error(e: &AdError) -> String {
    match e {
        AdError::Ldap { text, .. } if own_text(text) => text.clone(),
        AdError::Ldap { rc, .. } => format!("AD отклонил операцию (код LDAP {rc})."),
        AdError::ServiceBind { rc, .. } => format!("Учётка записи не вошла в домен (код LDAP {rc})."),
        AdError::Unavailable(_) => "Нет связи с контроллерами домена.".to_string(),
        AdError::Config(_) => "Ошибка настройки подключения к AD.".to_string(),
        e => e.to_string(),
    }
}

/// Имя группы (`cn`): 1–64 символа, без управляющих и невидимых символов.
pub fn check_group_name(v: &str) -> Result<(), String> {
    let n = v.chars().count();
    if n == 0 || n > MAX_CN {
        return Err(format!("Имя группы — от 1 до {MAX_CN} символов."));
    }
    if v.chars().any(|c| c.is_control() || crate::naming::is_format_char(c)) {
        return Err("В имени группы недопустимые символы.".into());
    }
    Ok(())
}

/// `sAMAccountName` группы: 1–256 символов, без `" / \ [ ] : ; | = , + * ? < > @`, управляющих и невидимых
/// символов, не только точки и пробелы, не с точкой в конце.
pub fn check_group_sam(v: &str) -> Result<(), String> {
    let n = v.chars().count();
    if n == 0 || n > MAX_SAM {
        return Err(format!("Имя группы до Windows 2000 (sAMAccountName) — от 1 до {MAX_SAM} символов."));
    }
    if v.chars().any(|c| SAM_FORBIDDEN.contains(c) || c.is_control() || crate::naming::is_format_char(c)) {
        return Err("Имя группы до Windows 2000 (sAMAccountName) не может содержать \" / \\ [ ] : ; | = , + * ? < > @ и невидимые символы.".into());
    }
    if v.ends_with('.') || v.chars().all(|c| c == '.' || c == ' ') {
        return Err("Имя группы до Windows 2000 (sAMAccountName) не может заканчиваться точкой.".into());
    }
    Ok(())
}

/// Описание группы: до 1024 символов, без управляющих и невидимых символов.
pub fn check_description(v: &str) -> Result<(), String> {
    if v.chars().count() > MAX_DESCRIPTION {
        return Err(format!("Описание — не длиннее {MAX_DESCRIPTION} символов."));
    }
    if v.chars().any(|c| c.is_control() || crate::naming::is_format_char(c)) {
        return Err("В описании недопустимые символы.".into());
    }
    Ok(())
}

/// Отказ: владелец привилегированный.
pub const PRIVILEGED_OWNER: &str = "Владельцем группы не может быть привилегированная учётка или группа (adminCount = 1, администраторы домена и т. п.).";

/// Владелец — DN учётки или группы из зеркала (как его вернул AD), есть в AD и не привилегированный. Пусто —
/// без владельца.
async fn resolve_owner(core: &Core, who: &CurrentUser, v: &str) -> ApiResult<String> {
    let v = v.trim();
    if v.is_empty() {
        return Ok(String::new());
    }
    let known: Option<String> = sqlx::query_scalar(
        "SELECT dn FROM ad_accounts WHERE lower(dn) = lower($1) AND NOT is_missing
         UNION ALL SELECT dn FROM ad_groups WHERE dn_key = $2 AND NOT is_missing LIMIT 1",
    )
    .bind(v)
    .bind(pult_ad::dn::key(v))
    .fetch_optional(&core.db)
    .await?;
    let Some(dn) = known else {
        return Err(bad("Владелец — DN учётки или группы из каталога AD."));
    };
    match reader(core, who).await?.owner_check(&dn).await.map_err(|e| ad_error(who, e))? {
        OwnerCheck::Normal => Ok(dn),
        OwnerCheck::Missing => Err(bad("Владельца нет в AD.")),
        OwnerCheck::Privileged => Err(ApiError::bad_request("privileged_owner", PRIVILEGED_OWNER)),
    }
}

/// Общее для запросов: включён ли каталог, ключ, учётка записи, основание, заявка, OU групп.
struct Common {
    key: String,
    basis: String,
    ticket_id: Option<Uuid>,
    settings: DirectorySettings,
}

async fn common(
    core: &Core,
    who: &CurrentUser,
    key: &str,
    basis: &str,
    ticket_number: Option<i64>,
) -> ApiResult<Result<Common, OperationView>> {
    if !pult_core::org::module_enabled(core, pult_core::org::Gated::Directory).await {
        return Err(ApiError::NotFound);
    }
    who.require(&perm::GROUP_MANAGE)?;
    let key = key.trim();
    if !(8..=200).contains(&key.chars().count()) {
        return Err(bad("Ключ идемпотентности — от 8 до 200 символов."));
    }
    if key.starts_with(ops::ROBOT_KEY_PREFIX) {
        return Err(bad("Такой ключ идемпотентности зарезервирован."));
    }
    if let Some(op) = ops::existing(core, Requester::User(who), key).await? {
        return Ok(Err(op));
    }
    let basis = basis.trim();
    if basis.is_empty() {
        return Err(bad("Укажите основание."));
    }
    if basis.chars().count() > 2000 {
        return Err(bad("Основание — не длиннее 2000 символов."));
    }
    let (s, ticket_id) = setup(core, ticket_number).await?;
    Ok(Ok(Common { key: key.to_string(), basis: basis.to_string(), ticket_id, settings: s }))
}

/// Запись в AD настроена, OU групп заданы, заявка (если обязательна) указана.
async fn setup(core: &Core, ticket_number: Option<i64>) -> ApiResult<(DirectorySettings, Option<Uuid>)> {
    let Some(dom) = domain::current(&core.db).await? else {
        return Err(ApiError::bad_request("ad_not_configured", "Домен AD не настроен."));
    };
    if ops::writer(&core.db, dom.id).await?.is_none() {
        return Err(ApiError::bad_request(
            "writer_not_configured",
            "Запись в AD не настроена: укажите учётку записи в разделе «Настройки → Active Directory: изменения».",
        ));
    }
    let s: DirectorySettings = settings::load(&core.db).await?;
    if s.group_ous.is_empty() {
        return Err(ApiError::bad_request(
            "groups_not_configured",
            "OU для групп не заданы в настройках каталога — операции с группами недоступны.",
        ));
    }
    let ticket_id = match ticket_number {
        Some(n) => Some(
            sqlx::query_scalar::<_, Uuid>("SELECT id FROM tickets WHERE number = $1")
                .bind(n)
                .fetch_optional(&core.db)
                .await?
                .ok_or_else(|| bad("Заявка не найдена."))?,
        ),
        None => None,
    };
    if s.require_ticket && ticket_id.is_none() {
        return Err(ApiError::bad_request("ticket_required", "Укажите заявку — основание операции."));
    }
    Ok((s, ticket_id))
}

/// Новая группа для ресурса «Запроса доступа»: проверена, как при запросе создания.
pub struct PreparedGroup {
    pub settings: DirectorySettings,
    pub spec: GroupSpec,
    pub ticket_id: Option<Uuid>,
}

/// Проверки создания группы для ресурса «Запроса доступа» (операцию вставит [`insert_create`] в транзакции
/// ресурса).
pub async fn prepare_for_resource(
    core: &Core,
    who: &CurrentUser,
    inp: &NewGroupInput,
    ticket_number: Option<i64>,
) -> ApiResult<PreparedGroup> {
    if !pult_core::org::module_enabled(core, pult_core::org::Gated::Directory).await {
        return Err(ApiError::NotFound);
    }
    who.require(&perm::GROUP_MANAGE)?;
    let (settings, ticket_id) = setup(core, ticket_number).await?;
    let spec = prepare_create(core, who, &settings, inp).await?;
    Ok(PreparedGroup { settings, spec, ticket_id })
}

/// Пул контроллеров с учёткой чтения.
async fn reader(core: &Core, who: &CurrentUser) -> ApiResult<DcPool> {
    let Some(dom) = domain::current(&core.db).await? else {
        return Err(ApiError::bad_request("ad_not_configured", "Домен AD не настроен."));
    };
    DcPool::new(dom.to_config(core)?).map_err(|e| ad_error(who, e))
}

/// Проверить форму новой группы и свободу имён (в AD и среди незавершённых операций).
pub async fn prepare_create(
    core: &Core,
    who: &CurrentUser,
    s: &DirectorySettings,
    inp: &NewGroupInput,
) -> ApiResult<GroupSpec> {
    let ou = inp.ou.trim().to_string();
    if !crate::zones::is_dn(&ou) {
        return Err(bad("Укажите OU, где создать группу."));
    }
    if !s.group_create_allowed(&ou) {
        return Err(bad("Группы создаются только в «OU для групп» из настроек каталога."));
    }
    let cn = inp.name.trim().to_string();
    check_group_name(&cn).map_err(bad)?;
    let sam = match inp.sam.trim() {
        "" => cn.clone(),
        v => v.to_string(),
    };
    check_group_sam(&sam).map_err(bad)?;
    if inp.scope == GroupScope::Universal {
        return Err(bad("Область группы — глобальная или локальная в домене."));
    }
    let description = inp.description.trim().to_string();
    check_description(&description).map_err(bad)?;
    let managed_by = resolve_owner(core, who, &inp.managed_by).await?;
    let dn = pult_ad::escape::child_dn("CN", &cn, &ou);
    let spec = GroupSpec { ou, cn, sam, dn, category: inp.category, scope: inp.scope, description, managed_by };
    let params = Params { group: Some(spec.clone()), ..Default::default() };
    ops::authorize(&who.grants, s, Kind::GroupCreate, &spec.dn, None, &params)?;
    let dup: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM directory_operations
                         WHERE kind = 'group.create' AND status IN ('approval', 'queued', 'running')
                           AND (lower(target_dn) = lower($1) OR lower(params #>> '{group,sam}') = lower($2)))",
    )
    .bind(&spec.dn)
    .bind(&spec.sam)
    .fetch_one(&core.db)
    .await?;
    if dup {
        return Err(already_requested());
    }
    let pool = reader(core, who).await?;
    let names = pool.group_names(&spec.ou, &spec.sam, &spec.cn, &spec.dn).await.map_err(|e| ad_error(who, e))?;
    if !names.ou_exists {
        return Err(bad(format!("OU {} нет в AD.", spec.ou)));
    }
    if !names.sam_free {
        return Err(ApiError::bad_request(
            "name_taken",
            format!("Имя {} (sAMAccountName) уже занято в домене.", spec.sam),
        ));
    }
    if !names.cn_free {
        return Err(ApiError::bad_request("name_taken", format!("Группа с именем {} уже есть в домене.", spec.cn)));
    }
    Ok(spec)
}

fn already_requested() -> ApiError {
    ApiError::bad_request("already_requested", "Создание группы с таким именем уже запрошено и не завершено.")
}

/// Индексы «одно незавершённое создание группы на DN и на имя».
pub(crate) fn is_group_unique(constraint: &str) -> bool {
    constraint.starts_with("directory_operations_group_")
}

fn unique_violation(e: &sqlx::Error) -> Option<String> {
    match e {
        sqlx::Error::Database(d) if d.code().as_deref() == Some("23505") => {
            Some(d.constraint().unwrap_or_default().to_string())
        }
        _ => None,
    }
}

async fn enqueue(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, id: Uuid) -> ApiResult<()> {
    pult_jobs::enqueue(
        &mut **tx,
        &NewJob::new(JOB, json!({"operation": id})).idempotency_key(format!("directory:{id}")),
    )
    .await
    .map_err(ApiError::internal)?;
    Ok(())
}

/// Записать операцию создания группы в транзакции вызывающего (запрос со страницы групп или ресурс «Запроса
/// доступа»). `None` — ключ уже занят.
pub async fn insert_create(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    who: &CurrentUser,
    s: &DirectorySettings,
    spec: &GroupSpec,
    key: &str,
    basis: &str,
    ticket_id: Option<Uuid>,
) -> ApiResult<Option<Uuid>> {
    let needs_approval = s.group_create_requires_approval;
    let approvers = if needs_approval {
        crate::create::approvers(&mut **tx, who.user_id, &perm::GROUP_MANAGE).await?
    } else {
        Vec::new()
    };
    if needs_approval && approvers.is_empty() {
        return Err(ApiError::bad_request("no_approver", NO_GROUP_APPROVER));
    }
    let params =
        serde_json::to_value(Params { group: Some(spec.clone()), ..Default::default() }).map_err(ApiError::internal)?;
    let (status, approval) = if needs_approval { ("approval", Some("pending")) } else { ("queued", None) };
    let inserted = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO directory_operations (idempotency_key, kind, account_id, target_dn, ticket_id, basis, requested_by,
                                           params, robot, status, approval)
         VALUES ($1, 'group.create', NULL, $2, $3, $4, $5, $6, false, $7, $8)
         ON CONFLICT (idempotency_key) DO NOTHING RETURNING id",
    )
    .bind(key)
    .bind(&spec.dn)
    .bind(ticket_id)
    .bind(basis)
    .bind(who.user_id)
    .bind(&params)
    .bind(status)
    .bind(approval)
    .fetch_optional(&mut **tx)
    .await;
    let id = match inserted {
        Ok(Some(id)) => id,
        Ok(None) => return Ok(None),
        Err(e) if unique_violation(&e).is_some_and(|c| is_group_unique(&c)) => return Err(already_requested()),
        Err(e) => return Err(e.into()),
    };
    let note = json!({"title": spec.sam, "operation": id, "login": spec.sam});
    if needs_approval {
        for u in approvers {
            pult_core::notify::notify(&mut **tx, u, "directory.group_approval", note.clone()).await?;
        }
    } else {
        enqueue(tx, id).await?;
    }
    audit::record(
        &mut **tx,
        &who.actor,
        Entry::new("directory.group.create_requested", Source::Portal)
            .object("directory_operation", id)
            .details(json!({"spec": spec, "basis": basis, "approval": needs_approval})),
    )
    .await?;
    Ok(Some(id))
}

/// Запросить создание группы. Повтор с тем же ключом — та же операция; не удалась — продолжить её.
pub async fn request_create(core: &Core, who: &CurrentUser, r: GroupCreateRequest) -> ApiResult<OperationView> {
    let c = match common(core, who, &r.idempotency_key, &r.basis, r.ticket_number).await? {
        Ok(c) => c,
        Err(op) => {
            if op.kind == Kind::GroupCreate.code()
                && op.status == "failed"
                && op.approval.as_deref() != Some("rejected")
            {
                return crate::create::retry(core, who, op.id).await;
            }
            return Ok(op);
        }
    };
    let spec = prepare_create(core, who, &c.settings, &r.group).await?;
    let mut tx = core.db.begin().await?;
    let Some(id) = insert_create(&mut tx, who, &c.settings, &spec, &c.key, &c.basis, c.ticket_id).await? else {
        tx.rollback().await?;
        return ops::existing(core, Requester::User(who), &c.key).await?.ok_or(ApiError::Forbidden);
    };
    tx.commit().await?;
    ops::view(&core.db, id).await
}

/// Группа для изменения или удаления: внутри OU групп, есть в AD, не привилегированная.
async fn target_group(
    core: &Core,
    who: &CurrentUser,
    s: &DirectorySettings,
    dn: &str,
) -> ApiResult<(DcPool, GroupState)> {
    let dn = dn.trim();
    if !crate::zones::is_dn(dn) {
        return Err(bad("Укажите группу."));
    }
    if !s.in_group_ou(dn) {
        return Err(bad("Менять и удалять через Pult можно только группы внутри «OU для групп»."));
    }
    let pool = reader(core, who).await?;
    let Some(g) = pool.group_state(dn, None).await.map_err(|e| ad_error(who, e))? else {
        return Err(ApiError::bad_request("no_group", "Группы нет в AD."));
    };
    if g.privileged {
        return Err(bad(pult_ad::write::PRIVILEGED_GROUP_CHANGE));
    }
    if g.guid.is_empty() {
        return Err(bad("У группы не прочитан objectGUID."));
    }
    Ok((pool, g))
}

/// Вставить операцию над существующей группой.
#[allow(clippy::too_many_arguments)]
async fn insert_target_op(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    who: &CurrentUser,
    c: &Common,
    kind: Kind,
    dn: &str,
    params: &Params,
    approval: bool,
    reverts: Option<&crate::revert::Original>,
) -> ApiResult<Option<Uuid>> {
    crate::revert::lock_original(tx, reverts).await?;
    let params = serde_json::to_value(params).map_err(ApiError::internal)?;
    let (status, approval) = if approval { ("approval", Some("pending")) } else { ("queued", None) };
    sqlx::query_scalar(
        "INSERT INTO directory_operations (idempotency_key, kind, account_id, target_dn, ticket_id, basis, requested_by,
                                           params, robot, status, approval, reverts)
         VALUES ($1, $2, NULL, $3, $4, $5, $6, $7, false, $8, $9, $10)
         ON CONFLICT (idempotency_key) DO NOTHING RETURNING id",
    )
    .bind(&c.key)
    .bind(kind.code())
    .bind(dn)
    .bind(c.ticket_id)
    .bind(&c.basis)
    .bind(who.user_id)
    .bind(&params)
    .bind(status)
    .bind(approval)
    .bind(reverts.map(|o| o.id))
    .fetch_optional(&mut **tx)
    .await
    .map_err(crate::offboard::map_active)
}

/// Запросить изменение описания и владельца группы.
pub async fn request_update(core: &Core, who: &CurrentUser, r: GroupUpdateRequest) -> ApiResult<OperationView> {
    request_update_as(core, who, r, None).await
}

/// Изменение группы; `reverts` — это откат операции (обратная операция, [`crate::revert`]).
pub(crate) async fn request_update_as(
    core: &Core,
    who: &CurrentUser,
    r: GroupUpdateRequest,
    reverts: Option<&crate::revert::Original>,
) -> ApiResult<OperationView> {
    let c = match common(core, who, &r.idempotency_key, &r.basis, r.ticket_number).await? {
        Ok(c) => c,
        Err(op) => return Ok(op),
    };
    let description = r.description.map(|d| d.trim().to_string());
    if let Some(d) = &description {
        check_description(d).map_err(bad)?;
    }
    let managed_by = match &r.managed_by {
        Some(m) => Some(resolve_owner(core, who, m).await?),
        None => None,
    };
    if description.is_none() && managed_by.is_none() {
        return Err(bad("Укажите, что изменить."));
    }
    let (_, g) = target_group(core, who, &c.settings, &r.dn).await?;
    crate::revert::same_group(reverts, &g.guid)?;
    // Смена владельца даёт ему право менять состав (если оно выдано на OU) — согласуется, как создание.
    let owner_changes = managed_by
        .as_deref()
        .is_some_and(|m| if m.is_empty() { !g.managed_by.is_empty() } else { !pult_ad::dn::same_dn(m, &g.managed_by) });
    let needs_approval = owner_changes && c.settings.group_create_requires_approval;
    let params = Params {
        group_target: Some(GroupTarget { guid: g.guid.clone(), sam: g.sam.clone(), cn: g.cn.clone() }),
        group_change: Some(GroupChangeSpec { description, managed_by }),
        ..Default::default()
    };
    ops::authorize(&who.grants, &c.settings, Kind::GroupUpdate, &g.dn, None, &params)?;
    let mut tx = core.db.begin().await?;
    let approvers = if needs_approval {
        crate::create::approvers(&mut *tx, who.user_id, &perm::GROUP_MANAGE).await?
    } else {
        Vec::new()
    };
    if needs_approval && approvers.is_empty() {
        return Err(ApiError::bad_request("no_approver", NO_GROUP_APPROVER));
    }
    let Some(id) =
        insert_target_op(&mut tx, who, &c, Kind::GroupUpdate, &g.dn, &params, needs_approval, reverts).await?
    else {
        tx.rollback().await?;
        return ops::existing(core, Requester::User(who), &c.key).await?.ok_or(ApiError::Forbidden);
    };
    if needs_approval {
        let note = json!({"title": g.sam, "operation": id, "login": g.sam, "update": true});
        for u in approvers {
            pult_core::notify::notify(&mut *tx, u, "directory.group_approval", note.clone()).await?;
        }
        audit::record(
            &mut *tx,
            &who.actor,
            Entry::new("directory.group.update_requested", Source::Portal)
                .object("directory_operation", id)
                .details(json!({"group": group_json(&g), "params": params, "basis": c.basis})),
        )
        .await?;
    } else {
        enqueue(&mut tx, id).await?;
    }
    tx.commit().await?;
    ops::view(&core.db, id).await
}

/// Где группа используется в Pult: ресурсы «Запроса доступа», профили учётки, явно разрешённые группы, ожидающие
/// операции с её составом. DN сравниваются как в AD ([`pult_ad::dn::same_dn`]): регистр, пробелы у запятых.
/// Пункты — на языке запроса (в задаче — по-русски).
pub async fn references(db: &sqlx::PgPool, s: &DirectorySettings, dn: &str) -> Result<Vec<String>, sqlx::Error> {
    use pult_ad::dn::same_dn;
    let resources: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, group_dn FROM access_resources WHERE coalesce(group_dn, '') <> '' ORDER BY lower(name), name",
    )
    .fetch_all(db)
    .await?;
    let profiles: Vec<(String, Vec<String>)> =
        sqlx::query_as("SELECT name, groups FROM directory_profiles ORDER BY lower(name), name").fetch_all(db).await?;
    let pending: Vec<String> = sqlx::query_scalar(
        "SELECT group_dn FROM directory_operations
          WHERE kind IN ('group.add_member', 'group.remove_member') AND status IN ('approval', 'queued', 'running')
            AND group_dn IS NOT NULL",
    )
    .fetch_all(db)
    .await?;
    let mut out: Vec<String> = resources
        .into_iter()
        .filter(|(_, g)| same_dn(g, dn))
        .map(|(n, _)| l10n::tr(&format!("ресурс «{n}» запроса доступа")).into_owned())
        .collect();
    out.extend(
        profiles
            .into_iter()
            .filter(|(_, groups)| groups.iter().any(|g| same_dn(g, dn)))
            .map(|(n, _)| l10n::tr(&format!("профиль учётки «{n}»")).into_owned()),
    );
    if s.groups.iter().any(|g| same_dn(g, dn)) {
        out.push(l10n::tr("настройки каталога (разрешённые группы)").into_owned());
    }
    let ops = pending.iter().filter(|g| same_dn(g, dn)).count();
    if ops > 0 {
        out.push(l10n::tr(&format!("незавершённые операции с составом группы: {ops}")).into_owned());
    }
    Ok(out)
}

fn in_use(list: &[String]) -> String {
    format!("Группа используется в Pult: {}. Сначала уберите её оттуда.", list.join("; "))
}

/// AD вернул пустой состав, а в зеркале участники есть: у учётки, возможно, нет права читать `member` — не
/// удалять. Зеркало обновится при открытии группы.
pub const EMPTY_MISMATCH: &str = "AD вернул пустой состав группы, а в Pult у неё есть участники: возможно, у учётки нет права читать атрибут member. Откройте группу, чтобы перечитать состав, и проверьте права учётки.";

async fn mirror_disagrees(db: &sqlx::PgPool, g: &GroupState) -> Result<bool, sqlx::Error> {
    Ok(g.members_read && g.members.is_empty() && group_mirror::mirror_member_count(db, &g.guid).await? > 0)
}

/// Запросить удаление группы: только пустой, ничьей не основной и не используемой в Pult; всегда через
/// согласование.
pub async fn request_delete(core: &Core, who: &CurrentUser, r: GroupDeleteRequest) -> ApiResult<OperationView> {
    request_delete_as(core, who, r, None).await
}

/// Удаление группы; `reverts` — это откат её создания (обратная операция, [`crate::revert`]).
pub(crate) async fn request_delete_as(
    core: &Core,
    who: &CurrentUser,
    r: GroupDeleteRequest,
    reverts: Option<&crate::revert::Original>,
) -> ApiResult<OperationView> {
    let c = match common(core, who, &r.idempotency_key, &r.basis, r.ticket_number).await? {
        Ok(c) => c,
        Err(op) => return Ok(op),
    };
    let (pool, g) = target_group(core, who, &c.settings, &r.dn).await?;
    crate::revert::same_group(reverts, &g.guid)?;
    let usage = pool.group_usage(&g.dn, &g.guid).await.map_err(|e| ad_error(who, e))?;
    if !usage.state.members.is_empty() {
        return Err(ApiError::bad_request("group_not_empty", pult_ad::group::NOT_EMPTY));
    }
    if mirror_disagrees(&core.db, &usage.state).await? {
        return Err(ApiError::bad_request("group_not_empty", EMPTY_MISMATCH));
    }
    if !usage.primary_for.is_empty() {
        return Err(ApiError::bad_request(
            "group_primary",
            format!(
                "Группа — основная (primaryGroupID) для учёток: {}. Pult её не удаляет.",
                usage.primary_for.join(", ")
            ),
        ));
    }
    let refs = references(&core.db, &c.settings, &g.dn).await?;
    if !refs.is_empty() {
        return Err(ApiError::bad_request("group_in_use", in_use(&refs)));
    }
    let params = Params {
        group_target: Some(GroupTarget { guid: g.guid.clone(), sam: g.sam.clone(), cn: g.cn.clone() }),
        ..Default::default()
    };
    ops::authorize(&who.grants, &c.settings, Kind::GroupDelete, &g.dn, None, &params)?;
    let mut tx = core.db.begin().await?;
    let approvers = crate::create::approvers(&mut *tx, who.user_id, &perm::GROUP_MANAGE).await?;
    if approvers.is_empty() {
        return Err(ApiError::bad_request("no_approver", NO_GROUP_APPROVER));
    }
    let Some(id) = insert_target_op(&mut tx, who, &c, Kind::GroupDelete, &g.dn, &params, true, reverts).await? else {
        tx.rollback().await?;
        return ops::existing(core, Requester::User(who), &c.key).await?.ok_or(ApiError::Forbidden);
    };
    let note = json!({"title": g.sam, "operation": id, "login": g.sam, "delete": true});
    for u in approvers {
        pult_core::notify::notify(&mut *tx, u, "directory.group_approval", note.clone()).await?;
    }
    audit::record(
        &mut *tx,
        &who.actor,
        Entry::new("directory.group.delete_requested", Source::Portal)
            .object("directory_operation", id)
            .details(json!({"group": group_json(&usage.state), "basis": c.basis})),
    )
    .await?;
    tx.commit().await?;
    ops::view(&core.db, id).await
}

/// Группа для журнала операций и аудита: всё, что нужно, чтобы восстановить её вручную.
pub fn group_json(g: &GroupState) -> Value {
    let (category, scope) = kind_of(g.group_type);
    json!({
        "dn": g.dn,
        "guid": g.guid,
        "sam": g.sam,
        "cn": g.cn,
        "category": category,
        "scope": scope,
        "group_type": g.group_type,
        "description": g.description,
        "managed_by": g.managed_by,
        "sid": g.sid,
        "members": g.members_read.then_some(g.members.len()),
    })
}

// ------------------------------------------------------------------ Выполнение

const CLAIM: &str = "o.kind, o.status, o.target_dn, o.params, o.created_guid, o.requested_by, o.basis,
        (SELECT t.number FROM tickets t WHERE t.id = o.ticket_id) AS ticket_number";

/// Снимок группы из запроса удаления (аудит `directory.group.delete_requested`).
async fn delete_snapshot(db: &sqlx::PgPool, op: Uuid) -> Result<Option<Value>, sqlx::Error> {
    sqlx::query_scalar::<_, Option<Value>>(
        "SELECT details -> 'group' FROM audit_log
          WHERE action = 'directory.group.delete_requested' AND object_type = 'directory_operation' AND object_id = $1
          ORDER BY id DESC LIMIT 1",
    )
    .bind(op.to_string())
    .fetch_optional(db)
    .await
    .map(Option::flatten)
}

#[derive(sqlx::FromRow)]
struct ClaimRow {
    kind: String,
    status: String,
    target_dn: String,
    params: Option<Value>,
    created_guid: Option<String>,
    requested_by: Option<Uuid>,
    basis: String,
    ticket_number: Option<i64>,
}

struct Claim {
    kind: Kind,
    dn: String,
    params: Params,
    created_guid: Option<String>,
    requested_by: Option<Uuid>,
    basis: String,
    ticket_number: Option<i64>,
}

impl ClaimRow {
    fn claim(self) -> ApiResult<Claim> {
        let kind =
            Kind::parse(&self.kind).ok_or_else(|| ApiError::internal(format!("неизвестная операция {}", self.kind)))?;
        let params: Params = match self.params {
            Some(v) => serde_json::from_value(v).map_err(ApiError::internal)?,
            None => Params::default(),
        };
        Ok(Claim {
            kind,
            dn: self.target_dn,
            params,
            created_guid: self.created_guid,
            requested_by: self.requested_by,
            basis: self.basis,
            ticket_number: self.ticket_number,
        })
    }
}

/// Имя группы для текстов.
fn group_name(c: &Claim) -> String {
    c.params
        .group
        .as_ref()
        .map(|g| g.sam.clone())
        .or_else(|| c.params.group_target.as_ref().map(|g| g.sam.clone()))
        .unwrap_or_else(|| c.dn.clone())
}

enum Perform {
    Retry(ApiError),
    Failed(Failure),
}

/// Неудача: текст для операции и (если он общий) подробности — в аудит.
struct Failure {
    msg: String,
    detail: Option<String>,
}

impl Failure {
    fn new(msg: impl Into<String>) -> Self {
        Self { msg: msg.into(), detail: None }
    }
}

impl From<String> for Failure {
    fn from(msg: String) -> Self {
        Self::new(msg)
    }
}

impl From<&str> for Failure {
    fn from(msg: &str) -> Self {
        Self::new(msg)
    }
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

/// Результат записи.
enum Done {
    Created(Box<pult_ad::GroupCreated>),
    Updated(Box<pult_ad::GroupApplied>),
    Deleted(Box<pult_ad::GroupDeleted>),
    /// Удаление прервалось после записи: группы с этим `objectGUID` в AD уже нет. Снимок — из запроса.
    DeletedEarlier {
        guid: String,
        snapshot: Value,
    },
}

/// Фоновая задача для операций над группой (вызывается из [`ops::execute`]). Захват — `UPDATE … WHERE
/// status = 'queued'`: вторая доставка той же задачи ничего не сделает.
pub(crate) async fn execute(core: &Core, op: Uuid, last_attempt: bool) -> ApiResult<Finished> {
    let claimed: Option<ClaimRow> = sqlx::query_as(&format!(
        "UPDATE directory_operations o SET status = 'running', started_at = now()
          WHERE o.id = $1 AND o.status = 'queued' RETURNING {CLAIM}" // SAFE: константа CLAIM
    ))
    .bind(op)
    .fetch_optional(&core.db)
    .await?;
    let c = match claimed {
        Some(row) => row.claim()?,
        None => {
            let row: Option<ClaimRow> =
                sqlx::query_as(&format!("SELECT {CLAIM} FROM directory_operations o WHERE o.id = $1")) // SAFE: константа CLAIM
                    .bind(op)
                    .fetch_optional(&core.db)
                    .await?;
            let Some(row) = row else { return Err(ApiError::NotFound) };
            if row.status != "running" {
                return Ok(Finished { view: ops::view(&core.db, op).await?, fresh: false });
            }
            // Вторая доставка: прошлое выполнение могло ещё идти — его итог не трогаем до тайм-аута.
            if !ops::running_expired(&core.db, op).await? {
                return ops::still_running(core, op, last_attempt).await;
            }
            let c = row.claim()?;
            return interrupted(core, op, &c).await;
        }
    };
    match perform(core, op, &c).await {
        Ok(done) => finish(core, op, &c, Ok(done)).await,
        Err(Perform::Retry(e)) if last_attempt => {
            tracing::warn!(operation = %op, error = %e, "операция с группой: попытки исчерпаны");
            let msg = "Нет связи с контроллерами домена: попытки исчерпаны. Запросите операцию заново.";
            finish(core, op, &c, Err(msg.into())).await
        }
        Err(Perform::Retry(e)) => {
            sqlx::query("UPDATE directory_operations SET status = 'queued' WHERE id = $1 AND status = 'running'")
                .bind(op)
                .execute(&core.db)
                .await?;
            Err(e)
        }
        Err(Perform::Failed(f)) => finish(core, op, &c, Err(f)).await,
    }
}

/// Прошлое выполнение оборвалось (тайм-аут вышел). Удаление: группы с этим `objectGUID` в AD уже нет — удаление
/// состоялось, итог «выполнена» со снимком из запроса. Остальное — «не выполнена» с подсказкой.
async fn interrupted(core: &Core, op: Uuid, c: &Claim) -> ApiResult<Finished> {
    if c.kind == Kind::GroupDelete
        && let Some(t) = &c.params.group_target
    {
        let gone = match writer_pool(core).await {
            Ok(pool) => match pool.object_by_guid(&t.guid).await {
                Ok(found) => found.is_none(),
                Err(e @ AdError::Unavailable(_)) => return Err(job_unavailable(e)),
                Err(e) => {
                    tracing::warn!(operation = %op, error = %e, "удаление группы: проверка по objectGUID");
                    false
                }
            },
            Err(Perform::Retry(e)) => return Err(e),
            Err(Perform::Failed(f)) => {
                tracing::warn!(operation = %op, error = %f.msg, "удаление группы: проверка по objectGUID");
                false
            }
        };
        if gone {
            let snapshot = delete_snapshot(&core.db, op).await?.unwrap_or_else(|| json!({"guid": t.guid}));
            let done = Done::DeletedEarlier { guid: t.guid.clone(), snapshot };
            return finish(core, op, c, Ok(done)).await;
        }
    }
    let msg = match c.kind {
        Kind::GroupCreate => format!(
            "Выполнение прервалось на середине. Проверьте группу {} в AD; создание можно повторить — оно продолжится с этой группой.",
            group_name(c)
        ),
        _ => format!(
            "Выполнение прервалось на середине. Проверьте группу {} в AD и запросите операцию заново.",
            group_name(c)
        ),
    };
    finish(core, op, c, Err(msg.into())).await
}

/// Пул контроллеров с учёткой записи.
async fn writer_pool(core: &Core) -> Result<DcPool, Perform> {
    let Some(dom) = domain::current(&core.db).await? else {
        return Err(Perform::Failed("Домен AD не настроен.".into()));
    };
    let Some((writer_dn, sealed)) = ops::writer(&core.db, dom.id).await? else {
        return Err(Perform::Failed("Учётка записи в AD не настроена.".into()));
    };
    let mut cfg = dom.to_config(core)?;
    cfg.bind_dn = writer_dn;
    cfg.bind_password = core.secrets.decrypt(&sealed).map_err(ApiError::internal)?;
    DcPool::new(cfg).map_err(|e| Perform::Failed(Failure { msg: public_error(&e), detail: Some(e.to_string()) }))
}

/// Владелец перед записью: есть в AD и не привилегированный.
async fn check_owner(pool: &DcPool, owner: &str) -> Result<(), Perform> {
    if owner.trim().is_empty() {
        return Ok(());
    }
    match pool.owner_check(owner).await {
        Ok(OwnerCheck::Normal) => Ok(()),
        Ok(OwnerCheck::Missing) => Err(Perform::Failed(format!("Владельца {owner} нет в AD.").into())),
        Ok(OwnerCheck::Privileged) => Err(Perform::Failed(PRIVILEGED_OWNER.into())),
        Err(e @ AdError::Unavailable(_)) => Err(Perform::Retry(job_unavailable(e))),
        Err(e) => Err(Perform::Failed(Failure { msg: public_error(&e), detail: Some(e.to_string()) })),
    }
}

async fn perform(core: &Core, op: Uuid, c: &Claim) -> Result<Done, Perform> {
    // Права запросившего — снова: между запросом (и согласованием) и выполнением их могли отозвать.
    let grants = match c.requested_by {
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
    if ops::authorize(&grants, &s, c.kind, &c.dn, None, &c.params).is_err() {
        return Err(Perform::Failed(
            "У запросившего больше нет права на эту операцию или группа вне разрешённой области.".into(),
        ));
    }
    if c.kind == Kind::GroupDelete {
        let refs = references(&core.db, &s, &c.dn).await?;
        if !refs.is_empty() {
            return Err(Perform::Failed(in_use(&refs).into()));
        }
    }
    let pool = writer_pool(core).await?;
    let name = group_name(c);
    let failed = |e: AdError| match e {
        e @ AdError::Unavailable(_) => Perform::Retry(job_unavailable(e)),
        e => Perform::Failed(Failure {
            msg: format!("Группа {name}: {}", public_error(&e)),
            detail: Some(e.to_string()),
        }),
    };
    match c.kind {
        Kind::GroupCreate => {
            let Some(spec) = &c.params.group else {
                return Err(Perform::Failed("нет параметров создания".into()));
            };
            check_owner(&pool, &spec.managed_by).await?;
            let g = NewGroup {
                dn: &spec.dn,
                sam: &spec.sam,
                cn: &spec.cn,
                group_type: group_type(spec.category, spec.scope),
                description: &spec.description,
                managed_by: &spec.managed_by,
            };
            // objectGUID новой группы — в операцию сразу после add: повтор продолжит с ней.
            let db = core.db.clone();
            let on = move |p: Progress| -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
                let db = db.clone();
                Box::pin(async move {
                    let Progress::Added(guid) = p else { return Ok(()) };
                    sqlx::query(
                        "UPDATE directory_operations SET created_guid = $2, created_dn = target_dn WHERE id = $1",
                    )
                    .bind(op)
                    .bind(guid)
                    .execute(&db)
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())
                })
            };
            match pool.create_group(&g, c.created_guid.as_deref(), &on).await {
                Ok(created) => Ok(Done::Created(Box::new(created))),
                Err(f) if matches!(f.error, AdError::Unavailable(_)) => Err(Perform::Retry(job_unavailable(f.error))),
                Err(f) if f.exists => Err(Perform::Failed(Failure {
                    msg: format!(
                        "Группа {name} создана в AD, но операция не доведена ({}). Повторите операцию — она продолжится с этой группой.",
                        public_error(&f.error)
                    ),
                    detail: Some(f.error.to_string()),
                })),
                Err(f) => Err(Perform::Failed(Failure {
                    msg: format!("Группа {name} не создана: {}", public_error(&f.error)),
                    detail: Some(f.error.to_string()),
                })),
            }
        }
        Kind::GroupUpdate => {
            let (Some(t), Some(ch)) = (&c.params.group_target, &c.params.group_change) else {
                return Err(Perform::Failed("нет параметров изменения".into()));
            };
            if let Some(owner) = &ch.managed_by {
                check_owner(&pool, owner).await?;
            }
            let change = GroupChange { description: ch.description.as_deref(), managed_by: ch.managed_by.as_deref() };
            pool.update_group(&c.dn, &t.guid, change).await.map(|r| Done::Updated(Box::new(r))).map_err(failed)
        }
        Kind::GroupDelete => {
            let Some(t) = &c.params.group_target else {
                return Err(Perform::Failed("нет параметров удаления".into()));
            };
            // Пустоту, которую увидит учётка записи, сверяем с зеркалом: без права читать member AD вернёт пусто.
            let seen = pool.group_usage(&c.dn, &t.guid).await.map_err(failed)?;
            if mirror_disagrees(&core.db, &seen.state).await? {
                return Err(Perform::Failed(EMPTY_MISMATCH.into()));
            }
            pool.delete_group(&c.dn, &t.guid).await.map(|r| Done::Deleted(Box::new(r))).map_err(failed)
        }
        _ => Err(Perform::Failed("не операция с группой".into())),
    }
}

/// Стало ли так, как просили.
fn holds(c: &Claim, done: &Done) -> bool {
    match done {
        Done::Created(r) => c.params.group.as_ref().is_some_and(|s| {
            let a = &r.after;
            a.sam.eq_ignore_ascii_case(&s.sam)
                && i64::from(group_type(s.category, s.scope)) == a.group_type
                && a.description == s.description
                && ((s.managed_by.is_empty() && a.managed_by.is_empty())
                    || pult_ad::dn::same_dn(&s.managed_by, &a.managed_by))
        }),
        Done::Updated(r) => c.params.group_change.as_ref().is_some_and(|ch| {
            ch.description.as_deref().is_none_or(|d| r.after.description == d.trim())
                && ch.managed_by.as_deref().is_none_or(|m| {
                    if m.is_empty() {
                        r.after.managed_by.is_empty()
                    } else {
                        pult_ad::dn::same_dn(m, &r.after.managed_by)
                    }
                })
        }),
        // Удаление проверено в `pult-ad`: после delete объекта по DN нет; прерванное — по objectGUID.
        Done::Deleted(_) | Done::DeletedEarlier { .. } => true,
    }
}

/// Записать итог: состояние до/после, проверку, зеркало групп, ресурс «Запроса доступа», аудит.
async fn finish(core: &Core, op: Uuid, c: &Claim, result: Result<Done, Failure>) -> ApiResult<Finished> {
    let (before, after, changed, verified, error, controller, guid) = match &result {
        Ok(done) => {
            let ok = holds(c, done);
            let err = (!ok).then(|| "Повторное чтение из AD не подтвердило изменение.".to_string());
            match done {
                Done::Created(r) => (
                    None,
                    Some(group_json(&r.after)),
                    Some(r.added),
                    Some(ok),
                    err,
                    Some(r.controller.clone()),
                    Some(r.after.guid.clone()),
                ),
                Done::Updated(r) => (
                    Some(group_json(&r.before)),
                    Some(group_json(&r.after)),
                    Some(r.changed),
                    Some(ok),
                    err,
                    Some(r.controller.clone()),
                    None,
                ),
                Done::Deleted(r) => {
                    (Some(group_json(&r.before)), None, Some(true), Some(ok), err, Some(r.controller.clone()), None)
                }
                Done::DeletedEarlier { snapshot, .. } => {
                    (Some(snapshot.clone()), None, Some(true), Some(ok), err, None, None)
                }
            }
        }
        Err(f) => (None, None, None, None, Some(f.msg.clone()), None, None),
    };
    let error_detail = result.as_ref().err().and_then(|f| f.detail.clone());
    if let Some(d) = &error_detail {
        tracing::warn!(operation = %op, error = %d, "операция с группой не выполнена");
    }
    let status = if verified == Some(true) { "done" } else { "failed" };
    let mut tx = core.db.begin().await?;
    let updated = sqlx::query(
        "UPDATE directory_operations SET status = $2, before = $3, after = $4, changed = $5, verified = $6, error = $7,
                created_guid = coalesce($8, created_guid),
                created_dn = CASE WHEN $8 IS NOT NULL THEN target_dn ELSE created_dn END, finished_at = now()
          WHERE id = $1 AND status IN ('queued', 'running')",
    )
    .bind(op)
    .bind(status)
    .bind(&before)
    .bind(&after)
    .bind(changed)
    .bind(verified)
    .bind(&error)
    .bind(&guid)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated == 0 {
        tx.rollback().await?;
        return Ok(Finished { view: ops::view(&core.db, op).await?, fresh: false });
    }
    let mut group_id = None;
    if let Ok(done) = &result
        && let Some(dom) = domain::current(&core.db).await?
    {
        group_id = match done {
            Done::Created(r) => Some(group_mirror::upsert(&mut tx, dom.id, &r.after, r.after.members_read).await?),
            Done::Updated(r) => Some(group_mirror::upsert(&mut tx, dom.id, &r.after, r.after.members_read).await?),
            Done::Deleted(r) => group_mirror::mark_deleted(&mut tx, &r.before.guid).await?,
            Done::DeletedEarlier { guid, .. } => group_mirror::mark_deleted(&mut tx, guid).await?,
        };
    }
    if c.kind == Kind::GroupCreate
        && verified == Some(true)
        && let Ok(Done::Created(r)) = &result
    {
        // Ресурс «Запроса доступа», заведённый вместе с группой, — теперь действует.
        sqlx::query(
            "UPDATE access_resources SET is_active = true, group_dn = $2
              WHERE group_operation_id = $1 AND NOT is_active",
        )
        .bind(op)
        .bind(&r.after.dn)
        .execute(&mut *tx)
        .await?;
    }
    let actor = Actor { user_id: c.requested_by, ..Actor::default() };
    let entry = Entry::new(c.kind.audit_action(), Source::Job);
    let entry = match group_id {
        Some(id) => entry.object("ad_group", id),
        None => entry.object("directory_operation", op),
    };
    audit::record(
        &mut *tx,
        &actor,
        entry.details(json!({
            "operation": op,
            "ticket": c.ticket_number,
            "basis": c.basis,
            "dn": c.dn,
            "params": c.params,
            "before": before,
            "after": after,
            // Удалённая группа целиком: DN, sAMAccountName, тип, описание, владелец, SID.
            "deleted": (c.kind == Kind::GroupDelete && verified == Some(true)).then_some(&before),
            "changed": changed,
            "verified": verified,
            "controller": controller,
            "error": error,
            "error_detail": error_detail,
        })),
    )
    .await?;
    tx.commit().await?;
    Ok(Finished { view: ops::view(&core.db, op).await?, fresh: true })
}

/// Подсказки формы групп.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct GroupOptions {
    /// OU для групп; пусто — операции с группами недоступны.
    pub ous: Vec<String>,
    pub requires_approval: bool,
    /// Согласовать некому (право управлять группами — только у этого пользователя): создание через
    /// согласование и удаление недоступны.
    pub approver_missing: bool,
    /// Запись в AD настроена (есть учётка записи).
    pub writer: bool,
}

pub async fn options(core: &Core, who: &CurrentUser) -> ApiResult<GroupOptions> {
    who.require(&perm::GROUP_MANAGE)?;
    let s: DirectorySettings = settings::load(&core.db).await?;
    let writer = match domain::current(&core.db).await? {
        Some(d) => ops::writer(&core.db, d.id).await?.is_some(),
        None => false,
    };
    let approver_missing = crate::create::approvers(&core.db, who.user_id, &perm::GROUP_MANAGE).await?.is_empty();
    Ok(GroupOptions {
        ous: s.group_ous.clone(),
        requires_approval: s.group_create_requires_approval,
        approver_missing,
        writer,
    })
}

pub mod api {
    //! HTTP: создать, изменить, удалить группу; подсказки формы.

    use super::*;
    use axum::{Json, extract::State, http::StatusCode};

    #[utoipa::path(get, path = "/api/directory/group-options", tag = "directory",
        responses((status = 200, body = GroupOptions)))]
    pub(crate) async fn group_options(State(core): State<Core>, user: CurrentUser) -> ApiResult<Json<GroupOptions>> {
        Ok(Json(options(&core, &user).await?))
    }

    fn confirmed(confirm: bool) -> ApiResult<()> {
        if confirm {
            Ok(())
        } else {
            Err(ApiError::bad_request("confirm_required", "Подтвердите операцию."))
        }
    }

    /// Создать группу AD (`group.create`) в OU групп.
    #[utoipa::path(post, path = "/api/directory/groups", tag = "directory", request_body = GroupCreateRequest,
        responses((status = 202, body = OperationView)))]
    pub(crate) async fn ad_create_group(
        State(core): State<Core>,
        user: CurrentUser,
        Json(b): Json<GroupCreateRequest>,
    ) -> ApiResult<(StatusCode, Json<OperationView>)> {
        confirmed(b.confirm)?;
        let op = request_create(&core, &user, b).await?;
        Ok((StatusCode::ACCEPTED, Json(op.localized())))
    }

    /// Изменить описание и владельца группы (`group.update`).
    #[utoipa::path(post, path = "/api/directory/groups/update", tag = "directory", request_body = GroupUpdateRequest,
        responses((status = 202, body = OperationView)))]
    pub(crate) async fn ad_update_group(
        State(core): State<Core>,
        user: CurrentUser,
        Json(b): Json<GroupUpdateRequest>,
    ) -> ApiResult<(StatusCode, Json<OperationView>)> {
        confirmed(b.confirm)?;
        let op = request_update(&core, &user, b).await?;
        Ok((StatusCode::ACCEPTED, Json(op.localized())))
    }

    /// Удалить пустую группу (`group.delete`) — после согласования вторым человеком.
    #[utoipa::path(post, path = "/api/directory/groups/delete", tag = "directory", request_body = GroupDeleteRequest,
        responses((status = 202, body = OperationView)))]
    pub(crate) async fn ad_delete_group(
        State(core): State<Core>,
        user: CurrentUser,
        Json(b): Json<GroupDeleteRequest>,
    ) -> ApiResult<(StatusCode, Json<OperationView>)> {
        confirmed(b.confirm)?;
        let op = request_delete(&core, &user, b).await?;
        Ok((StatusCode::ACCEPTED, Json(op.localized())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controller_diagnostics_stay_hidden_even_with_cyrillic_dn() {
        let msg = |text: &str| public_error(&AdError::Ldap { rc: 50, text: text.into() });
        for own in [
            pult_ad::write::PRIVILEGED_GROUP_CHANGE,
            "группа CN=x,DC=corp,DC=local не найдена в AD",
            "AD не ответил вовремя",
        ] {
            assert_eq!(msg(own), own);
        }
        for diag in [
            "0000208D: NameErr: DSID-0310028B, problem 2001 (NO_OBJECT), data 0, best match of: 'OU=Отдел,DC=corp,DC=local'",
            "00002098: Object CN=Иванов Иван,OU=Отдел,DC=corp,DC=local has no wp on name",
            "Object CN=Иванов Иван,OU=Отдел,DC=corp,DC=local has no write dacl access",
        ] {
            assert_eq!(msg(diag), "AD отклонил операцию (код LDAP 50).");
        }
    }

    #[test]
    fn group_types() {
        assert_eq!(group_type(GroupCategory::Security, GroupScope::Global), -2_147_483_646);
        assert_eq!(group_type(GroupCategory::Security, GroupScope::DomainLocal), -2_147_483_644);
        assert_eq!(group_type(GroupCategory::Distribution, GroupScope::Global), 2);
        assert_eq!(group_type(GroupCategory::Distribution, GroupScope::DomainLocal), 4);
        for c in [GroupCategory::Security, GroupCategory::Distribution] {
            for s in [GroupScope::Global, GroupScope::DomainLocal, GroupScope::Universal] {
                assert_eq!(kind_of(i64::from(group_type(c, s))), (c, s));
            }
        }
        let v: GroupSpec =
            serde_json::from_value(json!({"ou": "OU=G,DC=x", "cn": "a", "sam": "a", "dn": "CN=a,OU=G,DC=x",
            "category": "distribution", "scope": "domain_local"}))
            .unwrap();
        assert_eq!((v.category, v.scope), (GroupCategory::Distribution, GroupScope::DomainLocal));
    }

    #[test]
    fn names() {
        assert!(check_group_name("Бухгалтерия, касса").is_ok());
        assert!(check_group_name(&"я".repeat(64)).is_ok());
        assert!(check_group_name(&"я".repeat(65)).is_err());
        assert!(check_group_name("").is_err());
        for bad in ["a\u{202E}b", "a\u{200B}", "a\nb"] {
            assert!(check_group_name(bad).is_err(), "{bad:?}");
        }
        assert!(check_group_sam("Kassa-2026_x").is_ok());
        assert!(check_group_sam("Бухгалтерия").is_ok(), "sAMAccountName группы может быть не латиницей");
        assert!(check_group_sam(&"a".repeat(256)).is_ok());
        assert!(check_group_sam(&"a".repeat(257)).is_err());
        for bad in [
            "",
            "a@b",
            "a,b",
            "a/b",
            "a\\b",
            "a[b]",
            "a;b",
            "a|b",
            "a=b",
            "a+b",
            "a*b",
            "a?b",
            "a<b",
            "a\"b",
            "...",
            "ab.",
            "a\u{00AD}b",
        ] {
            assert!(check_group_sam(bad).is_err(), "{bad:?}");
        }
        assert!(check_description(&"ы".repeat(1024)).is_ok());
        assert!(check_description(&"ы".repeat(1025)).is_err());
        assert!(check_description("a\u{2066}b").is_err());
        assert!(check_description("").is_ok());
    }

    #[test]
    fn group_zone() {
        let s = DirectorySettings { group_ous: vec!["OU=Groups,DC=x".into()], ..Default::default() };
        let g = Grants { roles: Default::default(), permissions: ["directory.group.manage".to_string()].into() };
        let spec = |ou: &str, dn: &str| Params {
            group: Some(GroupSpec {
                ou: ou.into(),
                dn: dn.into(),
                cn: "a".into(),
                sam: "a".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ok = spec("OU=Groups,DC=x", "CN=a,OU=Groups,DC=x");
        assert!(ops::authorize(&g, &s, Kind::GroupCreate, "CN=a,OU=Groups,DC=x", None, &ok).is_ok());
        let deep = spec("OU=Groups,DC=x", "CN=a,OU=Sub,OU=Groups,DC=x");
        assert!(
            ops::authorize(&g, &s, Kind::GroupCreate, "CN=a,OU=Sub,OU=Groups,DC=x", None, &deep).is_err(),
            "DN не в той OU"
        );
        let outside = spec("OU=Other,DC=x", "CN=a,OU=Other,DC=x");
        assert!(ops::authorize(&g, &s, Kind::GroupCreate, "CN=a,OU=Other,DC=x", None, &outside).is_err());
        assert!(
            ops::authorize(&g, &s, Kind::GroupCreate, "CN=b,OU=Groups,DC=x", None, &ok).is_err(),
            "цель ≠ DN из параметров"
        );
        let p = Params::default();
        assert!(ops::authorize(&g, &s, Kind::GroupDelete, "CN=a,OU=Sub,OU=Groups,DC=x", None, &p).is_ok());
        assert!(ops::authorize(&g, &s, Kind::GroupUpdate, "CN=Domain Admins,CN=Users,DC=x", None, &p).is_err());
        assert!(ops::authorize(&g, &s, Kind::GroupUpdate, "CN=a,OU=Other,DC=x", None, &p).is_err());
        let none = Grants::default();
        assert!(ops::authorize(&none, &s, Kind::GroupDelete, "CN=a,OU=Groups,DC=x", None, &p).is_err(), "нет права");
    }
}
