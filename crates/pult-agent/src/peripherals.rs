//! Принтеры и сетевые ярлыки ПК: разбор того, что агент прочитал (ярлыки `.lnk`, ключи реестра печати).
//! Сам сбор — в `sys` (Windows); здесь то, что проверяется тестами на любой платформе.
//!
//! Агент только читает: команды портала не исполняет и процессов от имени пользователей не запускает.
//! Подключения принтеров, ярлыки и диски берутся из пользовательской части ПК — их задаёт сам пользователь;
//! портал использует их только для отметок «подключён / ярлык есть», доступы по ним не выдаются и не снимаются.

use pult_api_types::{DevicePrinter, NetworkLink};
use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr},
};

/// Принтеров в одном отчёте не больше (на сервере печати — сотни очередей).
pub const MAX_PRINTERS: usize = 500;
/// Сетевых ярлыков и дисков одного пользователя (и общего рабочего стола) — не больше.
pub const MAX_LINKS: usize = 100;
/// Сетевых ярлыков и дисков в одном отчёте — не больше.
pub const MAX_REPORT_LINKS: usize = 500;
/// Ярлыков, которые читаются в одной папке рабочего стола, — не больше.
pub const MAX_LNK_FILES: usize = 500;
/// Ярлык читается не дальше этого размера (обычный — 1–4 КБ).
pub const MAX_LNK_BYTES: u64 = 64 * 1024;
/// Длина строк (имя, порт, драйвер, путь).
const MAX_TEXT: usize = 260;
const MAX_PATH: usize = 500;

/// Строка без управляющих символов, не длиннее `n`; пустая — `None`.
pub fn clip(s: &str, n: usize) -> Option<String> {
    let v: String = s.trim().chars().filter(|c| !c.is_control()).take(n).collect();
    (!v.is_empty()).then_some(v)
}

/// UNC-путь: `\\сервер\…` (или с прямыми слэшами).
pub fn is_unc(s: &str) -> bool {
    let s = s.trim();
    let mut c = s.chars();
    matches!((c.next(), c.next(), c.next()), (Some('\\' | '/'), Some('\\' | '/'), Some(h)) if !matches!(h, '\\' | '/' | '?' | '.'))
}

/// Сетевой путь в обычном виде: обратные слэши, без завершающего слэша. Не UNC (`C:\…`, `\\?\…`) — `None`.
pub fn unc(s: &str) -> Option<String> {
    if !is_unc(s) {
        return None;
    }
    let p = s.trim().replace('/', "\\");
    clip(p.trim_end_matches('\\'), MAX_PATH)
}

/// Локальный путь с буквой диска (`C:\Users\ivanov`) или `None`. Отвергается всё, что может увести чтение
/// на чужой сервер или в пространство имён устройств: `\\сервер\…`, `//…`, `\??\…`, `\\?\…`, `\\.\…`,
/// относительные пути и `..`.
pub fn local_drive_path(s: &str) -> Option<String> {
    let s = s.trim();
    let b = s.as_bytes();
    let drive = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\';
    let bad = s.chars().any(|c| c.is_control() || c == '/')
        || s.get(2..).is_some_and(|rest| rest.contains(':'))
        || s.split('\\').any(|part| part == ".." || part == ".");
    (drive && !bad && s.len() <= MAX_PATH)
        .then(|| s.trim_end_matches('\\').to_string())
        .map(|p| if p.len() == 2 { format!("{p}\\") } else { p })
}

/// Имя входа по имени папки профиля: `ivanov` → `ivanov`; суффикс повтора `.000`, `.001` отбрасывается.
pub fn profile_login(folder: &str) -> Option<String> {
    let f = folder.trim();
    let f = match f.rsplit_once('.') {
        Some((head, tail)) if !head.is_empty() && !tail.is_empty() && tail.bytes().all(|c| c.is_ascii_digit()) => head,
        _ => f,
    };
    clip(f, 100).filter(|s| !s.contains(['\\', '/', ':']))
}

/// Адрес принтера из настроек порта (`IPAddress` или `HostName`): IPv4, IPv6 или имя узла как есть.
pub fn port_host(s: &str) -> Option<String> {
    let s = s.trim().trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = s.parse::<IpAddr>() {
        return Some(ip.to_string());
    }
    let ok = !s.is_empty()
        && s.len() <= 253
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
        && !s.starts_with(['.', '-']);
    ok.then(|| s.to_string())
}

/// Подключение принтера из имени раздела реестра: `,,print01,305-HP` → `\\print01\305-HP`.
pub fn connection_name(key: &str) -> Option<String> {
    let rest = key.strip_prefix(",,")?;
    let (server, queue) = rest.split_once(',')?;
    (!server.is_empty() && !queue.is_empty()).then(|| format!("\\\\{server}\\{queue}"))
}

/// Адрес из имени порта TCP/IP: `IP_10.0.0.21`, `10.0.0.21`, `10.0.0.21_1`.
pub fn port_ip(port: &str) -> Option<String> {
    let p = port.trim();
    let p = p.strip_prefix("IP_").or_else(|| p.strip_prefix("ip_")).unwrap_or(p);
    let p = p.split('_').next().unwrap_or(p);
    p.parse::<Ipv4Addr>().ok().map(|ip| ip.to_string())
}

/// Принтер по умолчанию из значения `Device` раздела `Windows`: `HP LaserJet,winspool,Ne01:` → `HP LaserJet`.
pub fn default_device(v: &str) -> Option<String> {
    v.split(',').next().and_then(|n| clip(n, MAX_TEXT))
}

/// Принтер из `HKLM\…\Print\Printers` (установлен на ПК).
#[derive(Debug, Default)]
pub struct LocalPrinter {
    pub name: String,
    pub port: Option<String>,
    /// Адрес из настроек порта TCP/IP (`IPAddress` или `HostName`).
    pub port_address: Option<String>,
    pub driver: Option<String>,
    /// `Attributes`: `PRINTER_ATTRIBUTE_SHARED` (0x8).
    pub attributes: u32,
    pub share_name: Option<String>,
}

/// Принтеры и подключения вошедшего пользователя.
#[derive(Debug, Default)]
pub struct UserPrinters {
    pub user: Option<String>,
    /// Имена разделов `Printers\Connections`: `,,сервер,очередь`.
    pub connections: Vec<String>,
    /// Значение `Device` (принтер по умолчанию).
    pub default: Option<String>,
}

const PRINTER_ATTRIBUTE_SHARED: u32 = 0x8;

/// Список принтеров ПК: установленные (с портом, IP, драйвером, общим доступом), подключения для всего ПК и
/// подключения вошедших пользователей. Без повторов, не больше [`MAX_PRINTERS`].
pub fn printers(
    local: Vec<LocalPrinter>,
    machine_connections: &[String],
    users: &[UserPrinters],
) -> Vec<DevicePrinter> {
    let defaults: Vec<(Option<&str>, String)> = users
        .iter()
        .filter_map(|u| Some((u.user.as_deref(), default_device(u.default.as_deref()?)?.to_lowercase())))
        .collect();
    let is_default = |name: &str, user: Option<&str>| {
        let n = name.to_lowercase();
        defaults.iter().any(|(u, d)| *d == n && (user.is_none() || *u == user))
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in local {
        let Some(name) = clip(&p.name, MAX_TEXT) else { continue };
        if !seen.insert((name.to_lowercase(), None::<String>)) {
            continue;
        }
        let port = p.port.as_deref().and_then(|s| clip(s, MAX_TEXT));
        let ip = p.port_address.as_deref().and_then(port_host).or_else(|| port.as_deref().and_then(port_ip));
        let shared = p.attributes & PRINTER_ATTRIBUTE_SHARED != 0;
        out.push(DevicePrinter {
            default: is_default(&name, None),
            network: is_unc(&name),
            port,
            ip,
            driver: p.driver.as_deref().and_then(|s| clip(s, MAX_TEXT)),
            shared,
            share_name: if shared { p.share_name.as_deref().and_then(|s| clip(s, MAX_TEXT)) } else { None },
            user: None,
            name,
        });
    }
    let conns = machine_connections
        .iter()
        .map(|c| (c, None))
        .chain(users.iter().flat_map(|u| u.connections.iter().map(move |c| (c, u.user.as_deref()))));
    for (key, user) in conns {
        let Some(name) = connection_name(key).and_then(|n| clip(&n, MAX_TEXT)) else { continue };
        let user = user.and_then(|u| clip(u, 100));
        if !seen.insert((name.to_lowercase(), user.as_ref().map(|u| u.to_lowercase()))) {
            continue;
        }
        out.push(DevicePrinter {
            default: is_default(&name, user.as_deref()),
            network: true,
            user,
            name,
            ..Default::default()
        });
    }
    out.truncate(MAX_PRINTERS);
    out
}

/// Ярлыки и диски: только с сетевой целью, без повторов; у каждого пользователя (и у общего рабочего стола) —
/// не больше [`MAX_LINKS`], всего — не больше [`MAX_REPORT_LINKS`]. Порядок сохраняется: то, что пришло
/// раньше (диски), лимитом не вытесняется.
pub fn links(items: impl IntoIterator<Item = NetworkLink>) -> Vec<NetworkLink> {
    let mut seen = HashSet::new();
    let mut per_user: HashMap<Option<String>, usize> = HashMap::new();
    items
        .into_iter()
        .filter_map(|l| {
            let target = unc(&l.target)?;
            let name = clip(&l.name, MAX_TEXT)?;
            let user = l.user.as_deref().and_then(|u| clip(u, 100));
            let key = user.as_ref().map(|u| u.to_lowercase());
            if !seen.insert((l.kind.clone(), name.to_lowercase(), key.clone())) {
                return None;
            }
            let n = per_user.entry(key).or_default();
            *n += 1;
            (*n <= MAX_LINKS).then_some(NetworkLink { kind: l.kind, name, target, user })
        })
        .take(MAX_REPORT_LINKS)
        .collect()
}

// ------------------------------------------------------------------ Однобайтовые кодировки

/// Windows-1251, символы 0x80–0xBF (0xC0–0xFF — подряд А…я).
const CP1251_HIGH: [u16; 64] = [
    0x0402, 0x0403, 0x201A, 0x0453, 0x201E, 0x2026, 0x2020, 0x2021, 0x20AC, 0x2030, 0x0409, 0x2039, 0x040A, 0x040C,
    0x040B, 0x040F, 0x0452, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0xFFFD, 0x2122, 0x0459, 0x203A,
    0x045A, 0x045C, 0x045B, 0x045F, 0x00A0, 0x040E, 0x045E, 0x0408, 0x00A4, 0x0490, 0x00A6, 0x00A7, 0x0401, 0x00A9,
    0x0404, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x0407, 0x00B0, 0x00B1, 0x0406, 0x0456, 0x0491, 0x00B5, 0x00B6, 0x00B7,
    0x0451, 0x2116, 0x0454, 0x00BB, 0x0458, 0x0405, 0x0455, 0x0457,
];

/// Строка в кодовой странице ANSI системы (`cp`): 1251, 1252 и UTF-8; в прочих — только ASCII.
pub fn decode_ansi(b: &[u8], cp: u32) -> String {
    if cp == 65001 {
        return String::from_utf8_lossy(b).into_owned();
    }
    b.iter()
        .map(|&c| match (c, cp) {
            (0..=0x7F, _) => char::from(c),
            (0xC0..=0xFF, 1251) => char::from_u32(0x0410 + u32::from(c - 0xC0)).unwrap_or('\u{FFFD}'),
            (0x80..=0xBF, 1251) => char::from_u32(u32::from(CP1251_HIGH[usize::from(c - 0x80)])).unwrap_or('\u{FFFD}'),
            (0xA0..=0xFF, 1252) => char::from(c),
            _ => '\u{FFFD}',
        })
        .collect()
}

// ------------------------------------------------------------------ Ярлык Windows (MS-SHLLINK)

fn u16_at(b: &[u8], off: usize) -> Option<usize> {
    b.get(off..off + 2).map(|s| usize::from(u16::from_le_bytes([s[0], s[1]])))
}

fn u32_at(b: &[u8], off: usize) -> Option<usize> {
    b.get(off..off + 4).and_then(|s| usize::try_from(u32::from_le_bytes([s[0], s[1], s[2], s[3]])).ok())
}

/// Строка ANSI с нулём в конце.
fn ansi_at(b: &[u8], off: usize, cp: u32) -> Option<String> {
    let s = b.get(off..)?;
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    Some(decode_ansi(&s[..end], cp))
}

/// Строка UTF-16 с нулём в конце.
fn utf16_at(b: &[u8], off: usize) -> Option<String> {
    let s = b.get(off..)?;
    let units: Vec<u16> = s.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&u| u != 0).collect();
    Some(String::from_utf16_lossy(&units))
}

fn join(base: &str, suffix: &str) -> String {
    if suffix.is_empty() { base.to_string() } else { format!("{}\\{suffix}", base.trim_end_matches('\\')) }
}

const LINK_CLSID: [u8; 16] = [0x01, 0x14, 0x02, 0, 0, 0, 0, 0, 0xC0, 0, 0, 0, 0, 0, 0, 0x46];
const HAS_ID_LIST: usize = 0x1;
const HAS_LINK_INFO: usize = 0x2;
const IS_UNICODE: usize = 0x80;
/// Флаги строк StringData по порядку: имя, относительный путь, рабочая папка, аргументы, значок.
const STRING_FLAGS: [usize; 5] = [0x4, 0x8, 0x10, 0x20, 0x40];
const ENV_BLOCK: usize = 0xA000_0001;

/// Цель из LinkInfo: сетевой ресурс (CommonNetworkRelativeLink) и путь внутри него.
fn link_info_target(li: &[u8], cp: u32) -> Option<String> {
    let header = u32_at(li, 4)?;
    let flags = u32_at(li, 8)?;
    let unicode = header >= 0x24;
    let suffix = match (unicode, u32_at(li, 32)) {
        (true, Some(off)) if off != 0 => utf16_at(li, off),
        _ => u32_at(li, 24).filter(|o| *o != 0).and_then(|o| ansi_at(li, o, cp)),
    }
    .unwrap_or_default();
    if flags & 0x2 != 0 {
        let cnrl = li.get(u32_at(li, 20)?..)?;
        let net_off = u32_at(cnrl, 8)?;
        let net =
            if net_off > 0x14 { u32_at(cnrl, 20).filter(|o| *o != 0).and_then(|o| utf16_at(cnrl, o)) } else { None }
                .or_else(|| ansi_at(cnrl, net_off, cp))?;
        return Some(join(&net, &suffix));
    }
    if flags & 0x1 != 0 {
        let local = match (unicode, u32_at(li, 28)) {
            (true, Some(off)) if off != 0 => utf16_at(li, off),
            _ => ansi_at(li, u32_at(li, 16)?, cp),
        }?;
        return Some(join(&local, &suffix));
    }
    None
}

/// Длинное имя из блока расширения 0xBEEF0004 элемента «файл/папка» списка IDList.
fn long_name(item: &[u8]) -> Option<String> {
    let sig = item.windows(4).position(|w| w == [0x04, 0x00, 0xEF, 0xBE])?;
    let ext = item.get(sig.checked_sub(4)?..)?;
    let version = u16_at(ext, 2)?;
    let off = match version {
        0..=2 => return None,
        3..=6 => 20,
        7 => 38,
        8 => 42,
        _ => 46,
    };
    utf16_at(ext, off).filter(|s| !s.is_empty())
}

/// Цель из IDList: элемент сетевого ресурса (`\\сервер\папка`) и следующие за ним папки. Если за элементом
/// сервера (`\\сервер`) идёт элемент ресурса (`\\сервер\папка`), основой становится ресурс.
fn id_list_target(ids: &[u8], cp: u32) -> Option<String> {
    let mut i = 0;
    let mut base: Option<String> = None;
    while let Some(size) = u16_at(ids, i) {
        if size < 3 {
            break;
        }
        let item = ids.get(i..i + size)?;
        let kind = item[2];
        match base.as_deref() {
            None if kind & 0x70 == 0x40 => base = ansi_at(item, 5, cp).filter(|s| is_unc(s)),
            Some(b) if kind & 0x70 == 0x40 => {
                // `\\сервер` → `\\сервер\папка`: следующий сетевой элемент уточняет предыдущий.
                let deeper = ansi_at(item, 5, cp).filter(|s| {
                    s.len() > b.len()
                        && s.get(..b.len()).is_some_and(|h| h.eq_ignore_ascii_case(b))
                        && s[b.len()..].starts_with('\\')
                });
                if deeper.is_some() {
                    base = deeper;
                }
            }
            Some(b) if kind & 0x70 == 0x30 => {
                let Some(name) = long_name(item).or_else(|| ansi_at(item, 14, cp)) else { break };
                base = Some(join(b, &name));
            }
            _ => {}
        }
        i += size;
    }
    base
}

/// Сетевая цель ярлыка Windows (`\\сервер\папка\…`) или `None`, если цель локальная или файл не ярлык.
/// `cp` — кодовая страница ANSI системы (для старых ярлыков без строк Unicode).
pub fn lnk_target(data: &[u8], cp: u32) -> Option<String> {
    if u32_at(data, 0)? != 0x4C || data.get(4..20)? != LINK_CLSID {
        return None;
    }
    let flags = u32_at(data, 0x14)?;
    let mut pos = 0x4C;
    let mut from_ids = None;
    if flags & HAS_ID_LIST != 0 {
        let size = u16_at(data, pos)?;
        from_ids = data.get(pos + 2..pos + 2 + size).and_then(|ids| id_list_target(ids, cp));
        pos += 2 + size;
    }
    let mut from_info = None;
    if flags & HAS_LINK_INFO != 0 {
        let size = u32_at(data, pos)?;
        from_info = data.get(pos..pos + size).and_then(|li| link_info_target(li, cp));
        pos += size;
    }
    for f in STRING_FLAGS {
        if flags & f != 0 {
            let n = u16_at(data, pos)?;
            pos += 2 + if flags & IS_UNICODE != 0 { n * 2 } else { n };
        }
    }
    // ExtraData: блок с путём в переменных окружения (TargetAnsi 260 байт, TargetUnicode 520 байт).
    let mut from_env = None;
    while let Some(size) = u32_at(data, pos) {
        if size < 8 {
            break;
        }
        if u32_at(data, pos + 4) == Some(ENV_BLOCK) {
            from_env = utf16_at(data, pos + 8 + 260)
                .filter(|s| is_unc(s))
                .or_else(|| ansi_at(data.get(pos + 8..pos + 8 + 260)?, 0, cp));
        }
        pos = pos.checked_add(size)?;
    }
    [from_info, from_env, from_ids].into_iter().flatten().find_map(|t| unc(&t))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16z(s: &str) -> Vec<u8> {
        s.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
    }

    fn cp1251z(s: &str) -> Vec<u8> {
        let mut v: Vec<u8> = s
            .chars()
            .map(|c| match c as u32 {
                0..=0x7F => c as u8,
                0x0410..=0x044F => (c as u32 - 0x0410 + 0xC0) as u8,
                _ => b'?',
            })
            .collect();
        v.push(0);
        v
    }

    fn header(flags: u32) -> Vec<u8> {
        let mut h = vec![0u8; 0x4C];
        h[0] = 0x4C;
        h[4..20].copy_from_slice(&LINK_CLSID);
        h[0x14..0x18].copy_from_slice(&flags.to_le_bytes());
        h
    }

    /// LinkInfo с сетевым ресурсом: ANSI или Unicode-строки.
    fn link_info(net: &str, suffix: &str, unicode: bool) -> Vec<u8> {
        let hsize: u32 = if unicode { 0x24 } else { 0x1C };
        // CommonNetworkRelativeLink: заголовок 0x14 (или 0x1C с Unicode-смещениями), затем имя ресурса.
        let mut cnrl = Vec::new();
        let chead: u32 = if unicode { 0x1C } else { 0x14 };
        let net_a = cp1251z(net);
        cnrl.extend_from_slice(&0u32.to_le_bytes()); // размер — ниже
        cnrl.extend_from_slice(&0u32.to_le_bytes()); // флаги
        cnrl.extend_from_slice(&chead.to_le_bytes()); // NetNameOffset
        cnrl.extend_from_slice(&0u32.to_le_bytes()); // DeviceNameOffset
        cnrl.extend_from_slice(&0x20000u32.to_le_bytes()); // WNNC_LANMAN
        if unicode {
            cnrl.extend_from_slice(&(chead + net_a.len() as u32).to_le_bytes());
            cnrl.extend_from_slice(&0u32.to_le_bytes());
        }
        cnrl.extend_from_slice(&net_a);
        if unicode {
            cnrl.extend_from_slice(&utf16z(net));
        }
        let n = cnrl.len() as u32;
        cnrl[0..4].copy_from_slice(&n.to_le_bytes());
        let cnrl_off = hsize;
        let suffix_off = cnrl_off + cnrl.len() as u32;
        let suffix_a = cp1251z(suffix);
        let suffix_u_off = suffix_off + suffix_a.len() as u32;
        let mut li = Vec::new();
        li.extend_from_slice(&0u32.to_le_bytes()); // LinkInfoSize — ниже
        li.extend_from_slice(&hsize.to_le_bytes());
        li.extend_from_slice(&2u32.to_le_bytes()); // CommonNetworkRelativeLinkAndPathSuffix
        li.extend_from_slice(&0u32.to_le_bytes()); // VolumeIDOffset
        li.extend_from_slice(&0u32.to_le_bytes()); // LocalBasePathOffset
        li.extend_from_slice(&cnrl_off.to_le_bytes());
        li.extend_from_slice(&suffix_off.to_le_bytes());
        if unicode {
            li.extend_from_slice(&0u32.to_le_bytes());
            li.extend_from_slice(&suffix_u_off.to_le_bytes());
        }
        li.extend_from_slice(&cnrl);
        li.extend_from_slice(&suffix_a);
        if unicode {
            li.extend_from_slice(&utf16z(suffix));
        }
        let n = li.len() as u32;
        li[0..4].copy_from_slice(&n.to_le_bytes());
        li
    }

    fn string_data(s: &str) -> Vec<u8> {
        let mut v = (s.encode_utf16().count() as u16).to_le_bytes().to_vec();
        v.extend(s.encode_utf16().flat_map(u16::to_le_bytes));
        v
    }

    #[test]
    fn lnk_with_network_link_info() {
        // Имя ярлыка в StringData (Unicode), затем пустой ExtraData.
        let mut f = header((HAS_LINK_INFO | 0x4 | IS_UNICODE) as u32);
        f.extend(link_info("\\\\filesrv\\Общая", "Бухгалтерия\\2026", false));
        f.extend(string_data("Бухгалтерия"));
        f.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(lnk_target(&f, 1251).as_deref(), Some("\\\\filesrv\\Общая\\Бухгалтерия\\2026"));
        // В другой кодовой странице кириллица ANSI не читается — но Unicode-строки LinkInfo главнее.
        let mut f = header(HAS_LINK_INFO as u32);
        f.extend(link_info("\\\\filesrv.corp.local\\Склад", "", true));
        assert_eq!(lnk_target(&f, 1252).as_deref(), Some("\\\\filesrv.corp.local\\Склад"));
    }

    #[test]
    fn lnk_local_or_garbage() {
        assert_eq!(lnk_target(b"", 1251), None);
        assert_eq!(lnk_target(&[0u8; 200], 1251), None, "не ярлык");
        let mut f = header(HAS_LINK_INFO as u32);
        f.extend_from_slice(&5000u32.to_le_bytes()); // LinkInfo длиннее файла
        assert_eq!(lnk_target(&f, 1251), None);
        // Локальная цель: VolumeID и LocalBasePath.
        let mut li = vec![0u8; 0x1C];
        li[4] = 0x1C;
        li[8] = 1;
        li[16] = 0x1C;
        li.extend(cp1251z("C:\\Windows\\notepad.exe"));
        let n = li.len() as u32;
        li[0..4].copy_from_slice(&n.to_le_bytes());
        let mut f = header(HAS_LINK_INFO as u32);
        f.extend(li);
        assert_eq!(lnk_target(&f, 1251), None, "локальная цель не нужна");
        // Обрезан посреди StringData: цель из LinkInfo уже прочитана.
        let mut f = header((HAS_LINK_INFO | 0x4) as u32);
        f.extend(link_info("\\\\fs01\\docs", "", false));
        f.extend_from_slice(&[200, 0]);
        assert_eq!(lnk_target(&f, 1251).as_deref(), Some("\\\\fs01\\docs"));
    }

    #[test]
    fn lnk_env_block_and_id_list() {
        // Путь из блока переменных окружения (ярлык на `%LOGONSERVER%\…` уже раскрыт в TargetUnicode).
        let mut f = header(0x200);
        let mut block = vec![0u8; 0x314];
        block[0..4].copy_from_slice(&0x314u32.to_le_bytes());
        block[4..8].copy_from_slice(&(ENV_BLOCK as u32).to_le_bytes());
        let u = utf16z("\\\\fs01\\scan\\305");
        block[8 + 260..8 + 260 + u.len()].copy_from_slice(&u);
        f.extend(block);
        f.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(lnk_target(&f, 1251).as_deref(), Some("\\\\fs01\\scan\\305"));
        // Только IDList: сетевой ресурс (0xC3) и папка с длинным именем в блоке 0xBEEF0004 (версия 9).
        let mut share = vec![0u8, 0, 0xC3, 0x01, 0x81];
        share.extend(cp1251z("\\\\fs01\\docs"));
        share.extend_from_slice(&[0, 0]);
        let n = share.len() as u16;
        share[0..2].copy_from_slice(&n.to_le_bytes());
        let mut folder = vec![0u8, 0, 0x31, 0];
        folder.extend_from_slice(&[0; 10]);
        folder.extend(cp1251z("OTCHET~1"));
        folder.push(0);
        let mut ext = vec![0u8; 46];
        ext[2..4].copy_from_slice(&9u16.to_le_bytes());
        ext[4..8].copy_from_slice(&[0x04, 0x00, 0xEF, 0xBE]);
        ext.extend(utf16z("Отчёты 2026"));
        ext.extend_from_slice(&[0, 0]);
        let en = ext.len() as u16;
        ext[0..2].copy_from_slice(&en.to_le_bytes());
        folder.extend(ext);
        let n = folder.len() as u16;
        folder[0..2].copy_from_slice(&n.to_le_bytes());
        let mut ids = share;
        ids.extend(folder);
        ids.extend_from_slice(&[0, 0]);
        let mut f = header(HAS_ID_LIST as u32);
        f.extend_from_slice(&(ids.len() as u16).to_le_bytes());
        f.extend(ids);
        assert_eq!(lnk_target(&f, 1251).as_deref(), Some("\\\\fs01\\docs\\Отчёты 2026"));
        // Сначала элемент сервера (0xC2), потом ресурса (0xC3) и папка: основа — ресурс.
        let net_item = |kind: u8, path: &str| {
            let mut v = vec![0u8, 0, kind, 0x01, 0x81];
            v.extend(cp1251z(path));
            v.extend_from_slice(&[0, 0]);
            let n = v.len() as u16;
            v[0..2].copy_from_slice(&n.to_le_bytes());
            v
        };
        let mut ids = net_item(0xC2, "\\\\fs01");
        ids.extend(net_item(0xC3, "\\\\fs01\\docs"));
        ids.extend(net_item(0xC3, "\\\\other\\x"));
        ids.extend_from_slice(&[0, 0]);
        let mut f = header(HAS_ID_LIST as u32);
        f.extend_from_slice(&(ids.len() as u16).to_le_bytes());
        f.extend(ids);
        assert_eq!(lnk_target(&f, 1251).as_deref(), Some("\\\\fs01\\docs"), "чужой ресурс основу не меняет");
    }

    #[test]
    fn ansi_code_pages() {
        assert_eq!(decode_ansi(&[0xD1, 0xEA, 0xEB, 0xE0, 0xE4], 1251), "Склад");
        assert_eq!(decode_ansi(&[0xA8, 0xB8, 0xB9], 1251), "Ёё№");
        assert_eq!(decode_ansi(&[0xC0, 0xFF], 1251), "Ая");
        assert_eq!(decode_ansi(&[0xE9], 1252), "é");
        assert_eq!(decode_ansi(&[b'a', 0xE9], 866), "a\u{FFFD}");
        assert_eq!(decode_ansi("ж".as_bytes(), 65001), "ж");
    }

    #[test]
    fn unc_paths() {
        assert!(is_unc("\\\\fs01\\docs") && is_unc("//fs01/docs"));
        for s in ["C:\\docs", "\\docs", "\\\\?\\C:\\x", "\\\\.\\pipe\\x", "\\\\", ""] {
            assert!(!is_unc(s), "{s}");
        }
        assert_eq!(unc(" //fs01/docs/ ").as_deref(), Some("\\\\fs01\\docs"));
        assert_eq!(unc("C:\\x"), None);
    }

    #[test]
    fn local_paths_only() {
        assert_eq!(local_drive_path("C:\\Users\\ivanov").as_deref(), Some("C:\\Users\\ivanov"));
        assert_eq!(local_drive_path(" d:\\Профили\\Иванов\\ ").as_deref(), Some("d:\\Профили\\Иванов"));
        assert_eq!(local_drive_path("C:\\").as_deref(), Some("C:\\"));
        for s in [
            "\\\\evil\\share\\Desktop",
            "//evil/share/Desktop",
            "\\\\?\\UNC\\evil\\share",
            "//?/UNC/evil/share",
            "\\\\.\\UNC\\evil\\share",
            "\\\\?\\C:\\Users\\ivanov",
            "\\\\.\\C:\\Users",
            "\\??\\UNC\\evil\\share",
            "\\??\\C:\\Users",
            "C:/Users/ivanov",
            "C:\\Users\\..\\..\\x",
            "C:\\Users\\ivanov\\x:stream",
            "C:Users",
            "Users\\ivanov",
            "\\Users\\ivanov",
            "1:\\x",
            "",
        ] {
            assert_eq!(local_drive_path(s), None, "{s}");
        }
        assert_eq!(profile_login("ivanov").as_deref(), Some("ivanov"));
        assert_eq!(profile_login("i.ivanov.001").as_deref(), Some("i.ivanov"));
        assert_eq!(profile_login("i.ivanov").as_deref(), Some("i.ivanov"));
        assert_eq!(profile_login(" "), None);
    }

    #[test]
    fn printer_registry_values() {
        assert_eq!(connection_name(",,print01,305-HP").as_deref(), Some("\\\\print01\\305-HP"));
        assert_eq!(connection_name(",,print01.corp.local,Каб 1"), Some("\\\\print01.corp.local\\Каб 1".into()));
        assert_eq!(connection_name("HP"), None);
        assert_eq!(connection_name(",,srv,"), None);
        assert_eq!(port_ip("IP_10.0.0.21").as_deref(), Some("10.0.0.21"));
        assert_eq!(port_ip("10.0.0.21_1").as_deref(), Some("10.0.0.21"));
        assert_eq!(port_ip("USB001"), None);
        assert_eq!(port_ip("WSD-1234"), None);
        assert_eq!(default_device("HP LaserJet,winspool,Ne01:").as_deref(), Some("HP LaserJet"));
        assert_eq!(port_host(" 10.0.0.21 ").as_deref(), Some("10.0.0.21"));
        assert_eq!(port_host("[FE80::0001]").as_deref(), Some("fe80::1"));
        assert_eq!(port_host("prn305.corp.local").as_deref(), Some("prn305.corp.local"));
        assert_eq!(port_host("prn 305"), None);
        assert_eq!(port_host("\\\\evil\\x"), None);
        assert_eq!(port_host(""), None);
    }

    #[test]
    fn printer_list() {
        let local = vec![
            LocalPrinter {
                name: "HP 305".into(),
                port: Some("IP_10.0.0.21".into()),
                driver: Some("HP Universal Printing PCL 6".into()),
                ..Default::default()
            },
            LocalPrinter {
                name: "305-Kyocera".into(),
                port: Some("kyocera305".into()),
                port_address: Some("10.0.0.22".into()),
                attributes: 0x8 | 0x40,
                share_name: Some("305-Kyocera".into()),
                ..Default::default()
            },
            LocalPrinter {
                name: "306-HP".into(),
                port: Some("prn306".into()),
                port_address: Some("PRN306.corp.local".into()),
                ..Default::default()
            },
            LocalPrinter { name: "hp 305".into(), ..Default::default() },
            LocalPrinter { name: " ".into(), ..Default::default() },
        ];
        let users = [UserPrinters {
            user: Some("ivanov".into()),
            connections: vec![",,print01,305-HP".into(), ",,print01,305-HP".into(), "мусор".into()],
            default: Some("\\\\print01\\305-HP,winspool,Ne02:".into()),
        }];
        let list = printers(local, &[",,print01,306-HP".into()], &users);
        let names: Vec<&str> = list.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["HP 305", "305-Kyocera", "306-HP", "\\\\print01\\306-HP", "\\\\print01\\305-HP"]);
        assert_eq!(list[0].ip.as_deref(), Some("10.0.0.21"), "IP из имени порта");
        assert!(!list[0].shared && list[0].share_name.is_none());
        assert_eq!((list[1].ip.as_deref(), list[1].shared), (Some("10.0.0.22"), true), "IP из настроек порта");
        assert_eq!(list[1].share_name.as_deref(), Some("305-Kyocera"));
        assert_eq!(list[2].ip.as_deref(), Some("PRN306.corp.local"), "имя узла из настроек порта — как есть");
        assert!(list[3].network && list[3].user.is_none() && !list[3].default);
        assert_eq!((list[4].user.as_deref(), list[4].default), (Some("ivanov"), true));
    }

    #[test]
    fn link_list() {
        let l = |kind: &str, name: &str, target: &str, user: Option<&str>| NetworkLink {
            kind: kind.into(),
            name: name.into(),
            target: target.into(),
            user: user.map(Into::into),
        };
        let out = links([
            l("shortcut", "Склад", "\\\\fs01\\sklad\\", None),
            l("shortcut", "склад", "\\\\fs01\\sklad", None),
            l("shortcut", "Блокнот", "C:\\Windows\\notepad.exe", Some("ivanov")),
            l("drive", "Z:", "//fs01/docs", Some("ivanov")),
        ]);
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(out[0].target, "\\\\fs01\\sklad");
        assert_eq!(out[1].target, "\\\\fs01\\docs");
        // Диски идут первыми и лимитом ярлыков не вытесняются; лимит — у каждого пользователя свой.
        let drives = (0..3).map(|i| l("drive", &format!("{}:", char::from(b'X' + i)), "\\\\fs01\\d", Some("ivanov")));
        let many = links(
            drives
                .chain((0..1000).map(|i| l("shortcut", &format!("x{i}"), "\\\\fs01\\x", Some("ivanov"))))
                .chain((0..1000).map(|i| l("shortcut", &format!("x{i}"), "\\\\fs01\\x", Some("petrov"))))
                .chain((0..1000).map(|i| l("shortcut", &format!("x{i}"), "\\\\fs01\\x", None))),
        );
        let count = |u: Option<&str>| many.iter().filter(|x| x.user.as_deref() == u).count();
        assert_eq!((count(Some("ivanov")), count(Some("petrov")), count(None)), (MAX_LINKS, MAX_LINKS, MAX_LINKS));
        assert_eq!(many.iter().take(3).filter(|x| x.kind == "drive").count(), 3);
        let crowd = links((0..10).flat_map(|u| {
            (0..MAX_LINKS).map(move |i| l("shortcut", &format!("x{i}"), "\\\\fs01\\x", Some(&format!("u{u}"))))
        }));
        assert_eq!(crowd.len(), MAX_REPORT_LINKS);
    }
}
