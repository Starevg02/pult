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

#[cfg(test)]
mod tests {
    use super::*;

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
