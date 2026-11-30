//! Оборудование и программы ПК из отчёта агента: приём, карточка ПК, поиск «где стоит программа».
//!
//! Агент присылает сведения при запуске и когда портал попросит (`want_inventory`: сведений нет
//! или им больше суток). Каждый раз они целиком заменяют прежние — история не копится.
//!
//! Принтеры ПК и сетевые ярлыки и диски вошедших пользователей — только у агента новой версии: у старого
//! поля нет, и в базе остаётся NULL («нет данных»), а не пустой список.

use crate::perm;
use axum::{
    Json,
    extract::{Query, State},
};
use pult_api_types::{DeviceDisk, DevicePrinter, HardwareInventory, InstalledSoftware, NetworkLink};
use pult_core::{ApiError, ApiResult, Core, CurrentUser};
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction, types::Json as Jsonb};
use std::collections::HashSet;
use time::OffsetDateTime;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

const MAX_DISKS: usize = 64;
const MAX_SOFTWARE: usize = 5000;
/// Принтеров с одного ПК (на сервере печати — его очереди) — не больше.
const MAX_PRINTERS: usize = 500;
/// Сетевых ярлыков и дисков с одного ПК — не больше (у агента — до 100 на пользователя, 500 всего).
const MAX_LINKS: usize = 500;
/// Сведения старше — агент получает `want_inventory`.
const FRESH_HOURS: i32 = 24;
const MAX_HITS: i64 = 500;

/// Невидимые символы направления и нулевой ширины: в имени программы ими можно перевернуть текст
/// (U+202E перед «exe.txt» показывает «txt.exe») или сделать два одинаковых на вид имени.
fn invisible(c: char) -> bool {
    matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{061C}' | '\u{FEFF}')
}

/// Строка от агента: без управляющих и невидимых символов, не длиннее `n`.
fn clip(s: Option<&str>, n: usize) -> Option<String> {
    s.map(|v| v.trim().chars().filter(|c| !c.is_control() && !invisible(*c)).take(n).collect::<String>())
        .filter(|v| !v.is_empty())
}

/// Заглушки производителя вместо модели и серийного номера («To be filled by O.E.M.», «0000…»).
pub fn placeholder(s: &str) -> bool {
    let l = s.trim().to_ascii_lowercase();
    l.chars().all(|c| matches!(c, '0' | ' ' | '-' | '.'))
        || matches!(
            l.as_str(),
            "to be filled by o.e.m."
                | "default string"
                | "system serial number"
                | "system product name"
                | "system manufacturer"
                | "chassis serial number"
                | "not specified"
                | "not applicable"
                | "none"
                | "n/a"
                | "na"
                | "oem"
                | "o.e.m."
                | "123456789"
                | "invalid"
                | "unknown"
        )
}

/// Проверенные сведения: строки обрезаны, заглушки убраны, программы без повторов.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Clean {
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub serial_number: Option<String>,
    pub bios_version: Option<String>,
    pub cpu: Option<String>,
    pub memory_mb: Option<i64>,
    pub disks: Vec<DeviceDisk>,
    pub software: Vec<InstalledSoftware>,
    pub printers: Option<Vec<DevicePrinter>>,
    pub network_links: Option<Vec<NetworkLink>>,
}

/// Сетевой путь от агента: `\\сервер\…`, обратные слэши, без завершающего слэша.
fn unc(s: &str, n: usize) -> Option<String> {
    let v = clip(Some(s), n)?.replace('/', "\\");
    let v = v.trim_end_matches('\\');
    (v.starts_with("\\\\") && v.len() > 2 && !v[2..].starts_with(['\\', '?', '.'])).then(|| v.to_string())
}

/// Адрес принтера: IPv4 или IPv6 в обычной записи либо имя узла (буквы, цифры, `.`, `-`, `_`) как есть.
fn host(s: Option<&str>) -> Option<String> {
    let v = s?.trim().trim_start_matches('[').trim_end_matches(']');
    if let Ok(a) = v.parse::<std::net::IpAddr>() {
        return Some(a.to_string());
    }
    let name = !v.is_empty()
        && v.len() <= 253
        && !v.starts_with(['.', '-'])
        && v.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'));
    name.then(|| v.to_string())
}

fn clean_printers(list: &[DevicePrinter]) -> Vec<DevicePrinter> {
    let mut seen = HashSet::new();
    list.iter()
        .filter_map(|p| {
            let name = clip(Some(&p.name), 260)?;
            let user = clip(p.user.as_deref(), 100);
            seen.insert((name.to_lowercase(), user.as_deref().map(str::to_lowercase))).then(|| DevicePrinter {
                network: p.network || unc(&name, 260).is_some(),
                port: clip(p.port.as_deref(), 260),
                ip: host(p.ip.as_deref()),
                driver: clip(p.driver.as_deref(), 260),
                default: p.default,
                shared: p.shared,
                share_name: if p.shared { clip(p.share_name.as_deref(), 260) } else { None },
                user,
                name,
            })
        })
        .take(MAX_PRINTERS)
        .collect()
}

fn clean_links(list: &[NetworkLink]) -> Vec<NetworkLink> {
    let mut seen = HashSet::new();
    list.iter()
        .filter(|l| matches!(l.kind.as_str(), "shortcut" | "drive"))
        .filter_map(|l| {
            let target = unc(&l.target, 500)?;
            let name = clip(Some(&l.name), 260)?;
            let user = clip(l.user.as_deref(), 100);
            seen.insert((l.kind.clone(), name.to_lowercase(), user.as_deref().map(str::to_lowercase)))
                .then(|| NetworkLink { kind: l.kind.clone(), name, target, user })
        })
        .take(MAX_LINKS)
        .collect()
}

pub fn clean(r: &HardwareInventory) -> Clean {
    let text = |s: &Option<String>, n: usize| clip(s.as_deref(), n).filter(|v| !placeholder(v));
    let mut seen = HashSet::new();
    let software = r
        .software
        .iter()
        .filter_map(|s| {
            let name = clip(Some(&s.name), 300)?;
            let version = clip(s.version.as_deref(), 100);
            seen.insert((name.to_lowercase(), version.clone())).then(|| InstalledSoftware {
                name,
                version,
                publisher: clip(s.publisher.as_deref(), 200),
            })
        })
        .take(MAX_SOFTWARE)
        .collect();
    let disks = r
        .disks
        .iter()
        .filter_map(|d| {
            let size_gb = d.size_gb.min(1 << 20);
            Some(DeviceDisk { name: clip(Some(&d.name), 10)?, size_gb, free_gb: d.free_gb.min(size_gb) })
        })
        .take(MAX_DISKS)
        .collect();
    Clean {
        manufacturer: text(&r.manufacturer, 200),
        model: text(&r.model, 200),
        serial_number: text(&r.serial_number, 100),
        bios_version: text(&r.bios_version, 200),
        cpu: clip(r.cpu.as_deref(), 200).map(|c| c.split_whitespace().collect::<Vec<_>>().join(" ")),
        memory_mb: r.memory_mb.filter(|m| (1..=1 << 30).contains(m)).and_then(|m| i64::try_from(m).ok()),
        disks,
        software,
        printers: r.printers.as_deref().map(clean_printers),
        network_links: r.network_links.as_deref().map(clean_links),
    }
}

/// Заменить сведения ПК. Вызывается в транзакции отчёта: строка `devices` уже заблокирована, два
/// отчёта одного ПК не смешают списки программ. Чаще раза в 10 минут не заменяются (ключ агента не
/// превратить в способ нагружать базу); пустой список программ прежний не стирает — это сбой чтения
/// реестра, а не ПК без программ.
pub async fn store(tx: &mut Transaction<'_, Postgres>, device: Uuid, c: &Clean) -> ApiResult<()> {
    let n = sqlx::query(
        "INSERT INTO device_inventory (device_id, manufacturer, model, serial_number, bios_version, cpu, memory_mb, disks,
                                       printers, network_links)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
         ON CONFLICT (device_id) DO UPDATE
            SET manufacturer = EXCLUDED.manufacturer, model = EXCLUDED.model, serial_number = EXCLUDED.serial_number,
                bios_version = EXCLUDED.bios_version, cpu = EXCLUDED.cpu, memory_mb = EXCLUDED.memory_mb,
                disks = EXCLUDED.disks, printers = EXCLUDED.printers, network_links = EXCLUDED.network_links,
                collected_at = now()
          WHERE device_inventory.collected_at < now() - interval '10 minutes'",
    )
    .bind(device)
    .bind(&c.manufacturer)
    .bind(&c.model)
    .bind(&c.serial_number)
    .bind(&c.bios_version)
    .bind(&c.cpu)
    .bind(c.memory_mb)
    .bind(Jsonb(&c.disks))
    .bind(c.printers.as_ref().map(Jsonb))
    .bind(c.network_links.as_ref().map(Jsonb))
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if n == 0 || c.software.is_empty() {
        return Ok(());
    }
    sqlx::query("DELETE FROM device_software WHERE device_id = $1").bind(device).execute(&mut **tx).await?;
    sqlx::query(
        "INSERT INTO device_software (device_id, name, version, publisher)
         SELECT $1, s.n, s.v, s.p FROM unnest($2::text[], $3::text[], $4::text[]) AS s(n, v, p)",
    )
    .bind(device)
    .bind(c.software.iter().map(|s| s.name.clone()).collect::<Vec<_>>())
    .bind(c.software.iter().map(|s| s.version.clone()).collect::<Vec<_>>())
    .bind(c.software.iter().map(|s| s.publisher.clone()).collect::<Vec<_>>())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Нужны ли порталу свежие сведения: их нет или им больше суток.
pub async fn wanted(core: &Core, device: Uuid) -> ApiResult<bool> {
    let fresh: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM device_inventory
                         WHERE device_id = $1 AND collected_at > now() - make_interval(hours => $2))",
    )
    .bind(device)
    .bind(FRESH_HOURS)
    .fetch_one(&core.db)
    .await?;
    Ok(!fresh)
}

/// Оборудование и программы ПК (карточка ПК).
#[derive(Debug, Serialize, ToSchema)]
pub struct DeviceInventory {
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub serial_number: Option<String>,
    pub bios_version: Option<String>,
    pub cpu: Option<String>,
    /// Оперативная память, МБ.
    pub memory_mb: Option<i64>,
    pub disks: Vec<DeviceDisk>,
    pub software: Vec<InstalledSoftware>,
    /// Принтеры ПК; `null` — агент их не собирает (старая версия или не Windows).
    pub printers: Option<Vec<DevicePrinter>>,
    /// Сетевые ярлыки и диски вошедших пользователей; `null` — агент их не собирает.
    pub network_links: Option<Vec<NetworkLink>>,
    /// Когда агент собрал сведения.
    #[serde(with = "time::serde::rfc3339")]
    pub collected_at: OffsetDateTime,
}

type InventoryRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Jsonb<Vec<DeviceDisk>>,
    Option<Jsonb<Vec<DevicePrinter>>>,
    Option<Jsonb<Vec<NetworkLink>>>,
    OffsetDateTime,
);

pub async fn load(core: &Core, device: Uuid) -> ApiResult<Option<DeviceInventory>> {
    let row: Option<InventoryRow> = sqlx::query_as(
        "SELECT manufacturer, model, serial_number, bios_version, cpu, memory_mb, disks, printers, network_links,
                collected_at
           FROM device_inventory WHERE device_id = $1",
    )
    .bind(device)
    .fetch_optional(&core.db)
    .await?;
    let Some((
        manufacturer,
        model,
        serial_number,
        bios_version,
        cpu,
        memory_mb,
        Jsonb(disks),
        printers,
        links,
        collected_at,
    )) = row
    else {
        return Ok(None);
    };
    let software: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT name, version, publisher FROM device_software WHERE device_id = $1 ORDER BY lower(name), version",
    )
    .bind(device)
    .fetch_all(&core.db)
    .await?;
    Ok(Some(DeviceInventory {
        manufacturer,
        model,
        serial_number,
        bios_version,
        cpu,
        memory_mb,
        disks,
        software: software
            .into_iter()
            .map(|(name, version, publisher)| InstalledSoftware { name, version, publisher })
            .collect(),
        printers: printers.map(|Jsonb(p)| p),
        network_links: links.map(|Jsonb(l)| l),
        collected_at,
    }))
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct SoftwareQuery {
    /// Часть названия программы, от 3 символов.
    pub q: String,
}

#[derive(Debug, Serialize, ToSchema, sqlx::FromRow)]
pub struct SoftwareHit {
    pub device_id: Uuid,
    pub hostname: String,
    pub name: String,
    pub version: Option<String>,
    pub publisher: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_seen_at: Option<OffsetDateTime>,
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// На каких ПК стоит программа: поиск по части названия среди включённых ПК (до 500 строк).
#[utoipa::path(get, path = "/api/remote/software", tag = "remote", params(SoftwareQuery),
    responses((status = 200, body = Vec<SoftwareHit>), (status = 400, description = "Слишком короткий запрос")))]
pub async fn search_software(
    State(core): State<Core>,
    user: CurrentUser,
    Query(q): Query<SoftwareQuery>,
) -> ApiResult<Json<Vec<SoftwareHit>>> {
    user.require(&perm::DEVICE_VIEW)?;
    let q: String = q.q.trim().chars().filter(|c| !c.is_control()).take(100).collect();
    // От трёх символов: так поиск идёт по триграммному индексу, а не перебором всех программ.
    if q.chars().count() < 3 {
        return Err(ApiError::bad_request("query_too_short", "Введите хотя бы 3 символа.".to_string()));
    }
    let rows = sqlx::query_as::<_, SoftwareHit>(
        "SELECT d.id AS device_id, d.hostname, s.name, s.version, s.publisher, d.last_seen_at
           FROM device_software s JOIN devices d ON d.id = s.device_id
          WHERE d.is_active AND lower(s.name) LIKE '%' || $1 || '%'
          ORDER BY lower(s.name), s.version, lower(d.hostname) LIMIT $2",
    )
    .bind(escape_like(&q.to_lowercase()))
    .bind(MAX_HITS)
    .fetch_all(&core.db)
    .await?;
    Ok(Json(rows))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders() {
        for s in ["To be filled by O.E.M.", "Default string", "0", "00000000", " ", "N/A", "System Serial Number"] {
            assert!(placeholder(s), "{s}");
        }
        for s in ["5CG1234XYZ", "OptiPlex 7090", "Dell Inc."] {
            assert!(!placeholder(s), "{s}");
        }
    }

    #[test]
    fn invisible_characters_are_removed() {
        assert_eq!(clip(Some("Evil\u{202E}exe.txt\u{200B}"), 100).as_deref(), Some("Evilexe.txt"));
        assert_eq!(clip(Some("\u{FEFF}\u{2066}"), 100), None);
        assert_eq!(clip(Some("Компас-3D v21"), 100).as_deref(), Some("Компас-3D v21"));
    }

    #[test]
    fn cleaning() {
        let sw = |n: &str, v: Option<&str>| InstalledSoftware {
            name: n.into(),
            version: v.map(Into::into),
            publisher: None,
        };
        let r = HardwareInventory {
            manufacturer: Some("  Dell Inc. ".into()),
            model: Some("To be filled by O.E.M.".into()),
            serial_number: Some("00000000".into()),
            cpu: Some("Intel(R) Core(TM) i5-10500   CPU @ 3.10GHz".into()),
            memory_mb: Some(0),
            disks: vec![DeviceDisk { name: "C:".into(), size_gb: 100, free_gb: 500 }],
            software: vec![
                sw("7-Zip", Some("24.08")),
                sw("7-zip", Some("24.08")),
                sw("7-Zip", Some("23.01")),
                sw(" ", None),
            ],
            ..Default::default()
        };
        let c = clean(&r);
        assert_eq!(c.manufacturer.as_deref(), Some("Dell Inc."));
        assert_eq!((c.model, c.serial_number, c.memory_mb), (None, None, None));
        assert_eq!(c.cpu.as_deref(), Some("Intel(R) Core(TM) i5-10500 CPU @ 3.10GHz"));
        assert_eq!(c.disks[0].free_gb, 100, "свободно не больше размера");
        assert_eq!(c.software.len(), 2, "повтор и пустое имя отброшены");
    }

    #[test]
    fn printers_and_links_cleaning() {
        let p = |name: &str, user: Option<&str>| DevicePrinter {
            name: name.into(),
            user: user.map(Into::into),
            ip: Some(" 10.0.0.21 ".into()),
            share_name: Some("x".into()),
            ..Default::default()
        };
        let link = |kind: &str, target: &str| NetworkLink {
            kind: kind.into(),
            name: "Склад".into(),
            target: target.into(),
            user: None,
        };
        let r = HardwareInventory {
            printers: Some(vec![
                p("HP 305", None),
                p("hp 305", None),
                p("\\\\print01\\305-HP", Some("ivanov")),
                p("\\\\print01\\305-HP", Some("petrov")),
                p("\u{202E}", None),
            ]),
            network_links: Some(vec![
                link("shortcut", "//fs01/sklad/"),
                link("shortcut", "C:\\x"),
                link("url", "\\\\x\\y"),
                link("drive", "\\\\?\\C:\\x"),
            ]),
            ..Default::default()
        };
        let c = clean(&r);
        let printers = c.printers.unwrap();
        let names: Vec<(&str, Option<&str>)> = printers.iter().map(|p| (p.name.as_str(), p.user.as_deref())).collect();
        assert_eq!(
            names,
            [("HP 305", None), ("\\\\print01\\305-HP", Some("ivanov")), ("\\\\print01\\305-HP", Some("petrov"))]
        );
        assert_eq!(printers[0].ip.as_deref(), Some("10.0.0.21"));
        assert_eq!(host(Some("[FE80::1]")).as_deref(), Some("fe80::1"));
        assert_eq!(host(Some("prn305.corp.local")).as_deref(), Some("prn305.corp.local"));
        assert_eq!(host(Some("prn 305; drop")), None);
        assert_eq!(host(Some("\\\\evil\\x")), None);
        assert!(!printers[0].network && printers[1].network, "сетевой — по имени \\\\сервер\\очередь");
        assert_eq!(printers[0].share_name, None, "без общего доступа имя общего ресурса не нужно");
        let links = c.network_links.unwrap();
        assert_eq!(links.len(), 1, "{links:?}");
        assert_eq!(links[0].target, "\\\\fs01\\sklad");
        let old = clean(&HardwareInventory::default());
        assert_eq!((old.printers, old.network_links), (None, None), "старый агент — нет данных");
    }

    #[test]
    fn like_escaping() {
        assert_eq!(escape_like("100%_a\\b"), "100\\%\\_a\\\\b");
    }
}
