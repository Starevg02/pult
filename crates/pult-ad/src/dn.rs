//! Сравнение DN так, как его сравнивает AD: без учёта регистра (в том числе кириллицы) и пробелов
//! у запятых, с учётом экранирования. Одно правило для проверки области записи (pult-directory) и для
//! «состоит ли учётка в группе» при записи: иначе группа из настроек в другом регистре прошла бы проверку
//! области, а исключение из неё «уже не состоит» ничего бы не меняло в AD.

/// Части DN (RDN) по неэкранированным запятым, без пробелов по краям и в нижнем регистре:
/// `CN=Smith\, John` — одна часть, а не две. Без этого объект `CN=a,OU=Admins\,OU=Users,DC=x`
/// (OU «Admins,OU=Users» в корне домена) сошёл бы за учётку внутри `OU=Users,DC=x`.
pub fn parts(dn: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = dn.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                cur.push(c);
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            ',' => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out.into_iter().map(|p| p.trim().to_lowercase()).collect()
}

/// `CN=Иванов,OU=Users,DC=x` внутри `OU=Users,DC=x`.
pub fn within(dn: &str, ou: &str) -> bool {
    let (d, o) = (parts(dn), parts(ou));
    !o.is_empty() && !o[0].is_empty() && d.len() > o.len() && d[d.len() - o.len()..] == o[..]
}

/// Один и тот же объект.
pub fn same_dn(a: &str, b: &str) -> bool {
    parts(a) == parts(b)
}

/// Разделитель частей в [`key`]: в DN его нет (управляющие символы AD экранирует как `\1F`).
pub const KEY_SEP: char = '\u{1f}';

/// Ключ DN для сравнения в SQL: части [`parts`] через [`KEY_SEP`]. Ключи равны ⇔ [`same_dn`]; объект внутри
/// OU ⇔ его ключ длиннее и кончается на `KEY_SEP` + ключ OU (экранированная запятая не сойдёт за границу).
pub fn key(dn: &str) -> String {
    parts(dn).join(&KEY_SEP.to_string())
}

/// Встроенные контейнеры домена (ADR-0007): в них и под ними Pult объекты не создаёт, что бы ни было
/// в настройках и в правах учётки записи. `CN=Users` и `CN=Computers` — контейнеры по умолчанию, а не OU:
/// делегирование на них обычно шире, чем нужно, а групповые политики к ним не привязываются.
const BUILTIN: &[&str] = &[
    "cn=users",
    "cn=builtin",
    "cn=computers",
    "cn=system",
    "cn=foreignsecurityprincipals",
    "cn=managed service accounts",
    "cn=program data",
    "cn=lostandfound",
    "cn=infrastructure",
    "cn=configuration",
    "cn=schema",
    "ou=domain controllers",
];

/// DN — встроенный контейнер или что-то внутри него (`CN=Users,DC=x`, `OU=a,CN=System,DC=x`).
pub fn in_builtin_container(dn: &str) -> bool {
    parts(dn).iter().any(|p| {
        let norm: String = match p.split_once('=') {
            Some((t, v)) => format!("{}={}", t.trim(), v.trim()),
            None => p.clone(),
        };
        BUILTIN.contains(&norm.as_str())
    })
}

/// Тип первой части DN в нижнем регистре: `OU=Staff,DC=x` → `ou`.
pub fn rdn_type(dn: &str) -> String {
    parts(dn).first().and_then(|p| p.split_once('=')).map(|(t, _)| t.trim().to_string()).unwrap_or_default()
}

/// Учётки создаются только в OU (не в контейнере `CN=…` и не в корне домена) и не во встроенных
/// контейнерах.
pub fn is_creation_ou(dn: &str) -> bool {
    rdn_type(dn) == "ou" && !in_builtin_container(dn)
}

/// DNS-имя домена по базовому DN: `OU=x,DC=corp,DC=local` → `corp.local` (суффикс UPN по умолчанию).
pub fn dns_name(base_dn: &str) -> String {
    parts(base_dn)
        .iter()
        .filter_map(|p| p.split_once('=').filter(|(t, _)| t.trim() == "dc").map(|(_, v)| v.trim().to_string()))
        .collect::<Vec<_>>()
        .join(".")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_containers() {
        for dn in [
            "CN=Users,DC=corp,DC=local",
            "cn=users, dc=corp, dc=local",
            "CN=Builtin,DC=corp,DC=local",
            "OU=Domain Controllers,DC=corp,DC=local",
            "OU=Sub,CN=Computers,DC=corp,DC=local",
            "CN=x,CN=System,DC=corp,DC=local",
            "CN=Managed Service Accounts,DC=corp,DC=local",
        ] {
            assert!(in_builtin_container(dn), "{dn}");
            assert!(!is_creation_ou(dn), "{dn}");
        }
        for dn in ["OU=Users,DC=corp,DC=local", "OU=Staff,OU=Corp,DC=corp,DC=local", r"OU=CN\=Users,DC=x"] {
            assert!(!in_builtin_container(dn), "{dn}");
            assert!(is_creation_ou(dn), "{dn}");
        }
        assert!(!is_creation_ou("DC=corp,DC=local"), "корень домена — не OU");
        assert!(!is_creation_ou("CN=Staff,DC=corp,DC=local"), "контейнер — не OU");
        assert!(!is_creation_ou(""));
    }

    #[test]
    fn keys() {
        assert_eq!(key("CN=Kassa , OU=Groups,DC=X"), key("cn=kassa,ou=groups, dc=x"));
        let ou = key("OU=Users,DC=x");
        let inside = key("CN=a b,OU=Users,DC=x");
        assert!(inside.len() > ou.len() && inside.ends_with(&format!("{KEY_SEP}{ou}")));
        // `OU=Admins\,OU=Users` — одна OU в корне домена, не вложенная в `OU=Users`.
        let tricky = key(r"CN=a,OU=Admins\,OU=Users,DC=x");
        assert!(!tricky.ends_with(&format!("{KEY_SEP}{ou}")));
    }

    #[test]
    fn dns_from_base() {
        assert_eq!(dns_name("DC=corp,DC=local"), "corp.local");
        assert_eq!(dns_name("OU=Company, dc=Example ,DC=com"), "example.com");
        assert_eq!(dns_name("OU=x"), "");
    }

    #[test]
    fn case_spaces_and_escapes() {
        assert!(same_dn("CN=Бухгалтерия,OU=Группы,DC=x", "cn=бухгалтерия, ou=группы, dc=x"));
        assert!(same_dn(r"CN=Smith\, John,OU=G,DC=x", r"cn=smith\, john, ou=g, dc=x"));
        assert!(!same_dn(r"CN=G\,OU=Groups,DC=x", "CN=G,OU=Groups,DC=x"));
        assert!(within("CN=a,OU=Users,DC=x", "ou=users, dc=x"));
        assert!(!within(r"CN=a,OU=Admins\,OU=Users,DC=x", "OU=Users,DC=x"));
        assert!(!within("OU=Users,DC=x", "OU=Users,DC=x"));
    }
}
