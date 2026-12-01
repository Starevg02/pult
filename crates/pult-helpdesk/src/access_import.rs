//! Импорт ресурсов «папка/диск» из CSV: название, путь, группа (DN или имя — сверяется с AD учёткой чтения).
//! Сначала предпросмотр, потом создание; владельца назначает администратор. Источник CSV — например,
//! `deploy/ad/export-gpp-shortcuts.ps1` (ярлыки GPP с нацеливанием на группу).

use crate::{
    access::{self, RESOURCES, ResourceInput},
    import::parse_csv,
    printers::slug,
};
use axum::{
    Json,
    extract::{FromRef, State},
};
use pult_core::{ApiError, ApiResult, Core, CurrentUser};
use pult_directory::groups::{Found, Groups};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use utoipa::ToSchema;
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

/// Не больше строк за один импорт.
const MAX_ROWS: usize = 1000;
/// Не больше 1 МБ текста.
const MAX_BYTES: usize = 1024 * 1024;

pub fn routes<S>() -> OpenApiRouter<S>
where
    S: Clone + Send + Sync + 'static,
    Core: FromRef<S>,
{
    OpenApiRouter::new().routes(routes!(import_resources))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ResourceImport {
    /// Текст CSV: столбцы «название», «путь», «группа» (`name`, `path`, `group`), разделитель `;` или `,`.
    pub csv: String,
    /// Владелец всех импортируемых ресурсов.
    pub owner_id: Uuid,
    /// Только предпросмотр (по умолчанию).
    #[serde(default = "yes")]
    pub dry_run: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, ToSchema, PartialEq, Eq)]
pub struct ResourceImportRow {
    /// Номер строки в файле (с заголовком).
    pub line: usize,
    pub name: String,
    pub path: Option<String>,
    /// Группа, как в файле.
    pub group: String,
    /// Найденная в AD группа.
    pub group_dn: Option<String>,
    /// `new`, `exists`, `duplicate`, `group_not_found`, `group_ambiguous`, `invalid`.
    pub status: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ResourceImportResult {
    pub rows: Vec<ResourceImportRow>,
    /// Создано ресурсов (0 — предпросмотр).
    pub created: usize,
}

/// Столбцы по заголовку: название, путь, группа — по-русски или по-английски (сравнение — латиницей).
fn columns(header: &[String]) -> Option<(usize, Option<usize>, usize)> {
    let find = |names: &[&str]| {
        header.iter().position(|h| {
            let h = slug(h.trim_start_matches('\u{feff}')).to_lowercase();
            names.contains(&h.as_str())
        })
    };
    Some((find(&["nazvanie", "name", "imya"])?, find(&["put", "path"]), find(&["gruppa", "group"])?))
}

/// Апостроф защиты от формул (`'=…`, `'-…`, как в выгрузках Pult и `export-gpp-shortcuts.ps1`) снимается.
fn unquote(s: &str) -> &str {
    match s.strip_prefix('\'') {
        Some(rest) if rest.starts_with(['=', '+', '-', '@']) => rest,
        _ => s,
    }
}

/// Имя группы без домена: `CORP\Бухгалтерия` → `Бухгалтерия`. DN — как есть.
fn group_of(s: &str) -> String {
    let s = s.trim();
    if pult_directory::zones::is_dn(s) && s.contains('=') {
        return s.to_string();
    }
    s.rsplit('\\').next().unwrap_or(s).trim().to_string()
}

/// Строки файла до сверки с AD: пустые пропускаются, неверные — `invalid`, повтор названия — `duplicate`.
fn parse_rows(text: &str) -> ApiResult<Vec<ResourceImportRow>> {
    let rows = parse_csv(text);
    let Some((header, body)) = rows.split_first() else {
        return Err(ApiError::bad_request("invalid_import", "Файл пустой."));
    };
    let Some((ni, pi, gi)) = columns(header) else {
        return Err(ApiError::bad_request("invalid_import", "Нужны столбцы «название», «путь», «группа»."));
    };
    if body.len() > MAX_ROWS {
        return Err(ApiError::bad_request("invalid_import", "Не больше 1000 строк за один импорт."));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (i, r) in body.iter().enumerate() {
        let cell = |k: usize| r.get(k).map(|s| unquote(s.trim()).to_string()).unwrap_or_default();
        let (name, group) = (cell(ni), group_of(&cell(gi)));
        let path = pi.map(cell).filter(|p| !p.is_empty());
        if name.is_empty() && group.is_empty() && path.is_none() {
            continue;
        }
        let invalid = name.is_empty()
            || name.chars().count() > 200
            || group.is_empty()
            || group.chars().count() > 500
            || path.as_ref().is_some_and(|p| p.chars().count() > 500);
        let status = if invalid {
            "invalid"
        } else if !seen.insert(name.to_lowercase()) {
            "duplicate"
        } else {
            "new"
        };
        out.push(ResourceImportRow { line: i + 2, name, path, group, group_dn: None, status: status.into() });
    }
    Ok(out)
}

/// Импорт ресурсов «папка/диск»: предпросмотр (`dry_run`) или создание строк со статусом `new`.
#[utoipa::path(post, path = "/api/admin/helpdesk/access/import", tag = "helpdesk", request_body = ResourceImport,
    responses((status = 200, body = ResourceImportResult)))]
async fn import_resources(
    State(core): State<Core>,
    user: CurrentUser,
    Json(b): Json<ResourceImport>,
) -> ApiResult<Json<ResourceImportResult>> {
    user.require(&RESOURCES)?;
    if b.csv.len() > MAX_BYTES {
        return Err(ApiError::bad_request("invalid_import", "Файл больше 1 МБ."));
    }
    if b.csv.contains('\u{fffd}') {
        return Err(ApiError::bad_request(
            "invalid_import",
            "Файл не в кодировке UTF-8: сохраните его как «CSV UTF-8» и загрузите снова.",
        ));
    }
    let mut rows = parse_rows(&b.csv)?;
    let Some(groups) = Groups::open(&core, &user.grants).await? else {
        return Err(ApiError::bad_request("ad_not_configured", "Домен AD не настроен."));
    };
    for r in rows.iter_mut().filter(|r| r.status == "new") {
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM access_resources WHERE lower(name) = lower($1))")
                .bind(&r.name)
                .fetch_one(&core.db)
                .await?;
        if exists {
            r.status = "exists".into();
        }
    }
    // Группы — одним подключением к DC и с общим таймаутом.
    let asks: Vec<String> = rows.iter().filter(|r| r.status == "new").map(|r| r.group.clone()).collect();
    let found = groups.resolve_all(&asks).await?;
    for (r, f) in rows.iter_mut().filter(|r| r.status == "new").zip(found) {
        match f {
            Found::One(dn) => r.group_dn = Some(dn),
            Found::Missing => r.status = "group_not_found".into(),
            Found::Ambiguous => r.status = "group_ambiguous".into(),
        }
    }
    let mut created = 0;
    if !b.dry_run {
        let mut tx = core.db.begin().await?;
        for r in rows.iter().filter(|r| r.status == "new") {
            let input = access::validated(ResourceInput {
                kind: "share".into(),
                name: r.name.clone(),
                description: String::new(),
                group_dn: r.group_dn.clone(),
                path: r.path.clone(),
                program: None,
                extension_id: None,
                owner_id: b.owner_id,
                is_active: true,
                new_group: None,
                ticket_number: None,
            })?;
            access::insert_resource(&mut tx, &user, &input, "csv").await?;
            created += 1;
        }
        tx.commit().await?;
    }
    Ok(Json(ResourceImportResult { rows, created }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_rows() {
        let csv = "\u{feff}Название;Путь;Группа\r\n\
                   Бухгалтерия;\\\\fs01\\buh;CORP\\Бухгалтерия-папка\r\n\
                   ;;\r\n\
                   бухгалтерия;\\\\fs01\\buh2;G2\r\n\
                   Склад;;CN=Sklad,OU=Groups,DC=corp,DC=local\r\n\
                   Без группы;\\\\fs01\\x;\r\n";
        let rows = parse_rows(csv).unwrap();
        assert_eq!(rows.len(), 4, "{rows:?}");
        assert_eq!((rows[0].line, rows[0].group.as_str(), rows[0].status.as_str()), (2, "Бухгалтерия-папка", "new"));
        assert_eq!(rows[0].path.as_deref(), Some("\\\\fs01\\buh"));
        assert_eq!(rows[1].status, "duplicate", "то же название без учёта регистра");
        assert_eq!((rows[2].group.as_str(), rows[2].path.as_deref()), ("CN=Sklad,OU=Groups,DC=corp,DC=local", None));
        assert_eq!(rows[3].status, "invalid");
        // Выгрузка export-gpp-shortcuts.ps1: латинские заголовки, другой порядок.
        let rows = parse_rows("group,name,path\nG1,Docs,\\\\fs\\docs\n").unwrap();
        assert_eq!((rows[0].name.as_str(), rows[0].group.as_str()), ("Docs", "G1"));
        assert!(parse_rows("a;b;c\n1;2;3\n").is_err(), "без нужных столбцов");
        // Ячейки, защищённые от формул апострофом, возвращаются как были.
        let rows = parse_rows("name;path;group\n'=Docs;\\\\fs\\d;'-Group\n").unwrap();
        assert_eq!((rows[0].name.as_str(), rows[0].group.as_str()), ("=Docs", "-Group"));
        assert_eq!(unquote("'обычный"), "'обычный", "апостроф без формулы не трогаем");
        assert!(parse_rows("").is_err());
    }
}
