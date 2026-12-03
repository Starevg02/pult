//! Создание учётки AD — операция `user.create` (ADR-0007, этап 2).
//!
//! - Где: OU из области «OU для создания учёток» (пусто — операция недоступна), не встроенный контейнер.
//! - Что: ФИО, логин по шаблону с транслитерацией ([`naming`]) и перебором при совпадении, UPN-суффикс из
//!   разрешённых, атрибуты из разрешённых для правки, группы из разрешённых (не привилегированные — проверка
//!   по SID в `pult-ad`).
//! - Уникальность `sAMAccountName` и UPN — по всему домену, `cn` — в OU; проверяется при предпросмотре, при
//!   запросе и ещё раз перед записью.
//! - По умолчанию — через согласование: операция ждёт решения второго человека с тем же разрешением,
//!   суперадминистраторы получают уведомление. Согласовать некому — запрос отклоняется сразу.
//! - Запись — фоновой задачей, по шагам (`pult_ad::create`). DN новой учётки запоминается в операции до
//!   записи (`created_dn`, уникален среди выполняемых), `objectGUID` — сразу после создания (`created_guid`):
//!   сбой на середине оставляет учётку отключённой, повтор («Повторить» или тот же ключ идемпотентности)
//!   продолжает только с этой учёткой и только пока ею не пользовались. Пароль один на все попытки, задаётся
//!   в AD один раз.
//! - После успеха — точечная синхронизация, связь с `ad_accounts` и с сотрудником справочника (если создавали
//!   из его карточки; ФИО должно совпадать, нужно право править справочник), пункт чек-листа заявки выполнен;
//!   временный пароль — запросившему, один раз.
//!
//! Почту (ящик Exchange) операция не создаёт — только UPN.

use crate::{
    JOB, naming,
    ops::{self, Finished, Kind, OperationView, Params, Requester},
    perm,
    zones::DirectorySettings,
};
use pult_ad::{
    AccountState, AdError, CreateFailure, DcPool, NewAccount, Progress, Resume, Stage, TlsMode, write::editable_attr,
};
use pult_core::{
    ApiError, ApiResult, Core, CurrentUser,
    audit::{self, Actor, Entry, Source},
    rbac::{self, Grants},
    settings,
};
use pult_jobs::NewJob;
use pult_people::domain;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    pin::Pin,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use utoipa::ToSchema;
use uuid::Uuid;

/// Действие пункта чек-листа «Создать учётку AD».
pub const CHECKLIST_ACTION: &str = "directory.create_user";

/// Атрибуты, которые задаются из ФИО, а не из списка атрибутов формы.
const NAME_ATTRS: &[&str] = &["givenName", "sn", "displayName"];

/// Что создать — хранится в `directory_operations.params.create`. Имена (логин, UPN, `cn`, DN) выбраны при
/// запросе и уточняются перед записью; после записи DN — в `created_dn`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CreateSpec {
    pub last_name: String,
    pub first_name: String,
    #[serde(default)]
    pub middle_name: String,
    pub ou: String,
    pub upn_suffix: String,
    pub login: String,
    /// Основа логина для перебора при совпадении; пусто — логин введён вручную, перебора нет.
    #[serde(default)]
    pub login_base: String,
    pub upn: String,
    pub cn: String,
    pub dn: String,
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
    #[serde(default)]
    pub profile_id: Option<Uuid>,
    /// Имена, которые видел согласующий (заполняется при согласовании).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved: Option<ApprovedNames>,
}

/// Согласованные имена: если перед записью их придётся сменить (заняли), это попадёт в аудит и в заявку.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ApprovedNames {
    pub login: String,
    pub upn: String,
    pub dn: String,
}

impl CreateSpec {
    fn full_name(&self) -> naming::FullName {
        naming::FullName {
            last: self.last_name.clone(),
            first: self.first_name.clone(),
            middle: self.middle_name.clone(),
        }
    }

    fn display(&self) -> String {
        self.full_name().display()
    }

    /// Логины для перебора, начиная с выбранного при запросе.
    fn login_choices(&self) -> Vec<String> {
        if self.login_base.is_empty() {
            return vec![self.login.clone()];
        }
        let all = naming::login_candidates(&self.login_base);
        let from = all.iter().position(|l| *l == self.login).unwrap_or(0);
        all[from..].to_vec()
    }

    fn cn_choices(&self) -> Vec<String> {
        let all = naming::cn_candidates(&self.display());
        let from = all.iter().position(|c| *c == self.cn).unwrap_or(0);
        all[from..].to_vec()
    }

    /// Повторное чтение показывает то, что создавали.
    fn holds(&self, s: &AccountState) -> bool {
        s.is_enabled()
            && s.pwd_last_set == 0
            && self.groups.iter().all(|g| s.in_group(g))
            && s.attr("sn") == self.last_name.trim()
            && s.attr("givenName") == self.first_name.trim()
            && s.attr("displayName") == self.display()
            && self
                .attributes
                .iter()
                .all(|(k, v)| if k == "manager" { pult_ad::dn::same_dn(s.attr(k), v) } else { s.attr(k) == v.trim() })
    }
}

/// Форма «Создать учётку AD».
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct NewUserInput {
    pub last_name: String,
    pub first_name: String,
    #[serde(default)]
    pub middle_name: String,
    /// OU (DN) из разрешённых для создания.
    pub ou: String,
    /// Суффикс UPN из разрешённых; пусто — первый.
    pub upn_suffix: Option<String>,
    /// Логин вручную; пусто — по шаблону.
    pub login: Option<String>,
    #[serde(default)]
    pub groups: Vec<String>,
    /// Атрибуты карточки (`title`, `department`…) из разрешённых; пустые не пишутся.
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
    /// Профиль учётки, из которого подставлены значения (для журнала).
    pub profile_id: Option<Uuid>,
    /// Сотрудник справочника, для которого создаём (кнопка в его карточке): после создания учётка связывается с ним.
    pub person_id: Option<Uuid>,
}

/// Запрос операции: форма, основание, заявка и пункт чек-листа.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct CreateUserRequest {
    pub user: NewUserInput,
    pub basis: String,
    pub ticket_number: Option<i64>,
    /// Пункт чек-листа «Создать учётку AD» этой заявки: выполнится после создания.
    pub checklist_item_id: Option<Uuid>,
    /// Один ключ на одно намерение; повтор с ключом неудавшейся операции продолжает её.
    pub idempotency_key: String,
    #[serde(default)]
    pub confirm: bool,
}

/// Предпросмотр: что будет создано (без записи в AD).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CreatePreview {
    pub dn: String,
    pub cn: String,
    pub login: String,
    pub upn: String,
    pub ou: String,
    pub display_name: String,
    pub groups: Vec<String>,
    pub attributes: BTreeMap<String, String>,
    /// Первый вариант логина занят — подобран следующий (какие именно заняты, не сообщается).
    pub login_adjusted: bool,
    /// Создание пойдёт на согласование.
    pub requires_approval: bool,
    /// Согласование включено, а согласовать некому: право создавать учётки только у запросившего.
    pub approver_missing: bool,
}

/// Право справочника «Править справочник» (модуль `pult-phonebook`): связать новую учётку с сотрудником может
/// только тот, кто вправе править сотрудника. Проверяется по коду разрешения — без зависимости от модуля.
const PERSON_EDIT: pult_core::Permission =
    pult_core::Permission { code: "phonebook.edit", description: "", default_roles: &[] };

/// Отказ: согласовать некому. Текст — в каталоге переводов (`l10n/en.tsv`).
const NO_APPROVER: &str = "Некому согласовать создание: право создавать учётки есть только у вас. Выдайте его второму человеку или отключите согласование в настройках каталога.";

/// Предпросмотров от одного сотрудника в минуту: каждый — несколько запросов к AD, а ответ говорит, занят ли
/// логин (перебором можно выяснять, какие учётки есть в домене).
const PREVIEWS_PER_MINUTE: u32 = 30;
static PREVIEWED: LazyLock<Mutex<HashMap<Uuid, (Instant, u32)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Не больше `PREVIEWS_PER_MINUTE` предпросмотров сотрудника за минуту (счёт на этой копии сервера).
fn preview_allowed(user: Uuid) -> bool {
    const MINUTE: Duration = Duration::from_secs(60);
    let mut seen = PREVIEWED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = Instant::now();
    if seen.len() > 10_000 {
        seen.retain(|_, (at, _)| now.duration_since(*at) < MINUTE);
    }
    let e = seen.entry(user).or_insert((now, 0));
    if now.duration_since(e.0) >= MINUTE {
        *e = (now, 0);
    }
    e.1 += 1;
    e.1 <= PREVIEWS_PER_MINUTE
}

fn bad(m: impl Into<String>) -> ApiError {
    ApiError::bad_request("invalid_operation", m)
}

/// Нарушено ограничение уникальности: имя ограничения.
fn unique_violation(e: &sqlx::Error) -> Option<String> {
    match e {
        sqlx::Error::Database(d) if d.code().as_deref() == Some("23505") => {
            Some(d.constraint().unwrap_or_default().to_string())
        }
        _ => None,
    }
}

/// Индекс «одно незавершённое создание на сотрудника».
const PERSON_ACTIVE: &str = "directory_operations_person_active";

fn already_requested() -> ApiError {
    ApiError::bad_request("already_requested", "Для этого сотрудника уже запрошено создание учётки, оно не завершено.")
}

/// Кто запрашивает создание: человек или робот сценария от имени человека (ADR-0008, Р2). Робот действует в
/// пределах пересечения прав роли «Робот» и прав этого человека; свою операцию человек не согласует.
#[derive(Clone, Copy)]
enum By<'a> {
    User(&'a CurrentUser),
    Robot { on_behalf: Uuid, grants: &'a Grants },
}

impl<'a> By<'a> {
    fn user_id(self) -> Uuid {
        match self {
            By::User(u) => u.user_id,
            By::Robot { on_behalf, .. } => on_behalf,
        }
    }

    fn grants(self) -> &'a Grants {
        match self {
            By::User(u) => &u.grants,
            By::Robot { grants, .. } => grants,
        }
    }

    fn requester(self) -> Requester<'a> {
        match self {
            By::User(u) => Requester::User(u),
            By::Robot { on_behalf, .. } => Requester::RobotFor(on_behalf),
        }
    }

    fn actor(self) -> Actor {
        match self {
            By::User(u) => u.actor.clone(),
            By::Robot { on_behalf, .. } => Actor { on_behalf_of: Some(on_behalf), ..Actor::default() },
        }
    }

    fn robot(self) -> bool {
        matches!(self, By::Robot { .. })
    }
}

/// Пул контроллеров с учёткой чтения (предпросмотр и проверка имён при запросе).
async fn reader(core: &Core) -> ApiResult<(DcPool, String)> {
    let Some(dom) = domain::current(&core.db).await? else {
        return Err(ApiError::bad_request("ad_not_configured", "Домен AD не настроен."));
    };
    let cfg = dom.to_config(core)?;
    let pool = DcPool::new(cfg).map_err(unavailable)?;
    Ok((pool, dom.base_dn))
}

fn unavailable(e: AdError) -> ApiError {
    tracing::warn!(error = %e, "создание учётки: нет связи с AD");
    ApiError::Unavailable { code: "ad_unavailable", message: crate::group_ops::public_error(&e) }
}

/// Ошибка AD для ответа: подробности (имена контроллеров, диагностика AD) — только администратору каталога
/// (`directory.manage`), остальным — общий текст с кодом LDAP; в журнал сервера — всегда целиком.
fn ad_error(grants: &Grants, e: &AdError) -> String {
    tracing::warn!(error = %e, "создание учётки: ошибка AD");
    if grants.has(&perm::MANAGE) { e.to_string() } else { crate::group_ops::public_error(e) }
}

/// Проверить форму и собрать черновик (без имён, которые зависят от AD).
fn draft(s: &DirectorySettings, base_dn: &str, inp: &NewUserInput) -> ApiResult<CreateSpec> {
    naming::check_name_part(&inp.last_name, true).map_err(bad)?;
    naming::check_name_part(&inp.first_name, true).map_err(bad)?;
    naming::check_name_part(&inp.middle_name, false).map_err(bad)?;
    let ou = inp.ou.trim().to_string();
    if !crate::zones::is_dn(&ou) {
        return Err(bad("Укажите OU, где создать учётку."));
    }
    if !s.create_allowed(&ou) {
        return Err(ApiError::bad_request(
            "out_of_scope",
            "Эта OU не из разрешённых для создания учёток (или это встроенный контейнер).",
        ));
    }
    let choices = s.upn_choices(base_dn);
    let suffix = match inp.upn_suffix.as_deref().map(|x| x.trim().trim_start_matches('@').to_lowercase()) {
        Some(x) if !x.is_empty() => x,
        _ => choices.first().cloned().unwrap_or_default(),
    };
    if !choices.contains(&suffix) {
        return Err(bad("Суффикс UPN не из разрешённых."));
    }
    let name = naming::FullName {
        last: inp.last_name.trim().to_string(),
        first: inp.first_name.trim().to_string(),
        middle: inp.middle_name.trim().to_string(),
    };
    let (login, login_base) = match inp.login.as_deref().map(str::trim).filter(|l| !l.is_empty()) {
        Some(l) => {
            naming::check_login(l).map_err(bad)?;
            (l.to_string(), String::new())
        }
        None => {
            let base = naming::login_base(s.template(), &name).map_err(bad)?;
            (naming::login_candidates(&base)[0].clone(), base)
        }
    };
    let mut groups: Vec<String> = Vec::new();
    for g in &inp.groups {
        let g = g.trim();
        if g.is_empty() || groups.iter().any(|x| pult_ad::dn::same_dn(x, g)) {
            continue;
        }
        if !crate::zones::is_dn(g) {
            return Err(bad(format!("Это не DN группы: {g}")));
        }
        groups.push(g.to_string());
    }
    let mut attributes = BTreeMap::new();
    for (k, v) in &inp.attributes {
        let Some((attr, max)) = editable_attr(k) else {
            return Err(bad(format!("Атрибут {k} нельзя править через Pult.")));
        };
        let v = v.trim();
        if NAME_ATTRS.contains(&attr) || v.is_empty() {
            continue;
        }
        if v.chars().any(|c| c.is_control() || naming::is_format_char(c)) {
            return Err(bad(format!("{attr}: недопустимые символы.")));
        }
        if v.chars().count() > max {
            return Err(bad(format!("{attr}: не длиннее {max} символов.")));
        }
        attributes.insert(attr.to_string(), v.to_string());
    }
    let display = name.display();
    let cn = naming::cn_candidates(&display)[0].clone();
    Ok(CreateSpec {
        last_name: name.last,
        first_name: name.first,
        middle_name: name.middle,
        dn: pult_ad::escape::child_dn("CN", &cn, &ou),
        upn: format!("{login}@{suffix}"),
        ou,
        upn_suffix: suffix,
        login,
        login_base,
        cn,
        groups,
        attributes,
        profile_id: inp.profile_id,
        approved: None,
    })
}

/// Группы и атрибуты — из разрешённых в настройках: понятный отказ вместо общего «нет прав».
fn check_allowed(s: &DirectorySettings, spec: &CreateSpec) -> ApiResult<()> {
    if let Some(g) = spec.groups.iter().find(|g| !s.group_allowed(g)) {
        return Err(ApiError::bad_request("group_not_allowed", format!("Группа не из разрешённых: {g}")));
    }
    if let Some(a) = spec.attributes.keys().find(|a| !s.attribute_allowed(a)) {
        return Err(ApiError::bad_request(
            "attribute_not_allowed",
            format!("Атрибут {a} не из разрешённых в настройках каталога."),
        ));
    }
    Ok(())
}

/// Руководитель — DN учётки из зеркала, как его вернул AD: повторное чтение сравнит его точно.
async fn resolve_manager(db: &sqlx::PgPool, spec: &mut CreateSpec) -> ApiResult<()> {
    let Some(v) = spec.attributes.get_mut("manager") else { return Ok(()) };
    let known: Option<String> =
        sqlx::query_scalar("SELECT dn FROM ad_accounts WHERE lower(dn) = lower($1) AND NOT is_missing LIMIT 1")
            .bind(&*v)
            .fetch_optional(db)
            .await?;
    *v = known.ok_or_else(|| bad("Руководитель — DN учётки из каталога AD."))?;
    Ok(())
}

/// Имена, занятые выполняемыми операциями создания (в AD учёток ещё может не быть).
#[derive(Debug, Default)]
struct Reserved {
    dns: Vec<String>,
    logins: Vec<String>,
}

async fn reserved(db: &sqlx::PgPool, except: Uuid) -> Result<Reserved, sqlx::Error> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT created_dn, coalesce(params #>> '{create,login}', '') FROM directory_operations
          WHERE kind = 'user.create' AND created_dn IS NOT NULL AND status IN ('queued', 'running') AND id <> $1",
    )
    .bind(except)
    .fetch_all(db)
    .await?;
    Ok(Reserved {
        dns: rows.iter().map(|(dn, _)| dn.clone()).collect(),
        logins: rows.into_iter().map(|(_, l)| l.to_lowercase()).collect(),
    })
}

/// Подобрать свободные имена (логин и UPN по домену, `cn` в OU), пропуская занятые выполняемыми операциями.
/// Ответ — логин не тот, что был выбран (тот занят).
async fn pick_names(pool: &DcPool, spec: &mut CreateSpec, reserved: &Reserved) -> Result<bool, PickError> {
    let before = spec.login.clone();
    let logins: Vec<String> =
        spec.login_choices().into_iter().filter(|l| !reserved.logins.contains(&l.to_lowercase())).collect();
    let cns: Vec<String> = spec
        .cn_choices()
        .into_iter()
        .filter(|c| {
            let dn = pult_ad::escape::child_dn("CN", c, &spec.ou);
            !reserved.dns.iter().any(|d| pult_ad::dn::same_dn(d, &dn))
        })
        .collect();
    let free = pool.free_names(&logins, &spec.upn_suffix, &spec.ou, &cns).await.map_err(PickError::Ad)?;
    if !free.ou_exists {
        return Err(PickError::Msg(format!("OU {} нет в AD.", spec.ou)));
    }
    let Some(li) = free.login else {
        // Какой логин занят и кем — не сообщается: предпросмотр не должен служить справкой о каталоге.
        return Err(PickError::Msg(if spec.login_base.is_empty() {
            "Логин недоступен: укажите другой.".to_string()
        } else {
            "Все варианты логина по шаблону заняты: укажите логин вручную.".to_string()
        }));
    };
    let Some(ci) = free.cn else {
        return Err(PickError::Msg("Все варианты имени в этой OU заняты.".into()));
    };
    spec.login = logins[li].clone();
    spec.upn = format!("{}@{}", spec.login, spec.upn_suffix);
    spec.cn = cns[ci].clone();
    spec.dn = pult_ad::escape::child_dn("CN", &spec.cn, &spec.ou);
    Ok(spec.login != before)
}

enum PickError {
    Ad(AdError),
    Msg(String),
}

impl PickError {
    fn into_api(self, grants: &Grants) -> ApiError {
        match self {
            PickError::Ad(e @ AdError::Unavailable(_)) => {
                let message = ad_error(grants, &e);
                ApiError::Unavailable { code: "ad_unavailable", message }
            }
            PickError::Ad(e) => bad(ad_error(grants, &e)),
            PickError::Msg(m) => bad(m),
        }
    }
}

/// Черновик, проверка права и области, свободные имена — общее для предпросмотра и запроса.
/// Ответ — что создать, сдвинут ли логин и настройки.
async fn prepare(core: &Core, grants: &Grants, inp: &NewUserInput) -> ApiResult<(CreateSpec, bool, DirectorySettings)> {
    if !grants.has(&perm::CREATE) {
        return Err(ApiError::Forbidden);
    }
    let s: DirectorySettings = settings::load(&core.db).await?;
    let (pool, base) = reader(core).await?;
    if pool.tls_mode() != TlsMode::Ldaps {
        return Err(ApiError::bad_request(
            "ldaps_required",
            "Создание учётки — только по LDAPS: без него не задать пароль. Включите LDAPS в настройках подключения к AD.",
        ));
    }
    let mut spec = draft(&s, &base, inp)?;
    check_allowed(&s, &spec)?;
    resolve_manager(&core.db, &mut spec).await?;
    let params = Params { create: Some(spec.clone()), ..Default::default() };
    ops::authorize(grants, &s, Kind::Create, &spec.dn, None, &params)?;
    let taken = reserved(&core.db, Uuid::nil()).await?;
    let adjusted = pick_names(&pool, &mut spec, &taken).await.map_err(|e| e.into_api(grants))?;
    Ok((spec, adjusted, s))
}

/// Кто может согласовать: активные пользователи с правом `p` (и суперадминистраторы), кроме `except`.
pub(crate) async fn approvers(
    db: impl sqlx::PgExecutor<'_>,
    except: Uuid,
    p: &pult_core::Permission,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT DISTINCT u.id FROM users u
           JOIN user_roles ur ON ur.user_id = u.id JOIN roles r ON r.id = ur.role_id
          WHERE u.is_active AND u.id <> $1
            AND (r.code = $2 OR EXISTS (SELECT 1 FROM role_permissions rp WHERE rp.role_id = r.id AND rp.permission = $3))",
    )
    .bind(except)
    .bind(pult_core::rbac::ROLE_SUPERADMIN)
    .bind(p.code)
    .fetch_all(db)
    .await
}

/// Предпросмотр: DN, логин, UPN, группы — без записи в AD.
pub async fn preview(core: &Core, who: &CurrentUser, inp: &NewUserInput) -> ApiResult<CreatePreview> {
    preview_for(core, &who.grants, who.user_id, who.user_id, inp).await
}

/// Предпросмотр с заданными правами — тот же, что у формы; сценарий показывает им, что создаст робот
/// (права — пересечение роли «Робот» и прав запустившего). Лимит предпросмотров считается по смотрящему `viewer`.
pub async fn preview_for(
    core: &Core,
    grants: &Grants,
    user: Uuid,
    viewer: Uuid,
    inp: &NewUserInput,
) -> ApiResult<CreatePreview> {
    if !pult_core::org::module_enabled(core, pult_core::org::Gated::Directory).await {
        return Err(ApiError::NotFound);
    }
    if !preview_allowed(viewer) {
        return Err(ApiError::TooManyRequests {
            message: "Слишком много предпросмотров. Повторите через минуту.".into(),
            retry_after_secs: 60,
        });
    }
    let (spec, login_adjusted, s) = prepare(core, grants, inp).await?;
    let approver_missing = s.create_requires_approval && approvers(&core.db, user, &perm::CREATE).await?.is_empty();
    Ok(CreatePreview {
        display_name: spec.display(),
        dn: spec.dn,
        cn: spec.cn,
        login: spec.login,
        upn: spec.upn,
        ou: spec.ou,
        groups: spec.groups,
        attributes: spec.attributes,
        login_adjusted,
        requires_approval: s.create_requires_approval,
        approver_missing,
    })
}

/// Сотрудник, с которым связать учётку: есть, не в архиве, без учётки; ФИО в форме — его ФИО (без учёта
/// регистра, «ё» и лишних пробелов); запросивший вправе править сотрудника.
async fn check_person(core: &Core, grants: &Grants, person: Uuid, inp: &NewUserInput) -> ApiResult<()> {
    if !grants.has(&PERSON_EDIT) {
        return Err(ApiError::Forbidden);
    }
    let row: Option<(Option<Uuid>, bool, bool)> = sqlx::query_as(
        "SELECT ad_account_id, is_archived,
                pult_norm(last_name) = pult_norm($2) AND pult_norm(first_name) = pult_norm($3)
                  AND pult_norm(middle_name) = pult_norm($4)
           FROM persons WHERE id = $1",
    )
    .bind(person)
    .bind(&inp.last_name)
    .bind(&inp.first_name)
    .bind(&inp.middle_name)
    .fetch_optional(&core.db)
    .await?;
    match row {
        None | Some((_, true, _)) => Err(bad("Сотрудник не найден.")),
        Some((Some(_), _, _)) => Err(bad("У сотрудника уже есть учётка AD.")),
        Some((None, false, false)) => {
            Err(ApiError::bad_request("person_mismatch", "ФИО в форме не совпадает с ФИО сотрудника в справочнике."))
        }
        Some((None, false, true)) => Ok(()),
    }
}

/// Запросить создание учётки. Повтор с тем же ключом — та же операция; если она не удалась — продолжить её.
pub async fn request(core: &Core, who: &CurrentUser, r: CreateUserRequest) -> ApiResult<OperationView> {
    request_as(core, By::User(who), r).await
}

/// Создание учётки роботом сценария от имени пользователя `on_behalf` (ADR-0008, Р2): то же согласование, та же
/// проверка права и области; права — пересечение роли «Робот» и прав этого пользователя. Ключ — `robot:…`.
/// Временный пароль покажется исполнителю пункта «Выдать ПК и пароль» ([`ops::reveal_robot`]).
pub async fn request_robot(core: &Core, on_behalf: Uuid, r: CreateUserRequest) -> ApiResult<OperationView> {
    let grants = rbac::robot_grants_for(&core.db, on_behalf).await?;
    request_as(core, By::Robot { on_behalf, grants: &grants }, r).await
}

async fn request_as(core: &Core, by: By<'_>, r: CreateUserRequest) -> ApiResult<OperationView> {
    if !pult_core::org::module_enabled(core, pult_core::org::Gated::Directory).await {
        return Err(ApiError::NotFound);
    }
    let key = r.idempotency_key.trim();
    if !(8..=200).contains(&key.chars().count()) {
        return Err(bad("Ключ идемпотентности — от 8 до 200 символов."));
    }
    if key.starts_with(ops::ROBOT_KEY_PREFIX) != by.robot() {
        return Err(bad("Такой ключ идемпотентности зарезервирован."));
    }
    if let Some(op) = ops::existing(core, by.requester(), key).await? {
        if op.kind == Kind::Create.code() && op.status == "failed" && op.approval.as_deref() != Some("rejected") {
            return retry_as(core, by, op.id).await;
        }
        return Ok(op);
    }
    let Some(dom) = domain::current(&core.db).await? else {
        return Err(ApiError::bad_request("ad_not_configured", "Домен AD не настроен."));
    };
    if ops::writer(&core.db, dom.id).await?.is_none() {
        return Err(ApiError::bad_request(
            "writer_not_configured",
            "Запись в AD не настроена: укажите учётку записи в разделе «Настройки → Active Directory: изменения».",
        ));
    }
    let basis = r.basis.trim();
    if basis.is_empty() {
        return Err(bad("Укажите основание."));
    }
    if basis.chars().count() > 2000 {
        return Err(bad("Основание — не длиннее 2000 символов."));
    }
    let s: DirectorySettings = settings::load(&core.db).await?;
    let ticket_id = match r.ticket_number {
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
    if let Some(item) = r.checklist_item_id {
        let ok: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM ticket_checklist_items WHERE id = $1 AND ticket_id = $2 AND action = $3)",
        )
        .bind(item)
        .bind(ticket_id)
        .bind(CHECKLIST_ACTION)
        .fetch_one(&core.db)
        .await?;
        if !ok {
            return Err(bad("Пункт чек-листа «Создать учётку AD» не из этой заявки."));
        }
    }
    if let Some(p) = r.user.person_id {
        check_person(core, by.grants(), p, &r.user).await?;
    }
    let (spec, _, s) = prepare(core, by.grants(), &r.user).await?;
    let needs_approval = s.create_requires_approval;
    if r.user.person_id.is_none() {
        // Без сотрудника дубль не поймать по нему: то же ФИО в той же OU, ещё не завершено, — второй раз нельзя.
        let dup: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM directory_operations
                             WHERE kind = 'user.create' AND status IN ('approval', 'queued', 'running')
                               AND pult_norm(params #>> '{create,last_name}') = pult_norm($1)
                               AND pult_norm(params #>> '{create,first_name}') = pult_norm($2)
                               AND pult_norm(params #>> '{create,middle_name}') = pult_norm($3)
                               AND lower(params #>> '{create,ou}') = lower($4))",
        )
        .bind(&spec.last_name)
        .bind(&spec.first_name)
        .bind(&spec.middle_name)
        .bind(&spec.ou)
        .fetch_one(&core.db)
        .await?;
        if dup {
            return Err(ApiError::bad_request(
                "already_requested",
                "Создание учётки с такими ФИО в этой OU уже запрошено и не завершено.",
            ));
        }
    }
    let mut tx = core.db.begin().await?;
    let approvers = if needs_approval { approvers(&mut *tx, by.user_id(), &perm::CREATE).await? } else { Vec::new() };
    if needs_approval && approvers.is_empty() {
        // Операция не должна молча висеть «на согласовании», которое некому дать.
        return Err(ApiError::bad_request("no_approver", NO_APPROVER));
    }
    let display = spec.display();
    let params = serde_json::to_value(Params { create: Some(spec.clone()), ..Default::default() })
        .map_err(ApiError::internal)?;
    let (status, approval) = if needs_approval { ("approval", Some("pending")) } else { ("queued", None) };
    let inserted = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO directory_operations (idempotency_key, kind, account_id, target_dn, ticket_id, checklist_item_id,
                                           basis, requested_by, params, robot, status, approval, for_person_id,
                                           on_behalf_of)
         VALUES ($1, 'user.create', NULL, $2, $3, $4, $5, $6, $7, $11, $8, $9, $10, $12)
         ON CONFLICT (idempotency_key) DO NOTHING RETURNING id",
    )
    .bind(key)
    .bind(&spec.dn)
    .bind(ticket_id)
    .bind(r.checklist_item_id)
    .bind(basis)
    .bind((!by.robot()).then(|| by.user_id()))
    .bind(&params)
    .bind(status)
    .bind(approval)
    .bind(r.user.person_id)
    .bind(by.robot())
    .bind(by.robot().then(|| by.user_id()))
    .fetch_optional(&mut *tx)
    .await;
    let id = match inserted {
        Ok(id) => id,
        Err(e) if unique_violation(&e).as_deref() == Some(PERSON_ACTIVE) => return Err(already_requested()),
        Err(e) => return Err(e.into()),
    };
    let Some(id) = id else {
        tx.rollback().await?;
        return ops::existing(core, by.requester(), key).await?.ok_or(ApiError::Forbidden);
    };
    let note = json!({"title": format!("{display} ({})", spec.login), "operation": id, "login": spec.login});
    if needs_approval {
        // Согласующие — все, у кого есть право создавать учётки, кроме запросившего.
        for u in approvers {
            pult_core::notify::notify(&mut *tx, u, "directory.approval", note.clone()).await?;
        }
    } else {
        pult_core::notify::notify_superadmins(&mut *tx, "directory.user_create", note.clone()).await?;
        enqueue(&mut tx, id, 0).await?;
    }
    audit::record(
        &mut *tx,
        &by.actor(),
        Entry::new("directory.user.create_requested", if by.robot() { Source::Job } else { Source::Portal })
            .object("directory_operation", id)
            .details(json!({"spec": spec, "basis": basis, "ticket": r.ticket_number, "approval": needs_approval,
                   "person": r.user.person_id, "robot": by.robot()})),
    )
    .await?;
    tx.commit().await?;
    ops::view(&core.db, id).await
}

async fn enqueue(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, id: Uuid, attempt: i32) -> ApiResult<()> {
    let key = if attempt == 0 { format!("directory:{id}") } else { format!("directory:{id}:{attempt}") };
    pult_jobs::enqueue(&mut **tx, &NewJob::new(JOB, json!({"operation": id})).idempotency_key(key))
        .await
        .map_err(ApiError::internal)?;
    Ok(())
}

/// Решение по операции на согласовании (создание учётки, создание и удаление группы): согласовать (операция
/// уходит в очередь) или отклонить. Решает второй человек с правом на эту операцию, не запросивший.
/// Согласованные имена учётки запоминаются (`params.create.approved`): если перед записью их придётся сменить,
/// это попадёт в аудит и в заявку.
pub async fn decide(
    core: &Core,
    who: &CurrentUser,
    op: Uuid,
    approve: bool,
    comment: Option<String>,
) -> ApiResult<OperationView> {
    if !who.grants.has(&perm::CREATE) && !who.grants.has(&perm::GROUP_MANAGE) && !who.grants.has(&perm::OFFBOARD) {
        return Err(ApiError::Forbidden);
    }
    let comment = comment.map(|c| c.trim().chars().take(2000).collect::<String>()).filter(|c| !c.is_empty());
    let mut tx = core.db.begin().await?;
    type DecideRow = (String, String, Option<Uuid>, Option<Value>, Option<Uuid>, Option<Uuid>);
    let row: Option<DecideRow> = sqlx::query_as(
        "SELECT kind, status, requested_by, params, on_behalf_of, account_id FROM directory_operations
          WHERE id = $1 FOR UPDATE",
    )
    .bind(op)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((kind, status, by, params, on_behalf, account)) = row else { return Err(ApiError::NotFound) };
    let kind = Kind::parse(&kind).filter(|k| APPROVABLE.contains(k));
    let Some(kind) = kind.filter(|_| status == "approval") else {
        return Err(ApiError::Conflict { current: json!(ops::view(&core.db, op).await?.localized()) });
    };
    who.require(kind.permission())?;
    if by == Some(who.user_id) || on_behalf == Some(who.user_id) {
        return Err(ApiError::bad_request("own_operation", "Свою операцию согласует другой человек."));
    }
    // Своё увольнение не согласуют: учётка операции — учётка согласующего.
    let own_account: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE id = $1 AND ad_account_id = $2)")
            .bind(who.user_id)
            .bind(account)
            .fetch_one(&mut *tx)
            .await?;
    if own_account {
        return Err(ApiError::bad_request("own_operation", "Свою операцию согласует другой человек."));
    }
    if approve {
        sqlx::query(
            "UPDATE directory_operations SET status = 'queued', approval = 'approved', decided_by = $2,
                    decided_at = now(), decision_comment = $3,
                    params = CASE WHEN kind = 'user.create' THEN jsonb_set(params, '{create,approved}',
                        jsonb_build_object('login', params #>> '{create,login}', 'upn', params #>> '{create,upn}',
                                           'dn', params #>> '{create,dn}'))
                        ELSE params END
              WHERE id = $1",
        )
        .bind(op)
        .bind(who.user_id)
        .bind(&comment)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query(
            "UPDATE directory_operations SET status = 'failed', approval = 'rejected', decided_by = $2,
                    decided_at = now(), decision_comment = $3, error = $4, finished_at = now() WHERE id = $1",
        )
        .bind(op)
        .bind(who.user_id)
        .bind(&comment)
        .bind(match kind {
            Kind::GroupCreate => "Создание группы отклонено при согласовании.",
            Kind::GroupUpdate => "Изменение группы отклонено при согласовании.",
            Kind::GroupDelete => "Удаление группы отклонено при согласовании.",
            Kind::Offboard => "Увольнение отклонено при согласовании.",
            _ => "Создание учётки отклонено при согласовании.",
        })
        .execute(&mut *tx)
        .await?;
    }
    // Отказ тоже проходит через задачу: итог попадёт в заявку тем же путём, что и результат выполнения.
    enqueue(&mut tx, op, 0).await?;
    let login = ["/create/login", "/group/sam", "/group_target/sam"]
        .iter()
        .find_map(|p| params.as_ref().and_then(|v| v.pointer(p)).and_then(Value::as_str))
        .unwrap_or_default()
        .to_string();
    let login = match account {
        Some(a) if login.is_empty() => {
            sqlx::query_scalar::<_, String>("SELECT sam_account_name FROM ad_accounts WHERE id = $1")
                .bind(a)
                .fetch_optional(&mut *tx)
                .await?
                .unwrap_or_default()
        }
        _ => login,
    };
    if let Some(by) = by {
        let note = json!({"title": login, "operation": op, "approved": approve});
        if kind == Kind::Create {
            pult_core::notify::notify(&mut *tx, by, "directory.approval_decided", note).await?;
        } else if kind == Kind::Offboard {
            pult_core::notify::notify(&mut *tx, by, "directory.offboard_decided", note).await?;
        } else {
            pult_core::notify::notify(&mut *tx, by, "directory.group_approval_decided", note).await?;
        }
    }
    audit::record(
        &mut *tx,
        &who.actor,
        Entry::new(
            match (kind, approve) {
                (Kind::GroupCreate, true) => "directory.group.create_approved",
                (Kind::GroupCreate, false) => "directory.group.create_rejected",
                (Kind::GroupUpdate, true) => "directory.group.update_approved",
                (Kind::GroupUpdate, false) => "directory.group.update_rejected",
                (Kind::GroupDelete, true) => "directory.group.delete_approved",
                (Kind::GroupDelete, false) => "directory.group.delete_rejected",
                (Kind::Offboard, true) => "directory.user.offboard_approved",
                (Kind::Offboard, false) => "directory.user.offboard_rejected",
                (_, true) => "directory.user.create_approved",
                (_, false) => "directory.user.create_rejected",
            },
            Source::Portal,
        )
        .object("directory_operation", op)
        .details(json!({"login": login, "comment": comment})),
    )
    .await?;
    tx.commit().await?;
    Ok(ops::view(&core.db, op).await?.localized())
}

/// Операции, которые ждут согласования.
const APPROVABLE: [Kind; 5] = [Kind::Create, Kind::GroupCreate, Kind::GroupUpdate, Kind::GroupDelete, Kind::Offboard];

/// Строка операции для «Повторить».
#[derive(sqlx::FromRow)]
struct RetryRow {
    kind: String,
    status: String,
    approval: Option<String>,
    requested_by: Option<Uuid>,
    attempt: i32,
    robot: bool,
    /// Кто согласовал и давно ли (больше [`crate::offboard::APPROVAL_DAYS`] дней).
    decided_by: Option<Uuid>,
    approval_stale: bool,
    params: Option<serde_json::Value>,
    /// DN учётки в каталоге портала сейчас.
    account_dn: Option<String>,
}

/// Повторить неудавшееся создание учётки или группы, перенос или увольнение: операция снова в очереди и продолжит с
/// места остановки — с объектом, чей `objectGUID` запомнен. Если учётка ещё не создавалась, имена подбираются заново.
/// Может запросивший или администратор каталога (`directory.manage`); создание группы — только с правом управлять
/// группами (или каталогом). Выполняется с правами запросившего.
pub async fn retry(core: &Core, who: &CurrentUser, op: Uuid) -> ApiResult<OperationView> {
    retry_as(core, By::User(who), op).await
}

/// «Продолжить» сценарий: повторить неудавшееся создание учётки роботом — теперь от имени `on_behalf`
/// (нажавшего «Продолжить»), в пределах его прав.
pub async fn retry_robot(core: &Core, on_behalf: Uuid, op: Uuid) -> ApiResult<OperationView> {
    let grants = rbac::robot_grants_for(&core.db, on_behalf).await?;
    retry_as(core, By::Robot { on_behalf, grants: &grants }, op).await
}

async fn retry_as(core: &Core, who: By<'_>, op: Uuid) -> ApiResult<OperationView> {
    let mut tx = core.db.begin().await?;
    let row: Option<RetryRow> = sqlx::query_as(
        "SELECT o.kind, o.status, o.approval, o.requested_by, o.attempt, o.robot, o.decided_by,
                coalesce(o.decided_at < now() - make_interval(days => $2), false) AS approval_stale, o.params,
                (SELECT a.dn FROM ad_accounts a WHERE a.id = o.account_id) AS account_dn
           FROM directory_operations o
          WHERE o.id = $1 FOR UPDATE OF o",
    )
    .bind(op)
    .bind(crate::offboard::APPROVAL_DAYS as i32)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(RetryRow {
        kind,
        status,
        approval,
        requested_by: by,
        attempt,
        robot,
        decided_by,
        approval_stale,
        params,
        account_dn,
    }) = row
    else {
        return Err(ApiError::NotFound);
    };
    let allowed = match who {
        By::User(u) => by == Some(u.user_id) || u.grants.has(&perm::MANAGE),
        By::Robot { grants, .. } => {
            robot
                && Kind::parse(&kind).is_some_and(|k| {
                    matches!(k, Kind::Create | Kind::Move | Kind::Offboard) && grants.has(k.permission())
                })
        }
    };
    if !allowed {
        return Err(ApiError::Forbidden);
    }
    let kind =
        Kind::parse(&kind).filter(|k| matches!(k, Kind::Create | Kind::GroupCreate | Kind::Move | Kind::Offboard));
    let Some(kind) = kind.filter(|_| status == "failed" && approval.as_deref() != Some("rejected")) else {
        return Err(ApiError::bad_request(
            "not_retryable",
            "Повторить можно только неудавшиеся создание учётки или группы, перенос или увольнение.",
        ));
    };
    if kind == Kind::GroupCreate && !who.grants().has(&perm::GROUP_MANAGE) && !who.grants().has(&perm::MANAGE) {
        return Err(ApiError::Forbidden);
    }
    // Откаченную операцию не продолжают: иначе возвращённого сотрудника уволило бы прежнее согласование.
    if crate::revert::is_reverted(&mut *tx, op).await? {
        return Err(crate::revert::already_reverted());
    }
    if kind == Kind::Offboard && offboard_approval_stale(approval_stale, params.as_ref(), account_dn.as_deref()) {
        return Err(ApiError::bad_request("approval_stale", crate::offboard::STALE_APPROVAL));
    }
    let attempt = attempt + 1;
    // Робот продолжает от имени нажавшего «Продолжить» — кроме согласовавшего: иначе операцию с согласованием
    // выполнил бы тот же человек, что её согласовал (разделение обязанностей). Тогда — от имени прежнего.
    let on_behalf = who.robot().then(|| who.user_id()).filter(|u| Some(*u) != decided_by);
    let requeue = "UPDATE directory_operations SET status = 'queued', error = NULL, verified = NULL, changed = NULL,
                          after = NULL, finished_at = NULL, reported_at = NULL, attempt = $2,
                          created_dn = CASE WHEN created_guid IS NULL THEN NULL ELSE created_dn END,
                          on_behalf_of = coalesce($3, on_behalf_of)
                    WHERE id = $1";
    let mut sp = sqlx::Acquire::begin(&mut tx).await?;
    match sqlx::query(requeue).bind(op).bind(attempt).bind(on_behalf).execute(&mut *sp).await {
        Ok(_) => sp.commit().await?,
        Err(e) => match unique_violation(&e) {
            Some(c) if c == PERSON_ACTIVE => return Err(already_requested()),
            Some(c) if c == crate::offboard::OFFBOARD_ACTIVE => return Err(crate::offboard::already_requested()),
            // Повтор неудавшегося отката, когда операцию уже откатили другой обратной операцией.
            Some(c) if c == crate::revert::REVERTS_ACTIVE => return Err(crate::revert::already_reverted()),
            Some(c) if crate::group_ops::is_group_unique(&c) => {
                return Err(ApiError::bad_request(
                    "already_requested",
                    "Создание группы с таким именем уже запрошено и не завершено.",
                ));
            }
            // Запомненный DN уже занят другой выполняемой операцией (своей учётки по нему нет): имена — заново.
            Some(_) => {
                sp.rollback().await?;
                sqlx::query(
                    "UPDATE directory_operations SET status = 'queued', error = NULL, verified = NULL, changed = NULL,
                            after = NULL, finished_at = NULL, reported_at = NULL, attempt = $2,
                            created_dn = NULL, created_guid = NULL, password_set = false,
                            on_behalf_of = coalesce($3, on_behalf_of)
                      WHERE id = $1",
                )
                .bind(op)
                .bind(attempt)
                .bind(on_behalf)
                .execute(&mut *tx)
                .await?;
            }
            None => return Err(e.into()),
        },
    }
    enqueue(&mut tx, op, attempt).await?;
    audit::record(
        &mut *tx,
        &who.actor(),
        Entry::new(
            match kind {
                Kind::GroupCreate => "directory.group.create_retry",
                Kind::Move => "directory.user.move_retry",
                Kind::Offboard => "directory.user.offboard_retry",
                _ => "directory.user.create_retry",
            },
            Source::Portal,
        )
        .object("directory_operation", op)
        .details(json!({"attempt": attempt})),
    )
    .await?;
    tx.commit().await?;
    ops::view(&core.db, op).await
}

/// Согласование увольнения не годится для «Повторить»: дано больше [`crate::offboard::APPROVAL_DAYS`] дней назад
/// или учётку после согласования перенесли (DN не тот, что видел согласующий, и не в архивной OU).
fn offboard_approval_stale(stale: bool, params: Option<&serde_json::Value>, dn: Option<&str>) -> bool {
    if stale {
        return true;
    }
    let spec = params.and_then(|p| p.get("offboard"));
    let field = |k: &str| spec.and_then(|o| o.get(k)).and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let (from, archive) = (field("from_dn"), field("archive_ou"));
    match dn {
        Some(dn) => !pult_ad::dn::same_dn(dn, &from) && (archive.is_empty() || !pult_ad::dn::within(dn, &archive)),
        None => true,
    }
}

/// Операции, которые ждут согласования: создания учёток (с правом создавать учётки), создания и удаления групп
/// (с правом управлять группами).
pub async fn pending(core: &Core, who: &CurrentUser) -> ApiResult<Vec<OperationView>> {
    let (users, groups) = (who.grants.has(&perm::CREATE), who.grants.has(&perm::GROUP_MANAGE));
    let offboard = who.grants.has(&perm::OFFBOARD);
    if !users && !groups && !offboard {
        return Err(ApiError::Forbidden);
    }
    Ok(sqlx::query_as(&format!(
        "{} WHERE o.status = 'approval'
            AND ((o.kind = 'user.create' AND $1)
                 OR (o.kind IN ('group.create', 'group.update', 'group.delete') AND $2)
                 OR (o.kind = 'user.offboard' AND $3))
          ORDER BY o.created_at LIMIT 200", // SAFE: константа VIEW_SQL
        ops::VIEW_SQL
    ))
    .bind(users)
    .bind(groups)
    .bind(offboard)
    .fetch_all(&core.db)
    .await?)
}

// ------------------------------------------------------------------ Выполнение

/// Поля операции для выполнения (`UPDATE … RETURNING` и `SELECT`).
const CLAIM: &str = "o.status, o.params, o.created_dn, o.created_guid, o.create_secret, o.password_set, o.requested_by,
        o.robot, o.on_behalf_of, o.basis, (SELECT t.number FROM tickets t WHERE t.id = o.ticket_id) AS ticket_number, o.for_person_id";

#[derive(sqlx::FromRow)]
struct ClaimRow {
    status: String,
    params: Option<Value>,
    created_dn: Option<String>,
    created_guid: Option<String>,
    create_secret: Option<Vec<u8>>,
    password_set: bool,
    requested_by: Option<Uuid>,
    robot: bool,
    on_behalf_of: Option<Uuid>,
    basis: String,
    ticket_number: Option<i64>,
    for_person_id: Option<Uuid>,
}

struct Claim {
    params: Params,
    created_dn: Option<String>,
    created_guid: Option<String>,
    create_secret: Option<Vec<u8>>,
    password_set: bool,
    requested_by: Option<Uuid>,
    robot: bool,
    on_behalf_of: Option<Uuid>,
    basis: String,
    ticket_number: Option<i64>,
    person: Option<Uuid>,
}

impl ClaimRow {
    fn claim(self) -> ApiResult<Claim> {
        let params: Params = match self.params {
            Some(v) => serde_json::from_value(v).map_err(ApiError::internal)?,
            None => Params::default(),
        };
        Ok(Claim {
            params,
            created_dn: self.created_dn,
            created_guid: self.created_guid,
            create_secret: self.create_secret,
            password_set: self.password_set,
            requested_by: self.requested_by,
            robot: self.robot,
            on_behalf_of: self.on_behalf_of,
            basis: self.basis,
            ticket_number: self.ticket_number,
            person: self.for_person_id,
        })
    }
}

enum Perform {
    Retry(ApiError),
    Failed(String),
    /// Ошибка AD: текст для операции (общий, с кодом LDAP) и подробности — в журнал и аудит.
    FailedAd(String, String),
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

/// Результат записи: состояние после, создана ли сейчас, контроллер, учётка для зеркала.
struct Done {
    created: pult_ad::Created,
    account: Option<pult_ad::AdAccount>,
    spec: CreateSpec,
}

/// Текст ошибки по шагу: что с учёткой сейчас и что делать.
fn failure_message(login: &str, f: &CreateFailure) -> String {
    let e = crate::group_ops::public_error(&f.error);
    match (f.stage, f.exists) {
        (Stage::Password, _) => format!(
            "Учётка {login} создана, но отключена: пароль не задан ({e}). Повторите операцию — она продолжится с этого шага."
        ),
        (Stage::Enable, _) => format!(
            "Учётка {login} создана, но отключена: не удалось включить ({e}). Повторите операцию — она продолжится с этого шага."
        ),
        (Stage::Groups, _) => format!(
            "Учётка {login} создана и включена, но не добавлена в группы ({e}). Повторите операцию — она продолжится с этого шага."
        ),
        // Учёткой уже пользовались или она привилегированная — повтор не поможет.
        (Stage::Check, true) => format!("Учётка {login} есть в AD, но Pult её не доводит: {e}"),
        (Stage::Verify, _) | (_, true) => format!(
            "Учётка {login} есть в AD, но создание не доведено ({e}). Повторите операцию — она продолжится с места остановки."
        ),
        (_, false) => format!("Учётка {login} не создана: {e}"),
    }
}

/// Фоновая задача для `user.create` (вызывается из [`ops::execute`]). Выполняется только операция «в очереди»:
/// захват — `UPDATE … WHERE status = 'queued'`, вторая доставка той же задачи ничего не сделает.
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
            // Прошлое выполнение оборвалось на середине (остановился сервер): итог — «не выполнена»,
            // продолжить можно «Повторить».
            let c = row.claim()?;
            let login = c.params.create.as_ref().map(|s| s.login.clone()).unwrap_or_default();
            let msg = format!(
                "Выполнение прервалось на середине. Учётка {login} могла остаться созданной и отключённой — повторите операцию, она продолжится с места остановки."
            );
            return finish(core, op, &c, Err(msg), None).await;
        }
    };
    let login = c.params.create.as_ref().map(|s| s.login.clone()).unwrap_or_default();
    match perform(core, op, &c).await {
        Ok(done) => finish(core, op, &c, Ok(done), None).await,
        Err(Perform::Retry(e)) if last_attempt => {
            tracing::warn!(operation = %op, error = %e, "создание учётки: попытки исчерпаны");
            let msg = format!(
                "Нет связи с контроллерами домена: попытки исчерпаны. Учётка {login} могла остаться созданной и отключённой — повторите операцию, она продолжится с места остановки."
            );
            finish(core, op, &c, Err(msg), None).await
        }
        Err(Perform::Retry(e)) => {
            sqlx::query("UPDATE directory_operations SET status = 'queued' WHERE id = $1 AND status = 'running'")
                .bind(op)
                .execute(&core.db)
                .await?;
            Err(e)
        }
        Err(Perform::Failed(msg)) => finish(core, op, &c, Err(msg), None).await,
        Err(Perform::FailedAd(msg, detail)) => {
            tracing::warn!(operation = %op, error = %detail, "создание учётки: ошибка AD");
            finish(core, op, &c, Err(msg), Some(detail)).await
        }
    }
}

/// Занять свободные имена: подобрать и записать в операцию (`created_dn`) до записи в AD. Уникальные индексы не
/// дают двум выполняемым операциям занять один DN или логин — тогда подбор повторяется.
async fn reserve(core: &Core, op: Uuid, pool: &DcPool, spec: &mut CreateSpec) -> Result<(), Perform> {
    for _ in 0..5 {
        let taken = reserved(&core.db, op).await?;
        match pick_names(pool, spec, &taken).await {
            Ok(_) => {}
            Err(PickError::Ad(e @ AdError::Unavailable(_))) => return Err(Perform::Retry(unavailable(e))),
            Err(PickError::Ad(e)) => {
                let msg = format!("Учётка {} не создана: {}", spec.login, crate::group_ops::public_error(&e));
                return Err(Perform::FailedAd(msg, e.to_string()));
            }
            Err(PickError::Msg(m)) => return Err(Perform::Failed(m)),
        }
        let params = serde_json::to_value(Params { create: Some(spec.clone()), ..Default::default() })
            .map_err(ApiError::internal)?;
        let r = sqlx::query(
            "UPDATE directory_operations SET created_dn = $2, target_dn = $2, params = $3, created_guid = NULL,
                    password_set = false
              WHERE id = $1",
        )
        .bind(op)
        .bind(&spec.dn)
        .bind(&params)
        .execute(&core.db)
        .await;
        match r {
            Ok(_) => return Ok(()),
            Err(e) if unique_violation(&e).is_some() => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(Perform::Failed(format!(
        "Учётка {} не создана: свободные имена заняты другими операциями создания. Повторите операцию.",
        spec.login
    )))
}

async fn perform(core: &Core, op: Uuid, c: &Claim) -> Result<Done, Perform> {
    // Права запросившего — снова: между запросом (и согласованием) и выполнением их могли отозвать.
    // Робот сценария — пересечение роли «Робот» и прав того, за кого действует.
    let grants = match c.requested_by {
        _ if c.robot => match c.on_behalf_of {
            Some(user) => rbac::robot_grants_for(&core.db, user).await?,
            None => Grants::default(),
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
    if ops::authorize(&grants, &s, Kind::Create, "", None, &c.params).is_err() {
        return Err(Perform::Failed(
            "У запросившего больше нет права на эту операцию или учётка вне разрешённой области.".into(),
        ));
    }
    let Some(mut spec) = c.params.create.clone() else {
        return Err(Perform::Failed("нет параметров создания".into()));
    };
    let Some(dom) = domain::current(&core.db).await? else {
        return Err(Perform::Failed("Домен AD не настроен.".into()));
    };
    let Some((writer_dn, sealed)) = ops::writer(&core.db, dom.id).await? else {
        return Err(Perform::Failed("Учётка записи в AD не настроена.".into()));
    };
    let mut cfg = dom.to_config(core)?;
    cfg.bind_dn = writer_dn;
    cfg.bind_password = core.secrets.decrypt(&sealed).map_err(ApiError::internal)?;
    let pool = DcPool::new(cfg).map_err(|e| Perform::FailedAd(crate::group_ops::public_error(&e), e.to_string()))?;
    // Пароль — один на все попытки операции (хранится зашифрованным), показывается только после успеха.
    let (password, reused) = match &c.create_secret {
        Some(sealed) => (core.secrets.decrypt(sealed).map_err(ApiError::internal)?, true),
        None => {
            let p = ops::temp_password()?;
            let sealed = core.secrets.encrypt(&p).map_err(ApiError::internal)?;
            sqlx::query("UPDATE directory_operations SET create_secret = $2 WHERE id = $1")
                .bind(op)
                .bind(&sealed)
                .execute(&core.db)
                .await?;
            (p, false)
        }
    };
    // Повтор продолжает только с учёткой, созданной этой операцией: по запомненному DN — тот же objectGUID.
    // Иначе (учётка не создавалась, её удалили или по DN чужой объект) имена подбираются заново.
    let own = match (&c.created_dn, &c.created_guid) {
        (Some(dn), Some(guid)) => match pool.object_at(dn).await {
            Ok(found) => found.is_some_and(|f| f.guid.eq_ignore_ascii_case(guid)),
            Err(e @ AdError::Unavailable(_)) => return Err(Perform::Retry(unavailable(e))),
            Err(e) => {
                let msg = format!("Учётка {} не создана: {}", spec.login, crate::group_ops::public_error(&e));
                return Err(Perform::FailedAd(msg, e.to_string()));
            }
        },
        _ => false,
    };
    let resume = if own {
        spec.dn = c.created_dn.clone().unwrap_or_default();
        Resume { guid: c.created_guid.clone(), password_set: c.password_set && reused }
    } else {
        let before = (spec.login.clone(), spec.dn.clone());
        reserve(core, op, &pool, &mut spec).await?;
        let changed = before.0 != spec.login || !pult_ad::dn::same_dn(&before.1, &spec.dn);
        if let Some(a) = &spec.approved
            && changed
            && (a.login != spec.login || !pult_ad::dn::same_dn(&a.dn, &spec.dn))
        {
            // Согласовали одни имена, а создадим с другими (те заняли): видно в журнале и в заявке.
            let actor = Actor { user_id: c.requested_by, ..Actor::default() };
            audit::record(
                &core.db,
                &actor,
                Entry::new("directory.user.create_renamed", Source::Job)
                    .object("directory_operation", op)
                    .details(json!({"approved": a, "login": spec.login, "upn": spec.upn, "dn": spec.dn})),
            )
            .await?;
        }
        Resume::default()
    };
    let display = spec.display();
    let a = NewAccount {
        dn: &spec.dn,
        sam: &spec.login,
        upn: &spec.upn,
        given_name: &spec.first_name,
        sn: &spec.last_name,
        display_name: &display,
        attributes: &spec.attributes,
        groups: &spec.groups,
        password: &password,
    };
    // Ход создания — в операцию сразу: GUID после add, отметка «пароль задан».
    let db = core.db.clone();
    let on = move |p: Progress| -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        let db = db.clone();
        Box::pin(async move {
            let q = match p {
                Progress::Added(guid) => {
                    sqlx::query("UPDATE directory_operations SET created_guid = $2, password_set = false WHERE id = $1")
                        .bind(op)
                        .bind(guid)
                }
                Progress::PasswordSet => {
                    sqlx::query("UPDATE directory_operations SET password_set = true WHERE id = $1").bind(op)
                }
            };
            q.execute(&db).await.map(|_| ()).map_err(|e| e.to_string())
        })
    };
    match pool.create_account(&a, &resume, &on).await {
        Ok(created) => {
            // Точечная синхронизация: учётка сразу в справочнике, не дожидаясь полной.
            let account = pool.created_account(&created.after.dn).await.ok().flatten();
            Ok(Done { created, account, spec })
        }
        Err(f) if matches!(f.error, AdError::Unavailable(_)) => Err(Perform::Retry(unavailable(f.error))),
        Err(f) => Err(Perform::FailedAd(failure_message(&spec.login, &f), f.error.to_string())),
    }
}

/// Записать итог: состояние после, проверку, пароль, связь с зеркалом и сотрудником, аудит.
/// Учётка не нашлась в справочнике сразу — сотрудник не теряется: `for_person_id` остаётся, связь установит
/// ближайшая синхронизация (`pult_people::sync::link_account`).
async fn finish(
    core: &Core,
    op: Uuid,
    c: &Claim,
    result: Result<Done, String>,
    error_detail: Option<String>,
) -> ApiResult<Finished> {
    let (after, verified, error) = match &result {
        Ok(d) => {
            let ok = d.spec.holds(&d.created.after);
            let err = (!ok).then(|| "Повторное чтение из AD не подтвердило создание учётки.".to_string());
            (Some(ops::state_json(&d.created.after)), Some(ok), err)
        }
        Err(msg) => (None, None, Some(msg.clone())),
    };
    let status = if verified == Some(true) { "done" } else { "failed" };
    let changed = result.as_ref().ok().map(|d| d.created.added);
    let guid = result.as_ref().ok().map(|d| d.created.guid.clone());
    let mut tx = core.db.begin().await?;
    // Пароль показывается только после успеха; до того он хранится для повтора и не выдаётся.
    let updated = sqlx::query(
        "UPDATE directory_operations SET status = $2, after = $3, changed = $4, verified = $5, error = $6,
                secret = CASE WHEN $5 IS TRUE THEN create_secret END,
                create_secret = CASE WHEN $5 IS TRUE THEN NULL ELSE create_secret END,
                created_guid = coalesce($7, created_guid), finished_at = now()
          WHERE id = $1 AND status IN ('queued', 'running')",
    )
    .bind(op)
    .bind(status)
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
    let mut account_id = None;
    let mut linked_person = None;
    if let Ok(Done { account: Some(acc), created, .. }) = &result
        && let Some(dom) = domain::current(&core.db).await?
    {
        let (id, _, _) = pult_people::sync::upsert(&mut tx, dom.id, acc).await?;
        ops::store_state(&mut *tx, id, &created.after).await?;
        sqlx::query("UPDATE directory_operations SET account_id = $2 WHERE id = $1")
            .bind(op)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        if let Some(person) = c.person {
            let n = sqlx::query(
                "UPDATE persons SET ad_account_id = $2, version = version + 1
                  WHERE id = $1 AND ad_account_id IS NULL AND NOT is_archived
                    AND NOT EXISTS (SELECT 1 FROM persons WHERE ad_account_id = $2)",
            )
            .bind(person)
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if n > 0 {
                pult_people::sync::sync_user_person(&mut tx, id).await?;
                linked_person = Some(person);
            }
        }
        if linked_person.is_none() {
            let link: pult_people::sync::LinkSettings = settings::load(&mut *tx).await?;
            pult_people::sync::link_account(&mut tx, id, &link).await?;
        }
        account_id = Some(id);
    }
    let actor = Actor { user_id: c.requested_by, ..Actor::default() };
    let entry = Entry::new(Kind::Create.audit_action(), Source::Job);
    let entry = match account_id {
        Some(id) => entry.object("ad_account", id),
        None => entry.object("directory_operation", op),
    };
    let spec = match &result {
        Ok(d) => Some(&d.spec),
        Err(_) => c.params.create.as_ref(),
    };
    audit::record(
        &mut *tx,
        &actor,
        entry.details(json!({
            "operation": op,
            "ticket": c.ticket_number,
            "basis": c.basis,
            "params": spec,
            "after": after,
            "created": changed,
            "verified": verified,
            "guid": guid,
            "controller": result.as_ref().ok().map(|d| d.created.controller.clone()),
            "person": linked_person,
            "person_pending": c.person.filter(|_| account_id.is_none() && verified == Some(true)),
            "error": error,
            "error_detail": error_detail,
            "robot": c.robot,
            "on_behalf_of": c.on_behalf_of,
        })),
    )
    .await?;
    tx.commit().await?;
    Ok(Finished { view: ops::view(&core.db, op).await?, fresh: true })
}

/// Подсказки формы: из чего выбирать.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CreateOptions {
    /// OU для создания (из настроек); пусто — создание недоступно.
    pub ous: Vec<String>,
    pub upn_suffixes: Vec<String>,
    /// Разрешённые группы.
    pub groups: Vec<String>,
    /// Атрибуты карточки, которые можно заполнить (кроме ФИО).
    pub attributes: Vec<String>,
    pub login_template: String,
    pub requires_approval: bool,
    /// Согласование включено, а согласовать некому: право создавать учётки только у этого пользователя.
    pub approver_missing: bool,
    /// Домен подключён по LDAPS (без него пароль не задать — создание невозможно).
    pub ldaps: bool,
    /// Запись в AD настроена (есть учётка записи).
    pub writer: bool,
    pub profiles: Vec<crate::profiles::AccountProfile>,
}

pub async fn options(core: &Core, who: &CurrentUser) -> ApiResult<CreateOptions> {
    who.require(&perm::CREATE)?;
    let s: DirectorySettings = settings::load(&core.db).await?;
    let dom = domain::current(&core.db).await?;
    let writer = match &dom {
        Some(d) => ops::writer(&core.db, d.id).await?.is_some(),
        None => false,
    };
    let approver_missing =
        s.create_requires_approval && approvers(&core.db, who.user_id, &perm::CREATE).await?.is_empty();
    Ok(CreateOptions {
        upn_suffixes: dom.as_ref().map(|d| s.upn_choices(&d.base_dn)).unwrap_or_default(),
        ldaps: dom.as_ref().is_some_and(|d| d.tls_mode == "ldaps"),
        login_template: s.template().to_string(),
        requires_approval: s.create_requires_approval,
        approver_missing,
        attributes: s.attributes.iter().filter(|a| !NAME_ATTRS.contains(&a.as_str())).cloned().collect(),
        groups: s.groups.clone(),
        ous: s.create_ous.clone(),
        writer,
        profiles: crate::profiles::active(&core.db).await?,
    })
}

pub mod api {
    //! HTTP: подсказки формы, предпросмотр, запрос, согласование, повтор.

    use super::*;
    use axum::{
        Json,
        extract::{Path, State},
        http::StatusCode,
    };

    #[utoipa::path(get, path = "/api/directory/create-options", tag = "directory",
        responses((status = 200, body = CreateOptions)))]
    pub(crate) async fn create_options(State(core): State<Core>, user: CurrentUser) -> ApiResult<Json<CreateOptions>> {
        Ok(Json(options(&core, &user).await?))
    }

    /// Предпросмотр создания: DN, логин, UPN, группы — без записи в AD.
    #[utoipa::path(post, path = "/api/directory/users/preview", tag = "directory", request_body = NewUserInput,
        responses((status = 200, body = CreatePreview)))]
    pub(crate) async fn preview_user(
        State(core): State<Core>,
        user: CurrentUser,
        Json(b): Json<NewUserInput>,
    ) -> ApiResult<Json<CreatePreview>> {
        Ok(Json(preview(&core, &user, &b).await?))
    }

    /// Создать учётку AD (`user.create`): по умолчанию — после согласования вторым человеком.
    #[utoipa::path(post, path = "/api/directory/users", tag = "directory", request_body = CreateUserRequest,
        responses((status = 202, body = OperationView)))]
    pub(crate) async fn create_user(
        State(core): State<Core>,
        user: CurrentUser,
        Json(b): Json<CreateUserRequest>,
    ) -> ApiResult<(StatusCode, Json<OperationView>)> {
        if !b.confirm {
            return Err(ApiError::bad_request("confirm_required", "Подтвердите операцию."));
        }
        let op = request(&core, &user, b).await?;
        Ok((StatusCode::ACCEPTED, Json(op.localized())))
    }

    /// Операции, которые ждут согласования: создание учётки, создание, изменение и удаление группы, увольнение.
    #[utoipa::path(get, path = "/api/directory/approvals", tag = "directory",
        responses((status = 200, body = Vec<OperationView>)))]
    pub(crate) async fn list_account_approvals(
        State(core): State<Core>,
        user: CurrentUser,
    ) -> ApiResult<Json<Vec<OperationView>>> {
        Ok(Json(pending(&core, &user).await?.into_iter().map(OperationView::localized).collect()))
    }

    #[derive(Debug, Deserialize, ToSchema)]
    pub struct CreateDecision {
        pub approve: bool,
        pub comment: Option<String>,
    }

    /// Согласовать или отклонить операцию: создание учётки, операцию с группой, увольнение.
    #[utoipa::path(post, path = "/api/directory/operations/{id}/decision", tag = "directory", params(("id" = Uuid, Path)),
        request_body = CreateDecision, responses((status = 200, body = OperationView), (status = 409, body = pult_core::error::ErrorBody)))]
    pub(crate) async fn decide_account_creation(
        State(core): State<Core>,
        user: CurrentUser,
        Path(id): Path<Uuid>,
        Json(b): Json<CreateDecision>,
    ) -> ApiResult<Json<OperationView>> {
        Ok(Json(super::decide(&core, &user, id, b.approve, b.comment).await?))
    }

    /// Повторить неудавшееся создание учётки или группы, перенос или увольнение: продолжит с места остановки.
    #[utoipa::path(post, path = "/api/directory/operations/{id}/retry", tag = "directory", params(("id" = Uuid, Path)),
        responses((status = 202, body = OperationView)))]
    pub(crate) async fn retry_account_creation(
        State(core): State<Core>,
        user: CurrentUser,
        Path(id): Path<Uuid>,
    ) -> ApiResult<(StatusCode, Json<OperationView>)> {
        let op = super::retry(&core, &user, id).await?;
        Ok((StatusCode::ACCEPTED, Json(op.localized())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> DirectorySettings {
        DirectorySettings {
            create_ous: vec!["OU=New,OU=Staff,DC=corp,DC=local".into()],
            groups: vec!["CN=Buh,OU=Groups,DC=corp,DC=local".into()],
            attributes: vec!["title".into(), "department".into()],
            ..Default::default()
        }
    }

    fn input() -> NewUserInput {
        NewUserInput {
            last_name: " Иванов ".into(),
            first_name: "Иван".into(),
            middle_name: "Петрович".into(),
            ou: "OU=New,OU=Staff,DC=corp,DC=local".into(),
            groups: vec!["CN=Buh,OU=Groups,DC=corp,DC=local".into(), " cn=buh,ou=groups,dc=corp,dc=local ".into()],
            attributes: BTreeMap::from([
                ("title".into(), " Бухгалтер ".into()),
                ("department".into(), String::new()),
                ("displayName".into(), "Подмена".into()),
            ]),
            ..Default::default()
        }
    }

    #[test]
    fn draft_builds_names_and_filters() {
        let s = settings();
        let d = draft(&s, "DC=corp,DC=local", &input()).unwrap();
        assert_eq!((d.login.as_str(), d.login_base.as_str()), ("i.ivanov", "i.ivanov"));
        assert_eq!(d.upn, "i.ivanov@corp.local", "суффикс по умолчанию — DNS-имя домена");
        assert_eq!(d.cn, "Иванов Иван Петрович");
        assert_eq!(d.dn, "CN=Иванов Иван Петрович,OU=New,OU=Staff,DC=corp,DC=local");
        assert_eq!(d.groups.len(), 1, "повтор группы в другом регистре — одна");
        assert_eq!(d.attributes, BTreeMap::from([("title".to_string(), "Бухгалтер".to_string())]));
        let params = Params { create: Some(d.clone()), ..Default::default() };
        let g = Grants { roles: Default::default(), permissions: ["directory.user.create".to_string()].into() };
        assert!(ops::authorize(&g, &s, Kind::Create, "", None, &params).is_ok());
        assert!(ops::authorize(&Grants::default(), &s, Kind::Create, "", None, &params).is_err(), "без права");
        // Группа не из разрешённых, атрибут не из разрешённых, DN вне OU — отказ.
        let mut other = d.clone();
        other.groups.push("CN=Domain Admins,CN=Users,DC=corp,DC=local".into());
        let p = Params { create: Some(other), ..Default::default() };
        assert!(ops::authorize(&g, &s, Kind::Create, "", None, &p).is_err());
        let mut other = d.clone();
        other.attributes.insert("mobile".into(), "1".into());
        let p = Params { create: Some(other), ..Default::default() };
        assert!(ops::authorize(&g, &s, Kind::Create, "", None, &p).is_err());
        let mut other = d.clone();
        other.dn = "CN=x,OU=Admins,DC=corp,DC=local".into();
        let p = Params { create: Some(other), ..Default::default() };
        assert!(ops::authorize(&g, &s, Kind::Create, "", None, &p).is_err());
        let mut other = d;
        other.dn = "CN=x,OU=Deep,OU=New,OU=Staff,DC=corp,DC=local".into();
        let p = Params { create: Some(other), ..Default::default() };
        assert!(ops::authorize(&g, &s, Kind::Create, "", None, &p).is_err(), "DN — прямо в выбранной OU");
    }

    #[test]
    fn draft_rejects_bad_input() {
        let s = settings();
        let bad = |f: fn(&mut NewUserInput)| {
            let mut i = input();
            f(&mut i);
            i
        };
        let cases: Vec<NewUserInput> = vec![
            bad(|i| i.last_name = " ".into()),
            bad(|i| i.first_name = "И\nван".into()),
            bad(|i| i.ou = "CN=Users,DC=corp,DC=local".into()),
            bad(|i| i.ou = "OU=Other,DC=corp,DC=local".into()),
            bad(|i| i.ou = String::new()),
            bad(|i| i.upn_suffix = Some("evil.example.com".into())),
            bad(|i| i.login = Some("i.ivanov.".into())),
            bad(|i| i.login = Some("*)(cn=*".into())),
            bad(|i| i.groups = vec!["Бухгалтерия".into()]),
            bad(|i| {
                i.attributes.insert("mail".into(), "x@example.com".into());
            }),
            bad(|i| {
                i.attributes.insert("title".into(), "x".repeat(129));
            }),
        ];
        for (n, c) in cases.iter().enumerate() {
            assert!(draft(&s, "DC=corp,DC=local", c).is_err(), "случай {n}");
        }
        // Имя с запятой и плюсом — экранировано в DN, одна часть DN.
        let mut i = input();
        i.last_name = "Smith, Jr+".into();
        i.middle_name = String::new();
        let d = draft(&s, "DC=corp,DC=local", &i).unwrap();
        assert_eq!(d.dn, r"CN=Smith\, Jr\+ Иван,OU=New,OU=Staff,DC=corp,DC=local");
        assert_eq!(d.login, "i.smithjr");
        // Логин вручную — без перебора; суффикс — из разрешённых.
        let mut s2 = settings();
        s2.upn_suffixes = vec!["example.com".into()];
        let mut i = input();
        i.login = Some("ivanov".into());
        i.upn_suffix = Some("@Example.com".into());
        let d = draft(&s2, "DC=corp,DC=local", &i).unwrap();
        assert_eq!((d.login.as_str(), d.login_base.as_str(), d.upn.as_str()), ("ivanov", "", "ivanov@example.com"));
        assert_eq!(d.login_choices(), ["ivanov"]);
    }

    #[test]
    fn resume_starts_from_the_chosen_names() {
        let spec = CreateSpec {
            last_name: "Иванов".into(),
            first_name: "Иван".into(),
            login: "i.ivanov3".into(),
            login_base: "i.ivanov".into(),
            cn: "Иванов Иван 2".into(),
            ..Default::default()
        };
        assert_eq!(&spec.login_choices()[..2], ["i.ivanov3", "i.ivanov4"]);
        assert_eq!(&spec.cn_choices()[..2], ["Иванов Иван 2", "Иванов Иван 3"]);
    }

    #[test]
    fn failure_texts_tell_the_state() {
        let f = |stage, exists| CreateFailure { stage, exists, error: AdError::Ldap { rc: 19, text: "x".into() } };
        assert!(failure_message("i.ivanov", &f(Stage::Password, true)).contains("создана, но отключена"));
        assert!(failure_message("i.ivanov", &f(Stage::Enable, true)).contains("создана, но отключена"));
        assert!(failure_message("i.ivanov", &f(Stage::Groups, true)).contains("не добавлена в группы"));
        assert!(failure_message("i.ivanov", &f(Stage::Add, false)).contains("не создана"));
        let in_use = failure_message("i.ivanov", &f(Stage::Check, true));
        assert!(in_use.contains("Pult её не доводит") && !in_use.contains("Повторите"), "{in_use}");
        assert!(failure_message("i.ivanov", &f(Stage::Add, true)).contains("продолжится с места остановки"));
        // Диагностика контроллера в операцию не попадает — только код LDAP (целиком — в журнал и аудит).
        let diag = CreateFailure {
            stage: Stage::Add,
            exists: false,
            error: AdError::Ldap { rc: 53, text: "0000052D: SvcErr: DSID-031A12D2, dc01.corp.local".into() },
        };
        let m = failure_message("i.ivanov", &diag);
        assert!(m.contains("код LDAP 53") && !m.contains("DSID") && !m.contains("dc01"), "{m}");
    }

    #[test]
    fn groups_and_attributes_outside_settings_are_explained() {
        let s = settings();
        let d = draft(&s, "DC=corp,DC=local", &input()).unwrap();
        assert!(check_allowed(&s, &d).is_ok());
        let code = |spec: &CreateSpec| match check_allowed(&s, spec) {
            Err(ApiError::BadRequest { code, .. }) => code,
            other => panic!("{other:?}"),
        };
        let mut other = d.clone();
        other.groups.push("CN=Domain Admins,CN=Users,DC=corp,DC=local".into());
        assert_eq!(code(&other), "group_not_allowed");
        let mut other = d;
        other.attributes.insert("mobile".into(), "1".into());
        assert_eq!(code(&other), "attribute_not_allowed");
    }

    #[test]
    fn hidden_format_characters_are_rejected() {
        let s = settings();
        let cases: [fn(&mut NewUserInput); 3] = [
            |i: &mut NewUserInput| i.last_name = "Ива\u{202E}нов".into(),
            |i: &mut NewUserInput| i.first_name = "\u{200B}Иван".into(),
            |i: &mut NewUserInput| {
                i.attributes.insert("title".into(), "Бух\u{2066}галтер".into());
            },
        ];
        for f in cases {
            let mut i = input();
            f(&mut i);
            assert!(draft(&s, "DC=corp,DC=local", &i).is_err());
        }
    }
}
