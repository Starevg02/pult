//! Windows: реестр, имена ПК, версия ОС, оборудование, права на папку агента.
#![allow(unsafe_code)]

use crate::{
    config::Settings,
    inventory::UninstallEntry,
    peripherals::{self, LocalPrinter, UserPrinters},
};
use pult_api_types::{DeviceDisk, DevicePrinter, NetworkLink};
use pult_core::Secret;
use std::{
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        Foundation::{HLOCAL, LocalFree},
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW, SDDL_REVISION_1,
            },
            DACL_SECURITY_INFORMATION, LookupAccountSidW, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            PSID, SID_NAME_USE, SetFileSecurityW,
        },
        Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives},
        System::{
            Registry::{
                HKEY, HKEY_LOCAL_MACHINE, HKEY_USERS, KEY_READ, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegCloseKey,
                RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
            },
            SystemInformation::{
                COMPUTER_NAME_FORMAT, ComputerNameDnsDomain, ComputerNameDnsFullyQualified, ComputerNameNetBIOS,
                GetComputerNameExW, GetPhysicallyInstalledSystemMemory, GetSystemFirmwareTable, RSMB,
            },
        },
    },
    core::{HSTRING, PCWSTR, PWSTR},
};

/// Строка реестра длиннее — не читается (значения в ветви пользователя задаёт он сам).
const MAX_REG_STRING_BYTES: u32 = 32 * 1024;

/// Строковое значение реестра; нет ключа или значения, или оно длиннее 32 КБ — `None`.
pub fn reg_string(root: HKEY, path: &str, name: &str) -> Option<String> {
    let (path, name) = (HSTRING::from(path), HSTRING::from(name));
    let mut bytes: u32 = 0;
    // SAFETY: первый вызов узнаёт размер (буфер не передаём), строки живут до конца функции.
    let rc = unsafe { RegGetValueW(root, &path, &name, RRF_RT_REG_SZ, None, None, Some(&mut bytes)) };
    if rc.is_err() || !(2..=MAX_REG_STRING_BYTES).contains(&bytes) {
        return None;
    }
    let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
    // SAFETY: буфер размером `bytes` байт; RegGetValueW пишет не больше и завершает строку нулём.
    let rc = unsafe {
        RegGetValueW(root, &path, &name, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut bytes))
    };
    if rc.is_err() {
        return None;
    }
    let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end])).filter(|s| !s.trim().is_empty())
}

/// Значение DWORD реестра.
pub fn reg_dword(root: HKEY, path: &str, name: &str) -> Option<u32> {
    let (path, name) = (HSTRING::from(path), HSTRING::from(name));
    let mut v: u32 = 0;
    let mut bytes = std::mem::size_of::<u32>() as u32;
    // SAFETY: буфер — одно u32 размером `bytes`; RRF_RT_REG_DWORD не даст записать больше.
    let rc = unsafe {
        RegGetValueW(root, &path, &name, RRF_RT_REG_DWORD, None, Some((&raw mut v).cast()), Some(&mut bytes))
    };
    rc.is_ok().then_some(v)
}

/// Имена подразделов ключа реестра; нет ключа — пусто.
pub fn reg_subkeys(root: HKEY, path: &str) -> Vec<String> {
    reg_subkeys_max(root, path, 20_000)
}

/// Не больше `max` первых подразделов ключа реестра.
pub fn reg_subkeys_max(root: HKEY, path: &str, max: u32) -> Vec<String> {
    let mut key = HKEY::default();
    // SAFETY: строка пути живёт до конца вызова; открытый ключ закрываем ниже.
    let rc = unsafe { RegOpenKeyExW(root, &HSTRING::from(path), None, KEY_READ, &mut key) };
    if rc.is_err() {
        return Vec::new();
    }
    let mut out = Vec::new();
    // Имя раздела реестра — не длиннее 255 символов.
    let mut buf = [0u16; 256];
    for i in 0..max {
        let mut len = buf.len() as u32;
        // SAFETY: буфер на `len` символов; функция пишет не больше и сообщает длину без нуля.
        let rc = unsafe { RegEnumKeyExW(key, i, Some(PWSTR(buf.as_mut_ptr())), &mut len, None, None, None, None) };
        if rc.is_err() {
            break;
        }
        out.push(String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]));
    }
    // SAFETY: ключ открыт выше и закрывается один раз.
    let _ = unsafe { RegCloseKey(key) };
    out
}

/// Программы из разделов Uninstall: 64- и 32-битные «для всех» и «для себя» у вошедших пользователей
/// (их ветви HKEY_USERS загружены, пока они в системе).
pub fn uninstall_entries() -> Vec<UninstallEntry> {
    const U: &str = r"Microsoft\Windows\CurrentVersion\Uninstall";
    let mut roots = vec![
        (HKEY_LOCAL_MACHINE, format!(r"SOFTWARE\{U}")),
        (HKEY_LOCAL_MACHINE, format!(r"SOFTWARE\WOW6432Node\{U}")),
    ];
    for sid in reg_subkeys(HKEY_USERS, "") {
        if sid.starts_with("S-1-5-21-") && !sid.ends_with("_Classes") {
            roots.push((HKEY_USERS, format!(r"{sid}\Software\{U}")));
        }
    }
    let mut out = Vec::new();
    for (root, base) in roots {
        for k in reg_subkeys(root, &base) {
            let p = format!(r"{base}\{k}");
            out.push(UninstallEntry {
                name: reg_string(root, &p, "DisplayName"),
                version: reg_string(root, &p, "DisplayVersion"),
                publisher: reg_string(root, &p, "Publisher"),
                system_component: reg_dword(root, &p, "SystemComponent") == Some(1),
                has_parent: reg_string(root, &p, "ParentKeyName").is_some(),
                release_type: reg_string(root, &p, "ReleaseType"),
            });
        }
    }
    out
}

const PROFILES: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList";

/// Имя учётной записи по SID (`LookupAccountSidW`; для доменной — у контроллера домена или из кэша LSA).
fn account_name(sid: &str) -> Option<String> {
    let mut psid = PSID::default();
    // SAFETY: строка SID живёт до конца вызова; SID выделяет система, освобождаем ниже.
    unsafe { ConvertStringSidToSidW(&HSTRING::from(sid), &mut psid) }.ok()?;
    let (mut name, mut domain) = ([0u16; 256], [0u16; 256]);
    let (mut name_len, mut domain_len) = (name.len() as u32, domain.len() as u32);
    let mut kind = SID_NAME_USE::default();
    // SAFETY: буферы на `name_len` и `domain_len` символов; функция пишет не больше и сообщает длину без нуля.
    let rc = unsafe {
        LookupAccountSidW(
            PCWSTR::null(),
            psid,
            Some(PWSTR(name.as_mut_ptr())),
            &mut name_len,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_len,
            &mut kind,
        )
    };
    // SAFETY: SID выделен ConvertStringSidToSidW, освобождаем один раз.
    unsafe { LocalFree(Some(HLOCAL(psid.0))) };
    rc.ok()?;
    let n = (name_len as usize).min(name.len());
    Some(String::from_utf16_lossy(&name[..n])).filter(|s| !s.trim().is_empty())
}

/// Папка профиля пользователя из `HKLM\…\ProfileList\<SID>` (раздел меняет только администратор): только
/// локальный путь с буквой диска.
fn profile_dir(sid: &str) -> Option<PathBuf> {
    reg_string(HKEY_LOCAL_MACHINE, &format!(r"{PROFILES}\{sid}"), "ProfileImagePath")
        .as_deref()
        .and_then(peripherals::local_drive_path)
        .map(PathBuf::from)
}

/// Вошедшие пользователи (их ветви HKEY_USERS загружены): SID и имя входа. Имя — по SID, иначе по папке
/// профиля из HKLM. Значениям из ветви самого пользователя (`Volatile Environment\USERNAME`) не верим: их
/// он может подменить. Имя не определилось — пользователь пропускается (его подключения и ярлыки не
/// засчитываются никому).
pub fn loaded_users() -> Vec<(String, String)> {
    reg_subkeys(HKEY_USERS, "")
        .into_iter()
        .filter(|sid| sid.starts_with("S-1-5-21-") && !sid.ends_with("_Classes"))
        .filter_map(|sid| {
            let name = account_name(&sid).or_else(|| {
                let dir = profile_dir(&sid)?;
                peripherals::profile_login(&dir.file_name()?.to_string_lossy())
            })?;
            Some((sid, name))
        })
        .collect()
}

/// Принтеры ПК: установленные (`Print\Printers`, порт TCP/IP — `Standard TCP/IP Port\Ports`), подключения
/// для всего ПК (`Print\Connections`) и подключения вошедших пользователей (`HKU\<SID>\Printers\Connections`).
/// Разделы читаются не дальше [`peripherals::MAX_PRINTERS`] записей.
pub fn printers(users: &[(String, String)]) -> Vec<DevicePrinter> {
    const PRINTERS: &str = r"SYSTEM\CurrentControlSet\Control\Print\Printers";
    const PORTS: &str = r"SYSTEM\CurrentControlSet\Control\Print\Monitors\Standard TCP/IP Port\Ports";
    const CONNECTIONS: &str = r"SYSTEM\CurrentControlSet\Control\Print\Connections";
    let max = peripherals::MAX_PRINTERS as u32;
    let local: Vec<LocalPrinter> = reg_subkeys_max(HKEY_LOCAL_MACHINE, PRINTERS, max)
        .into_iter()
        .map(|k| {
            let p = format!(r"{PRINTERS}\{k}");
            let port = reg_string(HKEY_LOCAL_MACHINE, &p, "Port");
            let port_address = port.as_deref().filter(|s| !s.contains(['\\', ','])).and_then(|port| {
                let pp = format!(r"{PORTS}\{port}");
                reg_string(HKEY_LOCAL_MACHINE, &pp, "IPAddress")
                    .or_else(|| reg_string(HKEY_LOCAL_MACHINE, &pp, "HostName"))
            });
            LocalPrinter {
                name: reg_string(HKEY_LOCAL_MACHINE, &p, "Name").unwrap_or(k),
                port,
                port_address,
                driver: reg_string(HKEY_LOCAL_MACHINE, &p, "Printer Driver"),
                attributes: reg_dword(HKEY_LOCAL_MACHINE, &p, "Attributes").unwrap_or(0),
                share_name: reg_string(HKEY_LOCAL_MACHINE, &p, "Share Name"),
            }
        })
        .collect();
    let machine = reg_subkeys_max(HKEY_LOCAL_MACHINE, CONNECTIONS, max);
    let per_user: Vec<UserPrinters> = users
        .iter()
        .map(|(sid, user)| UserPrinters {
            user: Some(user.clone()),
            connections: reg_subkeys_max(HKEY_USERS, &format!(r"{sid}\Printers\Connections"), max),
            default: reg_string(
                HKEY_USERS,
                &format!(r"{sid}\Software\Microsoft\Windows NT\CurrentVersion\Windows"),
                "Device",
            ),
        })
        .collect();
    peripherals::printers(local, &machine, &per_user)
}

/// Кодовая страница ANSI системы (для старых ярлыков без строк Unicode).
fn ansi_code_page() -> u32 {
    reg_string(HKEY_LOCAL_MACHINE, r"SYSTEM\CurrentControlSet\Control\Nls\CodePage", "ACP")
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(1252)
}

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// Обычная папка, не ссылка и не точка повторной обработки (junction, symlink).
fn plain_dir(p: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
}

/// Рабочий стол внутри профиля: профиль и `Desktop` — обычные папки (не junction и не symlink на чужой каталог
/// или сетевой ресурс), а канонический путь рабочего стола лежит внутри профиля.
fn desktop_in(profile: &Path) -> Option<PathBuf> {
    let desktop = profile.join("Desktop");
    if !plain_dir(profile) || !plain_dir(&desktop) {
        return None;
    }
    let (root, real) = (std::fs::canonicalize(profile).ok()?, std::fs::canonicalize(&desktop).ok()?);
    real.starts_with(&root).then_some(desktop)
}

/// Сетевые цели ярлыков `.lnk` в папке рабочего стола: только файлы верхнего уровня; ссылки и точки повторной
/// обработки не открываются (папку пользователя читает SYSTEM). Не больше [`peripherals::MAX_LINKS`] ярлыков,
/// [`peripherals::MAX_LNK_FILES`] файлов `.lnk` и [`peripherals::MAX_LNK_BYTES`] байт с файла.
fn desktop_links(dir: &Path, user: Option<&str>, cp: u32, out: &mut Vec<NetworkLink>) {
    use std::{
        io::Read,
        os::windows::fs::{MetadataExt, OpenOptionsExt},
    };
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    /// Записей папки, которые просматриваются, — не больше (на рабочем столе бывают тысячи файлов).
    const MAX_ENTRIES: usize = 10_000;
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut found = 0;
    let lnk = entries
        .take(MAX_ENTRIES)
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk")))
        .take(peripherals::MAX_LNK_FILES);
    for path in lnk {
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            continue;
        }
        let Ok(file) = std::fs::OpenOptions::new().read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(&path)
        else {
            continue;
        };
        let mut data = Vec::new();
        if file.take(peripherals::MAX_LNK_BYTES).read_to_end(&mut data).is_err() {
            continue;
        }
        if let Some(target) = peripherals::lnk_target(&data, cp) {
            let name = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            out.push(NetworkLink { kind: "shortcut".into(), name, target, user: user.map(Into::into) });
            found += 1;
            if found >= peripherals::MAX_LINKS {
                break;
            }
        }
    }
}

/// Сетевые диски вошедших пользователей (`HKU\<SID>\Network`), затем сетевые ярлыки общего рабочего стола и
/// рабочих столов вошедших пользователей. Папки — только из HKLM (`ProfileList`), только локальные пути с буквой
/// диска: перенаправленный на сервер рабочий стол SYSTEM не читает (машинная учётка не ходит на чужой SMB).
/// Только чтение реестра и файлов, без запуска процессов.
pub fn network_links(users: &[(String, String)]) -> Vec<NetworkLink> {
    let cp = ansi_code_page();
    let mut out = Vec::new();
    // Диски — первыми: их не больше 26 у пользователя, и лимит ярлыков их не вытеснит.
    for (sid, user) in users {
        let net = format!(r"{sid}\Network");
        for letter in reg_subkeys_max(HKEY_USERS, &net, 26) {
            if let Some(target) = reg_string(HKEY_USERS, &format!(r"{net}\{letter}"), "RemotePath") {
                let name = format!("{}:", letter.to_uppercase());
                out.push(NetworkLink { kind: "drive".into(), name, target, user: Some(user.clone()) });
            }
        }
    }
    let public = reg_string(HKEY_LOCAL_MACHINE, PROFILES, "Public")
        .as_deref()
        .and_then(peripherals::local_drive_path)
        .map(PathBuf::from);
    if let Some(dir) = public.as_deref().and_then(desktop_in) {
        desktop_links(&dir, None, cp, &mut out);
    }
    for (sid, user) in users {
        if let Some(dir) = profile_dir(sid).as_deref().and_then(desktop_in) {
            desktop_links(&dir, Some(user), cp, &mut out);
        }
    }
    peripherals::links(out)
}

/// Таблицы SMBIOS целиком (модель, серийный номер, версия BIOS).
pub fn smbios() -> Option<Vec<u8>> {
    // SAFETY: без буфера функция только сообщает нужный размер.
    let n = unsafe { GetSystemFirmwareTable(RSMB, 0, None) };
    if n == 0 || n > 1 << 20 {
        return None;
    }
    let mut buf = vec![0u8; n as usize];
    // SAFETY: буфер на `n` байт; функция пишет не больше и возвращает записанное.
    let got = unsafe { GetSystemFirmwareTable(RSMB, 0, Some(buf.as_mut_slice())) };
    if got == 0 || got > n {
        return None;
    }
    buf.truncate(got as usize);
    Some(buf)
}

/// Установленная память (по SMBIOS, а не доступная ОС), МБ.
pub fn installed_memory_mb() -> Option<u64> {
    let mut kb: u64 = 0;
    // SAFETY: функция пишет одно u64.
    unsafe { GetPhysicallyInstalledSystemMemory(&mut kb) }.ok()?;
    Some(kb / 1024).filter(|m| *m > 0)
}

/// Локальные несъёмные диски с размером и свободным местом, ГБ (ГиБ, как в Проводнике).
pub fn fixed_disks() -> Vec<DeviceDisk> {
    const DRIVE_FIXED: u32 = 3;
    // SAFETY: без аргументов, возвращает битовую маску дисков.
    let mask = unsafe { GetLogicalDrives() };
    (0u8..26)
        .filter(|i| mask & (1 << i) != 0)
        .filter_map(|i| {
            let letter = char::from(b'A' + i);
            let root = HSTRING::from(format!("{letter}:\\"));
            // SAFETY: строка пути живёт до конца вызова.
            if unsafe { GetDriveTypeW(&root) } != DRIVE_FIXED {
                return None;
            }
            let (mut total, mut free) = (0u64, 0u64);
            // SAFETY: строка пути живёт до конца вызова; функция пишет по одному u64 в каждый указатель.
            unsafe { GetDiskFreeSpaceExW(&root, None, Some(&raw mut total), Some(&raw mut free)) }.ok()?;
            Some(DeviceDisk { name: format!("{letter}:"), size_gb: total >> 30, free_gb: free >> 30 })
        })
        .collect()
}

fn settings_at(path: &str) -> Settings {
    Settings {
        portal: reg_string(HKEY_LOCAL_MACHINE, path, "PortalUrl"),
        enroll_token: reg_string(HKEY_LOCAL_MACHINE, path, "EnrollToken").map(Secret::new),
        update_key: reg_string(HKEY_LOCAL_MACHINE, path, "UpdatePublicKey"),
    }
}

/// Настройки: GPO (`Policies`) главнее свойств MSI.
pub fn settings() -> Settings {
    Settings::merge(settings_at(r"SOFTWARE\Policies\Pult\Agent"), settings_at(r"SOFTWARE\Pult\Agent"))
}

fn computer_name(kind: COMPUTER_NAME_FORMAT) -> Option<String> {
    let mut len: u32 = 0;
    // SAFETY: первый вызов без буфера возвращает нужную длину (ошибка ERROR_MORE_DATA ожидаема).
    let _ = unsafe { GetComputerNameExW(kind, None, &mut len) };
    if len == 0 {
        return None;
    }
    let mut buf = vec![0u16; len as usize + 1];
    len = buf.len() as u32;
    // SAFETY: буфер на `len` символов; функция пишет не больше и сообщает длину без нуля.
    unsafe { GetComputerNameExW(kind, Some(PWSTR(buf.as_mut_ptr())), &mut len) }.ok()?;
    Some(String::from_utf16_lossy(&buf[..len as usize])).filter(|s| !s.is_empty())
}

pub fn hostname() -> Option<String> {
    computer_name(ComputerNameNetBIOS)
}

pub fn fqdn() -> Option<String> {
    computer_name(ComputerNameDnsFullyQualified)
}

pub fn dns_domain() -> Option<String> {
    computer_name(ComputerNameDnsDomain)
}

/// «Windows 11 Pro 23H2 (22631)». В реестре Windows 11 до сих пор называется «Windows 10».
pub fn os_version() -> Option<String> {
    const CV: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let product = reg_string(HKEY_LOCAL_MACHINE, CV, "ProductName")?;
    let build = reg_string(HKEY_LOCAL_MACHINE, CV, "CurrentBuild").unwrap_or_default();
    let display = reg_string(HKEY_LOCAL_MACHINE, CV, "DisplayVersion").unwrap_or_default();
    Some(describe_os(&product, &display, &build))
}

pub fn describe_os(product: &str, display: &str, build: &str) -> String {
    let win11 = build.parse::<u32>().is_ok_and(|b| b >= 22000);
    let product = if win11 { product.replacen("Windows 10", "Windows 11", 1) } else { product.to_string() };
    let mut s = product;
    if !display.is_empty() {
        s.push(' ');
        s.push_str(display);
    }
    if !build.is_empty() {
        s.push_str(&format!(" ({build})"));
    }
    s
}

/// Папка агента: полный доступ только SYSTEM и администраторам, наследование от `ProgramData` снято
/// (иначе ключ агента прочитал бы любой пользователь ПК).
pub fn protect(path: &Path) -> windows::core::Result<()> {
    let sddl = HSTRING::from("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: строка SDDL живёт до конца вызова; дескриптор выделяет система, освобождаем ниже.
    unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut sd, None)? };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: путь — строка UTF-16 с нулём, дескриптор действителен до LocalFree.
    let ok = unsafe {
        SetFileSecurityW(PCWSTR(wide.as_ptr()), DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION, sd)
    };
    // SAFETY: дескриптор выделен ConvertStringSecurityDescriptorToSecurityDescriptorW, освобождаем один раз.
    unsafe { LocalFree(Some(HLOCAL(sd.0))) };
    ok.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_names() {
        assert_eq!(describe_os("Windows 10 Pro", "23H2", "22631"), "Windows 11 Pro 23H2 (22631)");
        assert_eq!(describe_os("Windows 10 Pro", "22H2", "19045"), "Windows 10 Pro 22H2 (19045)");
        assert_eq!(describe_os("Windows Server 2022", "", ""), "Windows Server 2022");
    }

    #[test]
    fn this_pc() {
        assert!(hostname().is_some_and(|h| !h.is_empty()));
        assert!(os_version().is_some_and(|v| v.starts_with("Windows")));
        assert!(reg_string(HKEY_LOCAL_MACHINE, r"SOFTWARE\Нет\Такого", "x").is_none());
    }

    #[test]
    fn this_pc_hardware() {
        assert!(fixed_disks().iter().any(|d| d.name == "C:" && d.size_gb > 0), "{:?}", fixed_disks());
        assert!(installed_memory_mb().is_some_and(|m| m >= 512));
        assert!(!reg_subkeys(HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall").is_empty());
        assert!(reg_subkeys(HKEY_LOCAL_MACHINE, r"SOFTWARE\Нет\Такого").is_empty());
        assert_eq!(reg_dword(HKEY_LOCAL_MACHINE, r"SOFTWARE\Нет\Такого", "x"), None);
        assert!(!crate::inventory::software(uninstall_entries()).is_empty());
        assert!(smbios().is_some_and(|t| t.len() > 8));
    }

    #[test]
    fn this_pc_printers_and_links() {
        let users = loaded_users();
        assert!(users.iter().all(|(sid, name)| sid.starts_with("S-1-5-21-") && !name.is_empty()), "{users:?}");
        let p = printers(&users);
        assert!(p.len() <= peripherals::MAX_PRINTERS && p.iter().all(|x| !x.name.is_empty()), "{p:?}");
        let l = network_links(&users);
        assert!(l.len() <= peripherals::MAX_REPORT_LINKS && l.iter().all(|x| peripherals::is_unc(&x.target)), "{l:?}");
        // Профиль текущего пользователя: рабочий стол внутри профиля, а ссылка вместо профиля не годится.
        if let Some(home) = std::env::var_os("USERPROFILE").map(PathBuf::from)
            && home.join("Desktop").is_dir()
        {
            assert!(desktop_in(&home).is_some_and(|d| d.starts_with(&home)));
        }
        assert!(desktop_in(Path::new(r"C:\Нет\Такого")).is_none());
        assert!((1..=65001).contains(&ansi_code_page()));
    }
}
