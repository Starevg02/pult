//! Стартовые данные helpdesk на языке установки (мастер).
//!
//! Миграции кладут категории, типы оборудования, шаблоны и типовые сценарии по-русски. Мастер переводит их
//! на выбранный язык через каталог `l10n`. Меняется только то, что администратор не трогал:
//! запись, совпадающая с исходной строкой на любом из языков. Повторный запуск ничего не портит.

use pult_core::l10n::{self, Lang};
use serde_json::Value;
use sqlx::PgConnection;

/// Категории заявок (`20261109000000_helpdesk.sql`).
const CATEGORIES: &[&str] = &[
    "Компьютер и периферия",
    "Принтеры и сканеры",
    "Сеть и Интернет",
    "Почта",
    "Учётная запись и пароль",
    "Программы и 1С",
    "Телефония",
    "Другое",
    "Не указана",
    "Запрос доступа",
];

/// Типы оборудования и подписи их полей (`20261110000002_stage3_catalog.sql`).
const ASSET_TYPES: &[&str] = &[
    "Принтер / МФУ",
    "Монитор",
    "Ноутбук",
    "ИБП",
    "Телефон",
    "Сетевое оборудование",
    "Программа / лицензия",
    "Прочее",
    "Компьютер",
    "Сервис / ИС",
    "Сервер",
];
const ASSET_FIELDS: &[&str] = &[
    "Модель",
    "Картридж",
    "IP-адрес",
    "Замена батареи",
    "Внутренний номер",
    "Производитель",
    "Действует до",
    "Число мест",
    "ОС",
    "Владелец",
    "Адрес",
    "MAC-адрес",
    "Очередь печати",
    "Группа AD",
];

/// Виды связей CMDB: прямое и обратное название (`20261120000009_cmdb.sql`).
const RELATIONS: &[&str] = &[
    "Зависит от",
    "Нужен для",
    "Подключено к",
    "К нему подключено",
    "Установлено на",
    "На нём установлено",
    "Входит в",
    "Состоит из",
];

/// Шаблоны заявок: название, тема, текст, пункты чек-листа.
const TEMPLATES: &[&str] = &[
    "Новый сотрудник",
    "Новый сотрудник: ФИО, должность, дата выхода",
    "ФИО:\nПодразделение и должность:\nДата выхода:\nРуководитель:\nНужные программы и доступы:",
    "Увольнение сотрудника",
    "Увольнение: ФИО, последний рабочий день",
    "ФИО:\nПоследний рабочий день:\nКому передать почту и файлы:",
    "Перевод в другой отдел",
    "Перевод: ФИО, новый отдел и должность",
    "ФИО:\nНовое подразделение и должность:\nДата перевода:",
];
const CHECKLIST: &[&str] = &[
    "Учётная запись в AD",
    "Почтовый ящик",
    "Группы и доступы к папкам",
    "Рабочее место: ПК, монитор, телефон",
    "Программы (1С и прочие)",
    "Запись в справочник, внутренний номер",
    "Отключить учётную запись в AD",
    "Почта: переадресация или архив",
    "Снять доступы и группы",
    "Забрать оборудование",
    "Отметить в справочнике",
    "Изменить подразделение и должность в AD",
    "Пересмотреть группы и доступы",
    "Перенести рабочее место",
    "Обновить справочник",
    "Подключить принтеры кабинета",
    "Создать учётку AD",
    "Уволить в AD: отключить, убрать из групп, перенести в архив",
];

/// Шаблоны ответов: название и текст.
const RESPONSES: &[&str] = &[
    "Приветствие",
    "Здравствуйте, {{requester.first_name}}! Заявку #{{ticket.number}} взял в работу.",
    "Нужна информация",
    "Здравствуйте, {{requester.first_name}}! Чтобы решить заявку, пришлите, пожалуйста, скриншот ошибки и имя компьютера.",
    "Решено",
    "Готово. Если что-то не так — нажмите «Нет, не решена», заявка вернётся ко мне. {{engineer.name}}",
];

/// Типовые сценарии и их категории (`20261210000000_typical_scenarios.sql`, `20261212000000_ad_triggers.sql`):
/// названия, описания, подписи полей, названия шагов и тексты.
const TYPICAL: &[&str] = &[
    "Фамилия",
    "Имя",
    "Отчество",
    "Подразделение (профиль учётки)",
    "Должность",
    "Кабинет",
    "Руководитель",
    "Дата выхода",
    "Последний рабочий день (если работает временно)",
    "Сотрудник",
    "Последний рабочий день",
    "Кому передать почту и файлы",
    "Новое подразделение (профиль учётки)",
    "Новая должность",
    "Новый руководитель",
    "Новый кабинет",
    "Дата перевода",
    "Прежнее подразделение (профиль учётки), если в справочнике уже новое",
    "Ответственный",
    "Согласование руководителя",
    "Согласование второго инженера",
    "Дождаться дня перед выходом",
    "Создать учётку AD",
    "Заполнить карточку в AD",
    "Срок действия учётки",
    "Принтеры кабинета",
    "Выдать ПК и временный пароль",
    "Рабочее место: ПК, монитор, телефон",
    "Сообщить заявителю",
    "Решить заявку",
    "Дождаться дня после последнего рабочего",
    "Уволить в AD: отключить, убрать из групп, перенести в архив",
    "Забрать оборудование",
    "Передать почту и файлы",
    "Дождаться даты перевода",
    "Сменить профиль: группы",
    "Изменить карточку в AD",
    "Принтеры нового кабинета",
    "Дождаться окончания работы",
    "Отключить учётку",
    "Приём: {{field.last_name}} {{field.first_name}}, {{field.position}}, профиль «{{field.profile}}», кабинет {{field.room}}, выход {{field.start}}.",
    "Увольнение: {{field.who}}, последний рабочий день {{field.last_day}}.",
    "Перевод: {{field.who}} — профиль «{{field.profile}}», должность {{field.position}}, кабинет {{field.room}}, с {{field.date}}.",
    "Временная учётка: {{field.last_name}} {{field.first_name}}, профиль «{{field.profile}}», с {{field.start}} по {{field.end}}.",
    "Передать почту и файлы: {{field.handover}}",
    "Заявка #{{ticket.number}}: учётка для {{field.last_name}} {{field.first_name}} создана, рабочее место готово.",
    "Заявка #{{ticket.number}}: учётка отключена и перенесена в архив, доступ забран, оборудование принято.",
    "Заявка #{{ticket.number}}: перевод выполнен — группы, карточка в AD и принтеры обновлены.",
    "Заявка #{{ticket.number}}: учётка для {{field.last_name}} {{field.first_name}} создана и действует по {{field.end}} включительно.",
    "Срок работы закончился: учётка отключена.",
    "Приём сотрудника",
    "Увольнение сотрудника",
    "Перевод сотрудника",
    "Временный сотрудник или подрядчик",
    "Новый сотрудник: учётка AD, доступ, рабочее место.",
    "Последний рабочий день: учётка отключается, доступ забирается.",
    "Новое подразделение, должность, руководитель или кабинет.",
    "Учётка на срок работы: после последнего дня она перестаёт действовать.",
    "Типовой сценарий: согласование руководителем и инженером, учётка AD накануне выхода, карточка, срок (для временного), принтеры кабинета, рабочее место.",
    "Типовой сценарий: согласование инженером, на следующий день после последнего рабочего — увольнение в AD (отключение, группы, архив, доступ), оборудование.",
    "Типовой сценарий: согласование новым руководителем и инженером, в дату перевода — смена профиля (группы), карточка в AD, принтеры нового кабинета.",
    "Типовой сценарий: учётка создаётся накануне начала работы, перестаёт действовать после последнего дня и отключается.",
    "Забрать доступ, выданный через Pult",
    "Отключён в AD: забрать доступ",
    "Сценарий триггера: согласование инженером, затем робот забирает всё, что выдано сотруднику через Pult.",
    "Учётку отключили в AD, а доступ остался.",
    "Забрать весь доступ: {{field.who}}.",
    "Учётка не используется: отключить",
    "Сценарий триггера: согласование инженером, затем робот отключает учётку и забирает доступ.",
    "Учётка истекла или давно не используется.",
    "Отключить учётку и забрать доступ: {{field.who}}.",
];

/// Строка на всех языках: исходная русская и переводы (по ним узнаём нетронутую запись).
fn variants(ru: &str) -> Vec<String> {
    Lang::CODES.iter().map(|c| l10n::tr_to(Lang::parse(c), ru).into_owned()).collect()
}

/// Перевод строки `s`, если она — одна из стартовых `list` на любом языке.
fn translate(list: &[&str], s: &str, lang: Lang) -> Option<String> {
    list.iter().find(|ru| variants(ru).iter().any(|v| v == s)).map(|ru| l10n::tr_to(lang, ru).into_owned())
}

/// Обновить колонку запросом `sql` (`$1` — новое значение, `$2` — прежние): стартовые строки — на язык `lang`.
async fn column(db: &mut PgConnection, sql: &'static str, list: &[&str], lang: Lang) -> Result<u64, sqlx::Error> {
    let mut n = 0;
    for ru in list {
        let to = l10n::tr_to(lang, ru).into_owned();
        let from: Vec<String> = variants(ru).into_iter().filter(|v| *v != to).collect();
        n += sqlx::query(sql).bind(&to).bind(&from).execute(&mut *db).await?.rows_affected();
    }
    Ok(n)
}

/// Перевести подписи внутри JSON-массива `[{key: …}]`.
fn relabel(v: &mut Value, key: &str, list: &[&str], lang: Lang) -> bool {
    let mut changed = false;
    for item in v.as_array_mut().into_iter().flatten() {
        if let Some(s) = item.get(key).and_then(Value::as_str)
            && let Some(t) = translate(list, s, lang)
            && t != s
        {
            item[key] = Value::String(t);
            changed = true;
        }
    }
    changed
}

/// Перевести стартовые данные helpdesk на язык `lang`. Возвращает число изменённых записей.
/// Вызывать в транзакции: перевод применяется целиком или никак.
pub async fn localize(db: &mut PgConnection, lang: Lang) -> Result<u64, sqlx::Error> {
    let mut n = column(db, "UPDATE ticket_categories SET name = $1 WHERE name = ANY($2)", CATEGORIES, lang).await?;
    n += column(
        db,
        "UPDATE asset_types SET name = $1 WHERE name = ANY($2)
          AND NOT EXISTS (SELECT 1 FROM asset_types o WHERE lower(o.name) = lower($1))",
        ASSET_TYPES,
        lang,
    )
    .await?;
    n += column(
        db,
        "UPDATE asset_relation_types SET name = $1 WHERE name = ANY($2)
          AND NOT EXISTS (SELECT 1 FROM asset_relation_types o WHERE lower(o.name) = lower($1))",
        RELATIONS,
        lang,
    )
    .await?;
    n += column(db, "UPDATE asset_relation_types SET reverse_name = $1 WHERE reverse_name = ANY($2)", RELATIONS, lang)
        .await?;
    n += column(db, "UPDATE ticket_templates SET name = $1 WHERE name = ANY($2)", TEMPLATES, lang).await?;
    n += column(db, "UPDATE ticket_templates SET title = $1 WHERE title = ANY($2)", TEMPLATES, lang).await?;
    n +=
        column(db, "UPDATE ticket_templates SET description = $1 WHERE description = ANY($2)", TEMPLATES, lang).await?;
    n += column(db, "UPDATE response_templates SET title = $1 WHERE title = ANY($2)", RESPONSES, lang).await?;
    n += column(db, "UPDATE response_templates SET body = $1 WHERE body = ANY($2)", RESPONSES, lang).await?;

    let rows: Vec<(sqlx::types::Uuid, Value)> =
        sqlx::query_as("SELECT id, fields FROM asset_types").fetch_all(&mut *db).await?;
    for (id, mut fields) in rows {
        if relabel(&mut fields, "label", ASSET_FIELDS, lang) {
            sqlx::query("UPDATE asset_types SET fields = $2 WHERE id = $1")
                .bind(id)
                .bind(&fields)
                .execute(&mut *db)
                .await?;
            n += 1;
        }
    }
    let rows: Vec<(sqlx::types::Uuid, Value)> =
        sqlx::query_as("SELECT id, checklist FROM ticket_templates").fetch_all(&mut *db).await?;
    for (id, mut items) in rows {
        if relabel(&mut items, "title", CHECKLIST, lang) {
            sqlx::query("UPDATE ticket_templates SET checklist = $2 WHERE id = $1")
                .bind(id)
                .bind(&items)
                .execute(&mut *db)
                .await?;
            n += 1;
        }
    }
    n += typical(db, lang).await?;
    Ok(n)
}

/// Перевести шаги версии: названия и тексты-значения.
fn retext(steps: &mut Value, lang: Lang) -> bool {
    let mut changed = relabel(steps, "title", TYPICAL, lang);
    for step in steps.as_array_mut().into_iter().flatten() {
        let params = step.get_mut("params").and_then(Value::as_object_mut);
        for src in params.into_iter().flat_map(|m| m.values_mut()) {
            if src.get("from").and_then(Value::as_str) == Some("const")
                && let Some(s) = src.get("value").and_then(Value::as_str)
                && let Some(t) = translate(TYPICAL, s, lang)
                && t != s
            {
                src["value"] = Value::String(t);
                changed = true;
            }
        }
    }
    changed
}

/// Типовые сценарии и их категории. Шаги — только у версии из поставки (без автора): сохранённую администратором
/// версию мастер не трогает.
async fn typical(db: &mut PgConnection, lang: Lang) -> Result<u64, sqlx::Error> {
    let mut n = column(
        db,
        "UPDATE ticket_categories SET name = $1
          WHERE name = ANY($2) AND scenario_id IN (SELECT id FROM scenarios WHERE code IS NOT NULL)",
        TYPICAL,
        lang,
    )
    .await?;
    n += column(
        db,
        "UPDATE ticket_categories SET description = $1
          WHERE description = ANY($2) AND scenario_id IN (SELECT id FROM scenarios WHERE code IS NOT NULL)",
        TYPICAL,
        lang,
    )
    .await?;
    n += column(
        db,
        "UPDATE scenarios SET name = $1 WHERE name = ANY($2) AND code IS NOT NULL
            AND NOT EXISTS (SELECT 1 FROM scenarios o WHERE lower(trim(o.name)) = lower(trim($1)))",
        TYPICAL,
        lang,
    )
    .await?;
    // Название было занято при установке — с пометкой «(Pult)»: переводится вместе с пометкой.
    n += column(
        db,
        "UPDATE scenarios SET name = $1 || ' (Pult)'
          WHERE name IN (SELECT x || ' (Pult)' FROM unnest($2::text[]) x) AND code IS NOT NULL
            AND NOT EXISTS (SELECT 1 FROM scenarios o WHERE lower(trim(o.name)) = lower(trim($1 || ' (Pult)')))",
        TYPICAL,
        lang,
    )
    .await?;
    n += column(
        db,
        "UPDATE scenarios SET description = $1 WHERE description = ANY($2) AND code IS NOT NULL",
        TYPICAL,
        lang,
    )
    .await?;
    let rows: Vec<(sqlx::types::Uuid, Value)> = sqlx::query_as(
        "SELECT id, form_schema FROM ticket_categories
          WHERE scenario_id IN (SELECT id FROM scenarios WHERE code IS NOT NULL)",
    )
    .fetch_all(&mut *db)
    .await?;
    for (id, mut form) in rows {
        if relabel(&mut form, "label", TYPICAL, lang) {
            sqlx::query("UPDATE ticket_categories SET form_schema = $2 WHERE id = $1")
                .bind(id)
                .bind(&form)
                .execute(&mut *db)
                .await?;
            n += 1;
        }
    }
    let rows: Vec<(sqlx::types::Uuid, i32, Value)> = sqlx::query_as(
        "SELECT v.scenario_id, v.version, v.steps FROM scenario_versions v JOIN scenarios c ON c.id = v.scenario_id
          WHERE c.code IS NOT NULL AND v.created_by IS NULL",
    )
    .fetch_all(&mut *db)
    .await?;
    for (id, version, mut steps) in rows {
        if retext(&mut steps, lang) {
            sqlx::query("UPDATE scenario_versions SET steps = $3 WHERE scenario_id = $1 AND version = $2")
                .bind(id)
                .bind(version)
                .bind(&steps)
                .execute(&mut *db)
                .await?;
            n += 1;
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_starter_string_is_translated() {
        for list in [CATEGORIES, ASSET_TYPES, ASSET_FIELDS, RELATIONS, TEMPLATES, CHECKLIST, RESPONSES, TYPICAL] {
            for ru in list {
                for lang in [Lang::En, Lang::Zh] {
                    let t = l10n::tr_to(lang, ru);
                    assert!(!t.chars().any(l10n::is_cyrillic), "{ru} ({lang:?}): {t}");
                }
            }
        }
    }

    #[test]
    fn placeholders_survive_translation() {
        for ru in RESPONSES.iter().filter(|s| s.contains("{{")) {
            for lang in [Lang::En, Lang::Zh] {
                let t = l10n::tr_to(lang, ru);
                for ph in ["{{requester.first_name}}", "{{ticket.number}}", "{{engineer.name}}"] {
                    assert_eq!(ru.contains(ph), t.contains(ph), "{ph} в {t}");
                }
            }
        }
    }

    #[test]
    fn typical_placeholders_survive_translation() {
        let names = |s: &str| -> Vec<String> {
            s.split("{{").skip(1).filter_map(|x| x.split_once("}}")).map(|(n, _)| n.to_string()).collect()
        };
        for ru in TYPICAL.iter().filter(|s| s.contains("{{")) {
            for lang in [Lang::En, Lang::Zh] {
                let t = l10n::tr_to(lang, ru);
                assert_eq!(names(ru), names(&t), "{t}");
            }
        }
    }

    #[test]
    fn edited_entries_are_left_alone() {
        assert_eq!(translate(CATEGORIES, "Почта", Lang::En).as_deref(), Some("Email"));
        assert_eq!(translate(CATEGORIES, "Email", Lang::Ru).as_deref(), Some("Почта"));
        assert_eq!(translate(CATEGORIES, "Почта и календарь", Lang::En), None);
    }
}
