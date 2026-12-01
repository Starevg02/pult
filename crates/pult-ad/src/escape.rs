//! Экранирование значений, пришедших от пользователя, перед тем как они попадут в LDAP:
//! - значение RDN в DN (RFC 4514): `CN=Smith\, John,OU=…`;
//! - значение в фильтре поиска (RFC 4515): `(sAMAccountName=a\2a)`.
//!
//! Других способов собрать DN или фильтр из пользовательского текста в Pult нет: при создании объектов
//! (ADR-0007) имя, логин и UPN приходят из формы, и без экранирования это LDAP-инъекция
//! (`*)(objectClass=*` в фильтре, `,OU=Admins` в имени).

/// Значение RDN (`CN=<значение>`): `,` `+` `"` `\` `<` `>` `;` `=` — с обратной косой чертой;
/// пробел в начале и в конце и `#` в начале — тоже; NUL и прочие управляющие символы — `\XX`.
/// Пустое значение остаётся пустым (проверка «имя не пустое» — у вызывающего).
pub fn rdn_value(v: &str) -> String {
    let chars: Vec<char> = v.chars().collect();
    let last = chars.len().saturating_sub(1);
    let mut out = String::with_capacity(v.len() + 8);
    for (i, &c) in chars.iter().enumerate() {
        match c {
            ',' | '+' | '"' | '\\' | '<' | '>' | ';' | '=' => {
                out.push('\\');
                out.push(c);
            }
            ' ' if i == 0 || i == last => out.push_str("\\ "),
            '#' if i == 0 => out.push_str("\\#"),
            c if c.is_control() => {
                let mut b = [0u8; 4];
                for byte in c.encode_utf8(&mut b).bytes() {
                    out.push_str(&format!("\\{byte:02X}"));
                }
            }
            c => out.push(c),
        }
    }
    out
}

/// Значение в фильтре поиска: `*` `(` `)` `\` NUL — шестнадцатеричной парой (`\2a` `\28` `\29` `\5c` `\00`).
/// Подстановочный знак `*`, если он нужен, вызывающий добавляет сам — после экранирования.
pub fn filter_value(v: &str) -> String {
    let mut out = String::with_capacity(v.len() + 8);
    for c in v.chars() {
        match c {
            '*' => out.push_str("\\2a"),
            '(' => out.push_str("\\28"),
            ')' => out.push_str("\\29"),
            '\\' => out.push_str("\\5c"),
            '\0' => out.push_str("\\00"),
            c => out.push(c),
        }
    }
    out
}

/// DN из RDN `тип=значение` и родителя: `CN=<экранированное значение>,<родитель>`.
pub fn child_dn(rdn_type: &str, value: &str, parent: &str) -> String {
    format!("{rdn_type}={},{}", rdn_value(value), parent.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dn::{parts, same_dn, within};

    #[test]
    fn rdn_specials_are_escaped() {
        assert_eq!(rdn_value("Иванов Иван"), "Иванов Иван");
        assert_eq!(rdn_value("Smith, John"), r"Smith\, John");
        for (c, want) in [
            (",", r"\,"),
            ("+", r"\+"),
            ("\"", "\\\""),
            ("\\", r"\\"),
            ("<", r"\<"),
            (">", r"\>"),
            (";", r"\;"),
            ("=", r"\="),
        ] {
            assert_eq!(rdn_value(&format!("a{c}b")), format!("a{want}b"), "{c}");
        }
        assert_eq!(rdn_value(r#",+"\<>;="#), r#"\,\+\"\\\<\>\;\="#);
    }

    #[test]
    fn rdn_edges() {
        assert_eq!(rdn_value(" a"), r"\ a", "ведущий пробел");
        assert_eq!(rdn_value("a "), r"a\ ", "хвостовой пробел");
        assert_eq!(rdn_value(" "), r"\ ", "один пробел — и ведущий, и хвостовой");
        assert_eq!(rdn_value("  a  "), r"\  a \ ", "внутренние пробелы не трогаются");
        assert_eq!(rdn_value("#1"), r"\#1", "ведущая решётка");
        assert_eq!(rdn_value("a#1"), "a#1", "решётка в середине — как есть");
        assert_eq!(rdn_value("a\0b"), r"a\00b", "NUL");
        assert_eq!(rdn_value("a\nb\r\t"), r"a\0Ab\0D\09", "управляющие символы");
        assert_eq!(rdn_value("a\u{7f}"), r"a\7F");
        assert_eq!(rdn_value(""), "");
        assert_eq!(rdn_value("Ёжиков-Щукин"), "Ёжиков-Щукин", "кириллица и дефис — как есть");
    }

    #[test]
    fn escaped_rdn_is_one_part_of_the_dn() {
        // Инъекция в имени не выводит объект из OU и не добавляет частей DN.
        let parent = "OU=New,OU=Staff,DC=corp,DC=local";
        for evil in ["x,OU=Admins", "x,DC=corp,DC=local", r"x\,OU=Admins", "a+CN=b", " ,", "#x", "x\\", "\\,"] {
            let dn = child_dn("CN", evil, parent);
            assert_eq!(parts(&dn).len(), parts(parent).len() + 1, "{evil} → {dn}");
            assert!(within(&dn, parent), "{evil} → {dn}");
        }
        assert!(same_dn(&child_dn("CN", "Smith, John", "OU=A,DC=x"), r"cn=smith\, john,ou=a,dc=x"));
    }

    #[test]
    fn filter_specials_are_escaped() {
        assert_eq!(filter_value("ivanov"), "ivanov");
        assert_eq!(filter_value("*"), r"\2a");
        assert_eq!(filter_value("("), r"\28");
        assert_eq!(filter_value(")"), r"\29");
        assert_eq!(filter_value("\\"), r"\5c");
        assert_eq!(filter_value("\0"), r"\00");
        assert_eq!(filter_value("*)(objectClass=*"), r"\2a\29\28objectClass=\2a");
        assert_eq!(filter_value("i.ivanov@corp.local"), "i.ivanov@corp.local");
        assert_eq!(filter_value("Иванов (ИТ)"), r"Иванов \28ИТ\29");
        // Экранирование не «съедает» уже экранированное: обратная косая черта — тоже символ.
        assert_eq!(filter_value(r"\2a"), r"\5c2a");
    }

    #[test]
    fn filter_matches_ldap3() {
        // Тот же результат, что у ldap3::ldap_escape, которым Pult пользовался раньше.
        for s in ["", "a", "*)(|(cn=*", "a\\b\0c", "Ёжик", "(x)"] {
            assert_eq!(filter_value(s), ldap3::ldap_escape(s), "{s:?}");
        }
    }
}
