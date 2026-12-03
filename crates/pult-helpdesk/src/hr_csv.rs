//! Кадровые события из CSV: кодировка, заголовок, строки. Проверка значений — общая с API ([`crate::hr`]).

use crate::{
    hr::{HrEventInput, MAX_CSV_BYTES, MAX_CSV_ROWS},
    import::parse_csv_lines,
};
use pult_core::l10n::{Lang, tr_to};

/// Windows-1251, символы 0x80–0xBF (0xC0–0xFF — подряд А…я).
const CP1251_HIGH: [u16; 64] = [
    0x0402, 0x0403, 0x201A, 0x0453, 0x201E, 0x2026, 0x2020, 0x2021, 0x20AC, 0x2030, 0x0409, 0x2039, 0x040A, 0x040C,
    0x040B, 0x040F, 0x0452, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0xFFFD, 0x2122, 0x0459, 0x203A,
    0x045A, 0x045C, 0x045B, 0x045F, 0x00A0, 0x040E, 0x045E, 0x0408, 0x00A4, 0x0490, 0x00A6, 0x00A7, 0x0401, 0x00A9,
    0x0404, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x0407, 0x00B0, 0x00B1, 0x0406, 0x0456, 0x0491, 0x00B5, 0x00B6, 0x00B7,
    0x0451, 0x2116, 0x0454, 0x00BB, 0x0458, 0x0405, 0x0455, 0x0457,
];

/// Колонки: ключ поля и подпись (в заголовке годится и ключ, и подпись на любом языке).
const COLUMNS: [(&str, &str); 14] = [
    ("event_id", "Ключ события"),
    ("kind", "Вид"),
    ("employee_id", "Табельный номер"),
    ("last_name", "Фамилия"),
    ("first_name", "Имя"),
    ("middle_name", "Отчество"),
    ("department", "Подразделение"),
    ("position", "Должность"),
    ("room", "Кабинет"),
    ("manager_id", "Табельный номер руководителя"),
    ("date", "Дата"),
    ("end_date", "Дата окончания"),
    ("temporary", "Временный"),
    ("cancelled", "Отменено"),
];

const FLAGS: [(&str, &str); 2] = [("1", "Да"), ("0", "Нет")];
const KINDS: [(&str, &str); 3] = [("hire", "Приём"), ("dismissal", "Увольнение"), ("transfer", "Перевод")];

/// Строка файла: номер и событие или почему её не разобрать.
pub type CsvRow = (usize, Result<HrEventInput, String>);

/// UTF-8 (с BOM и без) или Windows-1251.
pub fn decode(b: &[u8]) -> Result<String, &'static str> {
    if b.len() > MAX_CSV_BYTES {
        return Err("Файл больше 1 МБ.");
    }
    if b.contains(&0) || b.starts_with(&[0xFF, 0xFE]) || b.starts_with(&[0xFE, 0xFF]) {
        return Err("Это не CSV в UTF-8 или Windows-1251.");
    }
    if let Ok(s) = std::str::from_utf8(b) {
        return Ok(s.to_string());
    }
    Ok(b.iter()
        .map(|&c| match c {
            0..=0x7F => char::from(c),
            0xC0..=0xFF => char::from_u32(0x0410 + u32::from(c - 0xC0)).unwrap_or('\u{FFFD}'),
            _ => char::from_u32(u32::from(CP1251_HIGH[usize::from(c - 0x80)])).unwrap_or('\u{FFFD}'),
        })
        .collect())
}

fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase().replace('ё', "\u{435}")
}

/// Значение таблицы `(ключ, подпись)` по ключу или подписи на любом языке.
fn lookup(list: &[(&'static str, &'static str)], v: &str) -> Option<&'static str> {
    let v = norm(v);
    list.iter()
        .find(|(k, label)| v == *k || [Lang::Ru, Lang::En, Lang::Zh].iter().any(|l| v == norm(&tr_to(*l, label))))
        .map(|(k, _)| *k)
}

fn flag(v: &str) -> Result<bool, String> {
    match lookup(&FLAGS, v) {
        Some(f) => Ok(f == "1"),
        None if v.is_empty() => Ok(false),
        None => Err("В колонках «Временный» и «Отменено» — да или нет.".into()),
    }
}

/// `ДД.ММ.ГГГГ` → `ГГГГ-ММ-ДД`; остальное — как есть, проверит общая проверка.
fn date(v: &str) -> String {
    match v.split('.').collect::<Vec<_>>().as_slice() {
        [d, m, y] if d.len() == 2 && m.len() == 2 && y.len() == 4 => format!("{y}-{m}-{d}"),
        _ => v.to_string(),
    }
}

/// Апостроф, которым таблица защищает ячейку от формулы.
fn unquote(s: &str) -> &str {
    s.strip_prefix('\'').filter(|r| r.starts_with(['=', '+', '-', '@'])).unwrap_or(s)
}

pub fn parse(text: &str) -> Result<Vec<CsvRow>, String> {
    let mut rows = parse_csv_lines(text).into_iter();
    let Some((_, head)) = rows.next() else { return Err("В файле нет строк.".into()) };
    let mut cols: Vec<&str> = Vec::new();
    for h in &head {
        let Some(k) = lookup(&COLUMNS, h) else {
            return Err(format!("Неизвестная колонка «{}».", h.chars().take(50).collect::<String>()));
        };
        if cols.contains(&k) {
            return Err(format!("Колонка «{k}» повторяется."));
        }
        cols.push(k);
    }
    for need in ["event_id", "kind", "employee_id"] {
        if !cols.contains(&need) {
            return Err(format!("В файле нет колонки «{need}»."));
        }
    }
    let rows: Vec<_> = rows.collect();
    if rows.is_empty() {
        return Err("В файле нет строк.".into());
    }
    if rows.len() > MAX_CSV_ROWS {
        return Err(format!("В файле больше {MAX_CSV_ROWS} строк."));
    }
    Ok(rows.into_iter().map(|(line, r)| (line, row(&cols, &r))).collect())
}

fn row(cols: &[&str], r: &[String]) -> Result<HrEventInput, String> {
    if r.len() != cols.len() {
        return Err("Число значений не совпадает с заголовком: проверьте разделители и кавычки.".into());
    }
    let mut e = HrEventInput::default();
    for (k, v) in cols.iter().zip(r) {
        let v = unquote(v.trim());
        let s = v.to_string();
        match *k {
            "event_id" => e.event_id = s,
            "kind" => e.kind = lookup(&KINDS, v).unwrap_or(v).to_string(),
            "employee_id" => e.employee_id = s,
            "last_name" => e.last_name = s,
            "first_name" => e.first_name = s,
            "middle_name" => e.middle_name = s,
            "department" => e.department = s,
            "position" => e.position = s,
            "room" => e.room = s,
            "manager_id" => e.manager_id = s,
            "date" => e.date = date(v),
            "end_date" => e.end_date = date(v),
            "temporary" => e.temporary = flag(v)?,
            _ => e.cancelled = flag(v)?,
        }
    }
    Ok(e)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "Ключ события;Вид;Табельный номер;Фамилия;Имя;Дата";

    #[test]
    fn encodings() {
        let text = format!("{HEAD}\r\nE-1;Приём;0001;Ёлкина;\"Анна\";01.12.2026\r\n");
        let cp: Vec<u8> = text
            .chars()
            .map(|c| match c {
                'Ё' => 0xA8,
                'ё' => 0xB8,
                c if c.is_ascii() => c as u8,
                c => (c as u32 - 0x0410 + 0xC0) as u8,
            })
            .collect();
        for bytes in [text.clone().into_bytes(), format!("\u{feff}{text}").into_bytes(), cp] {
            let rows = parse(&decode(&bytes).unwrap()).unwrap();
            assert_eq!(rows.len(), 1);
            let (line, e) = &rows[0];
            let e = e.as_ref().unwrap();
            assert_eq!((*line, e.kind.as_str(), e.last_name.as_str()), (2, "hire", "Ёлкина"));
            assert_eq!((e.employee_id.as_str(), e.date.as_str()), ("0001", "2026-12-01"));
        }
        assert!(decode(b"PK\x03\x04\x00").is_err(), "книга Excel");
        assert!(decode(&vec![b'a'; MAX_CSV_BYTES + 1]).is_err());
    }

    #[test]
    fn commas_quotes_and_bad_rows() {
        let text = "event_id,kind,employee_id,department,temporary\nE-1,hire,1,\"Отдел \"\"А\"\", склад\",да\n\nE-2,hire,2\nE-3,hire,3,\"не\nзакрыта,нет\nE-4,hire,4,x,нет";
        let rows = parse(text).unwrap();
        assert_eq!(rows[0].1.as_ref().unwrap().department, "Отдел \"А\", склад");
        assert!(rows[0].1.as_ref().unwrap().temporary);
        assert_eq!(rows.iter().map(|r| r.0).collect::<Vec<_>>(), [2, 4, 5]);
        assert!(rows[1].1.is_err(), "не хватает значений");
        assert!(rows[2].1.is_err(), "незакрытая кавычка");
    }

    #[test]
    fn header_and_limits() {
        assert!(parse("").is_err());
        assert!(parse(HEAD).is_err(), "нет строк");
        assert!(parse("event_id;kind\nE;hire").is_err(), "нет табельного");
        assert!(parse("event_id;kind;employee_id;groups\nE;hire;1;Администраторы").is_err(), "лишняя колонка");
        assert!(parse("event_id;kind;employee_id;kind\nE;hire;1;hire").is_err());
        let many = format!("event_id;kind;employee_id\n{}", "E;hire;1\n".repeat(MAX_CSV_ROWS + 1));
        assert!(parse(&many).is_err());
    }
}
