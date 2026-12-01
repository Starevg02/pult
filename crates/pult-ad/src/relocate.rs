//! Перенос учётки в другую OU (ADR-0007, этап 4): modifyDN с `newSuperior`, тот же RDN, `deleteoldrdn`.
//!
//! Учётка ищется по `objectGUID`, а не по DN: после переноса DN другой, и повтор задачи находит её уже
//! в целевой OU — второго переноса нет. Занятое имя (CN) в целевой OU — понятный отказ, без суффиксов:
//! переименование учётки — отдельное решение человека.

use crate::{
    dn,
    errors::AdError,
    pool::DcPool,
    write::{PROTECTED, to_ad},
};
use ldap3::{Ldap, Scope, SearchEntry};

/// Объект — компьютер.
pub const COMPUTER: &str = "Объект — компьютер, а не учётка сотрудника: Pult его не переносит.";
/// Служебная учётка Pult (чтения или записи).
pub const SERVICE_ACCOUNT: &str = "Это служебная учётка Pult — Pult её не переносит и не отключает.";
/// Имя занято в целевой OU.
pub const NAME_TAKEN: &str = "В целевой OU уже есть объект с таким именем (CN) — перенос не выполнен. \
                              Переименуйте один из объектов в AD и повторите.";
/// Нет учётки с таким `objectGUID`.
pub const NOT_FOUND: &str = "Учётка не найдена в AD по objectGUID.";
/// `objectGUID` не в текстовом виде GUID: в `<GUID=…>` его не подставляем.
pub const BAD_GUID: &str = "Некорректный objectGUID — Pult по нему не ищет.";

/// Учётка, найденная по `objectGUID`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    pub dn: String,
    /// Объект — компьютер (у него тоже `objectClass=user`).
    pub computer: bool,
    /// `adminCount = 1`.
    pub protected: bool,
}

/// Результат переноса: DN до и после, на каком DC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    pub controller: String,
    pub before: String,
    pub after: String,
    /// `false` — учётка уже была в целевой OU (повтор после выполненного переноса).
    pub moved: bool,
}

/// RDN и родитель DN: `CN=Иванов\, Иван,OU=Staff,DC=x` → (`CN=Иванов\, Иван`, `OU=Staff,DC=x`).
pub fn split_rdn(dn: &str) -> Option<(&str, &str)> {
    let mut esc = false;
    for (i, c) in dn.char_indices() {
        match c {
            _ if esc => esc = false,
            '\\' => esc = true,
            ',' => return Some((dn[..i].trim(), dn[i + 1..].trim())),
            _ => {}
        }
    }
    None
}

/// `objectGUID` в текстовом виде: только шестнадцатеричные цифры и дефисы (значение идёт в `<GUID=…>`).
pub fn guid_ok(guid: &str) -> bool {
    !guid.is_empty() && guid.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// Учётка по `objectGUID`: DN, компьютер ли, `adminCount`.
async fn find(ldap: &mut Ldap, guid: &str) -> Result<Option<(String, bool, bool)>, AdError> {
    let base = format!("<GUID={guid}>");
    let res = ldap
        .search(&base, Scope::Base, "(objectClass=user)", vec!["objectClass", "adminCount"])
        .await
        .map_err(to_ad)?;
    let entries = match res.success() {
        Ok((rs, _)) => rs,
        Err(ldap3::LdapError::LdapResult { result }) if result.rc == 32 => Vec::new(),
        Err(e) => return Err(to_ad(e)),
    };
    Ok(entries.into_iter().next().map(|e| {
        let e = SearchEntry::construct(e);
        let computer = e.attrs.get("objectClass").is_some_and(|v| v.iter().any(|c| c.eq_ignore_ascii_case("computer")));
        let admin = e.attrs.get("adminCount").and_then(|v| v.first()).is_some_and(|v| v.trim() != "0");
        (e.dn, computer, admin)
    }))
}

/// Есть ли объект с этим DN.
async fn exists(ldap: &mut Ldap, dn: &str) -> Result<bool, AdError> {
    let res = ldap.search(dn, Scope::Base, "(objectClass=*)", vec!["objectGUID"]).await.map_err(to_ad)?;
    match res.success() {
        Ok((rs, _)) => Ok(!rs.is_empty()),
        Err(ldap3::LdapError::LdapResult { result }) if result.rc == 32 => Ok(false),
        Err(e) => Err(to_ad(e)),
    }
}

impl DcPool {
    /// Учётка (или компьютер) по `objectGUID`: DN, компьютер ли, `adminCount`. Нет такой — `None`.
    pub async fn account_by_guid(&self, guid: &str) -> Result<Option<Located>, AdError> {
        let guid = guid.trim().to_string();
        if !guid_ok(&guid) {
            return Err(AdError::Ldap { rc: 34, text: BAD_GUID.into() });
        }
        let (_, out) = self
            .with_service_conn(|mut ldap| {
                let guid = guid.clone();
                async move {
                    let found = find(&mut ldap, &guid).await?;
                    let _ = ldap.unbind().await;
                    Ok(found.map(|(dn, computer, protected)| Located { dn, computer, protected }))
                }
            })
            .await?;
        Ok(out)
    }

    /// Перенести учётку `guid` в OU `to_ou` (тот же RDN). Компьютеры, `adminCount = 1`, учётка этого пула и
    /// `service_dns` — отказ. Уже в `to_ou` — без записи (`moved = false`).
    pub async fn move_account(&self, guid: &str, to_ou: &str, service_dns: &[String]) -> Result<Moved, AdError> {
        let guid = guid.trim().to_string();
        if !guid_ok(&guid) {
            return Err(AdError::Ldap { rc: 34, text: BAD_GUID.into() });
        }
        let mut service: Vec<String> = service_dns.to_vec();
        service.push(self.cfg.bind_dn.clone());
        let (dc, out) = self
            .with_service_conn(|mut ldap| {
                let (guid, to_ou, service) = (guid.clone(), to_ou.to_string(), service.clone());
                async move {
                    let refuse = |text: &str| AdError::Ldap { rc: 50, text: text.into() };
                    let Some((before, computer, admin)) = find(&mut ldap, &guid).await? else {
                        return Err(AdError::Ldap { rc: 32, text: NOT_FOUND.into() });
                    };
                    if computer {
                        return Err(refuse(COMPUTER));
                    }
                    if admin {
                        return Err(refuse(PROTECTED));
                    }
                    if service.iter().any(|s| dn::same_dn(s, &before)) {
                        return Err(refuse(SERVICE_ACCOUNT));
                    }
                    let Some((rdn, parent)) = split_rdn(&before) else {
                        return Err(AdError::Ldap { rc: 34, text: NOT_FOUND.into() });
                    };
                    if dn::same_dn(parent, &to_ou) {
                        let _ = ldap.unbind().await;
                        return Ok((before.clone(), before, false));
                    }
                    let target = format!("{rdn},{to_ou}");
                    if exists(&mut ldap, &target).await? {
                        return Err(AdError::Ldap { rc: 68, text: NAME_TAKEN.into() });
                    }
                    let r = ldap.modifydn(&before, rdn, true, Some(&to_ou)).await.map_err(to_ad)?;
                    match r.rc {
                        0 => {}
                        68 => return Err(AdError::Ldap { rc: 68, text: NAME_TAKEN.into() }),
                        rc => return Err(AdError::Ldap { rc, text: r.text.trim_end_matches('\0').trim().to_string() }),
                    }
                    let after = find(&mut ldap, &guid)
                        .await?
                        .map(|(d, _, _)| d)
                        .ok_or_else(|| AdError::Ldap { rc: 32, text: NOT_FOUND.into() })?;
                    let _ = ldap.unbind().await;
                    Ok((before, after, true))
                }
            })
            .await?;
        Ok(Moved { controller: dc.to_string(), before: out.0, after: out.1, moved: out.2 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rdn_and_parent() {
        assert_eq!(split_rdn(r"CN=Иванов\, Иван,OU=Staff,DC=x"), Some((r"CN=Иванов\, Иван", "OU=Staff,DC=x")));
        assert_eq!(split_rdn("CN=a, OU=b,DC=x"), Some(("CN=a", "OU=b,DC=x")));
        assert_eq!(split_rdn("DC=x"), None);
    }

    #[test]
    fn guid_value() {
        assert!(guid_ok("a5a5a5a5-a5a5-a5a5-a5a5-a5a5a5a5a50a"));
        assert!(!guid_ok("a5>,(objectClass=*)"));
        assert!(!guid_ok(""));
    }
}
