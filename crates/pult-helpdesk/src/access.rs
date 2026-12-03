//! Запросы доступа и действия каталога AD из заявки.
//!
//! - Каталог ресурсов: группа AD, принтер (группа `PRN-…`), папка или диск, программа (выдаются через группу AD),
//!   внешний (вебхук расширения) и ручной (пункт чек-листа); у каждого ровно один владелец.
//! - Заявка категории «Запрос доступа» — один ресурс; назначается по обычным правилам. Можно попросить временный
//!   доступ (`access_until`); владелец может задать срок при согласовании.
//! - Исполнитель отправляет на согласование; владелец решает в «Согласованиях»;
//!   владелец недоступен — заявка ждёт; смена владельца переносит ожидающие.
//! - Согласованный доступ выдаёт робот исполнения ([`crate::robot`], если включено) или инженер:
//!   «Выполнить» (операция каталога от его имени) либо «Передать роботу».
//! - «Забрать доступ»: сотрудник, владелец ресурса или администратор ресурсов; забирает робот.
//! - Пункты чек-листа с действием каталога и быстрые действия карточки идут тем же путём (`pult-directory`).
//! - По инвентаризации агента видно, есть ли выданное на ПК сотрудника: программа, принтер, ярлык папки
//!   ([`crate::pc_inventory`]).

use crate::{
    checklist,
    notify::{self, Msg},
    pc_inventory::{self, PrinterTarget},
    robot::{self, Outcome, Step},
    tickets::{self, NewComment, T, Who},
};
use axum::{
    Json,
    extract::{FromRef, Path, State},
    http::StatusCode,
};
use pult_core::{
    ApiError, ApiResult, Core, CurrentUser, Permission,
    audit::{self, Entry, Source},
    l10n::{self, tr_to},
    rbac::ROLE_SUPERADMIN,
    settings,
};
use pult_directory::{
    group_ops,
    ops::{self, Kind, NewOperation, OperationView, Target},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use time::{Duration, OffsetDateTime};
use utoipa::ToSchema;
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

/// Код служебной категории «Запрос доступа».
pub const CATEGORY: &str = "access";

pub const RESOURCES: Permission = Permission {
    code: "helpdesk.access.resources",
    description: "Вести каталог ресурсов для запросов доступа и назначать их владельцев",
    default_roles: &[ROLE_SUPERADMIN],
};

/// Типы ресурсов.
pub const KINDS: &[&str] = &["ad_group", "printer", "share", "application", "external", "manual"];

pub fn routes<S>() -> OpenApiRouter<S>
where
    S: Clone + Send + Sync + 'static,
    Core: FromRef<S>,
{
    OpenApiRouter::new()
        .routes(routes!(list_resources))
        .routes(routes!(admin_resources, create_resource))
        .routes(routes!(update_resource))
        .routes(routes!(ticket_access))
        .routes(routes!(send_for_approval))
        .routes(routes!(execute_access))
        .routes(routes!(list_approvals))
        .routes(routes!(decide))
        .routes(routes!(my_access))
        .routes(routes!(owned_access))
        .routes(routes!(grant_access))
        .routes(routes!(revoke_access))
        .routes(routes!(retry_access))
        .routes(routes!(reset_access))
        .routes(routes!(access_history))
        .routes(routes!(run_checklist_item))
        .merge(robot::routes())
}

// ------------------------------------------------------------------ Ресурсы

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct Resource {
    id: Uuid,
    name: String,
    owner_id: Uuid,
}

#[derive(Debug, Clone, Serialize, ToSchema, sqlx::FromRow)]
pub struct ResourceView {
    pub id: Uuid,
    /// `ad_group`, `printer`, `share`, `application`, `external`, `manual`.
    pub kind: String,
    pub name: String,
    pub description: String,
    /// Группа AD, через которую выдаётся доступ.
    pub group_dn: Option<String>,
    /// Для показа: путь папки или очередь принтера (`\\сервер\имя`).
    pub path: Option<String>,
    /// Программа: название в списке установленных — по нему проверяется инвентаризация ПК.
    pub program: Option<String>,
    /// Внешний ресурс: расширение, которое выдаёт доступ.
    pub extension_id: Option<Uuid>,
    pub extension_name: Option<String>,
    pub owner_id: Uuid,
    pub owner_name: Option<String>,
    pub is_active: bool,
    /// Ресурс заведён вместе с новой группой: операция `group.create`, её состояние, согласование и ошибка.
    /// Ресурс включится сам, когда группа будет создана.
    pub group_operation_id: Option<Uuid>,
    pub group_operation_status: Option<String>,
    pub group_operation_approval: Option<String>,
    pub group_operation_error: Option<String>,
    /// Предупреждение администратору: группа не в «Группы, куда можно добавлять» — робот её не выдаст.
    #[sqlx(skip)]
    pub warning: Option<String>,
}

/// Группа ресурса вне области записи каталога: сохранить можно, но выдать робот и инженер не смогут.
async fn with_warnings(core: &Core, mut v: Vec<ResourceView>) -> ApiResult<Vec<ResourceView>> {
    let zones: pult_directory::zones::DirectorySettings = settings::load(&core.db).await?;
    for r in &mut v {
        if let Some(g) = &r.group_dn
            && robot::by_group(&r.kind, Some(g))
            && !zones.group_allowed(g)
        {
            let msg = "Группа не входит в «Группы, куда можно добавлять» (Настройки → Active Directory): робот и инженер не смогут выдать доступ, пока её не добавят.";
            r.warning = Some(l10n::tr(msg).into_owned());
        }
        r.group_operation_error = r.group_operation_error.take().map(|e| l10n::tr(&e).into_owned());
    }
    Ok(v)
}

const RES_VIEW: &str = "SELECT r.id, r.kind, r.name, r.description, r.group_dn, r.path, r.program, r.extension_id,
        x.name AS extension_name, r.owner_id,
        nullif(trim(concat_ws(' ', p.last_name, p.first_name)), '') AS owner_name, r.is_active,
        r.group_operation_id, go.status AS group_operation_status, go.approval AS group_operation_approval,
        go.error AS group_operation_error
   FROM access_resources r JOIN persons p ON p.id = r.owner_id LEFT JOIN extensions x ON x.id = r.extension_id
   LEFT JOIN directory_operations go ON go.id = r.group_operation_id";

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct ResourceInput {
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub group_dn: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub program: Option<String>,
    #[serde(default)]
    pub extension_id: Option<Uuid>,
    pub owner_id: Uuid,
    #[serde(default = "yes")]
    pub is_active: bool,
    /// Только при создании ресурса `ad_group`: создать новую группу AD (операция `group.create`). Ресурс
    /// заводится выключенным и включается, когда группа создана; `group_dn` не нужен.
    #[serde(default)]
    pub new_group: Option<pult_directory::group_ops::NewGroupInput>,
    /// Заявка — основание создания группы (если в настройках каталога заявка обязательна).
    #[serde(default)]
    pub ticket_number: Option<i64>,
}

fn yes() -> bool {
    true
}

/// Ресурс выбран и активен (форма заявки).
pub(crate) async fn check_resource(tx: &mut Transaction<'_, Postgres>, id: Option<Uuid>) -> ApiResult<Resource> {
    let Some(id) = id else {
        return Err(ApiError::bad_request("invalid_ticket", "Выберите ресурс, к которому нужен доступ."));
    };
    sqlx::query_as("SELECT id, name, owner_id FROM access_resources WHERE id = $1 AND is_active")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| ApiError::bad_request("invalid_ticket", "Ресурс не найден."))
}

/// Срок временного доступа: в будущем и не дальше 5 лет.
pub(crate) fn check_until(at: Option<OffsetDateTime>, now: OffsetDateTime) -> ApiResult<Option<OffsetDateTime>> {
    match at {
        Some(at) if at <= now || at > now + Duration::days(5 * 366) => {
            Err(ApiError::bad_request("invalid_until", "Срок доступа — в будущем и не дальше 5 лет."))
        }
        other => Ok(other),
    }
}

/// Новая заявка «Запрос доступа»: запрос в статусе «новый», ресурс — в заявке.
pub(crate) async fn open(
    tx: &mut Transaction<'_, Postgres>,
    t: &T,
    who: &Who,
    r: Resource,
    until: Option<OffsetDateTime>,
) -> ApiResult<()> {
    let until = check_until(until, OffsetDateTime::now_utc())?;
    sqlx::query("UPDATE tickets SET resource_id = $2 WHERE id = $1").bind(t.id).bind(r.id).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO access_requests (ticket_id, resource_id, person_id, expires_at) VALUES ($1, $2, $3, $4)")
        .bind(t.id)
        .bind(r.id)
        .bind(t.requester_id)
        .bind(until)
        .execute(&mut **tx)
        .await?;
    tickets::audit_rec(tx, who, "access.request", t, json!({"resource": r.name, "owner": r.owner_id, "until": until}))
        .await?;
    Ok(())
}

/// Ресурсы для формы заявки — активные. Сотрудникам — без расширения и пути (это для администраторов).
#[utoipa::path(get, path = "/api/helpdesk/access/resources", tag = "helpdesk", responses((status = 200, body = Vec<ResourceView>)))]
async fn list_resources(State(core): State<Core>, _user: CurrentUser) -> ApiResult<Json<Vec<ResourceView>>> {
    let mut rows: Vec<ResourceView> =
        sqlx::query_as(&format!("{RES_VIEW} WHERE r.is_active ORDER BY r.name")).fetch_all(&core.db).await?; // SAFE: константа
    for r in &mut rows {
        r.extension_id = None;
        r.extension_name = None;
        r.path = None;
    }
    Ok(Json(rows))
}

/// Все ресурсы, с неактивными — для админки.
#[utoipa::path(get, path = "/api/admin/helpdesk/access/resources", tag = "helpdesk", responses((status = 200, body = Vec<ResourceView>)))]
async fn admin_resources(State(core): State<Core>, user: CurrentUser) -> ApiResult<Json<Vec<ResourceView>>> {
    user.require(&RESOURCES)?;
    let rows = sqlx::query_as(&format!("{RES_VIEW} ORDER BY r.is_active DESC, r.name")).fetch_all(&core.db).await?; // SAFE: константа
    Ok(Json(with_warnings(&core, rows).await?))
}

fn text(v: Option<String>, max: usize) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).map(|s| s.chars().take(max).collect())
}

pub(crate) fn validated(b: ResourceInput) -> ApiResult<ResourceInput> {
    if !KINDS.contains(&b.kind.as_str()) {
        return Err(ApiError::bad_request(
            "invalid_resource",
            "Тип ресурса — группа AD, принтер, папка, программа, внешний или ручной.",
        ));
    }
    let name = b.name.trim().to_string();
    if name.is_empty() || name.chars().count() > 200 {
        return Err(ApiError::bad_request("invalid_resource", "Название — от 1 до 200 символов."));
    }
    let group_dn = b.group_dn.map(|g| g.trim().to_string()).filter(|g| !g.is_empty());
    if b.new_group.is_some() && (b.kind != "ad_group" || group_dn.is_some()) {
        return Err(ApiError::bad_request(
            "invalid_resource",
            "Новая группа — только для ресурса «Группа AD» и без DN существующей группы.",
        ));
    }
    let group_dn = match &b.new_group {
        // DN новой группы подставит создание; до него ресурс выключен.
        Some(_) => Some("CN=pending".to_string()),
        None => group_dn,
    };
    if let Some(g) = &group_dn
        && !pult_directory::zones::is_dn(g)
    {
        return Err(ApiError::bad_request("invalid_resource", "Группа AD — DN вида CN=…,OU=…,DC=…"));
    }
    match b.kind.as_str() {
        "ad_group" | "printer" if group_dn.is_none() => {
            return Err(ApiError::bad_request("invalid_resource", "Для группы AD и принтера укажите DN группы."));
        }
        "external" | "manual" if group_dn.is_some() => {
            return Err(ApiError::bad_request("invalid_resource", "У внешнего и ручного ресурса нет группы AD."));
        }
        "external" if b.extension_id.is_none() => {
            return Err(ApiError::bad_request("invalid_resource", "Для внешнего ресурса выберите расширение."));
        }
        _ => {}
    }
    let path = if matches!(b.kind.as_str(), "printer" | "share") { text(b.path, 500) } else { None };
    let program = if b.kind == "application" { text(b.program, 300) } else { None };
    let extension_id = if b.kind == "external" { b.extension_id } else { None };
    let description = b.description.trim().chars().take(2000).collect();
    let group_dn = if b.new_group.is_some() { None } else { group_dn };
    Ok(ResourceInput { name, group_dn, description, path, program, extension_id, ..b })
}

async fn check_owner(tx: &mut Transaction<'_, Postgres>, owner: Uuid) -> ApiResult<()> {
    let ok: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM persons WHERE id = $1 AND NOT is_archived)")
        .bind(owner)
        .fetch_one(&mut **tx)
        .await?;
    if ok { Ok(()) } else { Err(ApiError::bad_request("invalid_resource", "Владелец не найден.")) }
}

/// Расширение внешнего ресурса установлено и получает вебхуки.
async fn check_extension(tx: &mut Transaction<'_, Postgres>, ext: Option<Uuid>) -> ApiResult<()> {
    let Some(ext) = ext else { return Ok(()) };
    let ok: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM extensions WHERE id = $1 AND webhook_id IS NOT NULL)")
            .bind(ext)
            .fetch_one(&mut **tx)
            .await?;
    if ok {
        Ok(())
    } else {
        Err(ApiError::bad_request("invalid_resource", "Расширение не найдено или у него нет вебхука."))
    }
}

fn unique_name(e: sqlx::Error) -> ApiError {
    match &e {
        sqlx::Error::Database(d) if d.code().as_deref() == Some("23505") => {
            ApiError::bad_request("invalid_resource", "Ресурс с таким названием уже есть.")
        }
        _ => e.into(),
    }
}

async fn resource_view(core: &Core, id: Uuid) -> ApiResult<ResourceView> {
    let v = sqlx::query_as(&format!("{RES_VIEW} WHERE r.id = $1")).bind(id).fetch_one(&core.db).await?; // SAFE: константа
    Ok(with_warnings(core, vec![v]).await?.remove(0))
}

/// Новый ресурс в той же транзакции (форма и импорт из CSV).
pub(crate) async fn insert_resource(
    tx: &mut Transaction<'_, Postgres>,
    user: &CurrentUser,
    b: &ResourceInput,
    source: &'static str,
) -> ApiResult<Uuid> {
    check_owner(tx, b.owner_id).await?;
    check_extension(tx, b.extension_id).await?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO access_resources (kind, name, description, group_dn, path, program, extension_id, owner_id, is_active)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING id",
    )
    .bind(&b.kind)
    .bind(&b.name)
    .bind(&b.description)
    .bind(&b.group_dn)
    .bind(&b.path)
    .bind(&b.program)
    .bind(b.extension_id)
    .bind(b.owner_id)
    .bind(b.is_active)
    .fetch_one(&mut **tx)
    .await
    .map_err(unique_name)?;
    audit::record(
        &mut **tx,
        &user.actor,
        Entry::new("access.resource.create", Source::Portal).object("access_resource", id).details(json!({
            "name": b.name, "kind": b.kind, "group_dn": b.group_dn, "path": b.path, "program": b.program,
            "extension": b.extension_id, "owner": b.owner_id, "source": source,
        })),
    )
    .await?;
    Ok(id)
}

#[utoipa::path(post, path = "/api/admin/helpdesk/access/resources", tag = "helpdesk", request_body = ResourceInput,
    responses((status = 201, body = ResourceView)))]
async fn create_resource(
    State(core): State<Core>,
    user: CurrentUser,
    Json(b): Json<ResourceInput>,
) -> ApiResult<(StatusCode, Json<ResourceView>)> {
    user.require(&RESOURCES)?;
    let mut b = validated(b)?;
    let Some(new_group) = b.new_group.take() else {
        let mut tx = core.db.begin().await?;
        let id = insert_resource(&mut tx, &user, &b, "form").await?;
        tx.commit().await?;
        return Ok((StatusCode::CREATED, Json(resource_view(&core, id).await?)));
    };
    // Ресурс с новой группой — одним шагом: операция `group.create` и ресурс, который ждёт её (выключен).
    let g = group_ops::prepare_for_resource(&core, &user, &new_group, b.ticket_number).await?;
    b.group_dn = Some(g.spec.dn.clone());
    b.is_active = false;
    let mut tx = core.db.begin().await?;
    let basis = format!("Ресурс «{}» запроса доступа", b.name);
    let key = format!("resource:{}", Uuid::now_v7());
    let op = group_ops::insert_create(&mut tx, &user, &g.settings, &g.spec, &key, &basis, g.ticket_id)
        .await?
        .ok_or_else(|| ApiError::internal("ключ операции занят"))?;
    let id = insert_resource(&mut tx, &user, &b, "form").await?;
    sqlx::query("UPDATE access_resources SET group_operation_id = $2 WHERE id = $1")
        .bind(id)
        .bind(op)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(resource_view(&core, id).await?)))
}

/// Изменить ресурс. Новый владелец получает ожидающие согласования прежнего.
#[utoipa::path(put, path = "/api/admin/helpdesk/access/resources/{id}", tag = "helpdesk", params(("id" = Uuid, Path)),
    request_body = ResourceInput, responses((status = 200, body = ResourceView)))]
async fn update_resource(
    State(core): State<Core>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
    Json(b): Json<ResourceInput>,
) -> ApiResult<Json<ResourceView>> {
    user.require(&RESOURCES)?;
    if b.new_group.is_some() {
        return Err(ApiError::bad_request(
            "invalid_resource",
            "Новую группу можно создать только вместе с новым ресурсом.",
        ));
    }
    let b = validated(b)?;
    let c = notify::ctx(&core).await?;
    let lang = l10n::default_lang(&core.db).await;
    let mut tx = core.db.begin().await?;
    // Под блокировкой: две одновременные правки не разойдутся в том, кто владелец ожидающих согласований.
    let before: ResourceView = sqlx::query_as(&format!("{RES_VIEW} WHERE r.id = $1 FOR UPDATE OF r")) // SAFE: константа
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(ApiError::NotFound)?;
    check_owner(&mut tx, b.owner_id).await?;
    check_extension(&mut tx, b.extension_id).await?;
    // Ресурс ждёт создания своей группы: включится сам после него. Сменили группу — связь с операцией снимается.
    // Отклонённое или неудавшееся создание включать не мешает. DN сравниваются как в AD.
    let same_group = match (&before.group_dn, &b.group_dn) {
        (Some(x), Some(y)) => pult_directory::zones::same_dn(x, y),
        (x, y) => x == y,
    };
    if before.group_operation_id.is_some()
        && matches!(before.group_operation_status.as_deref(), Some("approval" | "queued" | "running"))
        && same_group
        && b.is_active
        && !before.is_active
    {
        return Err(ApiError::bad_request(
            "group_pending",
            "Группа ресурса ещё не создана: ресурс включится сам, когда операция создания группы будет выполнена.",
        ));
    }
    sqlx::query(
        "UPDATE access_resources SET kind = $2, name = $3, description = $4, group_dn = $5, owner_id = $6, is_active = $7,
                path = $8, program = $9, extension_id = $10,
                group_operation_id = CASE WHEN $11 THEN group_operation_id END
          WHERE id = $1",
    )
    .bind(id)
    .bind(&b.kind)
    .bind(&b.name)
    .bind(&b.description)
    .bind(&b.group_dn)
    .bind(b.owner_id)
    .bind(b.is_active)
    .bind(&b.path)
    .bind(&b.program)
    .bind(b.extension_id)
    .bind(same_group)
    .execute(&mut *tx)
    .await
    .map_err(unique_name)?;
    // Владелец согласовывал конкретную группу: сменилась группа или тип — прежнее согласование не действует.
    // Шаг выдачи, который робот ещё не начал, снимается вместе с ним; шаг сценария с таким запросом
    // останавливается с ошибкой — «Продолжить» отправит запрос владельцу заново.
    let mut reset = 0;
    if before.group_dn != b.group_dn || before.kind != b.kind || before.extension_id != b.extension_id {
        let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "UPDATE access_requests SET status = 'new', approver_id = NULL, decided_by = NULL, decided_at = NULL,
                    decision_comment = NULL, pending = NULL
              WHERE resource_id = $1 AND status IN ('pending', 'approved') AND operation_id IS NULL
                AND dispatched_at IS NULL
              RETURNING id, ticket_id",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        reset = rows.len();
        let mut tickets = Vec::with_capacity(rows.len());
        for (req, t) in rows {
            crate::scenario::on_access(&mut tx, req).await?;
            if !tickets.contains(&t) {
                tickets.push(t);
            }
        }
        let body = tr_to(
            lang,
            "Ресурс изменён администратором (группа или тип): согласование снято, отправьте запрос владельцу заново.",
        )
        .into_owned();
        for t in tickets {
            let note = NewComment { body: body.clone(), internal: true, ..Default::default() };
            tickets::insert_comment(&mut tx, t, &Who::from_user(&user), &note).await?;
        }
    }
    let mut moved = 0;
    if before.owner_id != b.owner_id {
        let tickets: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE access_requests SET approver_id = $2 WHERE resource_id = $1 AND status = 'pending' RETURNING ticket_id",
        )
        .bind(id)
        .bind(b.owner_id)
        .fetch_all(&mut *tx)
        .await?;
        moved = tickets.len();
        for t in tickets {
            let t: T = sqlx::query_as(&tickets::select_t("WHERE id = $1")).bind(t).fetch_one(&mut *tx).await?;
            ask_owner(&mut tx, &t, b.owner_id, &b.name, &c).await?;
        }
    }
    let d = audit::diff(&json!(before), &json!(resource_view_input(&b, id, before.warning.as_deref())));
    audit::record(
        &mut *tx,
        &user.actor,
        Entry::new("access.resource.update", Source::Portal)
            .object("access_resource", id)
            .details(json!({"changes": d, "moved_approvals": moved, "reset_approvals": reset})),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(resource_view(&core, id).await?))
}

fn resource_view_input(b: &ResourceInput, id: Uuid, warning: Option<&str>) -> Value {
    json!({"id": id, "kind": b.kind, "name": b.name, "description": b.description, "group_dn": b.group_dn,
           "path": b.path, "program": b.program, "extension_id": b.extension_id,
           "owner_id": b.owner_id, "is_active": b.is_active, "warning": warning})
}

// ------------------------------------------------------------------ Запросы и согласования

#[derive(Debug, Clone, Serialize, ToSchema, sqlx::FromRow)]
pub struct AccessRequestView {
    pub id: Uuid,
    pub ticket_number: i64,
    pub ticket_title: String,
    pub resource_id: Uuid,
    pub resource_name: String,
    pub resource_kind: String,
    /// Путь папки или очередь принтера — для показа.
    pub resource_path: Option<String>,
    pub resource_program: Option<String>,
    pub resource_owner_id: Uuid,
    /// Выдаётся группой AD: можно «Выполнить» вручную, робот работает через `group.add_member`.
    pub by_group: bool,
    /// Кому нужен доступ.
    pub person_id: Option<Uuid>,
    pub person_name: Option<String>,
    /// `new`, `pending`, `approved`, `rejected`, `done`, `revoked`.
    pub status: String,
    /// Шаг робота: `grant_queued`, `granting`, `revoke_queued`, `revoking`; пусто — шага нет.
    pub delivery: Option<String>,
    /// Ошибка последнего шага выдачи или отзыва.
    pub error: Option<String>,
    pub approver_id: Option<Uuid>,
    pub approver_name: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub sent_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub decided_at: Option<OffsetDateTime>,
    pub decided_by_name: Option<String>,
    pub decision_comment: Option<String>,
    pub operation_id: Option<Uuid>,
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub granted_at: Option<OffsetDateTime>,
    /// Временный доступ: когда робот заберёт его сам.
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub expires_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub revoked_at: Option<OffsetDateTime>,
    /// `employee`, `owner`, `admin`, `expired`.
    pub revoke_reason: Option<String>,
    /// Программа: найдена ли она на ПК сотрудника по инвентаризации (только для программ с названием).
    pub program_installed: Option<bool>,
    /// Принтер: подключён ли на ПК сотрудника по инвентаризации агента (очередь ресурса или IP принтера из
    /// «Оборудования» с той же группой); пусто — не принтер или нет данных.
    #[sqlx(skip)]
    pub printer_connected: Option<bool>,
    /// Папка: есть ли на ПК сотрудника сетевой ярлык или диск на путь ресурса; пусто — не папка, нет пути
    /// или нет данных.
    #[sqlx(skip)]
    pub shortcut_present: Option<bool>,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    pub created_at: OffsetDateTime,
}

const REQ_VIEW: &str = "SELECT q.id, t.number AS ticket_number, t.title AS ticket_title, q.resource_id,
        r.name AS resource_name, r.kind AS resource_kind, r.path AS resource_path, r.program AS resource_program,
        r.owner_id AS resource_owner_id,
        (r.kind IN ('ad_group', 'printer', 'share', 'application') AND r.group_dn IS NOT NULL) AS by_group, q.person_id,
        nullif(trim(concat_ws(' ', pp.last_name, pp.first_name)), '') AS person_name, q.status,
        CASE WHEN q.pending IS NULL THEN NULL WHEN q.dispatched_at IS NULL THEN q.pending || '_queued'
             WHEN q.pending = 'grant' THEN 'granting' ELSE 'revoking' END AS delivery,
        q.error, q.approver_id,
        nullif(trim(concat_ws(' ', ap.last_name, ap.first_name)), '') AS approver_name, q.sent_at, q.decided_at,
        (SELECT coalesce(nullif(trim(concat_ws(' ', dp.last_name, dp.first_name)), ''), da.display_name, da.sam_account_name)
           FROM users du JOIN ad_accounts da ON da.id = du.ad_account_id
           LEFT JOIN persons dp ON dp.id = du.person_id WHERE du.id = q.decided_by) AS decided_by_name,
        q.decision_comment, q.operation_id, q.granted_at, q.expires_at, q.revoked_at, q.revoke_reason,
        CASE WHEN r.kind = 'application' AND r.program IS NOT NULL THEN EXISTS (
            SELECT 1 FROM device_sessions s JOIN device_software ds ON ds.device_id = s.device_id
             WHERE s.account_id = pp.ad_account_id AND strpos(lower(ds.name), lower(r.program)) > 0) END AS program_installed,
        q.created_at
   FROM access_requests q
   JOIN tickets t ON t.id = q.ticket_id
   JOIN access_resources r ON r.id = q.resource_id
   LEFT JOIN persons pp ON pp.id = q.person_id
   LEFT JOIN persons ap ON ap.id = q.approver_id";

async fn request_view(ex: impl sqlx::PgExecutor<'_>, id: Uuid) -> ApiResult<AccessRequestView> {
    Ok(sqlx::query_as(&format!("{REQ_VIEW} WHERE q.id = $1")).bind(id).fetch_one(ex).await?) // SAFE: константа
}

/// Запросы с отметками «есть на ПК сотрудника» (проверка инвентаризации шагом сценария).
pub(crate) async fn views(core: &Core, ids: &[Uuid]) -> ApiResult<Vec<AccessRequestView>> {
    let mut v: Vec<AccessRequestView> =
        sqlx::query_as(&format!("{REQ_VIEW} WHERE q.id = ANY($1) ORDER BY q.created_at")) // SAFE: константа
            .bind(ids)
            .fetch_all(&core.db)
            .await?;
    on_pc(core, &mut v).await?;
    Ok(v)
}

/// Запрос с отметками «есть на ПК сотрудника».
async fn view(core: &Core, id: Uuid) -> ApiResult<AccessRequestView> {
    let mut v = [request_view(&core.db, id).await?];
    on_pc(core, &mut v).await?;
    let [v] = v;
    Ok(v)
}

/// Отметки по инвентаризации ПК сотрудника: подключён ли принтер, есть ли ярлык на папку.
pub async fn on_pc(core: &Core, views: &mut [AccessRequestView]) -> ApiResult<()> {
    let wanted = |v: &AccessRequestView| match v.resource_kind.as_str() {
        "printer" => true,
        "share" => v.resource_path.is_some(),
        _ => false,
    };
    let mut persons: Vec<Uuid> = views.iter().filter(|v| wanted(v)).filter_map(|v| v.person_id).collect();
    persons.sort_unstable();
    persons.dedup();
    if persons.is_empty() {
        return Ok(());
    }
    let pcs = pc_inventory::load(&core.db, &persons).await?;
    let mut targets: std::collections::HashMap<Uuid, PrinterTarget> = std::collections::HashMap::new();
    let printers: Vec<Uuid> = views.iter().filter(|v| v.resource_kind == "printer").map(|v| v.resource_id).collect();
    if !printers.is_empty() {
        // Очередь ресурса и принтеры «Оборудования» с той же группой AD: их очередь и IP.
        type Row = (Uuid, Option<String>, Option<String>, Option<String>);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT r.id, r.path, a.attributes->>'queue', a.attributes->>'ip'
               FROM access_resources r
               LEFT JOIN assets a ON a.status <> 'retired' AND r.group_dn IS NOT NULL
                    AND lower(trim(a.attributes->>'group_dn')) = lower(r.group_dn)
                    AND a.type_id IN (SELECT id FROM asset_types WHERE code = $2)
              WHERE r.id = ANY($1)",
        )
        .bind(&printers)
        .bind(crate::printers::TYPE_CODE)
        .fetch_all(&core.db)
        .await?;
        for (id, path, queue, ip) in rows {
            let t = targets.entry(id).or_default();
            t.add_queue(path.as_deref());
            t.add_queue(queue.as_deref());
            t.add_ip(ip.as_deref());
        }
    }
    for v in views.iter_mut().filter(|v| wanted(v)) {
        let Some(pc) = v.person_id.and_then(|p| pcs.get(&p)) else { continue };
        match v.resource_kind.as_str() {
            "printer" => {
                v.printer_connected =
                    targets.get(&v.resource_id).filter(|t| !t.is_empty()).and_then(|t| pc.has_printer(t))
            }
            _ => v.shortcut_present = v.resource_path.as_deref().and_then(|p| pc.has_link(p)),
        }
    }
    Ok(())
}

/// Текст ошибки шага (AD, расширение) видят инженер, владелец ресурса и администратор ресурсов;
/// остальным, в том числе заявителю, — обобщённая причина.
fn sees_errors(user: &CurrentUser, owner: Uuid) -> bool {
    Who::from_user(user).engineer || user.person_id == Some(owner) || user.grants.has(&RESOURCES)
}

fn generic_error() -> String {
    l10n::tr("Не удалось выполнить шаг выдачи — инженер разбирается.").into_owned()
}

fn redacted(user: &CurrentUser, mut v: AccessRequestView) -> AccessRequestView {
    if v.error.is_some() && !sees_errors(user, v.resource_owner_id) {
        v.error = Some(generic_error());
    }
    v
}

/// Заявка, которую пользователь видит (без блокировки: операции каталога ссылаются на неё своими транзакциями).
pub(crate) async fn visible(core: &Core, who: &Who, number: i64) -> ApiResult<T> {
    let mut tx = core.db.begin().await?;
    let t = tickets::lock(&mut tx, number, who).await?;
    tx.rollback().await?;
    Ok(t)
}

/// Запрос доступа заявки (`null` — заявка не про доступ).
#[utoipa::path(get, path = "/api/helpdesk/tickets/{number}/access", tag = "helpdesk", params(("number" = i64, Path)),
    responses((status = 200, body = Option<AccessRequestView>)))]
async fn ticket_access(
    State(core): State<Core>,
    user: CurrentUser,
    Path(number): Path<i64>,
) -> ApiResult<Json<Option<AccessRequestView>>> {
    let t = visible(&core, &Who::from_user(&user), number).await?;
    // Запрос формы «Запрос доступа» (запросы шагов сценария показывает панель сценария).
    let id: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM access_requests WHERE ticket_id = $1 AND scenario_step_id IS NULL")
            .bind(t.id)
            .fetch_optional(&core.db)
            .await?;
    Ok(Json(match id {
        Some(id) => Some(redacted(&user, view(&core, id).await?)),
        None => None,
    }))
}

/// Владельцу: колокольчик и письмо «нужно согласование».
pub(crate) async fn ask_owner(
    tx: &mut Transaction<'_, Postgres>,
    t: &T,
    owner: Uuid,
    resource: &str,
    c: &notify::Ctx,
) -> Result<(), sqlx::Error> {
    let person: Option<String> =
        sqlx::query_scalar("SELECT nullif(trim(concat_ws(' ', last_name, first_name)), '') FROM persons WHERE id = $1")
            .bind(t.requester_id)
            .fetch_optional(&mut **tx)
            .await?
            .flatten();
    let users: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM users WHERE person_id = $1 AND is_active")
        .bind(owner)
        .fetch_all(&mut **tx)
        .await?;
    let person = person.unwrap_or_default();
    for u in users {
        notify::bell(tx, u, "helpdesk.approval", t).await?;
        notify::to_user(tx, u, "helpdesk.approval", t, &Msg::ApprovalRequested { resource, person: &person }, c)
            .await?;
    }
    Ok(())
}

/// Исполнитель отправляет запрос владельцу ресурса.
#[utoipa::path(post, path = "/api/helpdesk/tickets/{number}/access/send", tag = "helpdesk", params(("number" = i64, Path)),
    responses((status = 200, body = AccessRequestView)))]
async fn send_for_approval(
    State(core): State<Core>,
    user: CurrentUser,
    Path(number): Path<i64>,
) -> ApiResult<Json<AccessRequestView>> {
    let who = Who::from_user(&user);
    if !who.engineer {
        return Err(ApiError::Forbidden);
    }
    let c = notify::ctx(&core).await?;
    // Заметки в заявке хранятся на языке установки: их читают все, у кого бы какой интерфейс ни был.
    let lang = l10n::default_lang(&core.db).await;
    let mut tx = core.db.begin().await?;
    let t = tickets::lock(&mut tx, number, &who).await?;
    let row: Option<(Uuid, String, Uuid, String, bool)> = sqlx::query_as(
        "SELECT q.id, q.status, r.owner_id, r.name, r.is_active FROM access_requests q
           JOIN access_resources r ON r.id = q.resource_id
          WHERE q.ticket_id = $1 AND q.scenario_step_id IS NULL FOR UPDATE OF q",
    )
    .bind(t.id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id, status, owner, resource, active)) = row else {
        return Err(ApiError::bad_request("not_access", "Это не запрос доступа."));
    };
    still_valid(&t, active)?;
    if !matches!(status.as_str(), "new" | "rejected") {
        return Err(ApiError::bad_request("invalid_state", "Запрос уже отправлен на согласование."));
    }
    sqlx::query(
        "UPDATE access_requests SET status = 'pending', approver_id = $2, sent_by = $3, sent_at = now(),
                decided_by = NULL, decided_at = NULL, decision_comment = NULL WHERE id = $1",
    )
    .bind(id)
    .bind(owner)
    .bind(user.user_id)
    .execute(&mut *tx)
    .await?;
    tickets::event(&mut tx, t.id, who.user, "access.sent", Value::Null, json!({"owner": owner})).await?;
    let owner_name: Option<String> =
        sqlx::query_scalar("SELECT nullif(trim(concat_ws(' ', last_name, first_name)), '') FROM persons WHERE id = $1")
            .bind(owner)
            .fetch_one(&mut *tx)
            .await?;
    let body = tr_to(
        lang,
        &format!(
            "Запрос отправлен на согласование владельцу ресурса «{resource}»: {}.",
            owner_name.unwrap_or_default()
        ),
    )
    .into_owned();
    let note = NewComment { body, internal: true, ..Default::default() };
    tickets::insert_comment(&mut tx, t.id, &who, &note).await?;
    ask_owner(&mut tx, &t, owner, &resource, &c).await?;
    tickets::audit_rec(&mut tx, &who, "access.send", &t, json!({"request": id, "owner": owner})).await?;
    tickets::ping(&mut tx, &t).await?;
    tx.commit().await?;
    Ok(Json(view(&core, id).await?))
}

/// Мои согласования: ожидающие и решённые мной.
#[utoipa::path(get, path = "/api/helpdesk/approvals", tag = "helpdesk", responses((status = 200, body = Vec<AccessRequestView>)))]
async fn list_approvals(State(core): State<Core>, user: CurrentUser) -> ApiResult<Json<Vec<AccessRequestView>>> {
    let Some(person) = user.person_id else { return Ok(Json(Vec::new())) };
    let mut rows: Vec<AccessRequestView> = sqlx::query_as(&format!(
        "{REQ_VIEW} WHERE (q.approver_id = $1 AND q.status = 'pending' AND t.status = ANY($3)) OR q.decided_by = $2 \
         ORDER BY (q.status = 'pending') DESC, q.created_at DESC LIMIT 200" // SAFE: константа
    ))
    .bind(person)
    .bind(user.user_id)
    .bind(tickets::OPEN_STATUSES)
    .fetch_all(&core.db)
    .await?;
    on_pc(&core, &mut rows).await?;
    Ok(Json(rows))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct Decision {
    pub approve: bool,
    pub comment: Option<String>,
    /// Согласовать временный доступ: до этого срока (заменяет срок из заявки).
    #[serde(default, with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub expires_at: Option<OffsetDateTime>,
    /// Согласовать бессрочно: снять срок, который просил заявитель.
    #[serde(default)]
    pub clear_expiry: bool,
}

/// Решение владельца ресурса. Принимается один раз. Включён робот — согласованный доступ он и выдаст.
#[utoipa::path(post, path = "/api/helpdesk/approvals/{id}", tag = "helpdesk", params(("id" = Uuid, Path)),
    request_body = Decision, responses((status = 200, body = AccessRequestView), (status = 409, body = pult_core::error::ErrorBody)))]
async fn decide(
    State(core): State<Core>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
    Json(b): Json<Decision>,
) -> ApiResult<Json<AccessRequestView>> {
    let who = Who::from_user(&user);
    let comment = b.comment.map(|c| c.trim().chars().take(2000).collect::<String>()).filter(|c| !c.is_empty());
    let until = if b.approve { check_until(b.expires_at, OffsetDateTime::now_utc())? } else { None };
    let clear = b.approve && b.clear_expiry && until.is_none();
    let c = notify::ctx(&core).await?;
    let lang = l10n::default_lang(&core.db).await;
    let mut tx = core.db.begin().await?;
    type DecideRow = (Uuid, String, Option<Uuid>, String, bool, Option<Uuid>);
    let row: Option<DecideRow> = sqlx::query_as(
        "SELECT q.ticket_id, q.status, q.approver_id, r.name, r.is_active, q.scenario_step_id FROM access_requests q
           JOIN access_resources r ON r.id = q.resource_id WHERE q.id = $1 FOR UPDATE OF q",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((ticket, status, approver, resource, active, scenario_step)) = row else {
        return Err(ApiError::NotFound);
    };
    if approver.is_none() || approver != user.person_id {
        return Err(ApiError::Forbidden);
    }
    if status != "pending" {
        return Err(ApiError::Conflict { current: json!(request_view(&mut *tx, id).await?) });
    }
    let t: T = sqlx::query_as(&tickets::select_t("WHERE id = $1")).bind(ticket).fetch_one(&mut *tx).await?;
    still_valid(&t, active)?;
    let new = if b.approve { "approved" } else { "rejected" };
    sqlx::query(
        "UPDATE access_requests SET status = $2, decided_by = $3, decided_at = now(), decision_comment = $4,
                expires_at = CASE WHEN $6 THEN NULL ELSE coalesce($5, expires_at) END
          WHERE id = $1",
    )
    .bind(id)
    .bind(new)
    .bind(user.user_id)
    .bind(&comment)
    .bind(until)
    .bind(clear)
    .execute(&mut *tx)
    .await?;
    let head = if b.approve {
        format!("Владелец ресурса «{resource}» согласовал доступ.")
    } else {
        format!("Владелец ресурса «{resource}» отказал в доступе.")
    };
    let head = tr_to(lang, &head).into_owned();
    let body = match &comment {
        Some(c) => format!("{head}\n\n{c}"),
        None => head,
    };
    tickets::insert_comment(&mut tx, t.id, &who, &NewComment { body, internal: false, ..Default::default() }).await?;
    tickets::event(&mut tx, t.id, who.user, "access.decided", json!(status), json!(new)).await?;
    if let Some(u) = t.assignee_id {
        notify::bell(&mut tx, u, "helpdesk.approval_decided", &t).await?;
        let m = Msg::ApprovalDecided { approved: b.approve, comment: comment.as_deref() };
        notify::to_user(&mut tx, u, "helpdesk.approval_decided", &t, &m, &c).await?;
    }
    let s: robot::RobotSettings = settings::load(&mut *tx).await?;
    // Запрос шага сценария выдаёт робот сразу после согласования: сценарий для этого и запущен.
    let auto = b.approve && (s.auto_grant || scenario_step.is_some());
    if auto {
        robot::queue(&mut tx, id, Step::Grant, Some(user.user_id), json!({"auto": true})).await?;
    } else if scenario_step.is_some() {
        // Отказ: шаг сценария узнаёт о нём сразу.
        crate::scenario::on_access(&mut tx, id).await?;
    }
    tickets::audit_rec(
        &mut tx,
        &who,
        "access.decide",
        &t,
        json!({"request": id, "decision": new, "until": until, "clear_expiry": clear, "robot": auto}),
    )
    .await?;
    tickets::ping(&mut tx, &t).await?;
    tx.commit().await?;
    Ok(Json(view(&core, id).await?))
}

/// «Мои доступы»: что запрошено, в каком состоянии, что выдано.
#[utoipa::path(get, path = "/api/helpdesk/access/mine", tag = "helpdesk", responses((status = 200, body = Vec<AccessRequestView>)))]
async fn my_access(State(core): State<Core>, user: CurrentUser) -> ApiResult<Json<Vec<AccessRequestView>>> {
    let Some(person) = user.person_id else { return Ok(Json(Vec::new())) };
    let mut rows: Vec<AccessRequestView> =
        sqlx::query_as(&format!("{REQ_VIEW} WHERE q.person_id = $1 ORDER BY q.created_at DESC LIMIT 200")) // SAFE: константа
            .bind(person)
            .fetch_all(&core.db)
            .await?;
    on_pc(&core, &mut rows).await?;
    Ok(Json(rows.into_iter().map(|v| redacted(&user, v)).collect()))
}

/// Владельцу ресурса: кому выдан доступ к его ресурсам (и кому уже забран).
#[utoipa::path(get, path = "/api/helpdesk/access/owned", tag = "helpdesk", responses((status = 200, body = Vec<AccessRequestView>)))]
async fn owned_access(State(core): State<Core>, user: CurrentUser) -> ApiResult<Json<Vec<AccessRequestView>>> {
    let Some(person) = user.person_id else { return Ok(Json(Vec::new())) };
    let mut rows: Vec<AccessRequestView> = sqlx::query_as(&format!(
        "{REQ_VIEW} WHERE r.owner_id = $1 AND (q.status IN ('done', 'revoked') OR q.pending IS NOT NULL) \
         ORDER BY (q.status = 'done') DESC, coalesce(q.revoked_at, q.granted_at, q.created_at) DESC LIMIT 500" // SAFE: константа
    ))
    .bind(person)
    .fetch_all(&core.db)
    .await?;
    on_pc(&core, &mut rows).await?;
    Ok(Json(rows))
}

#[derive(sqlx::FromRow)]
struct Party {
    ticket_number: i64,
    person_id: Option<Uuid>,
    owner_id: Uuid,
    approver_id: Option<Uuid>,
}

/// Кто этот пользователь для запроса: `employee`, `owner`, `admin` (ведёт ресурсы) или никто.
fn party_role(user: &CurrentUser, p: &Party) -> Option<&'static str> {
    if user.person_id.is_some() && user.person_id == p.person_id {
        Some("employee")
    } else if user.person_id == Some(p.owner_id) {
        Some("owner")
    } else if user.grants.has(&RESOURCES) {
        Some("admin")
    } else {
        None
    }
}

async fn party(ex: impl sqlx::PgExecutor<'_>, id: Uuid, lock: bool) -> ApiResult<Party> {
    let sql = if lock {
        "SELECT t.number AS ticket_number, q.person_id, r.owner_id, q.approver_id FROM access_requests q
           JOIN tickets t ON t.id = q.ticket_id JOIN access_resources r ON r.id = q.resource_id
          WHERE q.id = $1 FOR UPDATE OF q"
    } else {
        "SELECT t.number AS ticket_number, q.person_id, r.owner_id, q.approver_id FROM access_requests q
           JOIN tickets t ON t.id = q.ticket_id JOIN access_resources r ON r.id = q.resource_id
          WHERE q.id = $1"
    };
    sqlx::query_as(sql).bind(id).fetch_optional(ex).await?.ok_or(ApiError::NotFound)
}

/// Сколько раз в час сотрудник может забрать доступ у себя.
const SELF_REVOKES: i64 = 20;

#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct RevokeInput {
    pub comment: Option<String>,
}

/// «Забрать доступ»: сотрудник — у себя, владелец — у своего ресурса, администратор ресурсов — у любого.
/// Забирает робот (его очередь, остановка и лимит — те же).
#[utoipa::path(post, path = "/api/helpdesk/access/{id}/revoke", tag = "helpdesk", params(("id" = Uuid, Path)),
    request_body = RevokeInput, responses((status = 200, body = AccessRequestView)))]
async fn revoke_access(
    State(core): State<Core>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
    Json(b): Json<RevokeInput>,
) -> ApiResult<Json<AccessRequestView>> {
    let comment = b.comment.map(|c| c.trim().chars().take(2000).collect::<String>()).filter(|c| !c.is_empty());
    let lang = l10n::default_lang(&core.db).await;
    let mut tx = core.db.begin().await?;
    let p = party(&mut *tx, id, true).await?;
    let reason = party_role(&user, &p).ok_or(ApiError::Forbidden)?;
    let (status, pending): (String, Option<String>) =
        sqlx::query_as("SELECT status, pending FROM access_requests WHERE id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    if status != "done" || pending.is_some() {
        return Err(ApiError::bad_request("invalid_state", "Доступ сейчас не выдан или уже забирается."));
    }
    if reason == "employee" {
        // Свои отзывы — не больше SELF_REVOKES в час: общий лимит робота остаётся другим.
        let recent: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM access_events
              WHERE by_user = $1 AND action = 'queued' AND details->>'reason' = 'employee'
                AND created_at > now() - interval '1 hour'",
        )
        .bind(user.user_id)
        .fetch_one(&mut *tx)
        .await?;
        if recent >= SELF_REVOKES {
            return Err(ApiError::TooManyRequests {
                message: "Слишком много отзывов за час. Повторите позже.".into(),
                retry_after_secs: 600,
            });
        }
    }
    sqlx::query(
        "UPDATE access_requests SET revoke_reason = $2, revoke_requested_by = $3, revoke_comment = $4 WHERE id = $1",
    )
    .bind(id)
    .bind(reason)
    .bind(user.user_id)
    .bind(&comment)
    .execute(&mut *tx)
    .await?;
    robot::queue(&mut tx, id, Step::Revoke, Some(user.user_id), json!({"reason": reason})).await?;
    let t: T =
        sqlx::query_as(&tickets::select_t("WHERE number = $1")).bind(p.ticket_number).fetch_one(&mut *tx).await?;
    let head = match reason {
        "employee" => "Сотрудник попросил забрать доступ: робот заберёт его.",
        "owner" => "Владелец ресурса забирает доступ: робот заберёт его.",
        _ => "Администратор забирает доступ: робот заберёт его.",
    };
    let head = tr_to(lang, head).into_owned();
    let body = match &comment {
        Some(c) => format!("{head}\n\n{c}"),
        None => head,
    };
    let who = Who::from_user(&user);
    tickets::insert_comment(&mut tx, t.id, &who, &NewComment { body, internal: false, ..Default::default() }).await?;
    tickets::audit_rec(&mut tx, &who, "access.revoke", &t, json!({"request": id, "reason": reason})).await?;
    tickets::ping(&mut tx, &t).await?;
    tx.commit().await?;
    Ok(Json(view(&core, id).await?))
}

/// «Передать роботу»: согласованный доступ выдаст робот (группа AD, вебхук расширения или пункт чек-листа).
#[utoipa::path(post, path = "/api/helpdesk/access/{id}/grant", tag = "helpdesk", params(("id" = Uuid, Path)),
    responses((status = 200, body = AccessRequestView)))]
async fn grant_access(
    State(core): State<Core>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<AccessRequestView>> {
    let who = Who::from_user(&user);
    if !who.engineer {
        return Err(ApiError::Forbidden);
    }
    let mut tx = core.db.begin().await?;
    // Сначала запрос, потом заявка — в том же порядке, что у робота.
    let p = party(&mut *tx, id, true).await?;
    let t = tickets::lock(&mut tx, p.ticket_number, &who).await?;
    let (status, pending, active): (String, Option<String>, bool) = sqlx::query_as(
        "SELECT q.status, q.pending, r.is_active FROM access_requests q JOIN access_resources r ON r.id = q.resource_id
          WHERE q.id = $1",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if status != "approved" {
        return Err(ApiError::bad_request("not_approved", "Сначала нужно согласование владельца ресурса."));
    }
    if pending.is_some() {
        return Err(ApiError::bad_request("robot_busy", "Шаг уже у робота."));
    }
    still_valid(&t, active)?;
    robot::queue(&mut tx, id, Step::Grant, Some(user.user_id), json!({})).await?;
    tickets::audit_rec(&mut tx, &who, "access.grant", &t, json!({"request": id, "robot": true})).await?;
    tickets::ping(&mut tx, &t).await?;
    tx.commit().await?;
    Ok(Json(view(&core, id).await?))
}

/// «Повторить» шаг с ошибкой: согласованный — выдать снова, выданный — снова забрать.
/// Инженер, владелец ресурса или администратор ресурсов.
#[utoipa::path(post, path = "/api/helpdesk/access/{id}/retry", tag = "helpdesk", params(("id" = Uuid, Path)),
    responses((status = 200, body = AccessRequestView)))]
async fn retry_access(
    State(core): State<Core>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<AccessRequestView>> {
    let who = Who::from_user(&user);
    let mut tx = core.db.begin().await?;
    // Сначала запрос, потом заявка — как у робота.
    let p = party(&mut *tx, id, true).await?;
    let manages = user.person_id == Some(p.owner_id) || user.grants.has(&RESOURCES);
    if !manages && !who.engineer {
        return Err(ApiError::Forbidden);
    }
    let t: T = if manages {
        sqlx::query_as(&tickets::select_t("WHERE number = $1 FOR UPDATE"))
            .bind(p.ticket_number)
            .fetch_one(&mut *tx)
            .await?
    } else {
        tickets::lock(&mut tx, p.ticket_number, &who).await?
    };
    let (status, pending, error, active): (String, Option<String>, Option<String>, bool) = sqlx::query_as(
        "SELECT q.status, q.pending, q.error, r.is_active FROM access_requests q
           JOIN access_resources r ON r.id = q.resource_id WHERE q.id = $1",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if pending.is_some() || error.is_none() {
        return Err(ApiError::bad_request("invalid_state", "Повторять нечего: шага с ошибкой нет."));
    }
    let step = match status.as_str() {
        "approved" => {
            still_valid(&t, active)?;
            Step::Grant
        }
        "done" => Step::Revoke,
        _ => return Err(ApiError::bad_request("invalid_state", "Повторять нечего: шага с ошибкой нет.")),
    };
    robot::queue(&mut tx, id, step, Some(user.user_id), json!({"retry": true})).await?;
    tickets::audit_rec(&mut tx, &who, "access.retry", &t, json!({"request": id, "step": step.code()})).await?;
    tickets::ping(&mut tx, &t).await?;
    tx.commit().await?;
    Ok(Json(view(&core, id).await?))
}

/// «Сбросить шаг» (администратор ресурсов): шаг завис (нет ответа расширения, пункт чек-листа никто не отметит) —
/// снять его с ошибкой; невыполненный пункт чек-листа удаляется. Дальше — «Повторить».
#[utoipa::path(post, path = "/api/helpdesk/access/{id}/reset", tag = "helpdesk", params(("id" = Uuid, Path)),
    responses((status = 200, body = AccessRequestView)))]
async fn reset_access(
    State(core): State<Core>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<AccessRequestView>> {
    user.require(&RESOURCES)?;
    let lang = l10n::default_lang(&core.db).await;
    let c = notify::ctx(&core).await?;
    let mut tx = core.db.begin().await?;
    let p = party(&mut *tx, id, true).await?;
    robot::reset_step(&mut tx, id, user.user_id, lang, &c).await?;
    let t: T =
        sqlx::query_as(&tickets::select_t("WHERE number = $1")).bind(p.ticket_number).fetch_one(&mut *tx).await?;
    tickets::audit_rec(&mut tx, &Who::from_user(&user), "access.reset", &t, json!({"request": id})).await?;
    tx.commit().await?;
    Ok(Json(view(&core, id).await?))
}

#[derive(Debug, Clone, Serialize, ToSchema, sqlx::FromRow)]
pub struct AccessEventView {
    pub id: Uuid,
    /// `queued`, `grant`, `granted`, `revoke`, `revoked`, `failed`, `expiry_warning`, `expired`.
    pub action: String,
    pub by_name: Option<String>,
    pub robot: bool,
    pub operation_id: Option<Uuid>,
    #[schema(value_type = Object)]
    pub details: Value,
    #[serde(with = "time::serde::rfc3339")]
    #[schema(value_type = String, format = DateTime)]
    pub created_at: OffsetDateTime,
}

/// История выдачи: кто, когда и как выдал и забрал доступ.
#[utoipa::path(get, path = "/api/helpdesk/access/{id}/history", tag = "helpdesk", params(("id" = Uuid, Path)),
    responses((status = 200, body = Vec<AccessEventView>)))]
async fn access_history(
    State(core): State<Core>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Vec<AccessEventView>>> {
    let p = party(&core.db, id, false).await?;
    let approver = user.person_id.is_some() && user.person_id == p.approver_id;
    if party_role(&user, &p).is_none() && !approver && !Who::from_user(&user).engineer {
        return Err(ApiError::Forbidden);
    }
    let full = sees_errors(&user, p.owner_id);
    let rows: Vec<AccessEventView> = sqlx::query_as(
            "SELECT e.id, e.action,
                    (SELECT coalesce(nullif(trim(concat_ws(' ', bp.last_name, bp.first_name)), ''), ba.display_name, ba.sam_account_name)
                       FROM users bu JOIN ad_accounts ba ON ba.id = bu.ad_account_id
                       LEFT JOIN persons bp ON bp.id = bu.person_id WHERE bu.id = e.by_user) AS by_name,
                    e.robot, e.operation_id, e.details, e.created_at
               FROM access_events e WHERE e.request_id = $1 ORDER BY e.created_at, e.id",
    )
    .bind(id)
    .fetch_all(&core.db)
    .await?;
    Ok(Json(
        rows.into_iter()
            .map(|mut e| {
                if !full && e.action == "failed" && e.details.get("message").is_some_and(|m| !m.is_null()) {
                    e.details["message"] = json!(generic_error());
                }
                e
            })
            .collect(),
    ))
}

#[derive(sqlx::FromRow)]
struct ExecRow {
    id: Uuid,
    status: String,
    person_id: Option<Uuid>,
    kind: String,
    name: String,
    group_dn: Option<String>,
    is_active: bool,
    operation_id: Option<Uuid>,
    operation_status: Option<String>,
    pending: Option<String>,
}

/// Запрос ещё в силе: заявка открыта, ресурс не выключен.
fn still_valid(t: &T, resource_active: bool) -> ApiResult<()> {
    if !tickets::is_open(&t.status) {
        return Err(ApiError::bad_request("ticket_closed", "Заявка закрыта: по ней доступ не выдаётся."));
    }
    if !resource_active {
        return Err(ApiError::bad_request("resource_inactive", "Ресурс выключен: доступ к нему не выдаётся."));
    }
    Ok(())
}

/// «Выполнить»: согласованный доступ через группу AD — операция каталога от имени инженера. Повтор — та же операция.
#[utoipa::path(post, path = "/api/helpdesk/tickets/{number}/access/execute", tag = "helpdesk", params(("number" = i64, Path)),
    responses((status = 202, body = OperationView)))]
async fn execute_access(
    State(core): State<Core>,
    user: CurrentUser,
    Path(number): Path<i64>,
) -> ApiResult<(StatusCode, Json<OperationView>)> {
    let who = Who::from_user(&user);
    if !who.engineer {
        return Err(ApiError::Forbidden);
    }
    let t = visible(&core, &who, number).await?;
    let row: Option<ExecRow> = sqlx::query_as(
        "SELECT q.id, q.status, q.person_id, r.kind, r.name, r.group_dn, r.is_active, q.operation_id,
                (SELECT o.status FROM directory_operations o WHERE o.id = q.operation_id) AS operation_status, q.pending
           FROM access_requests q JOIN access_resources r ON r.id = q.resource_id
          WHERE q.ticket_id = $1 AND q.scenario_step_id IS NULL",
    )
    .bind(t.id)
    .fetch_optional(&core.db)
    .await?;
    let Some(ExecRow {
        id,
        status,
        person_id: person,
        kind,
        name: resource,
        group_dn: group,
        is_active,
        operation_id,
        operation_status,
        pending,
    }) = row
    else {
        return Err(ApiError::bad_request("not_access", "Это не запрос доступа."));
    };
    // Операция уже есть и не завершилась ошибкой — та же, кто бы из инженеров ни нажал.
    if let (Some(op), Some(st)) = (operation_id, operation_status.as_deref())
        && st != "failed"
    {
        return Ok((StatusCode::ACCEPTED, Json(ops::view(&core.db, op).await?.localized())));
    }
    if !matches!(status.as_str(), "approved" | "done") {
        return Err(ApiError::bad_request("not_approved", "Сначала нужно согласование владельца ресурса."));
    }
    if pending.is_some() {
        return Err(ApiError::bad_request("robot_busy", "Шаг уже у робота."));
    }
    still_valid(&t, is_active)?;
    let Some(group) = group.filter(|g| robot::by_group(&kind, Some(g))) else {
        return Err(ApiError::bad_request(
            "manual_resource",
            "Этот ресурс выдаётся без группы AD: нажмите «Передать роботу» — он создаст пункт чек-листа или вызовет расширение.",
        ));
    };
    let Some(person) = person else {
        return Err(ApiError::bad_request("no_account", "У сотрудника нет учётки AD."));
    };
    let op = ops::request(
        &core,
        &user,
        NewOperation {
            kind: Kind::AddMember,
            target: Target::Person(person),
            group_dn: Some(group),
            params: Default::default(),
            basis: format!("Заявка #{number}: доступ к «{resource}», согласован владельцем ресурса."),
            ticket_id: Some(t.id),
            checklist_item_id: None,
            // После неудачной операции — новый ключ: выполнение можно повторить.
            idempotency_key: match operation_id {
                Some(failed) => format!("access:{id}:{failed}"),
                None => format!("access:{id}"),
            },
            own_allowed: true,
        },
    )
    .await?;
    // Путь выдачи запоминается: отзыв пойдёт из этой группы, даже если ресурс потом изменят.
    sqlx::query(
        "UPDATE access_requests SET operation_id = $2, granted_kind = $4, granted_group_dn = $5, granted_extension_id = NULL
          WHERE id = $1 AND operation_id IS NOT DISTINCT FROM $3",
    )
    .bind(id)
    .bind(op.id)
    .bind(operation_id)
    .bind(&kind)
    .bind(&op.group_dn)
    .execute(&core.db)
    .await?;
    Ok((StatusCode::ACCEPTED, Json(op.localized())))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ChecklistRun {
    /// Логин учётки AD: нового сотрудника (его ещё нет в справочнике), уволенного и т. п.
    pub login: String,
    /// Для `directory.add_member`.
    pub group_dn: Option<String>,
}

/// Пункт чек-листа с действием каталога: «Включить учётку», «Отключить учётку», «Добавить в группу».
#[utoipa::path(post, path = "/api/helpdesk/tickets/{number}/checklist/{item}/run", tag = "helpdesk",
    params(("number" = i64, Path), ("item" = Uuid, Path)), request_body = ChecklistRun,
    responses((status = 202, body = OperationView)))]
async fn run_checklist_item(
    State(core): State<Core>,
    user: CurrentUser,
    Path((number, item)): Path<(i64, Uuid)>,
    Json(b): Json<ChecklistRun>,
) -> ApiResult<(StatusCode, Json<OperationView>)> {
    let who = Who::from_user(&user);
    if !who.engineer {
        return Err(ApiError::Forbidden);
    }
    let t = visible(&core, &who, number).await?;
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT title, action FROM ticket_checklist_items WHERE id = $1 AND ticket_id = $2")
            .bind(item)
            .bind(t.id)
            .fetch_optional(&core.db)
            .await?;
    let Some((title, Some(action))) = row else {
        return Err(ApiError::bad_request("invalid_item", "У пункта нет действия каталога."));
    };
    let kind = match action.as_str() {
        "directory.enable" => Kind::Enable,
        "directory.disable" => Kind::Disable,
        "directory.add_member" => Kind::AddMember,
        "directory.create_user" => {
            return Err(ApiError::bad_request("invalid_item", "Учётка создаётся формой «Создать учётку AD»."));
        }
        "directory.offboard" => {
            return Err(ApiError::bad_request("invalid_item", "Увольнение запрашивается формой «Уволить»."));
        }
        _ => return Err(ApiError::bad_request("invalid_item", "Неизвестное действие пункта.")),
    };
    debug_assert!(checklist::ACTIONS.contains(&action.as_str()));
    let account: Uuid = sqlx::query_scalar(
        "SELECT id FROM ad_accounts WHERE lower(sam_account_name) = lower($1) AND NOT is_missing ORDER BY synced_at DESC LIMIT 1",
    )
    .bind(b.login.trim())
    .fetch_optional(&core.db)
    .await?
    .ok_or_else(|| ApiError::bad_request("no_account", "Учётка с таким логином не найдена."))?;
    let group = b.group_dn.map(|g| g.trim().to_string()).filter(|g| !g.is_empty());
    // Ключ — пункт, учётка и группа: повторное нажатие (и другим инженером) не создаёт вторую операцию.
    // После неудачной — новый ключ от её id: выполнение можно повторить.
    let seed = format!("checklist:{item}:{account}:{}", group.as_deref().unwrap_or("-").to_lowercase());
    let hash = |s: &str| -> String {
        let h: String = pult_core::crypto::sha256(s.as_bytes()).iter().take(20).map(|b| format!("{b:02x}")).collect();
        format!("checklist:{h}")
    };
    let mut key = hash(&seed);
    for _ in 0..50 {
        let found: Option<(Uuid, String)> =
            sqlx::query_as("SELECT id, status FROM directory_operations WHERE idempotency_key = $1")
                .bind(&key)
                .fetch_optional(&core.db)
                .await?;
        match found {
            Some((failed, status)) if status == "failed" => key = hash(&format!("{seed}:{failed}")),
            // Уже запрошена (кем угодно из инженеров, видящих заявку): показать её, второй не создавать.
            Some((id, _)) => return Ok((StatusCode::ACCEPTED, Json(ops::view(&core.db, id).await?.localized()))),
            None => break,
        }
    }
    let op = ops::request(
        &core,
        &user,
        NewOperation {
            kind,
            target: Target::Account(account),
            group_dn: group,
            params: Default::default(),
            basis: format!("Заявка #{number}, пункт чек-листа «{title}»."),
            ticket_id: Some(t.id),
            checklist_item_id: Some(item),
            idempotency_key: key,
            own_allowed: false,
        },
    )
    .await?;
    Ok((StatusCode::ACCEPTED, Json(op.localized())))
}

// ------------------------------------------------------------------ Итог операции в заявке

/// Фоновая задача `directory.operation`: выполнить операцию каталога и отразить итог в заявке —
/// комментарий в ленте, запрос доступа «выдан»/«забран», пункт чек-листа выполнен. Итог пишется ровно один раз
/// (`reported_at`): если задача упала после записи в AD, повтор допишет итог, но не продублирует его.
pub async fn run_operation(core: &Core, op: Uuid, last_attempt: bool) -> ApiResult<Value> {
    crate::triggers::guard_operation(core, op, last_attempt).await?;
    let f = ops::execute(core, op, last_attempt).await?;
    follow_up(core, &f.view).await?;
    serde_json::to_value(&f.view).map_err(ApiError::internal)
}

fn outcome(v: &OperationView) -> String {
    let login = &v.login;
    if v.status != "done" {
        let kind = match v.kind.as_str() {
            "group.add_member" => "добавление в группу",
            "group.remove_member" => "исключение из группы",
            "user.update" => "изменение карточки учётки",
            "user.set_flags" => "изменение флагов учётки",
            "user.unlock" => "разблокировка",
            "user.enable" => "включение учётки",
            "user.disable" => "отключение учётки",
            "user.create" => "создание учётки",
            "group.create" => "создание группы",
            "group.update" => "изменение группы",
            "group.delete" => "удаление группы",
            "user.move" => "перенос учётки",
            "user.offboard" => "увольнение",
            "user.reinstate" => "возврат уволенного",
            _ => "сброс пароля",
        };
        let error = v.error.as_deref().unwrap_or("");
        return format!("Операция каталога AD «{kind}» для {login} не выполнена: {error}");
    }
    let group = v.group_dn.as_deref().unwrap_or("");
    let changed = v.changed.unwrap_or(true);
    let text = match (v.kind.as_str(), changed) {
        ("group.add_member", true) => format!("Учётка {login} добавлена в группу {group}."),
        ("group.add_member", false) => format!("Учётка {login} уже была в группе {group}, AD не меняли."),
        ("group.remove_member", true) => format!("Учётка {login} убрана из группы {group}."),
        ("group.remove_member", false) => format!("Учётки {login} не было в группе {group}, AD не меняли."),
        ("user.update", true) => format!("Карточка учётки {login} в AD изменена."),
        ("user.update", false) => format!("Карточка учётки {login} уже была такой, AD не меняли."),
        ("user.set_flags", true) => format!("Флаги учётки {login} изменены."),
        ("user.set_flags", false) => format!("Флаги учётки {login} уже были такими, AD не меняли."),
        ("user.unlock", true) => format!("Учётка {login} разблокирована."),
        ("user.unlock", false) => format!("Учётка {login} не была заблокирована, AD не меняли."),
        ("user.enable", true) => format!("Учётка {login} включена."),
        ("user.enable", false) => format!("Учётка {login} уже была включена, AD не меняли."),
        ("user.disable", true) => format!("Учётка {login} отключена."),
        ("user.disable", false) => format!("Учётка {login} уже была отключена, AD не меняли."),
        ("user.create", _) => {
            let dn = v.created_dn.as_deref().unwrap_or(&v.target_dn);
            let mut text = if v.robot {
                format!(
                    "Учётка {login} создана в AD ({dn}) и включена, при входе нужно сменить пароль. Временный пароль один раз покажется исполнителю пункта «Выдать ПК и пароль»."
                )
            } else {
                format!(
                    "Учётка {login} создана в AD ({dn}) и включена, при входе нужно сменить пароль. Временный пароль — у запросившего."
                )
            };
            // Согласовали другой логин (его заняли до записи) — об этом в заявке.
            let approved = v.params.as_ref().and_then(|p| p.pointer("/create/approved/login")).and_then(|x| x.as_str());
            if let Some(a) = approved.filter(|a| *a != login.as_str()) {
                text.push(' ');
                text.push_str(&format!("Согласован логин {a}, но он оказался занят — создана с логином {login}."));
            }
            if !v.has_account {
                text.push(' ');
                text.push_str(
                    "Учётка ещё не появилась в справочнике: связь с сотрудником установит ближайшая синхронизация.",
                );
            }
            text
        }
        ("group.create", _) => {
            let dn = v.created_dn.as_deref().unwrap_or(&v.target_dn);
            format!("Группа {login} создана в AD ({dn}).")
        }
        ("group.update", true) => format!("Описание и владелец группы {login} изменены."),
        ("group.update", false) => format!("Группа {login} уже была такой, AD не меняли."),
        ("group.delete", _) => format!(
            "Группа {login} удалена из AD ({}). Полное описание группы сохранено в журнале аудита.",
            v.target_dn
        ),
        ("user.move", true) => format!("Учётка {login} перенесена в AD: {}.", after_dn(v)),
        ("user.move", false) => format!("Учётка {login} уже была в этой OU, AD не меняли ({}).", after_dn(v)),
        ("user.offboard", _) => {
            let description =
                v.params.as_ref().and_then(|p| p.pointer("/offboard/description")).and_then(Value::as_str);
            format!(
                "Сотрудник уволен в AD: учётка {login} отключена, убрана из групп, описание «{}», перенесена в архивную OU ({}). Сотрудник — в архиве справочника, вход в Pult закрыт.",
                description.unwrap_or_default(),
                after_dn(v)
            )
        }
        ("user.reinstate", _) => {
            let mut text = format!(
                "Учётка {login} возвращена после увольнения ({}). Доступы, забранные при увольнении, не возвращены — запросите их заново.",
                after_dn(v)
            );
            let list = |path: &str| -> Vec<&str> {
                v.params
                    .as_ref()
                    .and_then(|p| p.pointer(path))
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default()
            };
            let by_access = list("/reinstate/done/access");
            let skipped: Vec<&str> =
                list("/reinstate/done/skipped").into_iter().filter(|g| !by_access.contains(g)).collect();
            if !by_access.is_empty() {
                text.push(' ');
                text.push_str(&format!(
                    "Группы ресурсов «Запроса доступа» не возвращаются — запросите доступ заново: {}.",
                    by_access.join("; ")
                ));
            }
            if !skipped.is_empty() {
                text.push(' ');
                text.push_str(&format!(
                    "Не возвращены группы (вне области или привилегированные): {}.",
                    skipped.join("; ")
                ));
            }
            text
        }
        _ => format!("Пароль учётки {login} сброшен, при входе нужно сменить. Временный пароль — у запросившего."),
    };
    format!("{text} Проверено повторным чтением из AD.")
}

/// DN учётки после операции.
fn after_dn(v: &OperationView) -> &str {
    v.after.as_ref().and_then(|a| a.get("dn")).and_then(Value::as_str).unwrap_or(&v.target_dn)
}

/// Выданный через Pult доступ уволенного сотрудника.
#[derive(sqlx::FromRow)]
struct Granted {
    id: Uuid,
    name: String,
    kind: String,
    group_dn: Option<String>,
    number: Option<i64>,
}

/// Список строк отчёта.
fn list(items: &[String]) -> String {
    if items.is_empty() { "—".to_string() } else { items.join(", ") }
}

/// Группа по DN — первое CN для отчёта.
pub(crate) fn group_label(dn: &str) -> String {
    let value = dn.split_once('=').map_or(dn, |(_, v)| v);
    let mut out = String::new();
    let mut esc = false;
    for c in value.chars() {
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
    out
}

/// Отчёт «что было выдано»: полный — в комментарий заявки, короткий — руководителю (без номеров чужих заявок
/// и без групп вне области записи).
struct OffboardReport {
    full: String,
    manager: String,
}

/// Увольнение выполнено: забрать выданные через Pult доступы (R1) и собрать отчёт «что было выдано» — группы,
/// доступы, принтеры. Доступ через группу, из которой учётку уже убрало увольнение, закрывается сразу; доступ
/// через группу вне области записи или привилегированную — с ошибкой (её убирает администратор); остальное
/// (вручную, вебхук) — отзывом робота.
async fn offboard_report(
    tx: &mut Transaction<'_, Postgres>,
    v: &OperationView,
    by: Option<Uuid>,
    lang: l10n::Lang,
    c: &notify::Ctx,
) -> ApiResult<OffboardReport> {
    let done: pult_directory::offboard::OffboardSteps = v
        .params
        .as_ref()
        .and_then(|p| p.pointer("/offboard/done"))
        .and_then(|d| serde_json::from_value(d.clone()).ok())
        .unwrap_or_default();
    let granted: Vec<Granted> = match v.person_id {
        Some(person) => {
            sqlx::query_as(
                "SELECT q.id, r.name, coalesce(q.granted_kind, r.kind) AS kind,
                        coalesce(q.granted_group_dn, r.group_dn) AS group_dn, t.number
                   FROM access_requests q JOIN access_resources r ON r.id = q.resource_id
                   LEFT JOIN tickets t ON t.id = q.ticket_id
                  WHERE q.person_id = $1 AND q.status = 'done' AND q.pending IS NULL
                  ORDER BY r.name",
            )
            .bind(person)
            .fetch_all(&mut **tx)
            .await?
        }
        None => Vec::new(),
    };
    let (mut resources, mut printers) = (Vec::new(), Vec::new());
    // Те же строки без номеров заявок — для руководителя.
    let (mut resources_short, mut printers_short) = (Vec::new(), Vec::new());
    for g in &granted {
        sqlx::query("UPDATE access_requests SET revoke_reason = 'offboard', revoke_requested_by = $2 WHERE id = $1")
            .bind(g.id)
            .bind(by)
            .execute(&mut **tx)
            .await?;
        robot::queue(tx, g.id, Step::Revoke, by, json!({"operation": v.id, "offboard": true})).await?;
        let state = match g.group_dn.as_deref().filter(|d| robot::by_group(&g.kind, Some(d))) {
            Some(dn) => {
                let in_list = |l: &[String]| l.iter().any(|k| pult_directory::zones::same_dn(k, dn));
                let (outside, privileged) = (in_list(&done.kept), in_list(&done.privileged));
                let kept = outside || privileged;
                let message = if privileged {
                    Some(
                        tr_to(lang, "Привилегированная группа: Pult её не меняет — уберите учётку из группы вручную.")
                            .into_owned(),
                    )
                } else {
                    outside.then(|| {
                        tr_to(lang, "Группа вне области записи: Pult её не меняет — уберите учётку из группы вручную.")
                            .into_owned()
                    })
                };
                let seq: i32 = sqlx::query_scalar("SELECT step_seq FROM access_requests WHERE id = $1")
                    .bind(g.id)
                    .fetch_one(&mut **tx)
                    .await?;
                let o = Outcome {
                    ok: !kept,
                    message,
                    operation: Some(v.id),
                    group_dn: None,
                    by,
                    robot: v.robot,
                    kept: None,
                };
                robot::complete(tx, g.id, Step::Revoke, Some(seq), o, lang, c).await?;
                if privileged {
                    "не забран: привилегированная группа, уберите вручную"
                } else if outside {
                    "не забран: группа вне области записи"
                } else {
                    "забран"
                }
            }
            None => "отзыв поставлен роботу",
        };
        let short = format!("«{}» — {}", g.name, tr_to(lang, state));
        let ticket = g.number.map(|n| format!(", заявка #{n}")).unwrap_or_default();
        let line = format!("{short}{ticket}");
        if g.kind == "printer" {
            printers.push(line);
            printers_short.push(short);
        } else {
            resources.push(line);
            resources_short.push(short);
        }
    }
    let removed: Vec<String> = done.removed.iter().map(|g| group_label(g)).collect();
    let kept: Vec<String> = done.kept.iter().map(|g| group_label(g)).collect();
    let privileged: Vec<String> = done.privileged.iter().map(|g| group_label(g)).collect();
    let head = tr_to(lang, &format!("Что было выдано сотруднику ({}):", v.login)).into_owned();
    let groups = tr_to(lang, &format!("Группы AD (убрана из них): {}", list(&removed))).into_owned();
    let mut full = vec![head.clone(), groups.clone()];
    if !privileged.is_empty() {
        full.push(
            tr_to(
                lang,
                &format!("Привилегированные группы (Pult их не меняет — уберите вручную): {}", list(&privileged)),
            )
            .into_owned(),
        );
    }
    full.extend([
        tr_to(lang, &format!("Группы вне области записи (остались, их меняет администратор): {}", list(&kept)))
            .into_owned(),
        tr_to(lang, &format!("Доступы: {}", list(&resources))).into_owned(),
        tr_to(lang, &format!("Принтеры: {}", list(&printers))).into_owned(),
    ]);
    let manager = [
        head,
        groups,
        tr_to(lang, &format!("Доступы: {}", list(&resources_short))).into_owned(),
        tr_to(lang, &format!("Принтеры: {}", list(&printers_short))).into_owned(),
    ];
    Ok(OffboardReport { full: full.join("\n"), manager: manager.join("\n") })
}

/// Пользователи руководителя (DN из `manager` учётки уволенного). DN сравниваются как DN (регистр, пробелы,
/// экранирование), а не как строки.
async fn manager_users(tx: &mut Transaction<'_, Postgres>, v: &OperationView) -> Result<Vec<Uuid>, sqlx::Error> {
    let dn = v.params.as_ref().and_then(|p| p.pointer("/offboard/done/manager_dn")).and_then(Value::as_str);
    let Some(dn) = dn.filter(|d| !d.is_empty()) else { return Ok(Vec::new()) };
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT DISTINCT u.id, a.dn FROM ad_accounts a JOIN users u ON u.ad_account_id = a.id
          WHERE u.is_active AND NOT a.is_missing",
    )
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.into_iter().filter(|(_, a)| pult_directory::zones::same_dn(a, dn)).map(|(u, _)| u).collect())
}

/// Операция «Выполнить» действительно выдаёт этот доступ: та же операция или добавление того же сотрудника
/// в группу ресурса. Ключ `access:…` может занять кто угодно с правом записи — по одному ключу запрос не закрывается.
async fn grants_request(tx: &mut Transaction<'_, Postgres>, req: Uuid, v: &OperationView) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM access_requests q JOIN access_resources r ON r.id = q.resource_id
                         WHERE q.id = $1
                           AND (q.operation_id = $2
                                OR ($5 = 'group.add_member' AND q.person_id = $4
                                    AND lower($3) IN (lower(r.group_dn), lower(q.granted_group_dn)))))",
    )
    .bind(req)
    .bind(v.id)
    .bind(&v.group_dn)
    .bind(v.person_id)
    .bind(&v.kind)
    .fetch_one(&mut **tx)
    .await
}

pub(crate) async fn follow_up(core: &Core, v: &OperationView) -> ApiResult<()> {
    if !matches!(v.status.as_str(), "done" | "failed") {
        return Ok(());
    }
    let lang = l10n::default_lang(&core.db).await;
    let c = notify::ctx(core).await?;
    let mut tx = core.db.begin().await?;
    // Порядок блокировок — как у робота: запрос доступа, потом заявка.
    let req = sqlx::query_scalar::<_, String>("SELECT idempotency_key FROM directory_operations WHERE id = $1")
        .bind(v.id)
        .fetch_optional(&mut *tx)
        .await?
        .and_then(|k| robot::link(&k));
    if let Some((req, _, _)) = req {
        sqlx::query("SELECT 1 FROM access_requests WHERE id = $1 FOR UPDATE").bind(req).execute(&mut *tx).await?;
    }
    // Увольнение: его доступы будут забраны — заблокировать их до заявки.
    let offboard = v.kind == Kind::Offboard.code() && v.status == "done";
    if offboard && let Some(person) = v.person_id {
        sqlx::query("SELECT 1 FROM access_requests WHERE person_id = $1 AND status = 'done' ORDER BY id FOR UPDATE")
            .bind(person)
            .execute(&mut *tx)
            .await?;
    }
    // Заявка, пункт чек-листа, кто запросил, ключ идемпотентности.
    type Reported = (Option<Uuid>, Option<Uuid>, Option<Uuid>, String);
    let row: Option<Reported> = sqlx::query_as(
        "UPDATE directory_operations SET reported_at = now() WHERE id = $1 AND reported_at IS NULL
         RETURNING ticket_id, checklist_item_id, requested_by, idempotency_key",
    )
    .bind(v.id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((ticket, item, by, key)) = row else {
        // Итог уже в заявке.
        return Ok(());
    };
    let report = if offboard { Some(offboard_report(&mut tx, v, by, lang, &c).await?) } else { None };
    if let Some(ticket) = ticket {
        let t: T = sqlx::query_as(&tickets::select_t("WHERE id = $1")).bind(ticket).fetch_one(&mut *tx).await?;
        let system = Who::system();
        let note = NewComment {
            body: tr_to(lang, &outcome(v)).into_owned(),
            internal: true,
            author_name: Some(tr_to(lang, "Каталог AD").into_owned()),
            source: "system".into(),
            ..Default::default()
        };
        tickets::insert_comment(&mut tx, t.id, &system, &note).await?;
        if let Some(r) = &report {
            let note = NewComment {
                body: r.full.clone(),
                internal: true,
                author_name: Some(tr_to(lang, "Каталог AD").into_owned()),
                source: "system".into(),
                ..Default::default()
            };
            tickets::insert_comment(&mut tx, t.id, &system, &note).await?;
        }
        tickets::event(
            &mut tx,
            t.id,
            by,
            "directory.operation",
            Value::Null,
            json!({"kind": v.kind, "status": v.status, "robot": v.robot}),
        )
        .await?;
        tickets::ping(&mut tx, &t).await?;
    }
    if v.status == "done"
        && let Some(item) = item
    {
        sqlx::query(
            "UPDATE ticket_checklist_items SET done_at = now(), done_by = $2 WHERE id = $1 AND done_at IS NULL",
        )
        .bind(item)
        .bind(by)
        .execute(&mut *tx)
        .await?;
    }
    // Запрос доступа: робот — по своему ключу, «Выполнить» — если операция и правда выдаёт этот доступ.
    if let Some((req, step, seq)) = robot::link(&key) {
        let genuine = match seq {
            Some(_) => v.robot,
            None => grants_request(&mut tx, req, v).await?,
        };
        if genuine {
            let o = Outcome {
                ok: v.status == "done",
                message: v.error.as_deref().map(|e| tr_to(lang, e).into_owned()),
                operation: Some(v.id),
                group_dn: (v.kind == "group.add_member").then(|| v.group_dn.clone()).flatten(),
                by,
                robot: v.robot,
                kept: None,
            };
            robot::complete(&mut tx, req, step, seq, o, lang, &c).await?;
        }
    }
    // Отчёт о выданном — руководителю уволенного (если он известен в AD): без номеров заявок и групп вне области.
    if let Some(r) = &report {
        let note = json!({"title": v.login, "operation": v.id, "text": r.manager});
        for u in manager_users(&mut tx, v).await? {
            pult_core::notify::notify(&mut *tx, u, "directory.offboard_report", note.clone()).await?;
        }
    }
    // Операция шага сценария: шаг проверит итог своей задачей.
    crate::scenario::on_operation(&mut tx, &key).await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(kind: &str, status: &str, changed: bool) -> OperationView {
        OperationView {
            id: Uuid::nil(),
            kind: kind.into(),
            status: status.into(),
            person_id: None,
            login: "ivanov".into(),
            target_dn: String::new(),
            group_dn: Some("CN=Buh,DC=x".into()),
            params: None,
            ticket_number: None,
            basis: String::new(),
            requested_by: Some(Uuid::nil()),
            requested_by_name: None,
            robot: false,
            before: None,
            after: None,
            changed: Some(changed),
            verified: Some(status == "done"),
            error: (status != "done").then(|| "нет прав".into()),
            has_password: false,
            created_dn: None,
            approval: None,
            decided_by_name: None,
            decision_comment: None,
            for_person_name: None,
            for_person_department: None,
            has_account: true,
            number: 1,
            reverts: None,
            reverts_number: None,
            reverted_by: None,
            revertible: false,
            created_at: OffsetDateTime::UNIX_EPOCH,
            finished_at: None,
        }
    }

    #[test]
    fn outcome_texts() {
        assert!(outcome(&op("group.add_member", "done", true)).contains("добавлена в группу CN=Buh,DC=x"));
        assert!(outcome(&op("group.add_member", "done", false)).contains("уже была в группе"));
        assert!(outcome(&op("user.unlock", "done", true)).contains("разблокирована"));
        assert!(outcome(&op("user.unlock", "failed", false)).contains("не выполнена: нет прав"));
        assert!(outcome(&op("group.remove_member", "done", true)).contains("убрана из группы CN=Buh,DC=x"));
        assert!(outcome(&op("user.update", "done", false)).contains("уже была такой"));
        assert!(outcome(&op("user.set_flags", "failed", false)).contains("«изменение флагов учётки»"));
        let mut created = op("user.create", "done", true);
        created.created_dn = Some("CN=Иванов Иван,OU=New,DC=x".into());
        assert!(outcome(&created).contains("создана в AD (CN=Иванов Иван,OU=New,DC=x)"));
        assert!(!outcome(&created).contains("Согласован логин"));
        created.params = Some(serde_json::json!({"create": {"approved": {"login": "i.ivanov"}}}));
        created.has_account = false;
        let text = outcome(&created);
        assert!(text.contains("Согласован логин i.ivanov") && text.contains("ближайшая синхронизация"), "{text}");
        assert!(outcome(&op("user.create", "failed", false)).contains("«создание учётки» для ivanov не выполнена"));
        let mut g = op("group.create", "done", true);
        g.target_dn = "CN=Kassa,OU=Groups,DC=x".into();
        assert!(outcome(&g).contains("Группа ivanov создана в AD (CN=Kassa,OU=Groups,DC=x)"));
        assert!(outcome(&op("group.update", "done", false)).contains("уже была такой"));
        assert!(outcome(&op("group.delete", "failed", false)).contains("«удаление группы» для ivanov не выполнена"));
        assert!(outcome(&op("group.delete", "done", true)).contains("журнале аудита"));
    }

    #[test]
    fn resource_validation() {
        let base = || ResourceInput {
            kind: "ad_group".into(),
            name: " Бухгалтерия ".into(),
            description: String::new(),
            group_dn: Some("CN=Buh,OU=Groups,DC=x".into()),
            path: Some("\\\\fs\\buh".into()),
            program: Some("1C".into()),
            extension_id: Some(Uuid::nil()),
            owner_id: Uuid::nil(),
            is_active: true,
            new_group: None,
            ticket_number: None,
        };
        let ok = validated(base()).unwrap();
        // Новая группа: без DN, только для «Группа AD».
        let new_group = || Some(group_ops::NewGroupInput { name: "Касса".into(), ..Default::default() });
        let g = validated(ResourceInput { group_dn: None, new_group: new_group(), ..base() }).unwrap();
        assert!(g.group_dn.is_none() && g.new_group.is_some());
        assert!(validated(ResourceInput { new_group: new_group(), ..base() }).is_err(), "и DN, и новая группа");
        assert!(
            validated(ResourceInput { kind: "share".into(), group_dn: None, new_group: new_group(), ..base() })
                .is_err()
        );
        assert_eq!(ok.name, "Бухгалтерия");
        assert!(ok.path.is_none() && ok.program.is_none() && ok.extension_id.is_none(), "лишние поля — не для группы");
        assert!(validated(ResourceInput { group_dn: None, ..base() }).is_err(), "группе нужен DN");
        assert!(validated(ResourceInput { group_dn: Some("Бухгалтерия".into()), ..base() }).is_err());
        assert!(validated(ResourceInput { kind: "share".into(), group_dn: None, ..base() }).is_ok());
        let share = validated(ResourceInput { kind: "share".into(), ..base() }).unwrap();
        assert_eq!(share.path.as_deref(), Some("\\\\fs\\buh"));
        assert!(validated(ResourceInput { kind: "printer".into(), ..base() }).is_ok());
        assert!(validated(ResourceInput { kind: "printer".into(), group_dn: None, ..base() }).is_err());
        let app = validated(ResourceInput { kind: "application".into(), group_dn: None, ..base() }).unwrap();
        assert_eq!(app.program.as_deref(), Some("1C"));
        assert!(validated(ResourceInput { kind: "external".into(), ..base() }).is_err(), "внешний — без группы");
        let ext = validated(ResourceInput { kind: "external".into(), group_dn: None, ..base() }).unwrap();
        assert_eq!(ext.extension_id, Some(Uuid::nil()));
        assert!(
            validated(ResourceInput { kind: "external".into(), group_dn: None, extension_id: None, ..base() }).is_err()
        );
        assert!(validated(ResourceInput { kind: "manual".into(), group_dn: None, ..base() }).is_ok());
        assert!(validated(ResourceInput { kind: "other".into(), ..base() }).is_err(), "«прочее» стало «ручным»");
    }

    #[test]
    fn access_until_limits() {
        let now = OffsetDateTime::UNIX_EPOCH + Duration::days(20_000);
        assert_eq!(check_until(None, now).unwrap(), None);
        assert!(check_until(Some(now - Duration::hours(1)), now).is_err(), "в прошлом");
        assert!(check_until(Some(now + Duration::days(30)), now).is_ok());
        assert!(check_until(Some(now + Duration::days(6 * 366)), now).is_err(), "дальше 5 лет");
    }
}
