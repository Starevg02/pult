//! Что есть на ПК сотрудника по инвентаризации агента (ADR-0008, этап Р1): подключён ли принтер, есть ли
//! сетевой ярлык или диск на папку. Агент только читает — портал ничего на ПК не ставит.
//!
//! - ПК сотрудника — где он сейчас в системе (сессии агента) и ПК из «Оборудования», за который он отвечает
//!   (карточка, принятая из обнаруженных агентом).
//! - Пути сравниваются без учёта регистра, слэшей и домена в имени сервера (`\\print01.corp.local\305-HP`
//!   и `\\PRINT01\305-hp` — одна очередь); принтеры — ещё и по адресу порта TCP/IP (IP или короткое имя узла).
//! - «Нет данных» (`None`) — у сотрудника нет ПК с агентом, который собирает принтеры и ярлыки.
//! - Подключения, ярлыки и диски задаёт сам пользователь ПК: это только отметки «подключён / ярлык есть» для
//!   инженера и сверки, по ним ничего не выдаётся и не снимается.

use serde::Deserialize;
use sqlx::types::Json as Jsonb;
use std::{collections::HashMap, net::IpAddr};
use uuid::Uuid;

/// Принтер из инвентаризации (`device_inventory.printers`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Printer {
    pub name: String,
    #[serde(default)]
    pub port: Option<String>,
    #[serde(default)]
    pub ip: Option<String>,
    #[serde(default)]
    pub driver: Option<String>,
    #[serde(default)]
    pub shared: bool,
    #[serde(default)]
    pub share_name: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
}

/// Сетевой ярлык или диск из инвентаризации (`device_inventory.network_links`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Link {
    pub target: String,
    #[serde(default)]
    pub user: Option<String>,
}

/// Сетевой путь для сравнения: `\\сервер\папка\…` в нижнем регистре, обратные слэши, без повторов и
/// завершающего слэша, сервер — без домена (адрес IP — как есть). Не сетевой путь — `None`.
pub fn unc_key(s: &str) -> Option<String> {
    let s = s.trim().replace('/', "\\");
    let rest = s.strip_prefix("\\\\")?;
    let mut parts = rest.split('\\').filter(|p| !p.trim().is_empty());
    let host = parts.next()?.trim().to_lowercase();
    if host == "?" || host == "." {
        return None;
    }
    let host = if host.parse::<IpAddr>().is_ok() { host } else { host.split('.').next()?.to_string() };
    let mut key = format!("\\\\{host}");
    for p in parts {
        key.push('\\');
        key.push_str(&p.trim().to_lowercase());
    }
    Some(key)
}

/// Имя сервера из сетевого пути (как в [`unc_key`]).
pub fn unc_host(s: &str) -> Option<String> {
    unc_key(s)?.trim_start_matches('\\').split('\\').next().map(str::to_string)
}

/// Адрес из имени порта TCP/IP (`IP_10.0.0.21`, `10.0.0.21`, `10.0.0.21_1`) или из записи адреса.
pub fn port_ip(port: &str) -> Option<IpAddr> {
    let p = port.trim().trim_start_matches('[').trim_end_matches(']');
    let p = p.strip_prefix("IP_").or_else(|| p.strip_prefix("ip_")).unwrap_or(p);
    p.parse().ok().or_else(|| p.split('_').next()?.parse().ok())
}

/// Адрес принтера для сравнения: IP в обычной записи (IPv4 и IPv6) или короткое имя узла в нижнем регистре
/// (`PRN305.corp.local` → `prn305`). Ни то ни другое — `None`.
pub fn addr_key(s: &str) -> Option<String> {
    if let Some(ip) = port_ip(s) {
        return Some(ip.to_string());
    }
    let s = s.trim();
    let name = !s.is_empty()
        && !s.starts_with(['.', '-'])
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'));
    name.then(|| s.split('.').next().unwrap_or(s).to_lowercase())
}

/// Два адреса принтера одного вида (оба IP или оба имени) — их можно сравнивать.
pub fn same_kind(a: &str, b: &str) -> bool {
    a.parse::<IpAddr>().is_ok() == b.parse::<IpAddr>().is_ok()
}

impl Printer {
    /// Адрес принтера: из настроек порта (IP или имя узла) или из имени порта.
    pub fn address(&self) -> Option<String> {
        self.ip
            .as_deref()
            .map(str::trim)
            .filter(|s| addr_key(s).is_some())
            .map(str::to_string)
            .or_else(|| self.port.as_deref().and_then(port_ip).map(|a| a.to_string()))
    }

    /// Очередь с общим доступом (ПК — сервер печати): имя общего ресурса или имя принтера.
    pub fn share(&self) -> Option<&str> {
        self.shared.then(|| self.share_name.as_deref().unwrap_or(&self.name)).map(str::trim).filter(|s| !s.is_empty())
    }
}

/// Сведения одного ПК сотрудника. `None` — агент этого ПК принтеры или ярлыки не собирает.
#[derive(Debug, Clone, Default)]
pub struct Pc {
    pub printers: Option<Vec<Printer>>,
    pub links: Option<Vec<Link>>,
}

/// ПК сотрудника и его имя входа (подключения и ярлыки пользователя — только его).
#[derive(Debug, Clone, Default)]
pub struct PersonPcs {
    pub login: Option<String>,
    pub pcs: Vec<Pc>,
}

/// Что искать для принтера: очереди (`\\сервер\очередь`) и адреса принтера из «Оборудования» (как в
/// [`addr_key`]).
#[derive(Debug, Clone, Default)]
pub struct PrinterTarget {
    pub queues: Vec<String>,
    pub addrs: Vec<String>,
}

impl PrinterTarget {
    pub fn add_queue(&mut self, q: Option<&str>) {
        if let Some(k) = q.and_then(unc_key)
            && !self.queues.contains(&k)
        {
            self.queues.push(k);
        }
    }

    pub fn add_ip(&mut self, ip: Option<&str>) {
        if let Some(a) = ip.and_then(addr_key)
            && !self.addrs.contains(&a)
        {
            self.addrs.push(a);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.queues.is_empty() && self.addrs.is_empty()
    }

    pub fn matches(&self, p: &Printer) -> bool {
        unc_key(&p.name).is_some_and(|k| self.queues.contains(&k))
            || p.address().and_then(|a| addr_key(&a)).is_some_and(|a| self.addrs.contains(&a))
    }
}

impl PersonPcs {
    /// Принтер или ярлык этого сотрудника: для всего ПК или подключён им самим (на общем ПК и на
    /// терминальном сервере чужие подключения не в счёт).
    fn mine(&self, user: Option<&str>) -> bool {
        match (user, self.login.as_deref()) {
            (None, _) => true,
            (Some(u), Some(l)) => u.eq_ignore_ascii_case(l),
            (Some(_), None) => false,
        }
    }

    /// Подключён ли принтер на ПК сотрудника; `None` — нет данных.
    pub fn has_printer(&self, t: &PrinterTarget) -> Option<bool> {
        let mut known = false;
        for list in self.pcs.iter().filter_map(|pc| pc.printers.as_ref()) {
            known = true;
            if list.iter().any(|p| self.mine(p.user.as_deref()) && t.matches(p)) {
                return Some(true);
            }
        }
        known.then_some(false)
    }

    /// Есть ли ярлык или диск на папку ресурса, на папку или файл внутри неё или на папку выше (диск `Z:` на
    /// `\\fs01\docs` для ресурса `\\fs01\docs\sub`; выше общего ресурса — сервер целиком — не в счёт);
    /// `None` — нет данных или путь не сетевой.
    pub fn has_link(&self, path: &str) -> Option<bool> {
        let want = unc_key(path)?;
        let covers = |k: &str| {
            let inside = |outer: &str, inner: &str| {
                inner.len() > outer.len() && inner.starts_with(outer) && inner[outer.len()..].starts_with('\\')
            };
            // `\\сервер\ресурс` — не меньше двух частей пути.
            k == want || inside(&want, k) || inside(k, &want) && k.trim_start_matches('\\').contains('\\')
        };
        let mut known = false;
        for list in self.pcs.iter().filter_map(|pc| pc.links.as_ref()) {
            known = true;
            let hit =
                list.iter().any(|l| self.mine(l.user.as_deref()) && unc_key(&l.target).is_some_and(|k| covers(&k)));
            if hit {
                return Some(true);
            }
        }
        known.then_some(false)
    }
}

type PcRow = (Uuid, Option<String>, Option<Jsonb<Vec<Printer>>>, Option<Jsonb<Vec<Link>>>);

/// ПК сотрудников с инвентаризацией: где они сейчас в системе и ПК из «Оборудования», за которые отвечают.
pub async fn load(ex: impl sqlx::PgExecutor<'_>, persons: &[Uuid]) -> Result<HashMap<Uuid, PersonPcs>, sqlx::Error> {
    let mut out: HashMap<Uuid, PersonPcs> = HashMap::new();
    if persons.is_empty() {
        return Ok(out);
    }
    // Сначала пары (сотрудник, ПК) — из сессий и из «Оборудования», без повторов, — потом их инвентаризация.
    let rows: Vec<PcRow> = sqlx::query_as(
        "WITH pairs AS (
             SELECT p.id AS person_id, s.device_id
               FROM persons p
               JOIN device_sessions s ON s.account_id = p.ad_account_id
              WHERE p.id = ANY($1)
             UNION
             SELECT x.responsible_person_id, ad.device_id
               FROM assets x
               JOIN asset_discovery ad ON ad.asset_id = x.id
              WHERE x.responsible_person_id = ANY($1) AND x.status <> 'retired'
         )
         SELECT pr.person_id, a.sam_account_name, i.printers, i.network_links
           FROM pairs pr
           JOIN persons p ON p.id = pr.person_id
           LEFT JOIN ad_accounts a ON a.id = p.ad_account_id
           JOIN device_inventory i ON i.device_id = pr.device_id
           JOIN devices d ON d.id = pr.device_id AND d.is_active",
    )
    .bind(persons)
    .fetch_all(ex)
    .await?;
    for (person, login, printers, links) in rows {
        let e = out.entry(person).or_default();
        e.login = login;
        e.pcs.push(Pc { printers: printers.map(|Jsonb(p)| p), links: links.map(|Jsonb(l)| l) });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unc_normalization() {
        assert_eq!(unc_key("\\\\Print01.corp.local\\305-HP\\").as_deref(), Some("\\\\print01\\305-hp"));
        assert_eq!(unc_key("//PRINT01/305-hp").as_deref(), Some("\\\\print01\\305-hp"));
        assert_eq!(unc_key("\\\\fs01\\\\Общая\\Бухгалтерия").as_deref(), Some("\\\\fs01\\общая\\бухгалтерия"));
        assert_eq!(unc_key("\\\\10.0.0.5\\scan").as_deref(), Some("\\\\10.0.0.5\\scan"), "адрес IP не режется");
        for s in ["C:\\docs", "305-HP", "\\\\?\\C:\\x", "\\\\.\\pipe", "\\\\", ""] {
            assert_eq!(unc_key(s), None, "{s}");
        }
        assert_eq!(unc_host("\\\\print01.corp.local\\q").as_deref(), Some("print01"));
    }

    #[test]
    fn port_addresses() {
        assert_eq!(port_ip("IP_10.0.0.21"), "10.0.0.21".parse().ok());
        assert_eq!(port_ip("10.0.0.21_1"), "10.0.0.21".parse().ok());
        assert_eq!(port_ip(" 10.0.0.21 "), "10.0.0.21".parse().ok());
        assert_eq!(port_ip("USB001"), None);
        let p = Printer { name: "HP".into(), port: Some("IP_10.0.0.22".into()), ..Default::default() };
        assert_eq!(p.address().as_deref(), Some("10.0.0.22"), "адрес из имени порта, если в настройках нет");
        let h = Printer { name: "HP".into(), ip: Some("PRN305.corp.local".into()), ..Default::default() };
        assert_eq!(h.address().as_deref(), Some("PRN305.corp.local"), "имя узла порта — как есть");
        assert_eq!(addr_key("PRN305.corp.local").as_deref(), Some("prn305"));
        assert_eq!(addr_key("[FE80::0001]").as_deref(), Some("fe80::1"));
        assert_eq!(addr_key("10.0.0.21").as_deref(), Some("10.0.0.21"), "IP не режется по точкам");
        assert_eq!(addr_key("\\\\x\\y"), None);
        assert!(same_kind("10.0.0.1", "fe80::1") && !same_kind("10.0.0.1", "prn305"));
        let s = Printer { name: "305-HP".into(), shared: true, ..Default::default() };
        assert_eq!(s.share(), Some("305-HP"), "без имени общего ресурса — имя принтера");
        assert_eq!(Printer { shared: false, ..s }.share(), None);
    }

    fn pcs(printers: Option<Vec<Printer>>, links: Option<Vec<Link>>) -> PersonPcs {
        PersonPcs { login: Some("ivanov".into()), pcs: vec![Pc { printers, links }] }
    }

    #[test]
    fn printer_connected() {
        let mut t = PrinterTarget::default();
        t.add_queue(Some("\\\\print01.corp.local\\305-HP"));
        t.add_ip(Some("10.0.0.21"));
        let conn = |user: Option<&str>| Printer {
            name: "\\\\PRINT01\\305-hp".into(),
            user: user.map(Into::into),
            ..Default::default()
        };
        assert_eq!(pcs(Some(vec![conn(Some("Ivanov"))]), None).has_printer(&t), Some(true), "подключение с сервера");
        assert_eq!(pcs(Some(vec![conn(None)]), None).has_printer(&t), Some(true), "для всего ПК");
        assert_eq!(pcs(Some(vec![conn(Some("petrov"))]), None).has_printer(&t), Some(false), "чужое подключение");
        let by_ip = Printer { name: "HP 305".into(), port: Some("IP_10.0.0.21".into()), ..Default::default() };
        assert_eq!(pcs(Some(vec![by_ip]), None).has_printer(&t), Some(true), "по IP, до сервера печати");
        let mut by_name = PrinterTarget::default();
        by_name.add_ip(Some("prn305.corp.local"));
        let host = Printer { name: "HP 305".into(), ip: Some("PRN305".into()), ..Default::default() };
        assert_eq!(pcs(Some(vec![host.clone()]), None).has_printer(&by_name), Some(true), "по короткому имени узла");
        assert_eq!(pcs(Some(vec![host]), None).has_printer(&t), Some(false));
        let mut v6 = PrinterTarget::default();
        v6.add_ip(Some("fe80::1"));
        let p6 = Printer { name: "HP".into(), ip: Some("FE80:0:0::1".into()), ..Default::default() };
        assert_eq!(pcs(Some(vec![p6]), None).has_printer(&v6), Some(true), "IPv6");
        assert_eq!(pcs(Some(vec![]), None).has_printer(&t), Some(false));
        assert_eq!(pcs(None, Some(vec![])).has_printer(&t), None, "старый агент — нет данных");
        assert_eq!(PersonPcs::default().has_printer(&t), None, "ПК с агентом нет");
        // Несколько ПК: на одном старый агент, на другом принтер есть.
        let two = PersonPcs {
            login: Some("ivanov".into()),
            pcs: vec![Pc::default(), Pc { printers: Some(vec![conn(None)]), links: None }],
        };
        assert_eq!(two.has_printer(&t), Some(true));
    }

    #[test]
    fn shortcut_present() {
        let link = |t: &str| Link { target: t.into(), user: None };
        let p = pcs(None, Some(vec![link("\\\\fs01.corp.local\\Sklad\\2026")]));
        assert_eq!(p.has_link("\\\\fs01\\sklad"), Some(true), "ярлык на папку внутри ресурса");
        assert_eq!(p.has_link("\\\\fs01\\sklad\\2026\\"), Some(true));
        assert_eq!(p.has_link("\\\\fs01\\sklad2"), Some(false), "не префикс имени");
        assert_eq!(p.has_link("\\\\fs01\\sklad\\2026\\январь"), Some(true), "ярлык на папку выше ресурса");
        assert_eq!(p.has_link("\\\\fs01\\sklad\\2026x\\январь"), Some(false), "не префикс имени");
        let drive = pcs(None, Some(vec![link("\\\\fs01\\docs"), link("\\\\fs02")]));
        assert_eq!(drive.has_link("\\\\fs01\\docs\\sub"), Some(true), "диск Z: на ресурс выше папки");
        assert_eq!(drive.has_link("\\\\fs02\\docs"), Some(false), "ярлык на сервер целиком не в счёт");
        let file = pcs(None, Some(vec![link("\\\\fs01\\docs\\plan.xlsx")]));
        assert_eq!(file.has_link("\\\\fs01\\docs"), Some(true), "ярлык на файл внутри папки ресурса");
        assert_eq!(p.has_link("C:\\x"), None);
        assert_eq!(pcs(Some(vec![]), None).has_link("\\\\fs01\\sklad"), None);
        let other = PersonPcs {
            login: None,
            pcs: vec![Pc {
                printers: None,
                links: Some(vec![Link { target: "\\\\fs01\\sklad".into(), user: Some("x".into()) }]),
            }],
        };
        assert_eq!(other.has_link("\\\\fs01\\sklad"), Some(false), "имя входа сотрудника неизвестно");
    }
}
