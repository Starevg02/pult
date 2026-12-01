//! Имена новой учётки (ADR-0007, этап 2): транслитерация, логин по шаблону, перебор при совпадении.
//!
//! Транслитерация — как в загранпаспорте (ICAO Doc 9303, близко к ГОСТ 52535.1), с упрощениями,
//! привычными для логинов: `й` → `y`, `ю` → `yu`, `я` → `ya`, `ъ` и `ь` опускаются. Таблица — в [`letter`].
//!
//! Шаблон логина — текст с подстановками:
//! - `{first}`, `{last}`, `{middle}` — имя, фамилия, отчество целиком;
//! - `{f}`, `{l}`, `{m}` — их первые буквы.
//!
//! Между подстановками — латинские буквы, цифры и `.`, `-`, `_`. По умолчанию `{f}.{last}` → `i.ivanov`.
//! Занят — `i.ivanov2`, `i.ivanov3`… Логин (`sAMAccountName`) — не длиннее 20 символов: длинная основа
//! укорачивается так, чтобы поместился и номер.

/// Шаблон по умолчанию: первая буква имени, точка, фамилия.
pub const DEFAULT_TEMPLATE: &str = "{f}.{last}";
/// Предел `sAMAccountName` в AD.
pub const MAX_LOGIN: usize = 20;
/// Предел `cn` (`rangeUpper` в схеме AD).
pub const MAX_CN: usize = 64;
/// Сколько вариантов логина и имени перебирать при совпадениях.
pub const MAX_CANDIDATES: usize = 30;

const TOKENS: &[&str] = &["first", "last", "middle", "f", "l", "m"];

/// Кириллическая буква (строчная) → латиница. `None` — не кириллица.
fn letter(c: char) -> Option<&'static str> {
    Some(match c {
        'а' => "a",
        'б' => "b",
        'в' => "v",
        'г' => "g",
        'д' => "d",
        'е' | 'ё' | 'э' | 'є' => "e",
        'ж' => "zh",
        'з' => "z",
        'и' | 'і' | 'ї' => "i",
        'й' => "y",
        'к' => "k",
        'л' => "l",
        'м' => "m",
        'н' => "n",
        'о' => "o",
        'п' => "p",
        'р' => "r",
        'с' => "s",
        'т' => "t",
        'у' | 'ў' => "u",
        'ф' => "f",
        'х' => "kh",
        'ц' => "ts",
        'ч' => "ch",
        'ш' => "sh",
        'щ' => "shch",
        'ъ' | 'ь' => "",
        'ы' => "y",
        'ю' => "yu",
        'я' => "ya",
        'ґ' => "g",
        _ => return None,
    })
}

/// Текст → латиница в нижнем регистре: кириллица по таблице, латиница и цифры как есть, дефис внутри
/// слова сохраняется, прочее (пробелы, апострофы, знаки) отбрасывается.
pub fn translit(s: &str) -> String {
    let mut out = String::new();
    for c in s.trim().chars().flat_map(char::to_lowercase) {
        if let Some(l) = letter(c) {
            out.push_str(l);
        } else if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if c == '-' && !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

/// Части шаблона: текст и подстановки.
#[derive(Debug, PartialEq, Eq)]
enum Part {
    Lit(String),
    Token(String),
}

fn parse(template: &str) -> Result<Vec<Part>, String> {
    let mut out = Vec::new();
    let mut rest = template.trim();
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix('{') {
            let Some(end) = r.find('}') else {
                return Err("Шаблон логина: незакрытая фигурная скобка.".into());
            };
            let t = &r[..end];
            if !TOKENS.contains(&t) {
                return Err(format!("Шаблон логина: неизвестная подстановка {{{t}}}."));
            }
            out.push(Part::Token(t.to_string()));
            rest = &r[end + 1..];
        } else {
            let end = rest.find('{').unwrap_or(rest.len());
            let lit = &rest[..end];
            if !lit.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-' | '_')) {
                return Err("Шаблон логина: между подстановками — только латинские буквы, цифры и . - _".into());
            }
            out.push(Part::Lit(lit.to_string()));
            rest = &rest[end..];
        }
    }
    Ok(out)
}

/// Проверить шаблон логина: известные подстановки, есть имя или фамилия, допустимые символы.
pub fn check_template(template: &str) -> Result<(), String> {
    if template.chars().count() > 64 {
        return Err("Шаблон логина — не длиннее 64 символов.".into());
    }
    let parts = parse(template)?;
    if !parts.iter().any(|p| matches!(p, Part::Token(t) if t == "first" || t == "last")) {
        return Err("Шаблон логина должен содержать {first} или {last}.".into());
    }
    Ok(())
}

/// ФИО нового сотрудника.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FullName {
    pub last: String,
    pub first: String,
    pub middle: String,
}

impl FullName {
    /// «Фамилия Имя Отчество» — `displayName` и основа `cn`.
    pub fn display(&self) -> String {
        [&self.last, &self.first, &self.middle]
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

const SEPARATORS: &[char] = &['.', '-', '_'];

/// Основа логина по шаблону (без номера): разделители не повторяются и не стоят по краям.
pub fn login_base(template: &str, n: &FullName) -> Result<String, String> {
    let parts = parse(if template.trim().is_empty() { DEFAULT_TEMPLATE } else { template })?;
    let first_letter = |s: &str| translit(s).chars().next().map(String::from).unwrap_or_default();
    let mut raw = String::new();
    for p in &parts {
        match p {
            Part::Lit(l) => raw.push_str(l),
            Part::Token(t) => raw.push_str(&match t.as_str() {
                "first" => translit(&n.first),
                "last" => translit(&n.last),
                "middle" => translit(&n.middle),
                "f" => first_letter(&n.first),
                "l" => first_letter(&n.last),
                _ => first_letter(&n.middle),
            }),
        }
    }
    let mut out = String::new();
    for c in raw.chars() {
        if SEPARATORS.contains(&c) && (out.is_empty() || out.ends_with(SEPARATORS)) {
            continue;
        }
        out.push(c);
    }
    let out = out.trim_end_matches(SEPARATORS).to_string();
    if !out.chars().any(|c| c.is_ascii_alphabetic()) {
        return Err("Не получилось составить логин: укажите фамилию и имя.".into());
    }
    Ok(out)
}

/// Логины по порядку: основа, затем основа с номером 2, 3… Каждый — не длиннее 20 символов.
pub fn login_candidates(base: &str) -> Vec<String> {
    (1..=MAX_CANDIDATES)
        .map(|i| {
            let suffix = if i == 1 { String::new() } else { i.to_string() };
            let room = MAX_LOGIN - suffix.len();
            let stem: String = base.chars().take(room).collect();
            format!("{}{suffix}", stem.trim_end_matches(SEPARATORS))
        })
        .collect()
}

/// Имена (`cn`) по порядку: «Фамилия Имя Отчество», затем с номером « 2», « 3»… — не длиннее 64 символов.
pub fn cn_candidates(display: &str) -> Vec<String> {
    (1..=MAX_CANDIDATES)
        .map(|i| {
            let suffix = if i == 1 { String::new() } else { format!(" {i}") };
            let stem: String = display.trim().chars().take(MAX_CN - suffix.chars().count()).collect();
            format!("{}{suffix}", stem.trim_end())
        })
        .collect()
}

/// Логин, введённый вручную: 1–20 символов, латиница, цифры, `.`, `-`, `_`; не только точки, не с точкой в конце.
pub fn check_login(login: &str) -> Result<(), String> {
    let n = login.chars().count();
    if n == 0 || n > MAX_LOGIN {
        return Err(format!("Логин — от 1 до {MAX_LOGIN} символов."));
    }
    if !login.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')) {
        return Err("Логин — латинские буквы, цифры и . - _".into());
    }
    if login.ends_with('.') || !login.chars().any(|c| c.is_ascii_alphanumeric()) {
        return Err("Логин не может заканчиваться точкой.".into());
    }
    Ok(())
}

/// Часть имени (фамилия, имя, отчество): без управляющих символов, не длиннее 64.
pub fn check_name_part(v: &str, required: bool) -> Result<(), String> {
    let v = v.trim();
    if required && v.is_empty() {
        return Err("Укажите фамилию и имя.".into());
    }
    if v.chars().count() > 64 {
        return Err("Фамилия, имя и отчество — не длиннее 64 символов каждое.".into());
    }
    if v.chars().any(|c| c.is_control() || is_format_char(c)) {
        return Err("В ФИО недопустимые символы.".into());
    }
    Ok(())
}

/// Невидимый символ форматирования (категория Unicode Cf): управление направлением текста (RLO и т. п.),
/// мягкий перенос, нулевой ширины. В имени учётки такой символ делает два разных имени неотличимыми на вид.
pub fn is_format_char(c: char) -> bool {
    matches!(
        u32::from(c),
        0x00AD
            | 0x0600..=0x0605
            | 0x061C
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

/// DNS-суффикс UPN: метки из латиницы, цифр и дефиса через точку, не длиннее 253.
pub fn is_upn_suffix(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(last: &str, first: &str, middle: &str) -> FullName {
        FullName { last: last.into(), first: first.into(), middle: middle.into() }
    }

    #[test]
    fn transliteration() {
        assert_eq!(translit("Иванов"), "ivanov");
        assert_eq!(translit("Щукин"), "shchukin");
        assert_eq!(translit("Хабибуллина"), "khabibullina");
        assert_eq!(translit("Цой"), "tsoy");
        assert_eq!(translit("Юлия"), "yuliya");
        assert_eq!(translit("Яковлев"), "yakovlev");
        assert_eq!(translit("Подъячев"), "podyachev", "ъ опускается");
        assert_eq!(translit("Соловьёв"), "solovev", "ь опускается, ё — e");
        assert_eq!(translit("Эдуард"), "eduard");
        assert_eq!(translit("Жуков"), "zhukov");
        assert_eq!(translit("Чернышёв"), "chernyshev");
        assert_eq!(translit("Шаповал"), "shapoval");
        assert_eq!(translit("Мамин-Сибиряк"), "mamin-sibiryak", "дефис внутри сохраняется");
        assert_eq!(translit(" -Ан на- "), "anna", "крайние дефисы и пробелы — нет");
        assert_eq!(translit("О'Нил"), "onil", "апостроф опускается");
        assert_eq!(translit("Smith"), "smith", "латиница — как есть");
        assert_eq!(translit("Ґонта Їжак Євген"), "gontaizhakevgen");
        assert_eq!(translit("Ўладзімір"), "uladzimir");
        assert_eq!(translit("Иван2"), "ivan2");
        assert_eq!(translit("Zoë"), "zo", "прочие буквы опускаются");
        assert_eq!(translit("АБВГДЕЁЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯ"), "abvgdeezhziyklmnoprstufkhtschshshchyeyuya");
    }

    #[test]
    fn templates() {
        let n = name("Иванов", "Иван", "Петрович");
        assert_eq!(login_base(DEFAULT_TEMPLATE, &n).unwrap(), "i.ivanov");
        assert_eq!(login_base("", &n).unwrap(), "i.ivanov", "пусто — по умолчанию");
        assert_eq!(login_base("{last}.{f}", &n).unwrap(), "ivanov.i");
        assert_eq!(login_base("{last}{f}{m}", &n).unwrap(), "ivanovip");
        assert_eq!(login_base("{first}.{last}", &n).unwrap(), "ivan.ivanov");
        assert_eq!(login_base("{f}{m}.{last}", &n).unwrap(), "ip.ivanov");
        assert_eq!(login_base("{l}_{first}", &n).unwrap(), "i_ivan");
        // Нет отчества — разделитель не повторяется и не висит в конце.
        let no_middle = name("Иванов", "Иван", "");
        assert_eq!(login_base("{last}.{m}", &no_middle).unwrap(), "ivanov");
        assert_eq!(login_base("{f}.{m}.{last}", &no_middle).unwrap(), "i.ivanov");
        assert_eq!(login_base("{f}.{last}", &name("Петров-Водкин", "Кузьма", "")).unwrap(), "k.petrov-vodkin");
        assert!(login_base("{f}.{last}", &name("", "", "")).is_err(), "пустое ФИО");
        assert!(login_base("{f}.{last}", &name("***", "", "")).is_err());
    }

    #[test]
    fn template_validation() {
        for ok in [DEFAULT_TEMPLATE, "{last}.{f}", "{first}_{last}", "u-{last}", "{last}{m}"] {
            assert!(check_template(ok).is_ok(), "{ok}");
        }
        for bad in [
            "{f}.{l}",
            "{x}.{last}",
            "{last",
            "{last}@corp",
            "{LAST}",
            "{last} {first}",
            "{last}*",
            "{last}(",
            &"x".repeat(65),
        ] {
            assert!(check_template(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn collisions_and_length() {
        let c = login_candidates("i.ivanov");
        assert_eq!(&c[..3], ["i.ivanov", "i.ivanov2", "i.ivanov3"]);
        assert_eq!(c.len(), MAX_CANDIDATES);
        assert!(c.iter().all(|l| l.chars().count() <= MAX_LOGIN));
        assert_eq!(c[9], "i.ivanov10");
        // Длинная основа укорачивается так, чтобы поместился номер.
        let long = login_candidates("k.konstantinopolskiy");
        assert_eq!(long[0], "k.konstantinopolskiy");
        assert_eq!(long[1], "k.konstantinopolski2");
        assert_eq!(long[9], "k.konstantinopolsk10");
        let longer = login_candidates("abcdefghijklmnopqrstuvwxyz");
        assert_eq!(longer[0], "abcdefghijklmnopqrst");
        // Укороченная основа не кончается разделителем перед номером.
        let sep = login_candidates("abcdefghijklmnopqr.s");
        assert_eq!(sep[1], "abcdefghijklmnopqr2");
        assert!(sep.iter().all(|l| check_login(l).is_ok()), "{sep:?}");
        let cn = cn_candidates("Иванов Иван Иванович");
        assert_eq!(&cn[..2], ["Иванов Иван Иванович", "Иванов Иван Иванович 2"]);
        let long_cn = cn_candidates(&"Я".repeat(70));
        assert!(long_cn.iter().all(|c| c.chars().count() <= MAX_CN));
        assert!(long_cn[1].ends_with(" 2"));
    }

    #[test]
    fn manual_login_and_names() {
        for ok in ["ivanov", "i.ivanov", "ivanov_i", "i-ivanov2", "a"] {
            assert!(check_login(ok).is_ok(), "{ok}");
        }
        for bad in ["", "i.ivanov.", "...", "иванов", "a b", "a@b", "a\\b", "a,b", "a*", &"a".repeat(21)] {
            assert!(check_login(bad).is_err(), "{bad}");
        }
        assert!(check_name_part("Иванов", true).is_ok());
        assert!(check_name_part(" ", true).is_err());
        assert!(check_name_part("", false).is_ok());
        assert!(check_name_part("Ива\nнов", true).is_err());
        for bidi in ["Иван\u{202E}вони", "Ива\u{200B}нов", "\u{2066}Иванов", "Иванов\u{FEFF}"]
        {
            assert!(check_name_part(bidi, true).is_err(), "{bidi:?}");
        }
        assert!(check_name_part(&"я".repeat(65), true).is_err());
        assert_eq!(name("Иванов", " Иван ", "").display(), "Иванов Иван");
        assert_eq!(name("Иванов", "Иван", "Петрович").display(), "Иванов Иван Петрович");
    }

    #[test]
    fn upn_suffixes() {
        for ok in ["corp.local", "example.com", "a-b.example.com", "local"] {
            assert!(is_upn_suffix(ok), "{ok}");
        }
        for bad in
            ["", "corp..local", "-corp.local", "corp-.local", "corp local", "corp.local.", "@corp.local", "корп.рф"]
        {
            assert!(!is_upn_suffix(bad), "{bad}");
        }
    }
}
