//! Зеркало групп AD (`ad_groups`, `ad_group_members`) и страница «Группы AD»: список, группа, участники,
//! выбор владельца. Читается учёткой чтения и только в области каталога: группы OU групп и явно разрешённые.
//! Список перечитывается из AD при открытии, если зеркало пустое или устарело, и кнопкой «Обновить из AD»;
//! группа с участниками — при открытии, не чаще раза в минуту; после операций — точечно. Состав
//! привилегированных групп и групп во встроенных контейнерах не читается и не хранится.

use crate::{
    group_ops::{GroupCategory, GroupScope, kind_of},
    ops::{self, OperationView},
    perm,
    zones::DirectorySettings,
};
pub use pult_ad::dn::key as dn_key;
use pult_ad::{AdError, DcPool, GroupState};
use pult_core::{ApiError, ApiResult, Core, CurrentUser, settings};
use pult_people::domain;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

/// Список групп перечитывается сам, если зеркалу больше стольких секунд.
const AUTO_REFRESH_SECS: f64 = 600.0;
/// «Обновить из AD» — не чаще раза в столько секунд.
const MANUAL_REFRESH_SECS: f64 = 30.0;
/// Группа с участниками перечитывается из AD не чаще раза в столько секунд (опрос карточки во время операции
/// берёт зеркало).
const VIEW_FRESH_SECS: f64 = 60.0;
/// Больше стольких прямых участников — состав не читается и не хранится.
pub(crate) const MEMBERS_LIMIT: usize = 5000;

/// Ответ клиенту, когда подробности ошибки AD ему не положены.
pub(crate) const AD_FAILED: &str =
    "Контроллер домена недоступен или отклонил запрос. Подробности — в журнале сервера, обратитесь к администратору.";

/// Ошибка AD для ответа: подробности (имена контроллеров, диагностика AD) — только администратору каталога
/// (`directory.manage`), остальным — общий текст; в журнал сервера — всегда целиком.
pub(crate) fn ad_error(who: &CurrentUser, e: AdError) -> ApiError {
    tracing::warn!(error = %e, user = %who.user_id, "каталог: ошибка AD");
    let message = if who.grants.has(&perm::MANAGE) { e.to_string() } else { AD_FAILED.to_string() };
    ApiError::Unavailable { code: "ad_unavailable", message }
}

fn out_of_scope() -> ApiError {
    ApiError::Refused {
        code: "group_out_of_scope",
        message: "Группа вне области каталога: её нет в «OU для групп» и среди разрешённых групп.".into(),
    }
}

/// Записать группу в зеркало. `full` — группа прочитана целиком (вложенность проверена, состав запрошен):
/// тогда участники заменяются прочитанными (или убираются, если состав не прочитан — слишком большой).
/// Состав привилегированной группы не хранится никогда.
pub(crate) async fn upsert(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    domain: Uuid,
    g: &GroupState,
    full: bool,
) -> Result<Uuid, sqlx::Error> {
    let keep = full && g.members_read && !g.privileged;
    let count = keep.then(|| i32::try_from(g.members.len()).unwrap_or(i32::MAX));
    let reset = full || g.privileged;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO ad_groups (domain_id, object_guid, dn, dn_key, cn, sam_account_name, group_type, description,
                                managed_by, object_sid, privileged, member_count, is_missing, members_read_at, synced_at)
         VALUES ($1, $2::uuid, $3, $13, $4, $5, $6, $7, $8, $9, $10, $11, false, CASE WHEN $12 THEN now() END, now())
         ON CONFLICT (object_guid) DO UPDATE SET domain_id = EXCLUDED.domain_id, dn = EXCLUDED.dn,
                dn_key = EXCLUDED.dn_key, cn = EXCLUDED.cn, sam_account_name = EXCLUDED.sam_account_name,
                group_type = EXCLUDED.group_type, description = EXCLUDED.description,
                managed_by = EXCLUDED.managed_by, object_sid = coalesce(EXCLUDED.object_sid, ad_groups.object_sid),
                -- Вложенность проверяется только при чтении группы целиком: список её не сбрасывает.
                privileged = CASE WHEN $12 THEN EXCLUDED.privileged ELSE EXCLUDED.privileged OR ad_groups.privileged END,
                member_count = CASE WHEN $14 THEN EXCLUDED.member_count ELSE ad_groups.member_count END,
                is_missing = false,
                members_read_at = CASE WHEN $12 THEN now() ELSE ad_groups.members_read_at END, synced_at = now()
         RETURNING id",
    )
    .bind(domain)
    .bind(&g.guid)
    .bind(&g.dn)
    .bind(&g.cn)
    .bind(&g.sam)
    .bind(g.group_type)
    .bind(&g.description)
    .bind(&g.managed_by)
    .bind(&g.sid)
    .bind(g.privileged)
    .bind(count)
    .bind(full)
    .bind(dn_key(&g.dn))
    .bind(reset)
    .fetch_one(&mut **tx)
    .await?;
    if reset {
        sqlx::query("DELETE FROM ad_group_members WHERE group_id = $1").bind(id).execute(&mut **tx).await?;
    }
    if keep {
        let mut seen = HashSet::new();
        let dns: Vec<&str> = g.members.iter().map(String::as_str).filter(|d| seen.insert(d.to_lowercase())).collect();
        sqlx::query("INSERT INTO ad_group_members (group_id, dn) SELECT $1, unnest($2::text[]) ON CONFLICT DO NOTHING")
            .bind(id)
            .bind(&dns)
            .execute(&mut **tx)
            .await?;
    }
    Ok(id)
}

/// Группа удалена в AD: в зеркале — «нет в AD», без участников. Ответ — её запись в зеркале.
pub(crate) async fn mark_deleted(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    guid: &str,
) -> Result<Option<Uuid>, sqlx::Error> {
    let id: Option<Uuid> = sqlx::query_scalar(
        "UPDATE ad_groups SET is_missing = true, member_count = 0, synced_at = now()
          WHERE object_guid = $1::uuid RETURNING id",
    )
    .bind(guid)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(id) = id {
        sqlx::query("DELETE FROM ad_group_members WHERE group_id = $1").bind(id).execute(&mut **tx).await?;
    }
    Ok(id)
}

/// Участник добавлен в группу или убран из неё (операция каталога выполнена): зеркало — сразу.
/// Состав, которого зеркало не хранит (не читался, привилегированная группа), не трогается.
pub(crate) async fn member_changed(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    group_dn: &str,
    member_dn: &str,
    added: bool,
) -> Result<(), sqlx::Error> {
    let q = if added {
        "INSERT INTO ad_group_members (group_id, dn)
         SELECT id, $2 FROM ad_groups
          WHERE dn_key = $1 AND NOT is_missing AND NOT privileged AND members_read_at IS NOT NULL
                AND member_count IS NOT NULL
         ON CONFLICT DO NOTHING"
    } else {
        "DELETE FROM ad_group_members m USING ad_groups g
          WHERE g.id = m.group_id AND g.dn_key = $1 AND lower(m.dn) = lower($2)"
    };
    let key = dn_key(group_dn);
    sqlx::query(q).bind(&key).bind(member_dn).execute(&mut **tx).await?;
    sqlx::query(
        "UPDATE ad_groups g SET member_count = (SELECT count(*) FROM ad_group_members m WHERE m.group_id = g.id)
          WHERE g.dn_key = $1 AND g.members_read_at IS NOT NULL AND g.member_count IS NOT NULL",
    )
    .bind(&key)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Сколько участников у группы в зеркале (по `objectGUID`).
pub(crate) async fn mirror_member_count(db: &sqlx::PgPool, guid: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT count(*) FROM ad_group_members m JOIN ad_groups g ON g.id = m.group_id
          WHERE g.object_guid = $1::uuid AND NOT g.is_missing",
    )
    .bind(guid)
    .fetch_one(db)
    .await
}

/// Группы OU групп из зеркала (не привилегированные): в них можно добавлять учётки.
pub(crate) async fn zone_groups(db: &sqlx::PgPool, s: &DirectorySettings) -> Result<Vec<String>, sqlx::Error> {
    if s.group_ous.is_empty() {
        return Ok(Vec::new());
    }
    let dns: Vec<String> =
        sqlx::query_scalar("SELECT dn FROM ad_groups WHERE NOT is_missing AND NOT privileged ORDER BY lower(cn)")
            .fetch_all(db)
            .await?;
    Ok(dns.into_iter().filter(|d| s.in_group_ou(d)).collect())
}

/// Прямые участники группы: для сверки доступа.
pub enum Membership {
    Direct(Vec<String>),
    /// Не прочитано: `unavailable` (нет связи с доменом), `not_found`, `privileged`, `too_many`, `error`.
    Unchecked(&'static str),
}

/// Чтение групп без человека (фоновая задача): любая группа, только чтение.
pub struct GroupReader(DcPool);

impl GroupReader {
    pub async fn new(core: &Core) -> ApiResult<Self> {
        let Some(dom) = domain::current(&core.db).await? else {
            return Err(ApiError::bad_request("ad_not_configured", "Домен AD не настроен."));
        };
        DcPool::new(dom.to_config(core)?).map(Self).map_err(ApiError::internal)
    }

    pub async fn members(&self, dn: &str) -> Membership {
        match self.0.group_state(dn, Some(MEMBERS_LIMIT)).await {
            Ok(None) => Membership::Unchecked("not_found"),
            Ok(Some(g)) if g.privileged => Membership::Unchecked("privileged"),
            Ok(Some(g)) if !g.members_read => Membership::Unchecked("too_many"),
            Ok(Some(g)) => Membership::Direct(g.members),
            Err(e) => {
                tracing::warn!(group = dn, error = %e, "участники группы не прочитаны");
                Membership::Unchecked(if matches!(e, AdError::Unavailable(_)) { "unavailable" } else { "error" })
            }
        }
    }
}

/// Пул контроллеров с учёткой чтения и домен.
async fn reader(core: &Core, who: &CurrentUser) -> ApiResult<(DcPool, Uuid)> {
    let Some(dom) = domain::current(&core.db).await? else {
        return Err(ApiError::bad_request("ad_not_configured", "Домен AD не настроен."));
    };
    let pool = DcPool::new(dom.to_config(core)?).map_err(|e| ad_error(who, e))?;
    Ok((pool, dom.id))
}

/// Перечитать из AD группы области (OU групп и явно разрешённые) — не чаще раза в `min_age` секунд на домен.
/// Удалённые в AD — «нет в AD»; переименованные и перенесённые находятся по `objectGUID` под новым DN (ушли
/// из области — «нет в AD»); записи вне области (настройки сменились) из зеркала убираются вместе с
/// участниками. Ответ — перечитано ли (`false` — рано, зеркало свежее).
pub async fn refresh(core: &Core, who: &CurrentUser, s: &DirectorySettings, min_age: f64) -> ApiResult<bool> {
    let (pool, domain) = reader(core, who).await?;
    let claimed: Option<Uuid> = sqlx::query_scalar(
        "UPDATE ad_domains SET groups_synced_at = now()
          WHERE id = $1 AND (groups_synced_at IS NULL OR groups_synced_at <= now() - make_interval(secs => $2))
         RETURNING id",
    )
    .bind(domain)
    .bind(min_age)
    .fetch_optional(&core.db)
    .await?;
    if claimed.is_none() {
        return Ok(false);
    }
    let found = if s.group_ous.is_empty() && s.groups.is_empty() {
        Vec::new()
    } else {
        pool.groups_in(&s.group_ous, &s.groups, 500).await.map_err(|e| ad_error(who, e))?
    };
    let mut tx = core.db.begin().await?;
    let mut seen = HashSet::new();
    for g in found.iter().filter(|g| s.group_visible(&g.dn)) {
        upsert(&mut tx, domain, g, false).await?;
        seen.insert(g.guid.to_lowercase());
    }
    let rows: Vec<(Uuid, String, String, bool)> =
        sqlx::query_as("SELECT id, object_guid::text, dn, is_missing FROM ad_groups").fetch_all(&mut *tx).await?;
    for (id, guid, dn, missing) in rows {
        if !s.group_visible(&dn) {
            sqlx::query("DELETE FROM ad_groups WHERE id = $1").bind(id).execute(&mut *tx).await?;
        } else if !missing && !seen.contains(&guid.to_lowercase()) {
            sqlx::query("UPDATE ad_groups SET is_missing = true, member_count = NULL WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM ad_group_members WHERE group_id = $1").bind(id).execute(&mut *tx).await?;
        }
    }
    tx.commit().await?;
    Ok(true)
}

/// Группа в списке.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct GroupItem {
    pub id: Uuid,
    pub dn: String,
    pub cn: String,
    pub sam: String,
    pub category: GroupCategory,
    pub scope: GroupScope,
    pub description: String,
    pub managed_by: String,
    /// Привилегированная: Pult её не меняет и состав не показывает.
    pub privileged: bool,
    /// Прямых участников; `None` — состав не читался или не хранится.
    pub member_count: Option<i32>,
    /// Внутри OU групп: можно изменить и удалить (с правом).
    pub in_group_ou: bool,
    /// Состав можно смотреть и менять (группа из разрешённых, не во встроенном контейнере, не привилегированная).
    pub allowed: bool,
}

#[derive(sqlx::FromRow)]
struct GroupRow {
    id: Uuid,
    dn: String,
    cn: String,
    sam_account_name: String,
    group_type: i64,
    description: String,
    managed_by: String,
    privileged: bool,
    member_count: Option<i32>,
    object_sid: Option<String>,
    members_read: bool,
}

impl GroupRow {
    fn item(self, s: &DirectorySettings) -> GroupItem {
        let (category, scope) = kind_of(self.group_type);
        let allowed = !self.privileged && s.group_allowed(&self.dn);
        GroupItem {
            in_group_ou: s.in_group_ou(&self.dn),
            allowed,
            id: self.id,
            dn: self.dn,
            cn: self.cn,
            sam: self.sam_account_name,
            category,
            scope,
            description: self.description,
            managed_by: self.managed_by,
            privileged: self.privileged,
            member_count: if allowed { self.member_count } else { None },
        }
    }
}

const GROUP_COLS: &str = "id, dn, cn, sam_account_name, group_type, description, managed_by, privileged, member_count,
     object_sid, members_read_at IS NOT NULL AS members_read";

/// Условие «группа в области» для SQL: `$2` — ключи явно разрешённых групп, `$3` — ключи OU групп
/// ([`DirectorySettings::group_scope_keys`]). Встроенные контейнеры отсекаются ещё и в Rust.
const SCOPE_SQL: &str = "(dn_key = ANY($2::text[]) OR EXISTS (SELECT 1 FROM unnest($3::text[]) o
         WHERE length(dn_key) > length(o) + 1 AND right(dn_key, length(o) + 1) = chr(31) || o))";

#[derive(Debug, Deserialize, IntoParams)]
pub struct GroupsQuery {
    /// Поиск по имени, sAMAccountName, описанию.
    pub q: Option<String>,
}

pub async fn list(core: &Core, who: &CurrentUser, q: &GroupsQuery) -> ApiResult<Vec<GroupItem>> {
    who.require(&perm::VIEW)?;
    let s: DirectorySettings = settings::load(&core.db).await?;
    if s.group_ous.is_empty() && s.groups.is_empty() {
        return Ok(Vec::new());
    }
    // Зеркало пустое или устарело — перечитать (не чаще раза в 10 минут); AD недоступен — показать, что есть.
    if let Err(e) = refresh(core, who, &s, AUTO_REFRESH_SECS).await {
        tracing::warn!(error = %e, "группы AD: зеркало не обновлено");
    }
    let (keys, ous) = s.group_scope_keys();
    let q = q.q.as_deref().map(str::trim).unwrap_or_default();
    let rows: Vec<GroupRow> = sqlx::query_as(&format!(
        "SELECT {GROUP_COLS} FROM ad_groups
          WHERE NOT is_missing AND {SCOPE_SQL}
            AND ($1 = '' OR strpos(lower(cn), lower($1)) > 0
                OR strpos(lower(sam_account_name), lower($1)) > 0 OR strpos(lower(description), lower($1)) > 0)
          ORDER BY lower(cn) LIMIT 1000" // SAFE: константы GROUP_COLS, SCOPE_SQL
    ))
    .bind(q)
    .bind(&keys)
    .bind(&ous)
    .fetch_all(&core.db)
    .await?;
    Ok(rows.into_iter().filter(|r| s.group_visible(&r.dn)).map(|r| r.item(&s)).collect())
}

/// Ответ «Обновить из AD».
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct GroupsRefreshed {
    /// `false` — список обновляли только что, AD не читался.
    pub refreshed: bool,
}

/// «Обновить из AD»: только с правом управлять группами или каталогом, не чаще раза в 30 секунд.
pub async fn refresh_now(core: &Core, who: &CurrentUser) -> ApiResult<GroupsRefreshed> {
    if !who.grants.has(&perm::GROUP_MANAGE) && !who.grants.has(&perm::MANAGE) {
        return Err(ApiError::Forbidden);
    }
    let s: DirectorySettings = settings::load(&core.db).await?;
    Ok(GroupsRefreshed { refreshed: refresh(core, who, &s, MANUAL_REFRESH_SECS).await? })
}

/// Группа: сведения, права текущего пользователя и операции над ней.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct GroupView {
    #[serde(flatten)]
    pub group: GroupItem,
    pub sid: Option<String>,
    /// Имя владельца (учётка или группа из зеркала).
    pub managed_by_name: Option<String>,
    /// Можно изменить и удалить: право `directory.group.manage`, группа внутри OU групп, не привилегированная.
    pub can_manage: bool,
    pub can_add_member: bool,
    pub can_remove_member: bool,
    /// Состав не показывается: в группе больше 5000 прямых участников.
    pub members_too_many: bool,
    /// Последние операции над группой (создание, изменение, удаление, состав).
    pub operations: Vec<OperationView>,
}

/// Группа: из зеркала, если оно свежее (минута), иначе — из AD (с участниками, если их можно показывать) с
/// обновлением зеркала. Только группы области.
pub async fn view(core: &Core, who: &CurrentUser, dn: &str) -> ApiResult<GroupView> {
    who.require(&perm::VIEW)?;
    let dn = dn.trim();
    if !crate::zones::is_dn(dn) {
        return Err(ApiError::bad_request("invalid_operation", "Укажите группу."));
    }
    let s: DirectorySettings = settings::load(&core.db).await?;
    if !s.group_visible(dn) {
        return Err(out_of_scope());
    }
    // Состав — только у групп из разрешённых (не во встроенных контейнерах).
    let wanted = s.group_allowed(dn);
    let cached: Option<(Uuid, bool)> = sqlx::query_as(
        "SELECT id, coalesce(synced_at > now() - make_interval(secs => $2)
                    AND (NOT $3 OR privileged OR members_read_at > now() - make_interval(secs => $2)), false)
           FROM ad_groups WHERE dn_key = $1 AND NOT is_missing LIMIT 1",
    )
    .bind(dn_key(dn))
    .bind(VIEW_FRESH_SECS)
    .bind(wanted)
    .fetch_optional(&core.db)
    .await?;
    let id = match cached {
        Some((id, true)) => id,
        _ => {
            let (pool, domain) = reader(core, who).await?;
            let read = pool.group_state(dn, wanted.then_some(MEMBERS_LIMIT)).await.map_err(|e| ad_error(who, e))?;
            let Some(g) = read else {
                sqlx::query("UPDATE ad_groups SET is_missing = true WHERE dn_key = $1")
                    .bind(dn_key(dn))
                    .execute(&core.db)
                    .await?;
                return Err(ApiError::bad_request("no_group", "Группы нет в AD."));
            };
            if g.guid.is_empty() {
                return Err(ApiError::bad_request("no_group", "У группы не прочитан objectGUID."));
            }
            let mut tx = core.db.begin().await?;
            let id = upsert(&mut tx, domain, &g, wanted).await?;
            tx.commit().await?;
            id
        }
    };
    let row: GroupRow = sqlx::query_as(&format!("SELECT {GROUP_COLS} FROM ad_groups WHERE id = $1")) // SAFE: константа GROUP_COLS
        .bind(id)
        .fetch_one(&core.db)
        .await?;
    let managed_by_name: Option<String> = if row.managed_by.is_empty() {
        None
    } else {
        sqlx::query_scalar(
            "SELECT coalesce(display_name, sam_account_name) FROM ad_accounts WHERE lower(dn) = lower($1)
             UNION ALL SELECT cn FROM ad_groups WHERE dn_key = $2 LIMIT 1",
        )
        .bind(&row.managed_by)
        .bind(dn_key(&row.managed_by))
        .fetch_optional(&core.db)
        .await?
    };
    let operations: Vec<OperationView> = sqlx::query_as(&format!(
        "{} WHERE (o.kind IN ('group.create', 'group.update', 'group.delete') AND lower(o.target_dn) = lower($1))
              OR lower(o.group_dn) = lower($1)
          ORDER BY o.created_at DESC LIMIT 20", // SAFE: константа VIEW_SQL
        ops::VIEW_SQL
    ))
    .bind(&row.dn)
    .fetch_all(&core.db)
    .await?;
    let sid = row.object_sid.clone();
    let too_many = row.members_read && row.member_count.is_none();
    let item = row.item(&s);
    Ok(GroupView {
        can_manage: who.grants.has(&perm::GROUP_MANAGE) && item.in_group_ou && !item.privileged,
        can_add_member: who.grants.has(&perm::ADD_MEMBER) && item.allowed,
        can_remove_member: who.grants.has(&perm::REMOVE_MEMBER) && item.allowed,
        members_too_many: item.allowed && too_many,
        group: item,
        sid,
        managed_by_name,
        operations: operations.into_iter().map(OperationView::localized).collect(),
    })
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct MembersQuery {
    pub dn: String,
    pub q: Option<String>,
    #[serde(default)]
    pub offset: i64,
    pub limit: Option<i64>,
}

/// Участник группы.
#[derive(Debug, Clone, Serialize, ToSchema, sqlx::FromRow)]
pub struct MemberItem {
    pub dn: String,
    pub name: String,
    /// `user`, `group` или `other` (объект не из зеркала: компьютер, учётка вне фильтра синхронизации…).
    pub kind: String,
    pub login: Option<String>,
    pub account_id: Option<Uuid>,
    pub person_id: Option<Uuid>,
    pub enabled: Option<bool>,
    /// Учётка из разрешённых OU: её можно убрать из группы через Pult.
    #[sqlx(skip)]
    pub in_zone: bool,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MembersPage {
    pub total: i64,
    pub items: Vec<MemberItem>,
}

/// Значение первого RDN без экранирования — имя объекта, которого нет в зеркале.
fn rdn_name(dn: &str) -> String {
    let first = pult_ad::dn::parts(dn).into_iter().next().unwrap_or_default();
    let raw = dn.split_once('=').map(|(_, v)| v).unwrap_or(dn);
    let mut out = String::new();
    let mut esc = false;
    for c in raw.chars() {
        match c {
            _ if esc => {
                out.push(c);
                esc = false;
            }
            '\\' => esc = true,
            ',' => break,
            _ => out.push(c),
        }
    }
    if out.is_empty() { first } else { out }
}

const MEMBERS_FROM: &str = "FROM ad_group_members m
   LEFT JOIN ad_accounts a ON lower(a.dn) = lower(m.dn) AND NOT a.is_missing
   LEFT JOIN LATERAL (SELECT id, last_name, first_name, middle_name FROM persons WHERE ad_account_id = a.id LIMIT 1) p ON true
   LEFT JOIN ad_groups g ON lower(g.dn) = lower(m.dn) AND NOT g.is_missing
  WHERE m.group_id = $1 AND ($2 = '' OR strpos(lower(m.dn), lower($2)) > 0
        OR strpos(lower(coalesce(a.sam_account_name, '')), lower($2)) > 0
        OR strpos(lower(coalesce(a.display_name, '')), lower($2)) > 0
        OR strpos(lower(concat_ws(' ', p.last_name, p.first_name, p.middle_name)), lower($2)) > 0)";

/// Участники группы из зеркала: поиск и постраничный вывод. Группа вне области — отказ; привилегированная или
/// во встроенном контейнере — пусто.
pub async fn members(core: &Core, who: &CurrentUser, q: &MembersQuery) -> ApiResult<MembersPage> {
    who.require(&perm::VIEW)?;
    let s: DirectorySettings = settings::load(&core.db).await?;
    let dn = q.dn.trim();
    if !s.group_visible(dn) {
        return Err(out_of_scope());
    }
    let empty = MembersPage { total: 0, items: Vec::new() };
    if !s.group_allowed(dn) {
        return Ok(empty);
    }
    let Some(group): Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM ad_groups WHERE dn_key = $1 AND NOT is_missing AND NOT privileged LIMIT 1")
            .bind(dn_key(dn))
            .fetch_optional(&core.db)
            .await?
    else {
        return Ok(empty);
    };
    let search = q.q.as_deref().map(str::trim).unwrap_or_default();
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let offset = q.offset.max(0);
    let total: i64 = sqlx::query_scalar(&format!("SELECT count(*) {MEMBERS_FROM}")) // SAFE: константа MEMBERS_FROM
        .bind(group)
        .bind(search)
        .fetch_one(&core.db)
        .await?;
    let mut items: Vec<MemberItem> = sqlx::query_as(&format!(
        "SELECT m.dn,
                coalesce(nullif(trim(concat_ws(' ', p.last_name, p.first_name, p.middle_name)), ''), a.display_name,
                         a.sam_account_name, g.cn, '') AS name,
                CASE WHEN a.id IS NOT NULL THEN 'user' WHEN g.id IS NOT NULL THEN 'group' ELSE 'other' END AS kind,
                a.sam_account_name AS login, a.id AS account_id, p.id AS person_id, a.is_enabled AS enabled
         {MEMBERS_FROM}
         ORDER BY (a.id IS NULL), lower(coalesce(nullif(trim(concat_ws(' ', p.last_name, p.first_name)), ''),
                  a.display_name, g.cn, m.dn)), m.dn
         LIMIT $3 OFFSET $4" // SAFE: константа MEMBERS_FROM
    ))
    .bind(group)
    .bind(search)
    .bind(limit)
    .bind(offset)
    .fetch_all(&core.db)
    .await?;
    for m in &mut items {
        if m.name.is_empty() {
            m.name = rdn_name(&m.dn);
        }
        m.in_zone = m.account_id.is_some() && s.user_allowed(&m.dn);
    }
    Ok(MembersPage { total, items })
}

/// Учётка или группа — для выбора владельца группы.
#[derive(Debug, Clone, Serialize, ToSchema, sqlx::FromRow)]
pub struct Principal {
    pub dn: String,
    pub name: String,
    /// `user` или `group`.
    pub kind: String,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct PrincipalsQuery {
    pub q: String,
}

pub async fn principals(core: &Core, who: &CurrentUser, q: &str) -> ApiResult<Vec<Principal>> {
    who.require(&perm::VIEW)?;
    let q = q.trim();
    if q.chars().count() < 2 {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_as(
        "(SELECT dn, coalesce(display_name, sam_account_name) || ' (' || sam_account_name || ')' AS name, 'user' AS kind
            FROM ad_accounts
           WHERE NOT is_missing AND (strpos(lower(sam_account_name), lower($1)) > 0
                 OR strpos(lower(coalesce(display_name, '')), lower($1)) > 0)
           ORDER BY lower(coalesce(display_name, sam_account_name)) LIMIT 15)
         UNION ALL
         (SELECT dn, cn AS name, 'group' AS kind FROM ad_groups
           WHERE NOT is_missing AND NOT privileged
             AND (strpos(lower(cn), lower($1)) > 0 OR strpos(lower(sam_account_name), lower($1)) > 0)
           ORDER BY lower(cn) LIMIT 10)",
    )
    .bind(q)
    .fetch_all(&core.db)
    .await?)
}

pub mod api {
    //! HTTP: список групп, обновление из AD, группа, участники, выбор владельца.

    use super::*;
    use axum::{
        Json,
        extract::{Query, State},
    };

    #[utoipa::path(get, path = "/api/directory/groups", tag = "directory", params(GroupsQuery),
        responses((status = 200, body = Vec<GroupItem>)))]
    pub(crate) async fn ad_list_groups(
        State(core): State<Core>,
        user: CurrentUser,
        Query(q): Query<GroupsQuery>,
    ) -> ApiResult<Json<Vec<GroupItem>>> {
        Ok(Json(list(&core, &user, &q).await?))
    }

    /// Перечитать список групп из AD (право управлять группами или каталогом; не чаще раза в 30 секунд).
    #[utoipa::path(post, path = "/api/directory/groups/refresh", tag = "directory",
        responses((status = 200, body = GroupsRefreshed)))]
    pub(crate) async fn ad_refresh_groups(
        State(core): State<Core>,
        user: CurrentUser,
    ) -> ApiResult<Json<GroupsRefreshed>> {
        Ok(Json(refresh_now(&core, &user).await?))
    }

    #[derive(Debug, Deserialize, IntoParams)]
    pub struct GroupQuery {
        pub dn: String,
    }

    /// Группа области: из зеркала или из AD (не чаще раза в минуту), с сохранением в зеркало.
    #[utoipa::path(get, path = "/api/directory/groups/one", tag = "directory", params(GroupQuery),
        responses((status = 200, body = GroupView)))]
    pub(crate) async fn ad_get_group(
        State(core): State<Core>,
        user: CurrentUser,
        Query(q): Query<GroupQuery>,
    ) -> ApiResult<Json<GroupView>> {
        Ok(Json(view(&core, &user, &q.dn).await?))
    }

    #[utoipa::path(get, path = "/api/directory/groups/members", tag = "directory", params(MembersQuery),
        responses((status = 200, body = MembersPage)))]
    pub(crate) async fn ad_group_members(
        State(core): State<Core>,
        user: CurrentUser,
        Query(q): Query<MembersQuery>,
    ) -> ApiResult<Json<MembersPage>> {
        Ok(Json(members(&core, &user, &q).await?))
    }

    #[utoipa::path(get, path = "/api/directory/principals", tag = "directory", params(PrincipalsQuery),
        responses((status = 200, body = Vec<Principal>)))]
    pub(crate) async fn list_principals(
        State(core): State<Core>,
        user: CurrentUser,
        Query(q): Query<PrincipalsQuery>,
    ) -> ApiResult<Json<Vec<Principal>>> {
        Ok(Json(principals(&core, &user, &q.q).await?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_dn() {
        assert_eq!(rdn_name(r"CN=Smith\, John,OU=Users,DC=x"), "Smith, John");
        assert_eq!(rdn_name("CN=PC-01,OU=Computers,DC=x"), "PC-01");
    }
}
