//! Принтеры для принт-сервера (план «управление объектами AD», П0) и пункт чек-листа «Подключить принтеры кабинета».
//!
//! - Принтер — оборудование типа с кодом `printer` («Принтер / МФУ»): кабинет, модель, IP, MAC, очередь
//!   (`\\сервер\очередь`), группа AD (`PRN-<очередь>`).
//! - Таблица для владельца: предлагаемая очередь `<кабинет>-<модель>` латиницей и группа `PRN-<очередь>`;
//!   выгрузка CSV (для принт-сервера и `deploy/ad/new-printer-groups.ps1`), значения с `= + - @` экранируются.
//! - Сверка «Оборудование ↔ группы» — чтением AD учёткой чтения.
//! - Сверка «Оборудование ↔ очереди сервера печати»: сервер печати — ПК с агентом, у которого есть принтеры с
//!   общим доступом (инвентаризация агента). Очередь без принтера в «Оборудовании», принтер без очереди,
//!   IP порта очереди не тот, что в «Оборудовании».
//! - Пункт чек-листа `printers.room`: принтеры кабинета сотрудника (модель, IP) — в тексте пункта; какие из них
//!   уже есть на ПК сотрудника — по инвентаризации ([`room_printers`]).

use crate::{
    access, objects,
    pc_inventory::{self, PrinterTarget, unc_host},
    tickets::{T, Who},
};
use axum::{
    Json,
    extract::{FromRef, Path, Query, State},
    http::header,
    response::{IntoResponse, Response},
};
use pult_core::{
    ApiError, ApiResult, Core, CurrentUser,
    l10n::{Lang, tr_to},
    settings::{self, LocaleSettings},
};
use pult_directory::groups::{Found, Groups};
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};
use std::{collections::HashSet, net::IpAddr};
use utoipa::{IntoParams, ToSchema};
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

/// Действие пункта чек-листа «Подключить принтеры кабинета».
pub const ROOM_ACTION: &str = "printers.room";
/// Код типа оборудования «Принтер / МФУ».
pub const TYPE_CODE: &str = "printer";
/// Префикс групп принтеров.
pub const GROUP_PREFIX: &str = "PRN-";
/// Длина имени очереди: `PRN-` + очередь укладывается в 64 символа имени группы.
const QUEUE_MAX: usize = 40;
/// Принтеров в таблице — не больше.
const MAX_ROWS: i64 = 2000;

pub fn routes<S>() -> OpenApiRouter<S>
where
    S: Clone + Send + Sync + 'static,
    Core: FromRef<S>,
{
    OpenApiRouter::new().routes(routes!(list_printers)).routes(routes!(export_printers)).routes(routes!(room_printers))
}

// ------------------------------------------------------------------ Имена очередей и групп

fn translit(c: char) -> Option<&'static str> {
    Some(match c {
        'а' => "a",
        'б' => "b",
        'в' => "v",
        'г' => "g",
        'д' => "d",
        'е' | 'ё' | 'э' => "e",
        'ж' => "zh",
        'з' => "z",
        'и' => "i",
        'й' | 'ы' => "y",
        'к' => "k",
        'л' => "l",
        'м' => "m",
        'н' => "n",
        'о' => "o",
        'п' => "p",
        'р' => "r",
        'с' => "s",
        'т' => "t",
        'у' => "u",
        'ф' => "f",
        'х' => "kh",
        'ц' => "ts",
        'ч' => "ch",
        'ш' => "sh",
        'щ' => "shch",
        'ъ' | 'ь' => "",
        'ю' => "yu",
        'я' => "ya",
        _ => return None,
    })
}

/// Латиница, цифры и дефисы: кириллица — транслитом, прочее — дефис, дефисы не подряд и не по краям.
pub fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        let lower = c.to_lowercase().next().unwrap_or(c);
        if let Some(t) = translit(lower) {
            if c != lower {
                // Заглавная кириллица — заглавная первая буква транслита.
                let mut it = t.chars();
                if let Some(f) = it.next() {
                    out.push(f.to_ascii_uppercase());
                    out.push_str(it.as_str());
                }
            } else {
                out.push_str(t);
            }
        } else if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// Предлагаемая очередь: `<кабинет>-<модель>`, не длиннее [`QUEUE_MAX`]. Без кабинета или модели — нет.
pub fn proposed_queue(room: &str, model: &str) -> Option<String> {
    let (room, model) = (slug(room), slug(model));
    if room.is_empty() || model.is_empty() {
        return None;
    }
    let q: String = format!("{room}-{model}").chars().take(QUEUE_MAX).collect();
    Some(q.trim_end_matches('-').to_string())
}

/// Имя очереди из `\\сервер\очередь` (или само имя).
pub fn queue_name(path: &str) -> &str {
    path.trim().rsplit(['\\', '/']).next().unwrap_or("").trim()
}

/// Группа принтера: `PRN-<очередь>`.
pub fn group_name(queue: &str) -> Option<String> {
    let q = slug(queue);
    (!q.is_empty()).then(|| format!("{GROUP_PREFIX}{}", q.chars().take(QUEUE_MAX).collect::<String>()))
}

/// CN из DN: `CN=PRN-305-HP,OU=…` → `PRN-305-HP`.
pub fn cn_of(dn: &str) -> Option<String> {
    let first = dn.split(',').next()?.trim();
    let (k, v) = first.split_once('=')?;
    k.trim().eq_ignore_ascii_case("cn").then(|| v.trim().replace('\\', ""))
}

/// Одинаковые очереди у разных принтеров — `-2`, `-3`… (сравнение без учёта регистра).
fn dedupe(taken: &mut HashSet<String>, q: String) -> String {
    if taken.insert(q.to_lowercase()) {
        return q;
    }
    for n in 2.. {
        let suffix = format!("-{n}");
        let base: String = q.chars().take(QUEUE_MAX.saturating_sub(suffix.len())).collect();
        let c = format!("{}{suffix}", base.trim_end_matches('-'));
        if taken.insert(c.to_lowercase()) {
            return c;
        }
    }
    unreachable!()
}

/// Ячейка CSV: формулы не исполняются (`=`, `+`, `-`, `@`, таб и CR в начале — с апострофом), разделитель `;`.
pub fn csv_cell(s: &str) -> String {
    let s = if s.starts_with(['=', '+', '-', '@', '\t', '\r']) { format!("'{s}") } else { s.to_string() };
    if s.contains([';', '"', '\n', '\r']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s }
}

// ------------------------------------------------------------------ Таблица

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PrinterRow {
    pub asset_id: Uuid,
    pub name: String,
    pub site_name: Option<String>,
    pub room: Option<String>,
    pub model: Option<String>,
    pub ip: Option<String>,
    pub mac: Option<String>,
    /// Очередь из карточки (`\\сервер\очередь`).
    pub queue: Option<String>,
    /// Группа AD из карточки (DN).
    pub group_dn: Option<String>,
    /// Предлагаемая очередь: из карточки или `<кабинет>-<модель>`.
    pub proposed_queue: Option<String>,
    /// Предлагаемая группа: из карточки или `PRN-<очередь>`.
    pub proposed_group: Option<String>,
    /// Ресурс «Запросов доступа» с этой группой.
    pub resource_id: Option<Uuid>,
    /// Сверка с AD: `ok` — группа есть; `missing` — группы из карточки нет; `found` — группа с предлагаемым
    /// именем есть, но в карточке не указана (`found_dn`); `absent` — группы нет и в карточке пусто;
    /// пусто — не проверялось.
    pub ad: Option<String>,
    pub found_dn: Option<String>,
    /// Сверка с очередями серверов печати: `ok`; `ip_mismatch` — IP порта очереди не тот; `other_name` —
    /// очередь с тем же IP, но другим именем; `missing` — очереди нет; пусто — серверов печати с агентом нет.
    pub server: Option<String>,
    /// Найденная очередь: `\\сервер\очередь`.
    pub server_queue: Option<String>,
    /// IP порта найденной очереди.
    pub server_ip: Option<String>,
}

/// Очередь с общим доступом на сервере печати (из инвентаризации агента).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ServerQueue {
    /// Имя сервера печати (ПК с агентом).
    pub server: String,
    pub queue: String,
    pub ip: Option<String>,
    pub driver: Option<String>,
    /// Ожидаемая группа: `PRN-<очередь>`.
    pub group: Option<String>,
    /// Сверка группы с AD: `found` — есть, `absent` — нет; пусто — не проверялось.
    pub ad: Option<String>,
    /// Адреса самого сервера печати (для очереди из карточки вида `\\10.0.0.5\очередь`).
    #[serde(skip)]
    pub server_ips: Vec<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PrinterTable {
    pub rows: Vec<PrinterRow>,
    /// Есть тип оборудования «Принтер / МФУ».
    pub has_type: bool,
    /// Группы проверены в AD.
    pub checked: bool,
    /// Серверы печати по инвентаризации агента: ПК с принтерами с общим доступом.
    pub servers: Vec<String>,
    /// Очереди серверов печати, которым нет принтера в «Оборудовании» (ни по имени, ни по IP).
    pub orphan_queues: Vec<ServerQueue>,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct PrinterQuery {
    /// Сверить группы с AD (чтение учёткой чтения).
    #[serde(default)]
    pub check: bool,
}

#[derive(sqlx::FromRow)]
struct Raw {
    asset_id: Uuid,
    name: String,
    site_name: Option<String>,
    room: Option<String>,
    model: Option<String>,
    ip: Option<String>,
    mac: Option<String>,
    queue: Option<String>,
    group_dn: Option<String>,
    resource_id: Option<Uuid>,
}

fn can_view(user: &CurrentUser) -> bool {
    user.grants.has(&objects::MANAGE_ASSETS) || user.grants.has(&access::RESOURCES)
}

fn clean(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

async fn build(core: &Core, check: bool, grants: &pult_core::rbac::Grants) -> ApiResult<PrinterTable> {
    let has_type: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM asset_types WHERE code = $1)")
        .bind(TYPE_CODE)
        .fetch_one(&core.db)
        .await?;
    let raw: Vec<Raw> = sqlx::query_as(
        "SELECT a.id AS asset_id, a.name, s.name AS site_name, a.room, a.attributes->>'model' AS model,
                a.attributes->>'ip' AS ip, a.attributes->>'mac' AS mac, a.attributes->>'queue' AS queue,
                a.attributes->>'group_dn' AS group_dn,
                (SELECT r.id FROM access_resources r
                  WHERE r.group_dn IS NOT NULL AND lower(r.group_dn) = lower(trim(a.attributes->>'group_dn'))
                  ORDER BY r.is_active DESC, r.created_at LIMIT 1) AS resource_id
           FROM assets a
           JOIN asset_types t ON t.id = a.type_id AND t.code = $1
           LEFT JOIN sites s ON s.id = a.site_id
          WHERE a.status <> 'retired'
          ORDER BY s.name NULLS LAST, lower(a.room) NULLS LAST, a.name
          LIMIT $2",
    )
    .bind(TYPE_CODE)
    .bind(MAX_ROWS)
    .fetch_all(&core.db)
    .await?;
    // Очереди из карточек заняты первыми — предлагаемые к ним не совпадут.
    let mut taken: HashSet<String> = raw
        .iter()
        .filter_map(|r| r.queue.as_deref().map(queue_name).filter(|q| !q.is_empty()).map(str::to_lowercase))
        .collect();
    let mut rows = Vec::with_capacity(raw.len());
    for r in raw {
        let (room, model, queue, group_dn) = (clean(r.room), clean(r.model), clean(r.queue), clean(r.group_dn));
        let proposed_queue = match queue.as_deref().map(queue_name).filter(|q| !q.is_empty()) {
            Some(q) => Some(q.to_string()),
            None => proposed_queue(room.as_deref().unwrap_or(""), model.as_deref().unwrap_or(&r.name))
                .map(|q| dedupe(&mut taken, q)),
        };
        let proposed_group = match group_dn.as_deref() {
            Some(dn) => cn_of(dn),
            None => proposed_queue.as_deref().and_then(group_name),
        };
        rows.push(PrinterRow {
            asset_id: r.asset_id,
            name: r.name,
            site_name: r.site_name,
            room,
            model,
            ip: clean(r.ip),
            mac: clean(r.mac),
            queue,
            group_dn,
            proposed_queue,
            proposed_group,
            resource_id: r.resource_id,
            ad: None,
            found_dn: None,
            server: None,
            server_queue: None,
            server_ip: None,
        });
    }
    let queues = server_queues(core).await?;
    let mut servers: Vec<String> = queues.iter().map(|q| q.server.clone()).collect();
    servers.sort_by_key(|s| s.to_lowercase());
    servers.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    let mut orphan_queues = reconcile(&mut rows, queues);
    let mut checked = false;
    if check && let Some(g) = Groups::open(core, grants).await? {
        // Все группы — одним подключением к DC: группа из карточки (DN) или предлагаемое имя.
        let asks: Vec<(usize, bool, String)> = rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| match (&r.group_dn, &r.proposed_group) {
                (Some(dn), _) => Some((i, true, dn.clone())),
                (None, Some(name)) => Some((i, false, name.clone())),
                _ => None,
            })
            .collect();
        // Группы очередей без принтера — тем же подключением.
        let orphan_asks: Vec<(usize, String)> =
            orphan_queues.iter().enumerate().filter_map(|(i, q)| Some((i, q.group.clone()?))).collect();
        let mut names: Vec<String> = asks.iter().map(|(_, _, s)| s.clone()).collect();
        names.extend(orphan_asks.iter().map(|(_, g)| g.clone()));
        let mut found = g.resolve_all(&names).await?;
        let orphan_found = found.split_off(asks.len().min(found.len()));
        for ((i, _), f) in orphan_asks.into_iter().zip(orphan_found) {
            orphan_queues[i].ad = Some(if matches!(f, Found::One(_)) { "found" } else { "absent" }.into());
        }
        for ((i, by_dn, _), f) in asks.into_iter().zip(found) {
            let row = &mut rows[i];
            match (by_dn, f) {
                (true, Found::One(_)) => row.ad = Some("ok".into()),
                (true, _) => row.ad = Some("missing".into()),
                (false, Found::One(dn)) => {
                    row.ad = Some("found".into());
                    row.found_dn = Some(dn);
                }
                (false, _) => row.ad = Some("absent".into()),
            }
        }
        checked = true;
    }
    Ok(PrinterTable { rows, has_type, checked, servers, orphan_queues })
}

/// Очереди с общим доступом на ПК с агентом (серверы печати), не больше [`MAX_ROWS`].
async fn server_queues(core: &Core) -> ApiResult<Vec<ServerQueue>> {
    type Row = (String, Vec<String>, sqlx::types::Json<pc_inventory::Printer>);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT d.hostname, ARRAY(SELECT host(a) FROM unnest(d.ip_addrs) a), p.v
           FROM device_inventory i
           JOIN devices d ON d.id = i.device_id AND d.is_active
           CROSS JOIN LATERAL jsonb_array_elements(i.printers) AS p(v)
          WHERE i.printers IS NOT NULL AND p.v->>'shared' = 'true'
          ORDER BY lower(d.hostname)
          LIMIT $1",
    )
    .bind(MAX_ROWS)
    .fetch_all(&core.db)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(server, server_ips, sqlx::types::Json(p))| {
            let queue = p.share()?.to_string();
            Some(ServerQueue {
                ip: p.address(),
                driver: p.driver.clone(),
                group: group_name(&queue),
                ad: None,
                server,
                queue,
                server_ips,
            })
        })
        .collect())
}

/// Сверка принтеров «Оборудования» с очередями серверов печати. Очередь принтера — из карточки
/// (`\\сервер\очередь`: тогда только на этом сервере; сервер указан адресом IP — сравнивается с адресами
/// сервера печати) или предлагаемая; не нашлась по имени — ищется по адресу принтера (IP или короткое имя узла).
/// Возвращает очереди, которым принтера не нашлось. Серверов печати нет — строки не трогаются.
pub fn reconcile(rows: &mut [PrinterRow], queues: Vec<ServerQueue>) -> Vec<ServerQueue> {
    if queues.is_empty() {
        return Vec::new();
    }
    let short = |h: &str| h.split('.').next().unwrap_or(h).to_lowercase();
    let mut used = vec![false; queues.len()];
    for r in rows.iter_mut() {
        let host = r.queue.as_deref().and_then(unc_host);
        let name = r.queue.as_deref().map(queue_name).filter(|q| !q.is_empty()).or(r.proposed_queue.as_deref());
        let host_ip = host.as_deref().and_then(|h| h.parse::<IpAddr>().ok());
        let on_server = |q: &ServerQueue| match (host.as_deref(), host_ip) {
            (None, _) => true,
            (Some(_), Some(ip)) => q.server_ips.iter().any(|a| a.parse::<IpAddr>().ok() == Some(ip)),
            (Some(h), None) => short(&q.server) == h,
        };
        let by_name = name.and_then(|n| queues.iter().position(|q| on_server(q) && q.queue.eq_ignore_ascii_case(n)));
        let ip = r.ip.as_deref().and_then(pc_inventory::addr_key);
        let qkey = |q: &ServerQueue| q.ip.as_deref().and_then(pc_inventory::addr_key);
        let by_ip = || {
            let ip = ip.as_deref()?;
            queues.iter().position(|q| qkey(q).as_deref() == Some(ip))
        };
        let (found, status) = match by_name {
            Some(i) => {
                let mismatch = matches!((ip.as_deref(), qkey(&queues[i]).as_deref()),
                    (Some(a), Some(b)) if a != b && pc_inventory::same_kind(a, b));
                (Some(i), if mismatch { "ip_mismatch" } else { "ok" })
            }
            None => match by_ip() {
                Some(i) => (Some(i), "other_name"),
                None => (None, "missing"),
            },
        };
        r.server = Some(status.into());
        if let Some(i) = found {
            used[i] = true;
            r.server_queue = Some(format!("\\\\{}\\{}", queues[i].server, queues[i].queue));
            r.server_ip = queues[i].ip.clone();
        }
    }
    queues.into_iter().zip(used).filter(|(_, u)| !u).map(|(q, _)| q).collect()
}

/// Принтеры из «Оборудования»: предлагаемые очереди и группы, сверка с группами AD.
#[utoipa::path(get, path = "/api/admin/helpdesk/printers", tag = "helpdesk", params(PrinterQuery),
    responses((status = 200, body = PrinterTable)))]
async fn list_printers(
    State(core): State<Core>,
    user: CurrentUser,
    Query(q): Query<PrinterQuery>,
) -> ApiResult<Json<PrinterTable>> {
    if !can_view(&user) {
        return Err(ApiError::Forbidden);
    }
    Ok(Json(build(&core, q.check, &user.grants).await?))
}

/// Столбцы выгрузки — латиницей: её читают скрипты (`deploy/ad/new-printer-groups.ps1`).
const CSV_HEADER: [&str; 9] = ["room", "model", "ip", "mac", "queue", "group", "group_dn", "name", "site"];

pub fn to_csv(rows: &[PrinterRow]) -> String {
    let mut out = String::from("\u{feff}");
    out.push_str(&CSV_HEADER.join(";"));
    out.push_str("\r\n");
    for r in rows {
        let cells = [
            r.room.as_deref(),
            r.model.as_deref(),
            r.ip.as_deref(),
            r.mac.as_deref(),
            r.proposed_queue.as_deref(),
            r.proposed_group.as_deref(),
            r.group_dn.as_deref(),
            Some(r.name.as_str()),
            r.site_name.as_deref(),
        ];
        let line: Vec<String> = cells.iter().map(|c| csv_cell(c.unwrap_or(""))).collect();
        out.push_str(&line.join(";"));
        out.push_str("\r\n");
    }
    out
}

/// Выгрузка таблицы принтеров в CSV.
#[utoipa::path(get, path = "/api/admin/helpdesk/printers/export", tag = "helpdesk",
    responses((status = 200, description = "CSV", content_type = "text/csv")))]
async fn export_printers(State(core): State<Core>, user: CurrentUser) -> Result<Response, ApiError> {
    if !can_view(&user) {
        return Err(ApiError::Forbidden);
    }
    let t = build(&core, false, &user.grants).await?;
    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (header::CONTENT_DISPOSITION, "attachment; filename=\"pult-printers.csv\""),
            (header::CACHE_CONTROL, "no-store"),
        ],
        to_csv(&t.rows),
    )
        .into_response())
}

// ------------------------------------------------------------------ Пункт чек-листа

/// Принтер кабинета из «Оборудования».
#[derive(Debug, sqlx::FromRow)]
struct RoomAsset {
    id: Uuid,
    name: String,
    model: Option<String>,
    ip: Option<String>,
    queue: Option<String>,
}

/// Кабинет сотрудника: из заявки или его карточки.
async fn room_of(ex: impl sqlx::PgExecutor<'_>, t: &T) -> ApiResult<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT coalesce(nullif(trim(t.contact_room), ''), nullif(trim(p.room), ''))
           FROM tickets t LEFT JOIN persons p ON p.id = t.requester_id WHERE t.id = $1",
    )
    .bind(t.id)
    .fetch_optional(ex)
    .await?
    .flatten())
}

/// Принтеры кабинета (площадка заявки или без площадки), не больше 20.
async fn room_assets(ex: impl sqlx::PgExecutor<'_>, t: &T, room: &str) -> ApiResult<Vec<RoomAsset>> {
    Ok(sqlx::query_as(
        "SELECT a.id, a.name, nullif(trim(a.attributes->>'model'), '') AS model,
                nullif(trim(a.attributes->>'ip'), '') AS ip, nullif(trim(a.attributes->>'queue'), '') AS queue
           FROM assets a JOIN asset_types ty ON ty.id = a.type_id AND ty.code = $1
          WHERE lower(trim(a.room)) = lower($2) AND a.status <> 'retired'
            AND ($3::uuid IS NULL OR a.site_id IS NULL OR a.site_id = $3)
          ORDER BY a.name LIMIT 20",
    )
    .bind(TYPE_CODE)
    .bind(room)
    .bind(t.site_id)
    .fetch_all(ex)
    .await?)
}

/// Текст пункта «Подключить принтеры кабинета»: кабинет — из заявки или карточки сотрудника, принтеры — из
/// «Оборудования» (модель, IP). Кабинет не известен — текст как есть.
pub(crate) async fn room_title(tx: &mut Transaction<'_, Postgres>, t: &T, title: &str) -> ApiResult<String> {
    let Some(room) = room_of(&mut **tx, t).await? else { return Ok(title.to_string()) };
    let printers = room_assets(&mut **tx, t, &room).await?;
    let list = if printers.is_empty() {
        let s: LocaleSettings = settings::load(&mut **tx).await?;
        tr_to(Lang::parse(&s.default_locale), "в «Оборудовании» принтеров нет").into_owned()
    } else {
        printers
            .iter()
            .map(|RoomAsset { name, model, ip, .. }| {
                let m = model.as_deref().unwrap_or(name);
                match ip {
                    Some(ip) => format!("{m} ({ip})"),
                    None => m.to_string(),
                }
            })
            .collect::<Vec<_>>()
            .join("; ")
    };
    Ok(format!("{title} {room}: {list}").chars().take(300).collect())
}

/// Принтер кабинета и есть ли он на ПК сотрудника.
#[derive(Debug, Serialize, ToSchema)]
pub struct RoomPrinter {
    pub asset_id: Uuid,
    pub name: String,
    pub model: Option<String>,
    pub ip: Option<String>,
    /// Очередь из карточки (`\\сервер\очередь`).
    pub queue: Option<String>,
    /// Подключён на ПК сотрудника (по очереди или IP); пусто — нет данных.
    pub on_pc: Option<bool>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RoomPrinters {
    /// Кабинет сотрудника; пусто — не указан ни в заявке, ни в карточке.
    pub room: Option<String>,
    pub printers: Vec<RoomPrinter>,
}

/// Принтеры кабинета сотрудника для пункта «Подключить принтеры кабинета»: какие уже есть на его ПК по
/// инвентаризации агента (сотрудник — заявитель).
#[utoipa::path(get, path = "/api/helpdesk/tickets/{number}/room-printers", tag = "helpdesk",
    params(("number" = i64, Path)), responses((status = 200, body = RoomPrinters)))]
async fn room_printers(
    State(core): State<Core>,
    user: CurrentUser,
    Path(number): Path<i64>,
) -> ApiResult<Json<RoomPrinters>> {
    let who = Who::from_user(&user);
    if !who.engineer {
        return Err(ApiError::Forbidden);
    }
    let t = access::visible(&core, &who, number).await?;
    let Some(room) = room_of(&core.db, &t).await? else {
        return Ok(Json(RoomPrinters { room: None, printers: Vec::new() }));
    };
    let assets = room_assets(&core.db, &t, &room).await?;
    let persons: Vec<Uuid> = t.requester_id.into_iter().collect();
    let pcs = pc_inventory::load(&core.db, &persons).await?;
    let pc = t.requester_id.and_then(|p| pcs.get(&p));
    let printers = assets
        .into_iter()
        .map(|a| {
            let mut target = PrinterTarget::default();
            target.add_queue(a.queue.as_deref());
            target.add_ip(a.ip.as_deref());
            let on_pc = pc.filter(|_| !target.is_empty()).and_then(|pc| pc.has_printer(&target));
            RoomPrinter { asset_id: a.id, name: a.name, model: a.model, ip: a.ip, queue: a.queue, on_pc }
        })
        .collect();
    Ok(Json(RoomPrinters { room: Some(room), printers }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_and_group_names() {
        assert_eq!(slug("Каб. 305"), "Kab-305");
        assert_eq!(slug("  HP LaserJet Pro M404dn  "), "HP-LaserJet-Pro-M404dn");
        assert_eq!(slug("Бухгалтерия / 2 этаж"), "Bukhgalteriya-2-etazh");
        assert_eq!(slug("щука-ёж"), "shchuka-ezh");
        assert_eq!(slug("--"), "");
        assert_eq!(proposed_queue("305", "Kyocera ECOSYS M2040dn").as_deref(), Some("305-Kyocera-ECOSYS-M2040dn"));
        assert_eq!(proposed_queue("", "HP"), None);
        let long = proposed_queue("Кабинет руководителя", "HP Color LaserJet Enterprise Flow MFP M776").unwrap();
        assert!(long.len() <= QUEUE_MAX && !long.ends_with('-'), "{long}");
        assert_eq!(group_name("305-HP").as_deref(), Some("PRN-305-HP"));
        assert_eq!(group_name("  "), None);
        assert_eq!(queue_name("\\\\print01\\305-HP"), "305-HP");
        assert_eq!(queue_name("305-HP"), "305-HP");
        assert_eq!(cn_of("CN=PRN-305-HP,OU=Printers,DC=corp,DC=local").as_deref(), Some("PRN-305-HP"));
        assert_eq!(cn_of("OU=Printers,DC=corp"), None);
        // Только то, что пропускает deploy/ad/new-printer-groups.ps1: ^PRN-[A-Za-z0-9-]{1,60}$
        let g = group_name(&proposed_queue("Каб. 1", "Принтер «Б»").unwrap()).unwrap();
        assert!(g.starts_with("PRN-") && g[4..].chars().all(|c| c.is_ascii_alphanumeric() || c == '-'), "{g}");
    }

    #[test]
    fn duplicate_queues_get_suffixes() {
        let mut taken = HashSet::from(["305-hp".to_string()]);
        assert_eq!(dedupe(&mut taken, "305-HP".into()), "305-HP-2");
        assert_eq!(dedupe(&mut taken, "305-HP".into()), "305-HP-3");
        assert_eq!(dedupe(&mut taken, "306-HP".into()), "306-HP");
        let long = "X".repeat(QUEUE_MAX);
        taken.insert(long.to_lowercase());
        let d = dedupe(&mut taken, long);
        assert!(d.len() <= QUEUE_MAX && d.ends_with("-2"), "{d}");
    }

    fn row(queue: Option<&str>, proposed: &str, ip: Option<&str>) -> PrinterRow {
        PrinterRow {
            asset_id: Uuid::nil(),
            name: proposed.into(),
            site_name: None,
            room: None,
            model: None,
            ip: ip.map(Into::into),
            mac: None,
            queue: queue.map(Into::into),
            group_dn: None,
            proposed_queue: Some(proposed.into()),
            proposed_group: group_name(proposed),
            resource_id: None,
            ad: None,
            found_dn: None,
            server: None,
            server_queue: None,
            server_ip: None,
        }
    }

    fn sq(server: &str, queue: &str, ip: Option<&str>) -> ServerQueue {
        ServerQueue {
            server: server.into(),
            queue: queue.into(),
            ip: ip.map(Into::into),
            driver: None,
            group: group_name(queue),
            ad: None,
            server_ips: Vec::new(),
        }
    }

    #[test]
    fn print_server_reconciliation() {
        let mut rows = vec![
            row(None, "305-HP", Some("10.0.0.21")),
            row(Some("\\\\print02.corp.local\\306-HP"), "306-HP", Some("10.0.0.22")),
            row(None, "307-Kyocera", Some("10.0.0.23")),
            row(None, "308-HP", Some("10.0.0.24")),
            row(None, "309-HP", None),
        ];
        let queues = vec![
            sq("PRINT01", "305-hp", Some("10.0.0.21")),
            sq("PRINT01", "306-HP", Some("10.0.0.22")),
            sq("PRINT02", "306-HP", Some("10.0.0.99")),
            sq("PRINT01", "Kyocera-307", Some("10.0.0.23")),
            sq("PRINT01", "Бухгалтерия", None),
        ];
        let orphans = reconcile(&mut rows, queues);
        let st: Vec<Option<&str>> = rows.iter().map(|r| r.server.as_deref()).collect();
        assert_eq!(st, [Some("ok"), Some("ip_mismatch"), Some("other_name"), Some("missing"), Some("missing")]);
        assert_eq!(rows[0].server_queue.as_deref(), Some("\\\\PRINT01\\305-hp"), "имя без учёта регистра");
        assert_eq!(
            (rows[1].server_queue.as_deref(), rows[1].server_ip.as_deref()),
            (Some("\\\\PRINT02\\306-HP"), Some("10.0.0.99")),
            "очередь из карточки — только на своём сервере"
        );
        assert_eq!(rows[2].server_queue.as_deref(), Some("\\\\PRINT01\\Kyocera-307"), "найдена по IP");
        let left: Vec<(&str, &str)> = orphans.iter().map(|q| (q.server.as_str(), q.queue.as_str())).collect();
        assert_eq!(left, [("PRINT01", "306-HP"), ("PRINT01", "Бухгалтерия")], "очереди без принтера");
        assert_eq!(orphans[0].group.as_deref(), Some("PRN-306-HP"));
        // Очередь из карточки по адресу сервера; адрес принтера — имя узла.
        let mut rows = vec![
            row(Some("\\\\10.0.0.5\\305-HP"), "305-HP", Some("10.0.0.21")),
            row(Some("\\\\10.0.0.6\\306-HP"), "306-HP", None),
            row(None, "307-HP", Some("prn307.corp.local")),
        ];
        let mut a = sq("PRINT01", "305-HP", Some("10.0.0.21"));
        a.server_ips = vec!["10.0.0.5".into()];
        let mut b = sq("PRINT01", "306-HP", None);
        b.server_ips = vec!["10.0.0.5".into()];
        let c = sq("PRINT01", "Kyocera-307", Some("PRN307"));
        let orphans = reconcile(&mut rows, vec![a, b, c]);
        let st: Vec<Option<&str>> = rows.iter().map(|r| r.server.as_deref()).collect();
        assert_eq!(st, [Some("ok"), Some("missing"), Some("other_name")], "{orphans:?}");
        // Серверов печати нет — сверки нет.
        let mut rows = vec![row(None, "305-HP", None)];
        assert!(reconcile(&mut rows, Vec::new()).is_empty());
        assert_eq!(rows[0].server, None);
    }

    #[test]
    fn csv_escapes_formulas() {
        assert_eq!(csv_cell("=HYPERLINK(\"x\")"), "\"'=HYPERLINK(\"\"x\"\")\"");
        assert_eq!(csv_cell("+7 495"), "'+7 495");
        assert_eq!(csv_cell("-1"), "'-1");
        assert_eq!(csv_cell("@SUM(A1)"), "'@SUM(A1)");
        assert_eq!(csv_cell("a;b"), "\"a;b\"");
        assert_eq!(csv_cell("10.0.0.21"), "10.0.0.21");
        let row = PrinterRow {
            asset_id: Uuid::nil(),
            name: "=cmd|' /C calc'!A0".into(),
            site_name: None,
            room: Some("305".into()),
            model: Some("HP".into()),
            ip: Some("10.0.0.21".into()),
            mac: None,
            queue: None,
            group_dn: None,
            proposed_queue: Some("305-HP".into()),
            proposed_group: Some("PRN-305-HP".into()),
            resource_id: None,
            ad: None,
            found_dn: None,
            server: None,
            server_queue: None,
            server_ip: None,
        };
        let csv = to_csv(&[row]);
        let line = csv.lines().nth(1).unwrap();
        assert_eq!(line, "305;HP;10.0.0.21;;305-HP;PRN-305-HP;;'=cmd|' /C calc'!A0;");
        assert!(csv.starts_with("\u{feff}room;model;ip;mac;queue;group;group_dn;name;site"));
    }
}
