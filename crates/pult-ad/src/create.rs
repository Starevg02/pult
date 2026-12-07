//! Создание учётки (ADR-0007, этап 2). Создание в AD — несколько записей подряд, атомарности нет:
//! 1. `add` (`objectClass=user`, `userAccountControl=514` — отключена, без пароля), сразу — `objectGUID`
//!    новой учётки вызывающему ([`Progress::Added`]);
//! 2. пароль (`unicodePwd`) — только по LDAPS, отметка [`Progress::PasswordSet`];
//! 3. включение и «сменить пароль при входе» (`pwdLastSet = 0`);
//! 4. группы;
//! 5. повторное чтение.
//!
//! Сбой на середине — [`CreateFailure`] с шагом: учётка остаётся как есть, ничего не удаляется.
//! Повтор ([`Resume`]) продолжает только с той учёткой, чей `objectGUID` запомнен после `add`, и только пока ею не
//! пользовались (не было входа, пароль не меняли): живую или чужую учётку Pult не «доводит» и пароль ей не задаёт.
//! Пароль, уже заданный этой операцией, повтор не задаёт снова.

use crate::{
    config::TlsMode,
    errors::AdError,
    escape::{child_dn, filter_value},
    pool::DcPool,
    sync::entry_guid,
    write::{
        AccountState, EDITABLE_ATTRS, PROTECTED, RC_ALREADY_EXISTS, UAC_ACCOUNT_DISABLE, group_guard, modify,
        privileged_account, read_state, replace, to_ad, unicode_pwd,
    },
};
use ldap3::{Ldap, Mod, Scope, SearchEntry};
use pult_core::Secret;
use std::{
    collections::{BTreeMap, HashSet},
    future::Future,
    pin::Pin,
};

/// `NORMAL_ACCOUNT` в `userAccountControl`.
const UAC_NORMAL_ACCOUNT: u32 = 0x200;
/// `PASSWD_NOTREQD`: пароль не обязателен — у создаваемых Pult учёток его не бывает.
const UAC_PASSWD_NOTREQD: u32 = 0x20;

/// Отказ: учёткой уже пользовались. Текст — в каталоге переводов (`l10n/en.tsv`).
pub const IN_USE: &str = "Учёткой уже пользовались (был вход или пароль сменён) — Pult её не доводит и пароль не задаёт. Проверьте учётку в AD.";

/// Что создать. Значения уже проверены вызывающим (длина, символы, область); DN собран с экранированием.
pub struct NewAccount<'a> {
    pub dn: &'a str,
    pub sam: &'a str,
    pub upn: &'a str,
    pub given_name: &'a str,
    pub sn: &'a str,
    pub display_name: &'a str,
    /// Прочие атрибуты карточки — только из [`EDITABLE_ATTRS`]; пустые не пишутся.
    pub attributes: &'a BTreeMap<String, String>,
    /// Группы (DN): проверяются до записи — есть ли и не привилегированные.
    pub groups: &'a [String],
    pub password: &'a Secret,
}

/// С чего продолжить: что уже сделано этой операцией.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resume {
    /// `objectGUID` учётки, созданной этой операцией (после `add`); `None` — учётка ещё не создавалась.
    pub guid: Option<String>,
    /// Пароль уже задан этой операцией (тем же паролем, что в `NewAccount`): второй раз не задаётся.
    pub password_set: bool,
}

/// Отметка о ходе создания: вызывающий сохраняет её сразу, до следующего шага.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    /// Учётка создана (`add`), её `objectGUID`.
    Added(String),
    /// Пароль задан.
    PasswordSet,
}

/// Сохранить отметку; ошибка — создание останавливается на этом шаге.
pub type OnProgress<'a> =
    dyn Fn(Progress) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> + Send + Sync + 'a;

/// Шаг, на котором остановились.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Проверки до записи: группы, имена, объект по DN.
    Check,
    Add,
    Password,
    Enable,
    Groups,
    Verify,
}

/// Сбой создания: шаг, есть ли учётка в AD (создана, но не доведена), причина.
#[derive(Debug)]
pub struct CreateFailure {
    pub stage: Stage,
    pub exists: bool,
    pub error: AdError,
}

impl CreateFailure {
    fn at(stage: Stage, exists: bool, error: AdError) -> Self {
        Self { stage, exists, error }
    }
}

/// Итог: учётка создана (или доведена при повторе).
#[derive(Debug, Clone)]
pub struct Created {
    pub controller: String,
    pub after: AccountState,
    /// `objectGUID` учётки.
    pub guid: String,
    /// `false` — учётка уже была (повтор продолжил с места остановки).
    pub added: bool,
}

/// Свободные имена.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreeNames {
    /// Номер первого логина, у которого свободны и `sAMAccountName`, и UPN (по всему домену).
    pub login: Option<usize>,
    /// Номер первого свободного CN в OU.
    pub cn: Option<usize>,
    /// OU есть в AD.
    pub ou_exists: bool,
}

/// Объект по DN: что нужно, чтобы решить, «своя» ли это учётка и пользовались ли ею.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Found {
    /// `objectGUID`; пусто — не прочитан.
    pub guid: String,
    pub sam: String,
    pub uac: u32,
    pub pwd_last_set: u64,
    pub last_logon: u64,
}

impl Found {
    /// Учёткой пользовались: был вход, или она включена и пароль уже не «сменить при входе».
    pub fn used(&self) -> bool {
        self.last_logon != 0 || (self.uac & UAC_ACCOUNT_DISABLE == 0 && self.pwd_last_set != 0)
    }
}

/// Логин или UPN уже заняты — кем угодно (учёткой, группой, компьютером).
pub(crate) async fn taken(ldap: &mut Ldap, base: &str, sam: &str, upn: &str) -> Result<bool, AdError> {
    let filter = format!("(|(sAMAccountName={})(userPrincipalName={}))", filter_value(sam), filter_value(upn));
    let (rs, _) = ldap
        .search(base, Scope::Subtree, &filter, vec!["sAMAccountName"])
        .await
        .and_then(|r| r.success())
        .map_err(to_ad)?;
    Ok(!rs.is_empty())
}

/// Объект с таким DN. `None` — объекта нет.
pub(crate) async fn object_at(ldap: &mut Ldap, dn: &str) -> Result<Option<Found>, AdError> {
    let attrs = vec!["objectGUID", "sAMAccountName", "userAccountControl", "pwdLastSet", "lastLogonTimestamp"];
    let res = ldap.search(dn, Scope::Base, "(objectClass=*)", attrs).await.map_err(to_ad)?;
    let entries = match res.success() {
        Ok((rs, _)) => rs,
        Err(ldap3::LdapError::LdapResult { result }) if result.rc == 32 => Vec::new(),
        Err(e) => return Err(to_ad(e)),
    };
    Ok(entries.into_iter().next().map(|e| {
        let e = SearchEntry::construct(e);
        let first = |a: &str| e.attrs.get(a).and_then(|v| v.first()).cloned().unwrap_or_default();
        let num = |a: &str| first(a).trim().parse::<u64>().unwrap_or(0);
        Found {
            guid: entry_guid(&e).unwrap_or_default(),
            sam: first("sAMAccountName"),
            uac: first("userAccountControl").trim().parse().unwrap_or(0),
            pwd_last_set: num("pwdLastSet"),
            last_logon: num("lastLogonTimestamp"),
        }
    }))
}

/// Атрибуты новой учётки для `add`.
fn add_attrs(a: &NewAccount<'_>) -> Vec<(Vec<u8>, HashSet<Vec<u8>>)> {
    let one = |name: &str, v: &str| (name.as_bytes().to_vec(), HashSet::from([v.as_bytes().to_vec()]));
    let mut out = vec![
        (
            b"objectClass".to_vec(),
            ["top", "person", "organizationalPerson", "user"].iter().map(|c| c.as_bytes().to_vec()).collect(),
        ),
        one("sAMAccountName", a.sam),
        one("userPrincipalName", a.upn),
        one("userAccountControl", &(UAC_NORMAL_ACCOUNT | UAC_ACCOUNT_DISABLE).to_string()),
    ];
    let mut set = BTreeMap::new();
    for (k, v) in [("givenName", a.given_name), ("sn", a.sn), ("displayName", a.display_name)] {
        set.insert(k.to_string(), v.trim().to_string());
    }
    for (k, v) in a.attributes {
        // Только белый список; имена (ФИО) — из полей формы, а не из атрибутов.
        if let Some((attr, _)) = EDITABLE_ATTRS.iter().find(|(x, _)| x.eq_ignore_ascii_case(k))
            && !set.contains_key(*attr)
        {
            set.insert((*attr).to_string(), v.trim().to_string());
        }
    }
    out.extend(set.iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| one(k, v)));
    out
}

impl DcPool {
    /// Свободные имена через одно подключение: первый логин из `logins`, у которого `sAMAccountName` и
    /// `логин@suffix` не заняты нигде в домене, первый CN из `cns`, которого нет в `ou`, и есть ли сама OU.
    pub async fn free_names(
        &self,
        logins: &[String],
        suffix: &str,
        ou: &str,
        cns: &[String],
    ) -> Result<FreeNames, AdError> {
        let base = self.cfg.base_dn.clone();
        let (logins, cns, ou, suffix) = (logins.to_vec(), cns.to_vec(), ou.to_string(), suffix.to_string());
        let (_, out) = self
            .with_service_conn(|mut ldap| {
                let (base, logins, cns, ou, suffix) =
                    (base.clone(), logins.clone(), cns.clone(), ou.clone(), suffix.clone());
                async move {
                    let ou_exists = object_at(&mut ldap, &ou).await?.is_some();
                    let mut login = None;
                    for (i, l) in logins.iter().enumerate() {
                        if !taken(&mut ldap, &base, l, &format!("{l}@{suffix}")).await? {
                            login = Some(i);
                            break;
                        }
                    }
                    let mut cn = None;
                    for (i, c) in cns.iter().enumerate() {
                        if object_at(&mut ldap, &child_dn("CN", c, &ou)).await?.is_none() {
                            cn = Some(i);
                            break;
                        }
                    }
                    let _ = ldap.unbind().await;
                    Ok(FreeNames { login, cn, ou_exists })
                }
            })
            .await?;
        Ok(out)
    }

    /// Что сейчас по DN (`None` — ничего): по нему повтор решает, продолжать ли с этой учёткой.
    pub async fn object_at(&self, dn: &str) -> Result<Option<Found>, AdError> {
        let (_, found) = self
            .with_service_conn(|mut ldap| {
                let dn = dn.to_string();
                async move {
                    let r = object_at(&mut ldap, &dn).await;
                    let _ = ldap.unbind().await;
                    r
                }
            })
            .await?;
        Ok(found)
    }

    /// Только что созданная учётка для справочника (точечная синхронизация): чтение повторяется — фильтр
    /// синхронизации может не сразу увидеть новую учётку (атрибуты, репликация между контроллерами).
    pub async fn created_account(&self, dn: &str) -> Result<Option<crate::AdAccount>, AdError> {
        for i in 0..3 {
            if i > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            if let Some(acc) = self.account_by_dn(dn).await? {
                return Ok(Some(acc));
            }
        }
        Ok(None)
    }

    /// Создать учётку или довести начатую (см. описание модуля). Пароль — только по LDAPS.
    pub async fn create_account(
        &self,
        a: &NewAccount<'_>,
        resume: &Resume,
        on: &OnProgress<'_>,
    ) -> Result<Created, CreateFailure> {
        if self.cfg.tls != TlsMode::Ldaps {
            let e = AdError::Ldap {
                rc: 0, text: "создание учётки — только по LDAPS (нужен пароль)".into()
            };
            return Err(CreateFailure::at(Stage::Check, false, e));
        }
        let base = self.cfg.base_dn.clone();
        let res = self
            .with_service_conn(|mut ldap| {
                let base = base.clone();
                async move {
                    let r = steps(&mut ldap, &base, a, resume, on).await;
                    let _ = ldap.unbind().await;
                    Ok(r)
                }
            })
            .await;
        match res {
            Ok((dc, Ok((after, guid, added)))) => Ok(Created { controller: dc.to_string(), after, guid, added }),
            Ok((_, Err(f))) => Err(f),
            // Подключиться не удалось — в этот раз в AD ничего не записано.
            Err(e) => Err(CreateFailure::at(Stage::Check, resume.guid.is_some(), e)),
        }
    }
}

/// Шаги создания на одном подключении. Ответ — состояние после, `objectGUID` и «создана сейчас».
async fn steps(
    ldap: &mut Ldap,
    base: &str,
    a: &NewAccount<'_>,
    resume: &Resume,
    on: &OnProgress<'_>,
) -> Result<(AccountState, String, bool), CreateFailure> {
    use CreateFailure as F;
    let progress = |e: String| AdError::Ldap {
        rc: 0, text: format!("не удалось сохранить ход создания: {e}")
    };
    let existing = object_at(ldap, a.dn).await.map_err(|e| F::at(Stage::Check, false, e))?;
    // Своя (повтор): по DN та учётка, что создана этой операцией (тот же objectGUID).
    let own = match (&existing, &resume.guid) {
        (Some(x), Some(g)) => !x.guid.is_empty() && x.guid.eq_ignore_ascii_case(g),
        _ => false,
    };
    // Группы — до любой записи: нет такой или привилегированная — учётку не создаём (или не доводим) вовсе.
    for g in a.groups {
        group_guard(ldap, g).await.map_err(|e| F::at(Stage::Check, own, e))?;
    }
    let (guid, added) = match existing {
        Some(x) if own => {
            if x.used() {
                return Err(F::at(Stage::Check, true, AdError::Ldap { rc: 50, text: IN_USE.into() }));
            }
            (x.guid, false)
        }
        Some(_) => {
            let e = AdError::Ldap {
                rc: RC_ALREADY_EXISTS, text: format!("по DN {} уже есть другой объект", a.dn)
            };
            return Err(F::at(Stage::Check, false, e));
        }
        None if resume.guid.is_some() => {
            let e = AdError::Ldap {
                rc: 32, text: format!("учётки, созданной этой операцией, нет по DN {}", a.dn)
            };
            return Err(F::at(Stage::Check, false, e));
        }
        None => {
            if taken(ldap, base, a.sam, a.upn).await.map_err(|e| F::at(Stage::Check, false, e))? {
                let e = AdError::Ldap {
                    rc: RC_ALREADY_EXISTS,
                    text: format!("логин {} или UPN {} уже занят", a.sam, a.upn),
                };
                return Err(F::at(Stage::Check, false, e));
            }
            let r = ldap.add(a.dn, add_attrs(a)).await.map_err(to_ad).map_err(|e| F::at(Stage::Add, false, e))?;
            if r.rc != 0 {
                let e = AdError::Ldap { rc: r.rc, text: r.text.trim_end_matches('\0').trim().to_string() };
                return Err(F::at(Stage::Add, false, e));
            }
            let guid = object_at(ldap, a.dn)
                .await
                .map_err(|e| F::at(Stage::Add, true, e))?
                .map(|x| x.guid)
                .filter(|g| !g.is_empty())
                .ok_or_else(|| {
                    F::at(Stage::Add, true, AdError::Ldap { rc: 32, text: "не удалось прочитать objectGUID".into() })
                })?;
            on(Progress::Added(guid.clone())).await.map_err(|e| F::at(Stage::Add, true, progress(e)))?;
            (guid, true)
        }
    };
    let missing = || AdError::Ldap { rc: 32, text: "учётка не найдена в AD".into() };
    let st = read_state(ldap, a.dn)
        .await
        .map_err(|e| F::at(Stage::Add, true, e))?
        .ok_or_else(|| F::at(Stage::Add, false, missing()))?;
    // Повтор: между запусками учётку могли принять в администраторы домена (`adminCount` появляется не сразу).
    let privileged =
        st.protected || (!added && privileged_account(ldap, &st.dn).await.map_err(|e| F::at(Stage::Check, true, e))?);
    if privileged {
        return Err(F::at(Stage::Check, true, AdError::Ldap { rc: 50, text: PROTECTED.into() }));
    }
    let dn = st.dn.clone();
    if !(resume.password_set && own) {
        modify(ldap, &dn, vec![replace("unicodePwd", unicode_pwd(a.password.expose()))])
            .await
            .map_err(|e| F::at(Stage::Password, true, e))?;
        on(Progress::PasswordSet).await.map_err(|e| F::at(Stage::Password, true, progress(e)))?;
    }
    let uac = (st.user_account_control & !UAC_ACCOUNT_DISABLE & !UAC_PASSWD_NOTREQD) | UAC_NORMAL_ACCOUNT;
    let mut m = vec![replace("pwdLastSet", b"0".to_vec())];
    if uac != st.user_account_control {
        m.insert(0, replace("userAccountControl", uac.to_string().into_bytes()));
    }
    modify(ldap, &dn, m).await.map_err(|e| F::at(Stage::Enable, true, e))?;
    for g in a.groups {
        if !st.in_group(g) {
            let add = vec![Mod::Add(b"member".to_vec(), HashSet::from([dn.as_bytes().to_vec()]))];
            modify(ldap, g, add).await.map_err(|e| F::at(Stage::Groups, true, e))?;
        }
    }
    let after = read_state(ldap, &dn)
        .await
        .map_err(|e| F::at(Stage::Verify, true, e))?
        .ok_or_else(|| F::at(Stage::Verify, true, missing()))?;
    Ok((after, guid, added))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn used_account_is_recognised() {
        let f = |uac: u32, pwd_last_set: u64, last_logon: u64| Found {
            guid: "g".into(),
            sam: "i.ivanov".into(),
            uac,
            pwd_last_set,
            last_logon,
        };
        // Только что созданная: отключена, пароль «сменить при входе», входов нет.
        assert!(!f(514, 0, 0).used());
        // Включена, но пароль ещё не меняли — повтор между включением и группами.
        assert!(!f(512, 0, 0).used());
        // Отключена, пароль задан Pult — повтор между паролем и включением.
        assert!(!f(514, 133_000_000_000_000_000, 0).used());
        // Был вход или пароль сменили после включения.
        assert!(f(514, 0, 133_000_000_000_000_000).used());
        assert!(f(512, 133_000_000_000_000_000, 0).used());
    }

    fn names(v: &[(Vec<u8>, HashSet<Vec<u8>>)]) -> Vec<String> {
        v.iter()
            .map(|(k, vals)| {
                let mut vals: Vec<String> = vals.iter().map(|x| String::from_utf8_lossy(x).to_string()).collect();
                vals.sort();
                format!("{}={}", String::from_utf8_lossy(k), vals.join("|"))
            })
            .collect()
    }

    #[test]
    fn new_account_is_disabled_and_only_whitelisted() {
        let attrs = BTreeMap::from([
            ("title".to_string(), " Инженер ".to_string()),
            ("department".to_string(), String::new()),
            ("mail".to_string(), "x@example.com".to_string()),
            ("unicodePwd".to_string(), "x".to_string()),
            ("displayName".to_string(), "Подмена".to_string()),
        ]);
        let p = Secret::new("x".to_string());
        let a = NewAccount {
            dn: "CN=Иванов Иван,OU=New,DC=corp,DC=local",
            sam: "i.ivanov",
            upn: "i.ivanov@corp.local",
            given_name: "Иван",
            sn: "Иванов",
            display_name: "Иванов Иван",
            attributes: &attrs,
            groups: &[],
            password: &p,
        };
        assert_eq!(
            names(&add_attrs(&a)),
            [
                "objectClass=organizationalPerson|person|top|user",
                "sAMAccountName=i.ivanov",
                "userPrincipalName=i.ivanov@corp.local",
                "userAccountControl=514",
                "displayName=Иванов Иван",
                "givenName=Иван",
                "sn=Иванов",
                "title=Инженер",
            ]
        );
    }
}
