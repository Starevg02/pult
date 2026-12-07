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
pub(crate) const RC_ALREADY_EXISTS: u32 = 68;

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

/// Отказ: группа привилегированная. Текст — в каталоге переводов (`l10n/en.tsv`).
pub const PRIVILEGED_GROUP: &str = "Группа привилегированная (администраторы, операторы, adminCount = 1) — Pult не добавляет в неё учётки. Это делает администратор домена.";

/// RID привилегированных групп домена: Enterprise Read-only DCs, Domain Admins, Domain Controllers,
/// Cert Publishers, Schema Admins, Enterprise Admins, Group Policy Creator Owners, Read-only DCs,
/// Key Admins, Enterprise Key Admins.
const PRIVILEGED_DOMAIN_RIDS: &[u32] = &[498, 512, 516, 517, 518, 519, 520, 521, 526, 527];
/// RID групп BUILTIN (`S-1-5-32-…`): Administrators, Account/Server/Print/Backup Operators, Replicator,
/// Network Configuration Operators, Cryptographic Operators, Hyper-V Administrators.
const PRIVILEGED_BUILTIN_RIDS: &[u32] = &[544, 548, 549, 550, 551, 552, 556, 569, 578];
/// Привилегированные группы без постоянного RID — по имени.
const PRIVILEGED_NAMES: &[&str] = &["dnsadmins"];

/// `objectSid` (двоичный) → признак BUILTIN и RID (последняя часть).
pub fn sid_rid(b: &[u8]) -> Option<(bool, u32)> {
    let n = usize::from(*b.get(1)?);
    if *b.first()? != 1 || b.len() != 8 + 4 * n || n == 0 {
        return None;
    }
    let authority = b[2..8].iter().fold(0u64, |a, x| (a << 8) | u64::from(*x));
    let sub = |i: usize| u32::from_le_bytes([b[8 + 4 * i], b[9 + 4 * i], b[10 + 4 * i], b[11 + 4 * i]]);
    if authority != 5 {
        return None;
    }
    Some((n == 2 && sub(0) == 32, sub(n - 1)))
}

/// Группа привилегированная: по SID, по `adminCount = 1` (её защищает AdminSDHolder) или по имени.
pub fn is_privileged_group(sid: Option<&[u8]>, admin_count: bool, sam: &str) -> bool {
    let by_sid = sid.and_then(sid_rid).is_some_and(|(builtin, rid)| {
        if builtin { PRIVILEGED_BUILTIN_RIDS.contains(&rid) } else { PRIVILEGED_DOMAIN_RIDS.contains(&rid) }
    });
    by_sid || admin_count || PRIVILEGED_NAMES.contains(&sam.trim().to_lowercase().as_str())
}

/// Отказ: группа привилегированная, а операция меняет её саму или её состав (убрать участника, изменить,
/// удалить). Текст — в каталоге переводов (`l10n/en.tsv`).
pub const PRIVILEGED_GROUP_CHANGE: &str = "Группа привилегированная (администраторы, операторы, adminCount = 1) — Pult её не меняет и не удаляет. Это делает администратор домена.";

/// Что за группа по DN — для жёсткого запрета (ADR-0007).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GroupCheck {
    Missing,
    /// `objectSid` не прочитан: не понять, что это за группа.
    NoSid,
    /// По SID, `adminCount = 1`, имени или вложенности в такую группу.
    Privileged,
    Normal,
}

/// Привилегированная ли группа. Группа, вложенная (на любой глубине) в привилегированную, тоже
/// привилегированная: её участники получают права той группы. Вложенность — правилом
/// `LDAP_MATCHING_RULE_IN_CHAIN`.
pub(crate) async fn check_group(ldap: &mut Ldap, dn: &str) -> Result<GroupCheck, AdError> {
    let Some(e) = read_one(ldap, dn, "(objectClass=group)", CHECK_ATTRS).await? else {
        return Ok(GroupCheck::Missing);
    };
    match privileged(&e) {
        None => return Ok(GroupCheck::NoSid),
        Some(true) => return Ok(GroupCheck::Privileged),
        Some(false) => {}
    }
    Ok(if in_privileged_group(ldap, &[&e.dn]).await? { GroupCheck::Privileged } else { GroupCheck::Normal })
}

/// Что нужно [`privileged`].
const CHECK_ATTRS: &[&str] = &["objectSid", "adminCount", "sAMAccountName"];

/// Один объект по DN (или `<SID=…>`); нет такого или не подходит под фильтр — `None`.
async fn read_one(ldap: &mut Ldap, base: &str, filter: &str, attrs: &[&str]) -> Result<Option<SearchEntry>, AdError> {
    let res = ldap.search(base, Scope::Base, filter, attrs.to_vec()).await.map_err(to_ad)?;
    match res.success() {
        Ok((rs, _)) => Ok(rs.into_iter().next().map(SearchEntry::construct)),
        Err(ldap3::LdapError::LdapResult { result }) if result.rc == 32 => Ok(None),
        Err(e) => Err(to_ad(e)),
    }
}

/// Отказ: не понять, какая у учётки основная группа. Текст — в каталоге переводов (`l10n/en.tsv`).
pub const NO_PRIMARY_GROUP: &str = "Не прочитана основная группа учётки (primaryGroupID) — Pult не сбрасывает ей пароль и не включает её. Проверьте права учётки записи на чтение.";

/// SID основной группы: SID домена учётки и RID из `primaryGroupID`.
fn primary_group_sid(account: &SearchEntry) -> Option<String> {
    let rid: u32 = account.attrs.get("primaryGroupID")?.first()?.trim().parse().ok()?;
    let sid = crate::group::sid_string(&crate::group::entry_sid(account)?)?;
    Some(format!("{}-{rid}", sid.rsplit_once('-')?.0))
}

/// Учётка — участник привилегированной группы: прямо, через вложенные или через основную группу (её нет ни в
/// `member`, ни в `memberOf`). `adminCount` у нового администратора появляется не сразу (SDProp — раз в час, в
/// Samba AD его нет), поэтому смотрим на сами группы. Основная группа не прочитана — ошибка, а не «обычная».
pub(crate) async fn privileged_account(ldap: &mut Ldap, dn: &str) -> Result<bool, AdError> {
    let unknown = || AdError::Ldap { rc: 50, text: NO_PRIMARY_GROUP.into() };
    let account = read_one(ldap, dn, "(objectClass=user)", &["objectSid", "primaryGroupID"]).await?;
    let sid = account.as_ref().and_then(primary_group_sid).ok_or_else(unknown)?;
    let group =
        read_one(ldap, &format!("<SID={sid}>"), "(objectClass=group)", CHECK_ATTRS).await?.ok_or_else(unknown)?;
    match privileged(&group) {
        None => Err(unknown()),
        Some(true) => Ok(true),
        Some(false) => in_privileged_group(ldap, &[dn, &group.dn]).await,
    }
}

/// Хотя бы один из объектов (группа или учётка) входит в привилегированную группу — прямо или через любые
/// промежуточные.
async fn in_privileged_group(ldap: &mut Ldap, dns: &[&str]) -> Result<bool, AdError> {
    let members: String =
        dns.iter().map(|d| format!("(member:{IN_CHAIN}:={})", crate::escape::filter_value(d))).collect();
    let filter = format!("(&(objectClass=group)(|{members}))");
    let base = crate::dn::parts(dns.first().copied().unwrap_or_default())
        .into_iter()
        .skip_while(|p| !p.to_ascii_lowercase().starts_with("dc="))
        .collect::<Vec<_>>()
        .join(",");
    let (outer, _) = ldap
        .search(&base, Scope::Subtree, &filter, CHECK_ATTRS.to_vec())
        .await
        .and_then(|r| r.success())
        .map_err(to_ad)?;
    Ok(outer.into_iter().map(SearchEntry::construct).any(|o| privileged(&o) != Some(false)))
}

/// Группа есть и не привилегированная — иначе ошибка (ADR-0007: жёсткий запрет в коде, независимо от настроек
/// и прав учётки записи). Не прочитан `objectSid` — тоже отказ: без него не понять, что это за группа.
pub(crate) async fn group_guard(ldap: &mut Ldap, dn: &str) -> Result<(), AdError> {
    guard_with(ldap, dn, PRIVILEGED_GROUP).await
}

/// То же, с текстом отказа для привилегированной группы.
pub(crate) async fn guard_with(ldap: &mut Ldap, dn: &str, privileged_text: &str) -> Result<(), AdError> {
    match check_group(ldap, dn).await? {
        GroupCheck::Missing => {
            Err(AdError::Ldap { rc: 32, text: format!("группа {dn} не найдена в AD") })
        }
        GroupCheck::NoSid => Err(AdError::Ldap { rc: 50, text: NO_SID.into() }),
        GroupCheck::Privileged => Err(AdError::Ldap { rc: 50, text: privileged_text.into() }),
        GroupCheck::Normal => Ok(()),
    }
}

/// `LDAP_MATCHING_RULE_IN_CHAIN`: членство через вложенные группы.
const IN_CHAIN: &str = "1.2.840.113556.1.4.1941";

/// Отказ: у группы не прочитан `objectSid`. Текст — в каталоге переводов (`l10n/en.tsv`).
pub const NO_SID: &str =
    "У группы не прочитан objectSid — Pult не добавляет в неё учётки. Проверьте права учётки записи на чтение.";

/// Привилегированная ли группа из записи поиска; `None` — нет `objectSid`.
pub(crate) fn privileged(e: &SearchEntry) -> Option<bool> {
    let sid = e
        .bin_attrs
        .get("objectSid")
        .and_then(|v| v.first().cloned())
        .or_else(|| e.attrs.get("objectSid").and_then(|v| v.first()).map(|s| s.as_bytes().to_vec()))
        .filter(|s| sid_rid(s).is_some())?;
    let first = |a: &str| e.attrs.get(a).and_then(|v| v.first()).cloned().unwrap_or_default();
    Some(is_privileged_group(Some(&sid), first("adminCount").trim() == "1", &first("sAMAccountName")))
}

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

impl Change<'_> {
    /// После изменения учёткой можно войти, а раньше было нельзя: новый пароль, включение, другой срок действия.
    /// Для администратора домена это захват домена, поэтому проверяются и сами группы ([`privileged_account`]).
    fn opens_login(&self) -> bool {
        match self {
            Self::SetPassword { .. } | Self::SetEnabled(true) => true,
            Self::SetFlags(f) => f.account_expires.is_some(),
            _ => false,
        }
    }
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

pub(crate) fn to_ad(e: ldap3::LdapError) -> AdError {
    match e {
        ldap3::LdapError::LdapResult { result } => {
            AdError::Ldap { rc: result.rc, text: result.text.trim_end_matches('\0').trim().to_string() }
        }
        other => AdError::Ldap { rc: 0, text: other.to_string() },
    }
}

pub(crate) async fn read_state(ldap: &mut Ldap, dn: &str) -> Result<Option<AccountState>, AdError> {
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

pub(crate) async fn modify(ldap: &mut Ldap, dn: &str, mods: Vec<Mod<Vec<u8>>>) -> Result<u32, AdError> {
    let r = ldap.modify(dn, mods).await.map_err(to_ad)?;
    match r.rc {
        0 | RC_ALREADY_EXISTS => Ok(r.rc),
        rc => Err(AdError::Ldap { rc, text: r.text.trim_end_matches('\0').trim().to_string() }),
    }
}

pub(crate) fn replace(attr: &str, value: Vec<u8>) -> Mod<Vec<u8>> {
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
        let g = crate::escape::filter_value(name.trim());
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
                                let g = crate::escape::filter_value(name.trim());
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

    /// Учётка — участник привилегированной группы, хотя `adminCount` ещё нет (см. [`privileged_account`]).
    pub async fn is_privileged_account(&self, dn: &str) -> Result<bool, AdError> {
        let (_, out) = self
            .with_service_conn(|mut ldap| {
                let dn = dn.to_string();
                async move {
                    let out = privileged_account(&mut ldap, &dn).await?;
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
                    if before.protected || (change.opens_login() && privileged_account(&mut ldap, &before.dn).await?) {
                        return Err(AdError::Ldap { rc: 50, text: PROTECTED.into() });
                    }
                    let plan: Option<(String, Vec<Mod<Vec<u8>>>)> = match change {
                        Change::AddToGroup { group_dn } if before.in_group(group_dn) => None,
                        Change::AddToGroup { group_dn } => Some((
                            {
                                group_guard(&mut ldap, group_dn).await?;
                                (*group_dn).to_string()
                            },
                            vec![Mod::Add(b"member".to_vec(), HashSet::from([dn.as_bytes().to_vec()]))],
                        )),
                        Change::RemoveFromGroup { group_dn } if !before.in_group(group_dn) => None,
                        Change::RemoveFromGroup { group_dn } => Some((
                            {
                                // Состав привилегированной группы Pult не меняет ни в какую сторону (ADR-0007).
                                guard_with(&mut ldap, group_dn, PRIVILEGED_GROUP_CHANGE).await?;
                                (*group_dn).to_string()
                            },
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

    fn sid(sub: &[u32]) -> Vec<u8> {
        let mut b = vec![1, u8::try_from(sub.len()).unwrap(), 0, 0, 0, 0, 0, 5];
        for s in sub {
            b.extend_from_slice(&s.to_le_bytes());
        }
        b
    }

    #[test]
    fn primary_group_sid_uses_account_domain_and_requires_both_attributes() {
        let mut account = SearchEntry {
            dn: String::new(),
            attrs: Default::default(),
            bin_attrs: [("objectSid".into(), vec![sid(&[21, 100, 200, 300, 1234])])].into(),
        };
        assert_eq!(primary_group_sid(&account), None);
        account.attrs.insert("primaryGroupID".into(), vec!["512".into()]);
        assert_eq!(primary_group_sid(&account).as_deref(), Some("S-1-5-21-100-200-300-512"));
        account.attrs.insert("primaryGroupID".into(), vec!["invalid".into()]);
        assert_eq!(primary_group_sid(&account), None);
        account.attrs.insert("primaryGroupID".into(), vec!["513".into()]);
        account.bin_attrs.clear();
        assert_eq!(primary_group_sid(&account), None);
    }

    #[test]
    fn privileged_groups_by_sid_admincount_and_name() {
        let domain = |rid: u32| sid(&[21, 1_111, 2_222, 3_333, rid]);
        assert_eq!(sid_rid(&domain(512)), Some((false, 512)));
        assert_eq!(sid_rid(&sid(&[32, 544])), Some((true, 544)));
        assert_eq!(sid_rid(&[1, 2, 0]), None, "обрезанный SID");
        assert_eq!(sid_rid(&[]), None);
        for rid in [512, 518, 519, 520, 516] {
            assert!(is_privileged_group(Some(&domain(rid)), false, "x"), "{rid}");
        }
        for rid in [544, 548, 549, 550, 551] {
            assert!(is_privileged_group(Some(&sid(&[32, rid])), false, "x"), "BUILTIN {rid}");
        }
        assert!(!is_privileged_group(Some(&domain(513)), false, "Domain Users"), "Domain Users — не привилегированная");
        assert!(!is_privileged_group(Some(&domain(1_105)), false, "Buh"), "обычная группа");
        assert!(!is_privileged_group(Some(&sid(&[32, 545])), false, "Users"), "BUILTIN\\Users");
        assert!(is_privileged_group(Some(&domain(1_105)), true, "Buh"), "adminCount = 1");
        assert!(is_privileged_group(None, false, "DnsAdmins"), "по имени");
        assert!(!is_privileged_group(None, false, "Бухгалтерия"));
    }

    #[test]
    fn password_encoding() {
        assert_eq!(unicode_pwd("Ab1"), vec![b'"', 0, b'A', 0, b'b', 0, b'1', 0, b'"', 0]);
    }
}
