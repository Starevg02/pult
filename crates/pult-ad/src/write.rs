//! Запись в AD (ADR-0002): типизированные операции, без «произвольного LDAP modify».
//!
//! Пул для записи создаётся с учёткой записи (делегированные права на нужные OU и группы).
//! Каждая операция выполняется на одном соединении: прочитать состояние → изменить, если нужно →
//! прочитать снова. Результат — состояние «до» и «после»; проверку (повторное чтение) делает
//! вызывающий код по `after`. Пароль — только по LDAPS и не попадает в ошибки и журнал.

use crate::{config::TlsMode, errors::AdError, pool::DcPool};
use ldap3::{Ldap, Mod, Scope, SearchEntry};
use pult_core::Secret;
use std::collections::{BTreeMap, HashSet};

/// Что ищется в [`DcPool::lookup_groups`]: группа по DN или по имени (`cn`, `sAMAccountName`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupQuery {
    Dn(String),
    Name(String),
}

/// `ACCOUNTDISABLE` в `userAccountControl`.
pub const UAC_ACCOUNT_DISABLE: u32 = 0x2;
/// `DONT_EXPIRE_PASSWORD`.
pub const UAC_DONT_EXPIRE_PASSWORD: u32 = 0x1_0000;
/// `accountExpires` «никогда» — так пишет ADUC (0 значит то же самое).
pub const NEVER_EXPIRES: u64 = 0x7FFF_FFFF_FFFF_FFFF;

/// Код LDAP `entryAlreadyExists`: AD так отвечает на добавление участника, который уже в группе.
const RC_ALREADY_EXISTS: u32 = 68;

/// Атрибуты, которые можно править операцией `user.update` (ADR-0007), и их `rangeUpper` в схеме AD.
/// Больше ничего этой операцией не пишется, что бы ни было в настройках: ни логин, ни почта, ни группы,
/// ни атрибуты безопасности.
pub const EDITABLE_ATTRS: &[(&str, usize)] = &[
    ("displayName", 256),
    ("givenName", 64),
    ("sn", 64),
    ("initials", 6),
    ("title", 128),
    ("department", 64),
    ("company", 64),
    ("telephoneNumber", 64),
    ("mobile", 64),
    ("physicalDeliveryOfficeName", 128),
    ("description", 1024),
    ("manager", 2048),
];

/// Правится ли атрибут (без учёта регистра); имя — как в [`EDITABLE_ATTRS`].
pub fn editable_attr(name: &str) -> Option<(&'static str, usize)> {
    EDITABLE_ATTRS.iter().copied().find(|(a, _)| a.eq_ignore_ascii_case(name))
}

const STATE_ATTRS: &[&str] = &[
    "userAccountControl",
    "lockoutTime",
    "pwdLastSet",
    "lastLogonTimestamp",
    "memberOf",
    "adminCount",
    "accountExpires",
];

/// Отказ: учётка привилегированная. Текст — в каталоге переводов (`l10n/en.tsv`).
pub const PROTECTED: &str = "Учётка привилегированная (adminCount = 1, член административных групп) — Pult её не меняет. Это делает администратор домена.";

/// Состояние учётки — то, что меняют операции и что показывает карточка заявителя.
/// Время — как в AD: FILETIME (100 нс от 1601-01-01), 0 — «нет».
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AccountState {
    pub dn: String,
    pub user_account_control: u32,
    pub lockout_time: u64,
    pub pwd_last_set: u64,
    pub last_logon: u64,
    /// DN групп, где учётка — прямой участник.
    pub member_of: Vec<String>,
    /// `adminCount = 1`: учётка состоит (или состояла) в привилегированной группе и защищена AdminSDHolder.
    pub protected: bool,
    /// `accountExpires` (FILETIME); 0 и [`NEVER_EXPIRES`] — бессрочно.
    pub account_expires: u64,
    /// Заполненные атрибуты из [`EDITABLE_ATTRS`] (первое значение).
    pub attributes: BTreeMap<String, String>,
}

impl AccountState {
    pub fn is_enabled(&self) -> bool {
        self.user_account_control & UAC_ACCOUNT_DISABLE == 0
    }

    pub fn password_never_expires(&self) -> bool {
        self.user_account_control & UAC_DONT_EXPIRE_PASSWORD != 0
    }

    /// Срок действия учётки (FILETIME); `None` — бессрочно.
    pub fn expires(&self) -> Option<u64> {
        (self.account_expires != 0 && self.account_expires < NEVER_EXPIRES).then_some(self.account_expires)
    }

    /// Значение атрибута; пусто — не заполнен.
    pub fn attr(&self, name: &str) -> &str {
        self.attributes.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map_or("", |(_, v)| v.as_str())
    }

    pub fn is_locked(&self) -> bool {
        self.lockout_time != 0
    }

    pub fn in_group(&self, group_dn: &str) -> bool {
        self.member_of.iter().any(|g| crate::dn::same_dn(g, group_dn))
    }
}

/// Изменение одной учётки.
pub enum Change<'a> {
    AddToGroup {
        group_dn: &'a str,
    },
    RemoveFromGroup {
        group_dn: &'a str,
    },
    Unlock,
    SetEnabled(bool),
    /// Новый пароль; `must_change` — сменить при следующем входе (`pwdLastSet = 0`).
    SetPassword {
        password: &'a Secret,
        must_change: bool,
    },
    /// Атрибуты из [`EDITABLE_ATTRS`]: значение — заменить, пустая строка — очистить.
    SetAttributes(&'a BTreeMap<String, String>),
    SetFlags(Flags),
}

/// Флаги учётки (`user.set_flags`); `None` — не менять.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Flags {
    pub password_never_expires: Option<bool>,
    /// `true` — `pwdLastSet = 0`; `false` — `pwdLastSet = -1` (AD ставит «сейчас»).
    pub must_change_password: Option<bool>,
    /// `Some(0)` — бессрочно, иначе FILETIME окончания.
    pub account_expires: Option<u64>,
}

/// Что записать в AD, чтобы атрибуты стали такими (`None` — уже так). Ошибка — атрибут не из белого списка.
fn attribute_mods(before: &AccountState, want: &BTreeMap<String, String>) -> Result<Vec<Mod<Vec<u8>>>, AdError> {
    let mut mods = Vec::new();
    for (name, value) in want {
        let Some((attr, _)) = editable_attr(name) else {
            return Err(AdError::Ldap {
                rc: 50, text: format!("атрибут {name} этой операцией не меняется")
            });
        };
        let value = value.trim();
        let current = before.attr(attr);
        if value == current {
            continue;
        }
        if value.is_empty() {
            mods.push(Mod::Delete(attr.as_bytes().to_vec(), HashSet::new()));
        } else {
            mods.push(replace(attr, value.as_bytes().to_vec()));
        }
    }
    Ok(mods)
}

fn flag_mods(before: &AccountState, f: Flags) -> Vec<Mod<Vec<u8>>> {
    let mut mods = Vec::new();
    if let Some(on) = f.password_never_expires
        && before.password_never_expires() != on
    {
        let uac = if on {
            before.user_account_control | UAC_DONT_EXPIRE_PASSWORD
        } else {
            before.user_account_control & !UAC_DONT_EXPIRE_PASSWORD
        };
        mods.push(replace("userAccountControl", uac.to_string().into_bytes()));
    }
    if let Some(must) = f.must_change_password
        && (before.pwd_last_set == 0) != must
    {
        mods.push(replace("pwdLastSet", if must { b"0".to_vec() } else { b"-1".to_vec() }));
    }
    if let Some(at) = f.account_expires {
        let want = (at != 0 && at < NEVER_EXPIRES).then_some(at);
        if before.expires() != want {
            mods.push(replace("accountExpires", want.unwrap_or(NEVER_EXPIRES).to_string().into_bytes()));
        }
    }
    mods
}

/// Итог: что было, что стало, меняли ли (повтор — «уже так», без записи).
#[derive(Debug, Clone)]
pub struct Applied {
    pub controller: String,
    pub before: AccountState,
    pub after: AccountState,
    pub changed: bool,
}

/// FILETIME → секунды Unix. 0 и «никогда» (`i64::MAX`) — `None`.
pub fn filetime_to_unix(ft: u64) -> Option<i64> {
    if ft == 0 || ft >= 0x7FFF_FFFF_FFFF_FFFF {
        return None;
    }
    i64::try_from(ft / 10_000_000).ok().map(|s| s - 11_644_473_600)
}

/// Пароль для `unicodePwd`: UTF-16LE в кавычках.
pub(crate) fn unicode_pwd(p: &str) -> Vec<u8> {
    format!("\"{p}\"").encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn to_ad(e: ldap3::LdapError) -> AdError {
    match e {
        ldap3::LdapError::LdapResult { result } => {
            AdError::Ldap { rc: result.rc, text: result.text.trim_end_matches('\0').trim().to_string() }
        }
        other => AdError::Ldap { rc: 0, text: other.to_string() },
    }
}

async fn read_state(ldap: &mut Ldap, dn: &str) -> Result<Option<AccountState>, AdError> {
    let attrs: Vec<&str> = STATE_ATTRS.iter().copied().chain(EDITABLE_ATTRS.iter().map(|(a, _)| *a)).collect();
    let res = ldap.search(dn, Scope::Base, "(objectClass=user)", attrs).await.map_err(to_ad)?;
    let entries = match res.success() {
        Ok((rs, _)) => rs,
        Err(ldap3::LdapError::LdapResult { result }) if result.rc == 32 => Vec::new(),
        Err(e) => return Err(to_ad(e)),
    };
    let Some(e) = entries.into_iter().next() else {
        return Ok(None);
    };
    let e = SearchEntry::construct(e);
    let num = |a: &str| e.attrs.get(a).and_then(|v| v.first()).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    // Флаги пишутся целиком (`userAccountControl` = прежнее значение ± бит): не прочитав их, записали бы
    // поверх настоящих флагов почти пустое значение.
    let uac =
        e.attrs.get("userAccountControl").and_then(|v| v.first()).and_then(|s| s.parse::<u32>().ok()).ok_or_else(
            || AdError::Ldap {
                rc: 50, text: "не удалось прочитать userAccountControl учётки".into()
            },
        )?;
    Ok(Some(AccountState {
        dn: e.dn.clone(),
        user_account_control: uac,
        lockout_time: num("lockoutTime"),
        pwd_last_set: num("pwdLastSet"),
        last_logon: num("lastLogonTimestamp"),
        member_of: e.attrs.get("memberOf").cloned().unwrap_or_default(),
        protected: num("adminCount") != 0,
        account_expires: num("accountExpires"),
        attributes: EDITABLE_ATTRS
            .iter()
            .filter_map(|(a, _)| {
                let v = e.attrs.iter().find(|(k, _)| k.eq_ignore_ascii_case(a))?.1.first()?;
                (!v.is_empty()).then(|| ((*a).to_string(), v.clone()))
            })
            .collect(),
    }))
}

async fn modify(ldap: &mut Ldap, dn: &str, mods: Vec<Mod<Vec<u8>>>) -> Result<u32, AdError> {
    let r = ldap.modify(dn, mods).await.map_err(to_ad)?;
    match r.rc {
        0 | RC_ALREADY_EXISTS => Ok(r.rc),
        rc => Err(AdError::Ldap { rc, text: r.text.trim_end_matches('\0').trim().to_string() }),
    }
}

fn replace(attr: &str, value: Vec<u8>) -> Mod<Vec<u8>> {
    Mod::Replace(attr.as_bytes().to_vec(), HashSet::from([value]))
}

impl DcPool {
    pub fn tls_mode(&self) -> TlsMode {
        self.cfg.tls
    }

    /// Состояние учётки по DN (`None` — нет такой).
    pub async fn account_state(&self, dn: &str) -> Result<Option<AccountState>, AdError> {
        let dn = dn.to_string();
        let (_, st) = self
            .with_service_conn(|mut ldap| {
                let dn = dn.clone();
                async move {
                    let st = read_state(&mut ldap, &dn).await?;
                    let _ = ldap.unbind().await;
                    Ok(st)
                }
            })
            .await?;
        Ok(st)
    }

    /// Максимальный срок пароля в домене (`maxPwdAge`), секунд; `None` — не ограничен или не прочитан.
    pub async fn max_password_age(&self) -> Result<Option<i64>, AdError> {
        let base = self.cfg.base_dn.clone();
        let (_, age) = self
            .with_service_conn(|mut ldap| {
                let base = base.clone();
                async move {
                    let res =
                        ldap.search(&base, Scope::Base, "(objectClass=*)", vec!["maxPwdAge"]).await.map_err(to_ad)?;
                    let _ = ldap.unbind().await;
                    let Ok((rs, _)) = res.success() else { return Ok(None) };
                    Ok(rs.into_iter().next().and_then(|e| {
                        let e = SearchEntry::construct(e);
                        // Отрицательное число интервалов по 100 нс; «никогда» — минимальное i64.
                        let v: i64 = e.attrs.get("maxPwdAge")?.first()?.parse().ok()?;
                        (v < 0 && v != i64::MIN)
                            .then(|| v.unsigned_abs() / 10_000_000)
                            .and_then(|s| i64::try_from(s).ok())
                    }))
                }
            })
            .await?;
        Ok(age)
    }

    /// Есть ли группа с таким DN.
    pub async fn group_exists(&self, dn: &str) -> Result<bool, AdError> {
        let dn = dn.to_string();
        let (_, ok) = self
            .with_service_conn(|mut ldap| {
                let dn = dn.clone();
                async move {
                    let res = ldap.search(&dn, Scope::Base, "(objectClass=group)", vec!["cn"]).await.map_err(to_ad)?;
                    let _ = ldap.unbind().await;
                    Ok(matches!(res.success(), Ok((rs, _)) if !rs.is_empty()))
                }
            })
            .await?;
        Ok(ok)
    }

    /// DN групп с таким именем (`cn` или `sAMAccountName`), не больше двух: две — имя неоднозначно.
    pub async fn group_dns_by_name(&self, name: &str) -> Result<Vec<String>, AdError> {
        let g = ldap3::ldap_escape(name.trim());
        let filter = format!("(&(objectCategory=group)(|(cn={g})(sAMAccountName={g})))");
        let base = self.cfg.base_dn.clone();
        let (_, dns) = self
            .with_service_conn(|mut ldap| {
                let filter = filter.clone();
                let base = base.clone();
                async move {
                    let (rs, _) = ldap
                        .search(&base, Scope::Subtree, &filter, vec!["cn"])
                        .await
                        .and_then(|r| r.success())
                        .map_err(to_ad)?;
                    let _ = ldap.unbind().await;
                    Ok(rs.into_iter().take(2).map(|e| SearchEntry::construct(e).dn).collect::<Vec<_>>())
                }
            })
            .await?;
        Ok(dns)
    }

    /// Сверка многих групп через одно подключение: для DN — есть ли группа (`[dn]` или пусто),
    /// для имени — DN найденных групп, не больше двух. Вся сверка — не дольше `limit`.
    pub async fn lookup_groups(
        &self,
        items: &[GroupQuery],
        limit: std::time::Duration,
    ) -> Result<Vec<Vec<String>>, AdError> {
        match tokio::time::timeout(limit, self.lookup_groups_inner(items)).await {
            Ok(r) => r,
            Err(_) => Err(AdError::Ldap { rc: 0, text: "AD не ответил вовремя".into() }),
        }
    }

    async fn lookup_groups_inner(&self, items: &[GroupQuery]) -> Result<Vec<Vec<String>>, AdError> {
        let items = items.to_vec();
        let base = self.cfg.base_dn.clone();
        let (_, out) = self
            .with_service_conn(|mut ldap| {
                let items = items.clone();
                let base = base.clone();
                async move {
                    let mut out = Vec::with_capacity(items.len());
                    for it in &items {
                        let found = match it {
                            GroupQuery::Dn(dn) => {
                                let res = ldap
                                    .search(dn, Scope::Base, "(objectClass=group)", vec!["cn"])
                                    .await
                                    .map_err(to_ad)?;
                                match res.success() {
                                    Ok((rs, _)) if !rs.is_empty() => vec![dn.clone()],
                                    _ => Vec::new(),
                                }
                            }
                            GroupQuery::Name(name) => {
                                let g = ldap3::ldap_escape(name.trim());
                                let filter = format!("(&(objectCategory=group)(|(cn={g})(sAMAccountName={g})))");
                                let (rs, _) = ldap
                                    .search(&base, Scope::Subtree, &filter, vec!["cn"])
                                    .await
                                    .and_then(|r| r.success())
                                    .map_err(to_ad)?;
                                rs.into_iter().take(2).map(|e| SearchEntry::construct(e).dn).collect()
                            }
                        };
                        out.push(found);
                    }
                    let _ = ldap.unbind().await;
                    Ok(out)
                }
            })
            .await?;
        Ok(out)
    }

    /// Изменить учётку `dn`: прочитать, изменить (если ещё не так), прочитать снова — на одном DC.
    pub async fn apply(&self, dn: &str, change: Change<'_>) -> Result<Applied, AdError> {
        if matches!(change, Change::SetPassword { .. }) && self.cfg.tls != TlsMode::Ldaps {
            return Err(AdError::Ldap { rc: 0, text: "смена пароля — только по LDAPS".into() });
        }
        let change = &change;
        let (dc, (before, after, changed)) = self
            .with_service_conn(|mut ldap| {
                let dn = dn.to_string();
                async move {
                    let before = read_state(&mut ldap, &dn)
                        .await?
                        .ok_or_else(|| AdError::Ldap {
                            rc: 32, text: "учётка не найдена в AD".into()
                        })?;
                    // Делегирование на OU на такие учётки и так не действует (AdminSDHolder), но если права
                    // выданы шире, Pult всё равно не трогает администраторов домена: сброс пароля одному из них —
                    // захват домена.
                    if before.protected {
                        return Err(AdError::Ldap { rc: 50, text: PROTECTED.into() });
                    }
                    let plan: Option<(String, Vec<Mod<Vec<u8>>>)> = match change {
                        Change::AddToGroup { group_dn } if before.in_group(group_dn) => None,
                        Change::AddToGroup { group_dn } => Some((
                            (*group_dn).to_string(),
                            vec![Mod::Add(b"member".to_vec(), HashSet::from([dn.as_bytes().to_vec()]))],
                        )),
                        Change::RemoveFromGroup { group_dn } if !before.in_group(group_dn) => None,
                        Change::RemoveFromGroup { group_dn } => Some((
                            (*group_dn).to_string(),
                            // Значение — DN учётки в том виде, как его вернул AD: так `member` сравнивается точно.
                            vec![Mod::Delete(b"member".to_vec(), HashSet::from([before.dn.as_bytes().to_vec()]))],
                        )),
                        Change::SetAttributes(want) => {
                            let m = attribute_mods(&before, want)?;
                            (!m.is_empty()).then(|| (dn.clone(), m))
                        }
                        Change::SetFlags(f) => {
                            let m = flag_mods(&before, *f);
                            (!m.is_empty()).then(|| (dn.clone(), m))
                        }
                        Change::Unlock if !before.is_locked() => None,
                        Change::Unlock => Some((dn.clone(), vec![replace("lockoutTime", b"0".to_vec())])),
                        Change::SetEnabled(on) if before.is_enabled() == *on => None,
                        Change::SetEnabled(on) => {
                            let uac = if *on {
                                before.user_account_control & !UAC_ACCOUNT_DISABLE
                            } else {
                                before.user_account_control | UAC_ACCOUNT_DISABLE
                            };
                            Some((dn.clone(), vec![replace("userAccountControl", uac.to_string().into_bytes())]))
                        }
                        Change::SetPassword { password, must_change } => {
                            let mut m = vec![replace("unicodePwd", unicode_pwd(password.expose()))];
                            if *must_change {
                                m.push(replace("pwdLastSet", b"0".to_vec()));
                            }
                            Some((dn.clone(), m))
                        }
                    };
                    let changed = match plan {
                        Some((target, m)) => modify(&mut ldap, &target, m).await? != RC_ALREADY_EXISTS,
                        None => false,
                    };
                    let after = read_state(&mut ldap, &dn)
                        .await?
                        .ok_or_else(|| AdError::Ldap {
                            rc: 32, text: "учётка не найдена в AD".into()
                        })?;
                    let _ = ldap.unbind().await;
                    Ok((before, after, changed))
                }
            })
            .await?;
        Ok(Applied { controller: dc.to_string(), before, after, changed })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filetime() {
        assert_eq!(filetime_to_unix(0), None);
        assert_eq!(filetime_to_unix(0x7FFF_FFFF_FFFF_FFFF), None);
        // 2026-01-01T00:00:00Z
        assert_eq!(filetime_to_unix(134_116_992_000_000_000), Some(1_767_225_600));
    }

    fn state() -> AccountState {
        AccountState {
            dn: "CN=Ivan,OU=Users,DC=x".into(),
            user_account_control: 512,
            lockout_time: 0,
            pwd_last_set: 5,
            last_logon: 0,
            member_of: vec![],
            protected: false,
            account_expires: NEVER_EXPIRES,
            attributes: BTreeMap::from([("title".to_string(), "Инженер".to_string())]),
        }
    }

    fn names(m: &[Mod<Vec<u8>>]) -> Vec<String> {
        m.iter()
            .map(|m| match m {
                Mod::Replace(a, v) => format!(
                    "replace {}={}",
                    String::from_utf8_lossy(a),
                    v.iter().map(|x| String::from_utf8_lossy(x).to_string()).collect::<String>()
                ),
                Mod::Delete(a, _) => format!("delete {}", String::from_utf8_lossy(a)),
                Mod::Add(a, _) => format!("add {}", String::from_utf8_lossy(a)),
                Mod::Increment(a, _) => format!("increment {}", String::from_utf8_lossy(a)),
            })
            .collect()
    }

    #[test]
    fn attributes_only_from_the_list_and_only_when_different() {
        let s = state();
        let want = BTreeMap::from([
            ("title".to_string(), "Инженер".to_string()),
            ("Department".to_string(), " ИТ ".to_string()),
        ]);
        assert_eq!(names(&attribute_mods(&s, &want).unwrap()), ["replace department=ИТ"]);
        let clear = BTreeMap::from([("title".to_string(), String::new()), ("mobile".to_string(), String::new())]);
        assert_eq!(names(&attribute_mods(&s, &clear).unwrap()), ["delete title"], "пустой mobile и так пуст");
        for bad in ["mail", "sAMAccountName", "userAccountControl", "member", "unicodePwd"] {
            let w = BTreeMap::from([(bad.to_string(), "x".to_string())]);
            assert!(attribute_mods(&s, &w).is_err(), "{bad} не правится");
        }
    }

    #[test]
    fn flags() {
        let s = state();
        let none = Flags::default();
        assert!(flag_mods(&s, none).is_empty());
        let f =
            Flags { password_never_expires: Some(true), must_change_password: Some(true), account_expires: Some(0) };
        assert_eq!(names(&flag_mods(&s, f)), ["replace userAccountControl=66048", "replace pwdLastSet=0"]);
        let f = Flags { must_change_password: Some(false), account_expires: Some(134_116_992_000_000_000), ..none };
        assert_eq!(names(&flag_mods(&s, f)), ["replace accountExpires=134116992000000000"]);
        let mut s2 = s.clone();
        s2.pwd_last_set = 0;
        s2.account_expires = 134_116_992_000_000_000;
        s2.user_account_control = 512 | UAC_DONT_EXPIRE_PASSWORD;
        let f =
            Flags { password_never_expires: Some(false), must_change_password: Some(false), account_expires: Some(0) };
        assert_eq!(
            names(&flag_mods(&s2, f)),
            ["replace userAccountControl=512", "replace pwdLastSet=-1", "replace accountExpires=9223372036854775807"]
        );
        assert_eq!(s2.expires(), Some(134_116_992_000_000_000));
        assert_eq!(s.expires(), None);
    }

    #[test]
    fn password_encoding() {
        assert_eq!(unicode_pwd("Ab1"), vec![b'"', 0, b'A', 0, b'b', 0, b'1', 0, b'"', 0]);
    }
}
