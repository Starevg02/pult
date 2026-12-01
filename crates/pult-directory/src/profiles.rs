//! Профили учётки: «подразделение / должность → OU, группы, атрибуты, суффикс UPN». Выбор профиля в форме
//! «Создать учётку AD» подставляет значения; проверяются они при создании, как введённые вручную.

use crate::{perm, zones::DirectorySettings};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use pult_core::{
    ApiError, ApiResult, Core, CurrentUser,
    audit::{self, Entry, Source},
    settings,
};
use pult_people::domain;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AccountProfile {
    pub id: Uuid,
    pub name: String,
    pub department_id: Option<Uuid>,
    pub department_name: Option<String>,
    pub position_id: Option<Uuid>,
    pub position_name: Option<String>,
    /// OU для создания (из разрешённых); пусто — не подставляется.
    pub ou: String,
    pub groups: Vec<String>,
    pub attributes: BTreeMap<String, String>,
    pub upn_suffix: String,
    pub is_active: bool,
    pub sort: i32,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct AccountProfileInput {
    pub name: String,
    pub department_id: Option<Uuid>,
    pub position_id: Option<Uuid>,
    #[serde(default)]
    pub ou: String,
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
    #[serde(default)]
    pub upn_suffix: String,
    #[serde(default = "yes")]
    pub is_active: bool,
    #[serde(default)]
    pub sort: i32,
}

fn yes() -> bool {
    true
}

type Row = (
    Uuid,
    String,
    Option<Uuid>,
    Option<String>,
    Option<Uuid>,
    Option<String>,
    String,
    Vec<String>,
    Value,
    String,
    bool,
    i32,
);

const SELECT: &str =
    "SELECT p.id, p.name, p.department_id, d.name, p.position_id, s.name, p.ou, p.groups, p.attributes,
        p.upn_suffix, p.is_active, p.sort
   FROM directory_profiles p
   LEFT JOIN departments d ON d.id = p.department_id
   LEFT JOIN positions s ON s.id = p.position_id";

fn from_row(r: Row) -> AccountProfile {
    let (
        id,
        name,
        department_id,
        department_name,
        position_id,
        position_name,
        ou,
        groups,
        attrs,
        upn_suffix,
        is_active,
        sort,
    ) = r;
    let attributes = match attrs {
        Value::Object(m) => m.into_iter().filter_map(|(k, v)| Some((k, v.as_str()?.to_string()))).collect(),
        _ => BTreeMap::new(),
    };
    AccountProfile {
        id,
        name,
        department_id,
        department_name,
        position_id,
        position_name,
        ou,
        groups,
        attributes,
        upn_suffix,
        is_active,
        sort,
    }
}

async fn list(db: &sqlx::PgPool, active_only: bool) -> Result<Vec<AccountProfile>, sqlx::Error> {
    let filter = if active_only { " WHERE p.is_active" } else { "" };
    let rows: Vec<Row> = sqlx::query_as(&format!("{SELECT}{filter} ORDER BY p.sort, p.name")) // SAFE: константы
        .fetch_all(db)
        .await?;
    Ok(rows.into_iter().map(from_row).collect())
}

/// Активные профили — для формы создания.
pub(crate) async fn active(db: &sqlx::PgPool) -> Result<Vec<AccountProfile>, sqlx::Error> {
    list(db, true).await
}

/// Включённый профиль учётки по идентификатору (шаг сценария «Создать учётку по профилю»).
pub async fn active_by_id(db: &sqlx::PgPool, id: Uuid) -> Result<Option<AccountProfile>, sqlx::Error> {
    Ok(list(db, true).await?.into_iter().find(|p| p.id == id))
}

/// Включённые профили — для редактора сценариев.
pub async fn active_list(db: &sqlx::PgPool) -> Result<Vec<AccountProfile>, sqlx::Error> {
    list(db, true).await
}

fn bad(m: impl Into<String>) -> ApiError {
    ApiError::bad_request("invalid_profile", m)
}

/// Проверить и привести к виду для записи: OU и группы — из разрешённых, атрибуты — из разрешённых для правки,
/// суффикс — из разрешённых.
async fn check(core: &Core, mut b: AccountProfileInput) -> ApiResult<AccountProfileInput> {
    let s: DirectorySettings = settings::load(&core.db).await?;
    b.name = b.name.trim().to_string();
    if b.name.is_empty() || b.name.chars().count() > 200 {
        return Err(bad("Название профиля — от 1 до 200 символов."));
    }
    b.ou = b.ou.trim().to_string();
    if !b.ou.is_empty() && !s.create_allowed(&b.ou) {
        return Err(bad("Эта OU не из разрешённых для создания учёток (или это встроенный контейнер)."));
    }
    let mut groups: Vec<String> = Vec::new();
    for g in &b.groups {
        let g = g.trim();
        if g.is_empty() || groups.iter().any(|x| pult_ad::dn::same_dn(x, g)) {
            continue;
        }
        if !s.group_allowed(g) {
            return Err(bad(format!("Группа не из разрешённых: {g}")));
        }
        groups.push(g.to_string());
    }
    b.groups = groups;
    let mut attributes = BTreeMap::new();
    for (k, v) in &b.attributes {
        let v = v.trim();
        if v.is_empty() {
            continue;
        }
        let Some((attr, max)) = pult_ad::write::editable_attr(k) else {
            return Err(bad(format!("Атрибут {k} нельзя править через Pult.")));
        };
        if !s.attribute_allowed(attr) || matches!(attr, "givenName" | "sn" | "displayName") {
            return Err(bad(format!("Атрибут {attr} не из разрешённых для профиля.")));
        }
        if v.chars().any(char::is_control) || v.chars().count() > max {
            return Err(bad(format!("{attr}: недопустимое значение.")));
        }
        attributes.insert(attr.to_string(), v.to_string());
    }
    b.attributes = attributes;
    b.upn_suffix = b.upn_suffix.trim().trim_start_matches('@').to_lowercase();
    if !b.upn_suffix.is_empty() {
        let base = domain::current(&core.db).await?.map(|d| d.base_dn).unwrap_or_default();
        if !s.upn_choices(&base).contains(&b.upn_suffix) {
            return Err(bad("Суффикс UPN не из разрешённых."));
        }
    }
    Ok(b)
}

fn conflict(e: sqlx::Error) -> ApiError {
    match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => {
            ApiError::bad_request("duplicate", "Профиль с таким названием уже есть.")
        }
        _ => e.into(),
    }
}

async fn save(core: &Core, id: Option<Uuid>, b: &AccountProfileInput) -> ApiResult<Option<Uuid>> {
    let attrs = json!(b.attributes);
    let q = match id {
        None => sqlx::query_scalar(
            "INSERT INTO directory_profiles (id, name, department_id, position_id, ou, groups, attributes, upn_suffix,
                                             is_active, sort)
             VALUES (coalesce($1, uuid_v7()), $2, $3, $4, $5, $6, $7, $8, $9, $10) RETURNING id",
        ),
        Some(_) => sqlx::query_scalar(
            "UPDATE directory_profiles SET name = $2, department_id = $3, position_id = $4, ou = $5, groups = $6,
                    attributes = $7, upn_suffix = $8, is_active = $9, sort = $10 WHERE id = $1 RETURNING id",
        ),
    };
    q.bind(id)
        .bind(&b.name)
        .bind(b.department_id)
        .bind(b.position_id)
        .bind(&b.ou)
        .bind(&b.groups)
        .bind(&attrs)
        .bind(&b.upn_suffix)
        .bind(b.is_active)
        .bind(b.sort)
        .fetch_optional(&core.db)
        .await
        .map_err(conflict)
}

async fn rec(core: &Core, user: &CurrentUser, action: &'static str, id: Uuid, details: Value) -> ApiResult<()> {
    audit::record(
        &core.db,
        &user.actor,
        Entry::new(action, Source::Portal).object("directory_profile", id).details(details),
    )
    .await?;
    Ok(())
}

/// Профили учётки (все, и неактивные).
#[utoipa::path(get, path = "/api/admin/directory/profiles", tag = "directory",
    responses((status = 200, body = Vec<AccountProfile>)))]
pub(crate) async fn list_profiles(State(core): State<Core>, user: CurrentUser) -> ApiResult<Json<Vec<AccountProfile>>> {
    user.require(&perm::MANAGE)?;
    Ok(Json(list(&core.db, false).await?))
}

#[utoipa::path(post, path = "/api/admin/directory/profiles", tag = "directory", request_body = AccountProfileInput,
    responses((status = 201, body = Object)))]
pub(crate) async fn create_profile(
    State(core): State<Core>,
    user: CurrentUser,
    Json(b): Json<AccountProfileInput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    user.require(&perm::MANAGE)?;
    let b = check(&core, b).await?;
    let id = save(&core, None, &b).await?.ok_or_else(|| ApiError::internal("профиль не создан"))?;
    rec(&core, &user, "directory.profile.create", id, json!({"name": b.name, "ou": b.ou, "groups": b.groups})).await?;
    Ok((StatusCode::CREATED, Json(json!({"id": id}))))
}

#[utoipa::path(put, path = "/api/admin/directory/profiles/{id}", tag = "directory", params(("id" = Uuid, Path)),
    request_body = AccountProfileInput, responses((status = 204)))]
pub(crate) async fn update_profile(
    State(core): State<Core>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
    Json(b): Json<AccountProfileInput>,
) -> ApiResult<StatusCode> {
    user.require(&perm::MANAGE)?;
    let b = check(&core, b).await?;
    if save(&core, Some(id), &b).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    rec(&core, &user, "directory.profile.update", id, json!({"name": b.name, "ou": b.ou, "groups": b.groups})).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(delete, path = "/api/admin/directory/profiles/{id}", tag = "directory", params(("id" = Uuid, Path)),
    responses((status = 204)))]
pub(crate) async fn delete_profile(
    State(core): State<Core>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    user.require(&perm::MANAGE)?;
    let n =
        sqlx::query("DELETE FROM directory_profiles WHERE id = $1").bind(id).execute(&core.db).await?.rows_affected();
    if n == 0 {
        return Err(ApiError::NotFound);
    }
    rec(&core, &user, "directory.profile.delete", id, Value::Null).await?;
    Ok(StatusCode::NO_CONTENT)
}
