//! Группы AD (ADR-0007, этап 3): тип группы, состояние, создание, изменение описания и владельца, удаление
//! пустой группы.
//!
//! - Создание — одна запись (`add`): группа либо создана целиком, либо нет. `objectGUID` новой группы сразу
//!   передаётся вызывающему ([`Progress::Added`]): повтор продолжает только с этой группой, чужой объект с тем же
//!   DN не трогается, дубль не создаётся.
//! - Изменение и удаление — только той группы, чей `objectGUID` запомнен при запросе, и не привилегированной
//!   (по SID, `adminCount = 1`, имени и вложенности — как при добавлении участника).
//! - Удаление — только пустой группы: участники (`member`) читаются непосредственно перед удалением; группа,
//!   которая для кого-то основная (`primaryGroupID`), не удаляется. Корзины AD Pult не требует: полное
//!   описание удалённой группы вызывающий пишет в аудит.
//! - Участники читаются целиком, в том числе у больших групп (AD отдаёт `member` частями: `member;range=…`).

use crate::{
    create::{OnProgress, Progress, object_at},
    errors::AdError,
    escape::filter_value,
    pool::DcPool,
    sync::{entry_guid, read_all},
    write::{GroupCheck, PRIVILEGED_GROUP_CHANGE, check_group, is_privileged_group, modify, replace, to_ad},
};
use ldap3::{Ldap, Mod, Scope, SearchEntry};
use std::collections::HashSet;

/// `groupType`: глобальная группа.
pub const GROUP_TYPE_GLOBAL: u32 = 0x2;
/// `groupType`: локальная в домене.
pub const GROUP_TYPE_DOMAIN_LOCAL: u32 = 0x4;
/// `groupType`: универсальная.
pub const GROUP_TYPE_UNIVERSAL: u32 = 0x8;
/// `groupType`: группа безопасности (без флага — группа распространения).
pub const GROUP_TYPE_SECURITY: u32 = 0x8000_0000;

/// Значение `groupType` для записи: AD хранит его как знаковое 32-битное число (`-2147483646` — глобальная
/// группа безопасности).
pub fn group_type_value(security: bool, scope_flag: u32) -> i32 {
    let v = if security { scope_flag | GROUP_TYPE_SECURITY } else { scope_flag };
    i32::from_ne_bytes(v.to_ne_bytes())
}

/// `groupType` из AD → флаги без знака.
pub fn group_type_flags(v: i64) -> u32 {
    u32::try_from(v & 0xFFFF_FFFF).unwrap_or(0)
}

/// Отказ: группа не пустая. Текст — в каталоге переводов (`l10n/en.tsv`).
pub const NOT_EMPTY: &str =
    "Группа не пустая: Pult удаляет только группы без участников. Сначала уберите всех участников.";

/// Сколько учёток с этой основной группой показывать в отказе.
const PRIMARY_SHOWN: usize = 20;

/// Атрибуты группы без участников.
const GROUP_ATTRS: &[&str] =
    &["objectGUID", "objectSid", "sAMAccountName", "cn", "groupType", "description", "managedBy", "adminCount"];

/// Больше стольких участников Pult не читает (защита от бесконечного цикла частей).
const MAX_MEMBERS: usize = 1_000_000;

/// Состояние группы — то, что меняют операции и что показывает страница группы.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct GroupState {
    pub dn: String,
    /// `objectGUID`; пусто — не прочитан.
    pub guid: String,
    pub sam: String,
    pub cn: String,
    pub group_type: i64,
    pub description: String,
    /// DN владельца (`managedBy`); пусто — не задан.
    pub managed_by: String,
    /// `objectSid` строкой (`S-1-5-21-…`); `None` — не прочитан.
    pub sid: Option<String>,
    /// RID из `objectSid` (последняя часть): по нему ищутся учётки с этой основной группой.
    pub rid: Option<u32>,
    /// Привилегированная: по SID, `adminCount = 1`, имени (и вложенности — если читали с проверкой).
    pub privileged: bool,
    /// Прямые участники (DN). Пусто, если читали без участников.
    pub members: Vec<String>,
    /// Участники прочитаны.
    pub members_read: bool,
}

impl GroupState {
    pub fn is_security(&self) -> bool {
        group_type_flags(self.group_type) & GROUP_TYPE_SECURITY != 0
    }

    /// Флаг области: [`GROUP_TYPE_GLOBAL`], [`GROUP_TYPE_DOMAIN_LOCAL`] или [`GROUP_TYPE_UNIVERSAL`].
    pub fn scope_flag(&self) -> u32 {
        group_type_flags(self.group_type) & (GROUP_TYPE_GLOBAL | GROUP_TYPE_DOMAIN_LOCAL | GROUP_TYPE_UNIVERSAL)
    }
}

/// `objectSid` (двоичный) → `S-1-5-21-…`.
pub fn sid_string(b: &[u8]) -> Option<String> {
    let n = usize::from(*b.get(1)?);
    if *b.first()? != 1 || b.len() != 8 + 4 * n {
        return None;
    }
    let authority = b[2..8].iter().fold(0u64, |a, x| (a << 8) | u64::from(*x));
    let mut s = format!("S-1-{authority}");
    for i in 0..n {
        let x = u32::from_le_bytes([b[8 + 4 * i], b[9 + 4 * i], b[10 + 4 * i], b[11 + 4 * i]]);
        s.push_str(&format!("-{x}"));
    }
    Some(s)
}

/// Часть участников: `member;range=0-1499` → `Some(Some(1499))`, `member;range=1500-*` → `Some(None)` (последняя),
/// просто `member` — `None` (все сразу).
fn member_range(attr: &str) -> Option<Option<usize>> {
    let lower = attr.to_ascii_lowercase();
    let range = lower.strip_prefix("member;range=")?;
    let (_, hi) = range.split_once('-')?;
    Some(if hi == "*" { None } else { hi.parse().ok() })
}

/// Двоичный `objectSid` записи.
pub(crate) fn entry_sid(e: &SearchEntry) -> Option<Vec<u8>> {
    e.bin_attrs
        .get("objectSid")
        .and_then(|v| v.first().cloned())
        .or_else(|| e.attrs.get("objectSid").and_then(|v| v.first()).map(|s| s.as_bytes().to_vec()))
        .filter(|s| crate::write::sid_rid(s).is_some())
}

/// Группа из записи поиска (без участников).
fn group_from(e: &SearchEntry) -> GroupState {
    let first = |a: &str| {
        e.attrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(a))
            .and_then(|(_, v)| v.first())
            .cloned()
            .unwrap_or_default()
    };
    let sid = entry_sid(e);
    let admin = first("adminCount").trim() == "1";
    let sam = first("sAMAccountName");
    GroupState {
        dn: e.dn.clone(),
        guid: entry_guid(e).unwrap_or_default(),
        cn: first("cn"),
        group_type: first("groupType").trim().parse().unwrap_or(0),
        description: first("description"),
        managed_by: first("managedBy"),
        rid: sid.as_deref().and_then(crate::write::sid_rid).map(|(_, rid)| rid),
        privileged: is_privileged_group(sid.as_deref(), admin, &sam),
        sid: sid.as_deref().and_then(sid_string),
        sam,
        members: Vec::new(),
        members_read: false,
    }
}

/// Группа по DN; `members` — прочитать и участников (частями, если их много). `None` — группы нет.
/// Участников больше [`MAX_MEMBERS`] — ошибка: для удаления «не прочитали» нельзя принять за «пусто».
pub(crate) async fn read_group(ldap: &mut Ldap, dn: &str, members: bool) -> Result<Option<GroupState>, AdError> {
    read_group_limited(ldap, dn, members.then_some(MAX_MEMBERS), true).await
}

/// То же с пределом числа участников. `strict` — сверх предела ошибка, иначе группа без участников
/// (`members_read = false`): для показа большой группы.
async fn read_group_limited(
    ldap: &mut Ldap,
    dn: &str,
    limit: Option<usize>,
    strict: bool,
) -> Result<Option<GroupState>, AdError> {
    let members = limit.is_some();
    let limit = limit.unwrap_or(0);
    let mut attrs: Vec<String> = GROUP_ATTRS.iter().map(|a| (*a).to_string()).collect();
    if members {
        attrs.push("member".into());
    }
    let res = ldap.search(dn, Scope::Base, "(objectClass=group)", attrs).await.map_err(to_ad)?;
    let entries = match res.success() {
        Ok((rs, _)) => rs,
        Err(ldap3::LdapError::LdapResult { result }) if result.rc == 32 => Vec::new(),
        Err(e) => return Err(to_ad(e)),
    };
    let Some(e) = entries.into_iter().next().map(SearchEntry::construct) else { return Ok(None) };
    let mut g = group_from(&e);
    if !members {
        return Ok(Some(g));
    }
    let mut out = Vec::new();
    let mut next = collect_members(&e, &mut out);
    loop {
        if out.len() > limit || (next.is_some() && out.len() >= limit) {
            if strict {
                return Err(AdError::Ldap {
                    rc: 0, text: format!("в группе {dn} слишком много участников")
                });
            }
            return Ok(Some(g));
        }
        let Some(from) = next else { break };
        let attr = format!("member;range={from}-*");
        let (rs, _) = ldap
            .search(&g.dn, Scope::Base, "(objectClass=group)", vec![attr])
            .await
            .and_then(|r| r.success())
            .map_err(to_ad)?;
        let Some(part) = rs.into_iter().next().map(SearchEntry::construct) else { break };
        let before = out.len();
        next = collect_members(&part, &mut out);
        if out.len() == before {
            break;
        }
    }
    g.members = out;
    g.members_read = true;
    Ok(Some(g))
}

/// Участники из записи; ответ — с какого номера читать дальше (`None` — прочитаны все).
fn collect_members(e: &SearchEntry, out: &mut Vec<String>) -> Option<usize> {
    let mut next = None;
    for (k, v) in &e.attrs {
        if k.eq_ignore_ascii_case("member") {
            out.extend(v.iter().cloned());
        } else if let Some(hi) = member_range(k) {
            out.extend(v.iter().cloned());
            next = hi.map(|h| h + 1);
        }
    }
    next
}

/// Что создать. Значения уже проверены вызывающим (длина, символы, область); DN собран с экранированием.
pub struct NewGroup<'a> {
    pub dn: &'a str,
    pub sam: &'a str,
    pub cn: &'a str,
    /// Значение `groupType` ([`group_type_value`]).
    pub group_type: i32,
    /// Пусто — не задавать.
    pub description: &'a str,
    /// DN владельца; пусто — не задавать.
    pub managed_by: &'a str,
}

/// Итог создания.
#[derive(Debug, Clone)]
pub struct GroupCreated {
    pub controller: String,
    pub after: GroupState,
    /// `false` — группа уже была создана этой операцией (повтор).
    pub added: bool,
}

/// Сбой создания: есть ли группа в AD (создана этой операцией), причина.
#[derive(Debug)]
pub struct GroupFailure {
    pub exists: bool,
    pub error: AdError,
}

/// Свободны ли имена новой группы.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupNames {
    pub ou_exists: bool,
    /// `sAMAccountName` не занят никем в домене (учёткой, группой, компьютером).
    pub sam_free: bool,
    /// Нет группы с таким `cn` в домене и объекта с таким DN.
    pub cn_free: bool,
}

/// Итог изменения.
#[derive(Debug, Clone)]
pub struct GroupApplied {
    pub controller: String,
    pub before: GroupState,
    pub after: GroupState,
    pub changed: bool,
}

/// Изменение группы: `None` — не менять, пустая строка — очистить.
#[derive(Debug, Clone, Copy, Default)]
pub struct GroupChange<'a> {
    pub description: Option<&'a str>,
    pub managed_by: Option<&'a str>,
}

/// Группа к удалению: состояние с участниками и учётки, для которых она основная (не больше 20).
#[derive(Debug, Clone)]
pub struct GroupUsage {
    pub state: GroupState,
    pub primary_for: Vec<String>,
}

/// Итог удаления.
#[derive(Debug, Clone)]
pub struct GroupDeleted {
    pub controller: String,
    /// Группа перед удалением — для аудита.
    pub before: GroupState,
}

/// Не та группа: по DN объект с другим `objectGUID`.
fn other_object(dn: &str) -> AdError {
    AdError::Ldap {
        rc: 32, text: format!("по DN {dn} уже другая группа (objectGUID не совпадает)")
    }
}

fn missing(dn: &str) -> AdError {
    AdError::Ldap { rc: 32, text: format!("группа {dn} не найдена в AD") }
}

/// Учётки, для которых группа с этим RID основная (`primaryGroupID`), — не больше [`PRIMARY_SHOWN`].
async fn primary_for(ldap: &mut Ldap, base: &str, rid: Option<u32>) -> Result<Vec<String>, AdError> {
    let Some(rid) = rid else { return Ok(Vec::new()) };
    let (rs, _) = ldap
        .search(base, Scope::Subtree, &format!("(primaryGroupID={rid})"), vec!["sAMAccountName"])
        .await
        .and_then(|r| r.success())
        .map_err(to_ad)?;
    Ok(rs
        .into_iter()
        .take(PRIMARY_SHOWN)
        .map(|e| {
            let e = SearchEntry::construct(e);
            e.attrs.get("sAMAccountName").and_then(|v| v.first()).cloned().unwrap_or(e.dn)
        })
        .collect())
}

/// Свободны ли имена: `sAMAccountName` — по всему домену, `cn` — среди групп домена и по DN в OU.
async fn names_free(ldap: &mut Ldap, base: &str, sam: &str, cn: &str, dn: &str) -> Result<(bool, bool), AdError> {
    let (rs, _) = ldap
        .search(base, Scope::Subtree, &format!("(sAMAccountName={})", filter_value(sam)), vec!["cn"])
        .await
        .and_then(|r| r.success())
        .map_err(to_ad)?;
    let sam_free = rs.is_empty();
    let (rs, _) = ldap
        .search(base, Scope::Subtree, &format!("(&(objectCategory=group)(cn={}))", filter_value(cn)), vec!["cn"])
        .await
        .and_then(|r| r.success())
        .map_err(to_ad)?;
    let cn_free = rs.is_empty() && object_at(ldap, dn).await?.is_none();
    Ok((sam_free, cn_free))
}

/// Атрибуты новой группы для `add`.
fn add_attrs(g: &NewGroup<'_>) -> Vec<(Vec<u8>, HashSet<Vec<u8>>)> {
    let one = |name: &str, v: &str| (name.as_bytes().to_vec(), HashSet::from([v.as_bytes().to_vec()]));
    let mut out = vec![
        (b"objectClass".to_vec(), ["top", "group"].iter().map(|c| c.as_bytes().to_vec()).collect()),
        one("sAMAccountName", g.sam),
        one("groupType", &g.group_type.to_string()),
    ];
    if !g.description.trim().is_empty() {
        out.push(one("description", g.description.trim()));
    }
    if !g.managed_by.trim().is_empty() {
        out.push(one("managedBy", g.managed_by.trim()));
    }
    out
}

/// Что записать, чтобы описание и владелец стали такими (пусто — уже так).
fn change_mods(before: &GroupState, c: GroupChange<'_>) -> Vec<Mod<Vec<u8>>> {
    let mut mods = Vec::new();
    if let Some(d) = c.description.map(str::trim)
        && d != before.description
    {
        mods.push(if d.is_empty() {
            Mod::Delete(b"description".to_vec(), HashSet::new())
        } else {
            replace("description", d.as_bytes().to_vec())
        });
    }
    if let Some(m) = c.managed_by.map(str::trim) {
        let same = if m.is_empty() { before.managed_by.is_empty() } else { crate::dn::same_dn(m, &before.managed_by) };
        if !same {
            mods.push(if m.is_empty() {
                Mod::Delete(b"managedBy".to_vec(), HashSet::new())
            } else {
                replace("managedBy", m.as_bytes().to_vec())
            });
        }
    }
    mods
}

/// Группа та же (по `objectGUID`), не привилегированная — иначе ошибка.
async fn checked(ldap: &mut Ldap, dn: &str, guid: &str, members: bool) -> Result<GroupState, AdError> {
    let g = read_group(ldap, dn, members).await?.ok_or_else(|| missing(dn))?;
    if !guid.is_empty() && !g.guid.eq_ignore_ascii_case(guid) {
        return Err(other_object(dn));
    }
    match check_group(ldap, &g.dn).await? {
        GroupCheck::Missing => Err(missing(dn)),
        GroupCheck::NoSid => Err(AdError::Ldap { rc: 50, text: crate::write::NO_SID.into() }),
        GroupCheck::Privileged => Err(AdError::Ldap { rc: 50, text: PRIVILEGED_GROUP_CHANGE.into() }),
        GroupCheck::Normal => Ok(g),
    }
}

impl DcPool {
    /// Группа по DN с признаком «привилегированная» (с учётом вложенности). `None` — группы нет.
    /// `members` — прочитать и участников, не больше стольких (больше — группа без участников); у
    /// привилегированной группы участники не читаются никогда.
    pub async fn group_state(&self, dn: &str, members: Option<usize>) -> Result<Option<GroupState>, AdError> {
        let (_, g) = self
            .with_service_conn(|mut ldap| {
                let dn = dn.to_string();
                async move {
                    let Some(mut g) = read_group(&mut ldap, &dn, false).await? else {
                        let _ = ldap.unbind().await;
                        return Ok(None);
                    };
                    if !g.privileged {
                        g.privileged = !matches!(check_group(&mut ldap, &g.dn).await?, GroupCheck::Normal);
                    }
                    if !g.privileged
                        && let Some(limit) = members
                        && let Some(full) = read_group_limited(&mut ldap, &g.dn, Some(limit), false).await?
                    {
                        g.members = full.members;
                        g.members_read = full.members_read;
                    }
                    let _ = ldap.unbind().await;
                    Ok(Some(g))
                }
            })
            .await?;
        Ok(g)
    }

    /// Есть ли объект с этим `objectGUID` (где угодно в домене): DN или `None`. Поиск по `<GUID=…>`.
    pub async fn object_by_guid(&self, guid: &str) -> Result<Option<String>, AdError> {
        // Значение идёт в DN поиска `<GUID=…>`: только шестнадцатеричные цифры и дефисы.
        if !crate::relocate::guid_ok(guid.trim()) {
            return Err(AdError::Ldap { rc: 34, text: crate::relocate::BAD_GUID.into() });
        }
        let base = format!("<GUID={}>", guid.trim());
        let (_, out) = self
            .with_service_conn(|mut ldap| {
                let base = base.clone();
                async move {
                    let res =
                        ldap.search(&base, Scope::Base, "(objectClass=*)", vec!["objectGUID"]).await.map_err(to_ad)?;
                    let found = match res.success() {
                        Ok((rs, _)) => rs.into_iter().next().map(|e| SearchEntry::construct(e).dn),
                        Err(ldap3::LdapError::LdapResult { result }) if result.rc == 32 => None,
                        Err(e) => return Err(to_ad(e)),
                    };
                    let _ = ldap.unbind().await;
                    Ok(found)
                }
            })
            .await?;
        Ok(out)
    }

    /// Владелец группы (`managedBy`): есть ли объект и не привилегированный ли он. Группа — по SID,
    /// `adminCount = 1`, имени и вложенности; учётка — `adminCount = 1` и встроенные Administrator и krbtgt.
    pub async fn owner_check(&self, dn: &str) -> Result<OwnerCheck, AdError> {
        let (_, out) = self
            .with_service_conn(|mut ldap| {
                let dn = dn.to_string();
                async move {
                    let r = owner_steps(&mut ldap, &dn).await;
                    let _ = ldap.unbind().await;
                    r
                }
            })
            .await?;
        Ok(out)
    }

    /// Группы под этими OU (на любой глубине) и группы по DN — без участников, через одно подключение.
    pub async fn groups_in(&self, ous: &[String], dns: &[String], page_size: i32) -> Result<Vec<GroupState>, AdError> {
        let (ous, dns) = (ous.to_vec(), dns.to_vec());
        let (_, out) = self
            .with_service_conn(|mut ldap| {
                let (ous, dns) = (ous.clone(), dns.clone());
                async move {
                    let mut out: Vec<GroupState> = Vec::new();
                    for ou in &ous {
                        let entries =
                            match read_all(&mut ldap, ou, "(objectCategory=group)", GROUP_ATTRS, page_size).await {
                                Ok(e) => e,
                                // OU нет в AD — групп в ней тоже нет.
                                Err(AdError::Ldap { rc: 32, .. }) => Vec::new(),
                                Err(e) => return Err(e),
                            };
                        out.extend(
                            entries
                                .iter()
                                .filter(|e| crate::dn::within(&e.dn, ou))
                                .map(group_from)
                                .filter(|g| !g.guid.is_empty()),
                        );
                    }
                    for dn in &dns {
                        if let Some(g) = read_group(&mut ldap, dn, false).await?
                            && !g.guid.is_empty()
                            && !out.iter().any(|x| x.guid == g.guid)
                        {
                            out.push(g);
                        }
                    }
                    let _ = ldap.unbind().await;
                    Ok(out)
                }
            })
            .await?;
        Ok(out)
    }

    /// Свободны ли имена новой группы и есть ли OU.
    pub async fn group_names(&self, ou: &str, sam: &str, cn: &str, dn: &str) -> Result<GroupNames, AdError> {
        let base = self.cfg.base_dn.clone();
        let (_, out) = self
            .with_service_conn(|mut ldap| {
                let (base, ou, sam, cn, dn) =
                    (base.clone(), ou.to_string(), sam.to_string(), cn.to_string(), dn.to_string());
                async move {
                    let ou_exists = object_at(&mut ldap, &ou).await?.is_some();
                    let (sam_free, cn_free) = names_free(&mut ldap, &base, &sam, &cn, &dn).await?;
                    let _ = ldap.unbind().await;
                    Ok(GroupNames { ou_exists, sam_free, cn_free })
                }
            })
            .await?;
        Ok(out)
    }

    /// Группа к удалению (только чтение): состояние с участниками и учётки, для которых она основная.
    /// Привилегированная или не та (`objectGUID`) — ошибка, как при удалении.
    pub async fn group_usage(&self, dn: &str, guid: &str) -> Result<GroupUsage, AdError> {
        let base = self.cfg.base_dn.clone();
        let (_, out) = self
            .with_service_conn(|mut ldap| {
                let (base, dn, guid) = (base.clone(), dn.to_string(), guid.to_string());
                async move {
                    let state = checked(&mut ldap, &dn, &guid, true).await?;
                    let primary_for = primary_for(&mut ldap, &base, state.rid).await?;
                    let _ = ldap.unbind().await;
                    Ok(GroupUsage { state, primary_for })
                }
            })
            .await?;
        Ok(out)
    }

    /// Создать группу или продолжить начатое (повтор): группа по DN с `resume_guid` — своя, её не создаём
    /// второй раз. Чужой объект по DN или занятые имена — отказ без записи.
    pub async fn create_group(
        &self,
        g: &NewGroup<'_>,
        resume_guid: Option<&str>,
        on: &OnProgress<'_>,
    ) -> Result<GroupCreated, GroupFailure> {
        let base = self.cfg.base_dn.clone();
        let res = self
            .with_service_conn(|mut ldap| {
                let base = base.clone();
                async move {
                    let r = create_steps(&mut ldap, &base, g, resume_guid, on).await;
                    let _ = ldap.unbind().await;
                    Ok(r)
                }
            })
            .await;
        match res {
            Ok((dc, Ok((after, added)))) => Ok(GroupCreated { controller: dc.to_string(), after, added }),
            Ok((_, Err(f))) => Err(f),
            Err(e) => Err(GroupFailure { exists: false, error: e }),
        }
    }

    /// Изменить описание и владельца группы `dn` (той, чей `objectGUID` — `guid`): прочитать, записать, если
    /// нужно, прочитать снова — на одном DC.
    pub async fn update_group(&self, dn: &str, guid: &str, c: GroupChange<'_>) -> Result<GroupApplied, AdError> {
        let (dc, (before, after, changed)) = self
            .with_service_conn(|mut ldap| {
                let (dn, guid) = (dn.to_string(), guid.to_string());
                async move {
                    let before = checked(&mut ldap, &dn, &guid, false).await?;
                    let mods = change_mods(&before, c);
                    let changed = !mods.is_empty();
                    if changed {
                        modify(&mut ldap, &before.dn, mods).await?;
                    }
                    let after = read_group(&mut ldap, &before.dn, false).await?.ok_or_else(|| missing(&dn))?;
                    let _ = ldap.unbind().await;
                    Ok((before, after, changed))
                }
            })
            .await?;
        Ok(GroupApplied { controller: dc.to_string(), before, after, changed })
    }

    /// Удалить группу `dn` (ту, чей `objectGUID` — `guid`): только пустую и ничью не основную. Участники
    /// читаются непосредственно перед удалением, на том же подключении; после — проверка, что группы нет.
    pub async fn delete_group(&self, dn: &str, guid: &str) -> Result<GroupDeleted, AdError> {
        let base = self.cfg.base_dn.clone();
        let (dc, before) = self
            .with_service_conn(|mut ldap| {
                let (base, dn, guid) = (base.clone(), dn.to_string(), guid.to_string());
                async move {
                    let before = checked(&mut ldap, &dn, &guid, true).await?;
                    if !before.members.is_empty() {
                        return Err(AdError::Ldap { rc: 66, text: NOT_EMPTY.into() });
                    }
                    let primary = primary_for(&mut ldap, &base, before.rid).await?;
                    if !primary.is_empty() {
                        let list = primary.join(", ");
                        return Err(AdError::Ldap {
                            rc: 66,
                            text: format!("Группа — основная (primaryGroupID) для учёток: {list}. Pult её не удаляет."),
                        });
                    }
                    let r = ldap.delete(&before.dn).await.map_err(to_ad)?;
                    if r.rc != 0 {
                        return Err(AdError::Ldap { rc: r.rc, text: r.text.trim_end_matches('\0').trim().to_string() });
                    }
                    if object_at(&mut ldap, &before.dn).await?.is_some() {
                        return Err(AdError::Ldap {
                            rc: 0, text: "группа после удаления всё ещё в AD".into()
                        });
                    }
                    let _ = ldap.unbind().await;
                    Ok(before)
                }
            })
            .await?;
        Ok(GroupDeleted { controller: dc.to_string(), before })
    }
}

/// Владелец группы: что за объект.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerCheck {
    Missing,
    /// Привилегированная учётка или группа: владельцем её Pult не ставит.
    Privileged,
    Normal,
}

/// RID учёток, которые владельцем быть не могут: Administrator, krbtgt.
const PRIVILEGED_USER_RIDS: &[u32] = &[500, 502];

async fn owner_steps(ldap: &mut Ldap, dn: &str) -> Result<OwnerCheck, AdError> {
    let attrs = vec!["objectClass", "objectSid", "adminCount"];
    let res = ldap.search(dn, Scope::Base, "(objectClass=*)", attrs).await.map_err(to_ad)?;
    let entries = match res.success() {
        Ok((rs, _)) => rs,
        Err(ldap3::LdapError::LdapResult { result }) if result.rc == 32 => Vec::new(),
        Err(e) => return Err(to_ad(e)),
    };
    let Some(e) = entries.into_iter().next().map(SearchEntry::construct) else { return Ok(OwnerCheck::Missing) };
    let classes = e.attrs.iter().find(|(k, _)| k.eq_ignore_ascii_case("objectClass")).map(|(_, v)| v.clone());
    let is_group = classes.unwrap_or_default().iter().any(|c| c.eq_ignore_ascii_case("group"));
    if is_group {
        return Ok(match check_group(ldap, &e.dn).await? {
            GroupCheck::Missing => OwnerCheck::Missing,
            GroupCheck::Normal => OwnerCheck::Normal,
            GroupCheck::NoSid | GroupCheck::Privileged => OwnerCheck::Privileged,
        });
    }
    let admin = e
        .attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("adminCount"))
        .and_then(|(_, v)| v.first())
        .is_some_and(|v| v.trim() == "1");
    let rid = entry_sid(&e).and_then(|s| crate::write::sid_rid(&s)).filter(|(builtin, _)| !builtin).map(|(_, rid)| rid);
    if admin || rid.is_some_and(|r| PRIVILEGED_USER_RIDS.contains(&r)) {
        return Ok(OwnerCheck::Privileged);
    }
    Ok(OwnerCheck::Normal)
}

/// Объект по DN — та же группа, что просили создать: `sAMAccountName` и `groupType` совпадают (DN тот же, значит
/// и OU). Так повтор узнаёт группу, созданную прерванной попыткой, `objectGUID` которой не успели запомнить.
fn same_as_requested(found: &GroupState, g: &NewGroup<'_>) -> bool {
    !found.guid.is_empty() && found.sam.eq_ignore_ascii_case(g.sam) && found.group_type == i64::from(g.group_type)
}

/// Шаги создания на одном подключении. Ответ — состояние после и «создана сейчас».
async fn create_steps(
    ldap: &mut Ldap,
    base: &str,
    g: &NewGroup<'_>,
    resume_guid: Option<&str>,
    on: &OnProgress<'_>,
) -> Result<(GroupState, bool), GroupFailure> {
    let fail = |exists: bool, error: AdError| GroupFailure { exists, error };
    let existing = object_at(ldap, g.dn).await.map_err(|e| fail(false, e))?;
    let own = match (&existing, resume_guid) {
        (Some(x), Some(guid)) => !x.guid.is_empty() && x.guid.eq_ignore_ascii_case(guid),
        // objectGUID не запомнен (сбой сразу после add): своя — если это группа с теми же именем и типом.
        (Some(_), None) => read_group(ldap, g.dn, false)
            .await
            .map_err(|e| fail(false, e))?
            .is_some_and(|found| same_as_requested(&found, g)),
        _ => false,
    };
    let added = match existing {
        Some(_) if own => false,
        Some(_) => {
            let e = AdError::Ldap {
                rc: crate::write::RC_ALREADY_EXISTS,
                text: format!("по DN {} уже есть другой объект", g.dn),
            };
            return Err(fail(false, e));
        }
        None => {
            let (sam_free, cn_free) = names_free(ldap, base, g.sam, g.cn, g.dn).await.map_err(|e| fail(false, e))?;
            if !sam_free || !cn_free {
                let e = AdError::Ldap {
                    rc: crate::write::RC_ALREADY_EXISTS,
                    text: format!("имя группы {} или sAMAccountName {} уже занято", g.cn, g.sam),
                };
                return Err(fail(false, e));
            }
            let r = ldap.add(g.dn, add_attrs(g)).await.map_err(to_ad).map_err(|e| fail(false, e))?;
            if r.rc != 0 {
                let e = AdError::Ldap { rc: r.rc, text: r.text.trim_end_matches('\0').trim().to_string() };
                return Err(fail(false, e));
            }
            let guid = object_at(ldap, g.dn)
                .await
                .map_err(|e| fail(true, e))?
                .map(|x| x.guid)
                .filter(|x| !x.is_empty())
                .ok_or_else(|| fail(true, AdError::Ldap { rc: 32, text: "не удалось прочитать objectGUID".into() }))?;
            on(Progress::Added(guid)).await.map_err(|e| {
                fail(
                    true,
                    AdError::Ldap {
                        rc: 0, text: format!("не удалось сохранить ход создания: {e}")
                    },
                )
            })?;
            true
        }
    };
    // Группа создана (или найдена своей): сбой чтения — «есть в AD, не доведено», повтор продолжит с ней.
    let after =
        read_group(ldap, g.dn, true).await.map_err(|e| fail(true, e))?.ok_or_else(|| fail(true, missing(g.dn)))?;
    Ok((after, added))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_type_constants() {
        // Значения, которые показывает ADUC / Get-ADGroup.
        assert_eq!(group_type_value(true, GROUP_TYPE_GLOBAL), -2_147_483_646);
        assert_eq!(group_type_value(true, GROUP_TYPE_DOMAIN_LOCAL), -2_147_483_644);
        assert_eq!(group_type_value(false, GROUP_TYPE_GLOBAL), 2);
        assert_eq!(group_type_value(false, GROUP_TYPE_DOMAIN_LOCAL), 4);
        assert_eq!(group_type_value(true, GROUP_TYPE_UNIVERSAL), -2_147_483_640);
        let g = GroupState { group_type: -2_147_483_644, ..Default::default() };
        assert!(g.is_security());
        assert_eq!(g.scope_flag(), GROUP_TYPE_DOMAIN_LOCAL);
        let d = GroupState { group_type: 2, ..Default::default() };
        assert!(!d.is_security());
        assert_eq!(d.scope_flag(), GROUP_TYPE_GLOBAL);
        assert_eq!(group_type_flags(-2_147_483_646), 0x8000_0002);
    }

    #[test]
    fn sid_to_string() {
        let mut b = vec![1, 5, 0, 0, 0, 0, 0, 5];
        for x in [21u32, 1, 2, 3, 1105] {
            b.extend_from_slice(&x.to_le_bytes());
        }
        assert_eq!(sid_string(&b).as_deref(), Some("S-1-5-21-1-2-3-1105"));
        assert_eq!(sid_string(&b[..10]), None);
        assert_eq!(sid_string(&[]), None);
    }

    #[test]
    fn member_ranges() {
        assert_eq!(member_range("member;range=0-1499"), Some(Some(1499)));
        assert_eq!(member_range("Member;Range=1500-*"), Some(None));
        assert_eq!(member_range("member"), None);
        assert_eq!(member_range("memberOf"), None);
        let mut attrs = std::collections::HashMap::new();
        attrs.insert("member;range=0-1".to_string(), vec!["CN=a".to_string(), "CN=b".to_string()]);
        let e = SearchEntry { dn: "CN=g".into(), attrs, bin_attrs: Default::default() };
        let mut out = Vec::new();
        assert_eq!(collect_members(&e, &mut out), Some(2));
        assert_eq!(out, ["CN=a", "CN=b"]);
    }

    #[test]
    fn changes_only_when_different() {
        let g = GroupState {
            description: "Бухгалтерия".into(),
            managed_by: "CN=Иванов,OU=Users,DC=x".into(),
            ..Default::default()
        };
        let n = |c: GroupChange<'_>| change_mods(&g, c).len();
        assert_eq!(n(GroupChange::default()), 0);
        assert_eq!(
            n(GroupChange {
                description: Some(" Бухгалтерия "), managed_by: Some("cn=иванов, ou=users, dc=x")
            }),
            0
        );
        assert_eq!(n(GroupChange { description: Some("Касса"), managed_by: None }), 1);
        assert_eq!(n(GroupChange { description: Some(""), managed_by: Some("") }), 2);
        let empty = GroupState::default();
        assert_eq!(change_mods(&empty, GroupChange { description: Some(""), managed_by: Some("") }).len(), 0);
    }

    #[test]
    fn new_group_attributes() {
        let g = NewGroup {
            dn: "CN=Касса,OU=Groups,DC=x",
            sam: "Kassa",
            cn: "Касса",
            group_type: group_type_value(true, GROUP_TYPE_GLOBAL),
            description: " ",
            managed_by: "",
        };
        let names: Vec<String> = add_attrs(&g).iter().map(|(k, _)| String::from_utf8_lossy(k).to_string()).collect();
        assert_eq!(names, ["objectClass", "sAMAccountName", "groupType"], "пустые описание и владелец не пишутся");
    }
}
