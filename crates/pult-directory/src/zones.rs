//! Область записи: в каких OU можно менять учётки и в какие группы добавлять (ADR-0002).
//! Пустой список — ничего нельзя: установка по умолчанию только читает.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct DirectorySettings {
    /// OU (DN), учётки внутри которых (на любой глубине) можно разблокировать, включать, сбрасывать пароль.
    pub user_ous: Vec<String>,
    /// Группы (DN), в которые можно добавлять участников.
    pub groups: Vec<String>,
    /// Без заявки операцию не запросить (только основание-комментарий — нельзя).
    pub require_ticket: bool,
    /// Атрибуты, которые можно править операцией `user.update` (подмножество `pult_ad::write::EDITABLE_ATTRS`).
    /// Пусто — правка карточки в AD недоступна.
    pub attributes: Vec<String>,
    /// OU (DN), в которых (и во вложенных) можно создавать учётки (`user.create`). Пусто — создание недоступно.
    /// Встроенные контейнеры (`CN=Users`, `CN=Builtin`, `OU=Domain Controllers`…) не допускаются.
    pub create_ous: Vec<String>,
    /// Разрешённые суффиксы UPN (`corp.local`); пусто — только DNS-имя домена.
    pub upn_suffixes: Vec<String>,
    /// Шаблон логина новой учётки (`naming`); пусто — `{f}.{last}`.
    pub login_template: String,
    /// Создание учётки — только после согласования вторым человеком (по умолчанию да).
    pub create_requires_approval: bool,
    /// OU групп (DN): в них (и во вложенных) создаются и удаляются группы (`group.*`), а группы внутри них
    /// разрешены для изменения состава. Пусто — операции с группами недоступны.
    pub group_ous: Vec<String>,
    /// Создание группы — только после согласования (по умолчанию нет). Удаление — всегда через согласование.
    pub group_create_requires_approval: bool,
    /// Архивная OU для уволенных (DN): сюда `user.offboard` переносит учётку. Пусто — увольнение с переносом
    /// недоступно. Учётки в ней только читаются и возвращаются обратно переносом (`user.move`); OU не
    /// пересекается с OU для создания учёток и групп.
    pub archive_ou: String,
}

impl Default for DirectorySettings {
    fn default() -> Self {
        Self {
            user_ous: Vec::new(),
            groups: Vec::new(),
            require_ticket: false,
            attributes: Vec::new(),
            create_ous: Vec::new(),
            upn_suffixes: Vec::new(),
            login_template: String::new(),
            create_requires_approval: true,
            group_ous: Vec::new(),
            group_create_requires_approval: false,
            archive_ou: String::new(),
        }
    }
}

impl pult_core::settings::SettingsGroup for DirectorySettings {
    const KEY: &'static str = "directory";
}

pub use pult_ad::dn::{same_dn, within};

/// Похоже на DN: каждая часть — `тип=значение`, без управляющих символов, не длиннее 500 символов.
pub fn is_dn(s: &str) -> bool {
    !s.is_empty()
        && s.chars().count() <= 500
        && !s.chars().any(char::is_control)
        && pult_ad::dn::parts(s).iter().all(|p| p.split_once('=').is_some_and(|(t, _)| !t.trim().is_empty()))
}

impl DirectorySettings {
    /// Учётка из разрешённых OU. Во встроенных контейнерах (`CN=Users`, `CN=Builtin`…) — никогда (ADR-0007),
    /// что бы ни было в настройках.
    /// Учётки в архивной OU — нет: уволенного только читают и возвращают переносом.
    pub fn user_allowed(&self, dn: &str) -> bool {
        !pult_ad::dn::in_builtin_container(dn) && !self.in_archive(dn) && self.user_ous.iter().any(|ou| within(dn, ou))
    }

    /// Учётка в архивной OU (на любой глубине).
    pub fn in_archive(&self, dn: &str) -> bool {
        !self.archive_ou.is_empty() && within(dn, &self.archive_ou)
    }

    /// Откуда можно перенести учётку (`user.move`): из области записи или из архива (возврат уволенного).
    pub fn move_source_allowed(&self, dn: &str) -> bool {
        !pult_ad::dn::in_builtin_container(dn) && (self.user_allowed(dn) || self.in_archive(dn))
    }

    /// Куда можно перенести учётку (`user.move`): OU из области записи учёток или OU для создания (сами или
    /// вложенные). Архивная OU — нет: туда переносит только увольнение. Встроенные контейнеры — никогда.
    pub fn move_target_allowed(&self, ou: &str) -> bool {
        let inside = |o: &String| same_dn(o, ou) || within(ou, o);
        pult_ad::dn::is_creation_ou(ou)
            && !self.in_archive_ou(ou)
            && (self.user_ous.iter().any(inside) || self.create_ous.iter().any(inside))
    }

    /// OU — архивная или внутри неё.
    fn in_archive_ou(&self, ou: &str) -> bool {
        !self.archive_ou.is_empty() && (same_dn(ou, &self.archive_ou) || within(ou, &self.archive_ou))
    }

    /// Группа из разрешённых (в списке или внутри OU групп); группы встроенных контейнеров — никогда.
    /// Привилегированные группы отсекает проверка по SID при записи.
    pub fn group_allowed(&self, dn: &str) -> bool {
        !pult_ad::dn::in_builtin_container(dn) && (self.groups.iter().any(|g| same_dn(g, dn)) || self.in_group_ou(dn))
    }

    /// Группа из области каталога: внутри OU групп или явно разрешённая. Только такие группы Pult читает,
    /// показывает и хранит в зеркале; состав — лишь у [`Self::group_allowed`] (и не привилегированных).
    pub fn group_visible(&self, dn: &str) -> bool {
        self.in_group_ou(dn) || self.groups.iter().any(|g| same_dn(g, dn))
    }

    /// Ключи области для SQL ([`pult_ad::dn::key`]): явно разрешённые группы и OU групп.
    pub fn group_scope_keys(&self) -> (Vec<String>, Vec<String>) {
        let keys = |v: &[String]| v.iter().map(|d| pult_ad::dn::key(d)).collect::<Vec<_>>();
        (keys(&self.groups), keys(&self.group_ous))
    }

    /// Объект внутри OU групп (на любой глубине); встроенные контейнеры — никогда.
    pub fn in_group_ou(&self, dn: &str) -> bool {
        !pult_ad::dn::in_builtin_container(dn) && self.group_ous.iter().any(|ou| within(dn, ou))
    }

    /// Можно ли создать группу в этой OU: она из OU групп (или вложена в одну из них) и это OU.
    pub fn group_create_allowed(&self, ou: &str) -> bool {
        pult_ad::dn::is_creation_ou(ou) && self.group_ous.iter().any(|o| same_dn(o, ou) || within(ou, o))
    }

    /// Можно ли создать учётку в этой OU: она из разрешённых (или вложена в разрешённую) и это OU, а не
    /// встроенный контейнер (жёсткий запрет ADR-0007, что бы ни было в настройках).
    pub fn create_allowed(&self, ou: &str) -> bool {
        pult_ad::dn::is_creation_ou(ou) && self.create_ous.iter().any(|o| same_dn(o, ou) || within(ou, o))
    }

    /// Суффиксы UPN, из которых выбирать: из настроек, а если их нет — DNS-имя домена.
    pub fn upn_choices(&self, base_dn: &str) -> Vec<String> {
        if self.upn_suffixes.is_empty() {
            let d = pult_ad::dn::dns_name(base_dn);
            if d.is_empty() { Vec::new() } else { vec![d] }
        } else {
            self.upn_suffixes.clone()
        }
    }

    /// Шаблон логина (пусто — по умолчанию).
    pub fn template(&self) -> &str {
        let t = self.login_template.trim();
        if t.is_empty() { crate::naming::DEFAULT_TEMPLATE } else { t }
    }

    /// Разрешено ли править атрибут (имя — как в `EDITABLE_ATTRS`).
    pub fn attribute_allowed(&self, name: &str) -> bool {
        self.attributes.iter().any(|a| a.eq_ignore_ascii_case(name))
    }

    /// Убрать пустые строки и повторы; DN проверяется на вид `X=…`, атрибуты — по белому списку.
    pub fn validate(mut self) -> Result<Self, String> {
        let mut attrs = Vec::new();
        for a in &self.attributes {
            let a = a.trim();
            if a.is_empty() {
                continue;
            }
            let Some((name, _)) = pult_ad::write::editable_attr(a) else {
                return Err(format!("Атрибут {a} нельзя править через Pult."));
            };
            if !attrs.iter().any(|x: &String| x == name) {
                attrs.push(name.to_string());
            }
        }
        self.attributes = attrs;
        for list in [&mut self.user_ous, &mut self.groups, &mut self.create_ous, &mut self.group_ous] {
            list.retain(|s| !s.trim().is_empty());
            for s in list.iter_mut() {
                *s = s.trim().to_string();
                if !is_dn(s) {
                    return Err(format!("Это не DN: {s}"));
                }
            }
            list.dedup_by(|a, b| same_dn(a, b));
        }
        for ou in &self.create_ous {
            if !pult_ad::dn::is_creation_ou(ou) {
                return Err(format!("Учётки создаются только в OU, не во встроенных контейнерах: {ou}"));
            }
        }
        for ou in &self.group_ous {
            if !pult_ad::dn::is_creation_ou(ou) {
                return Err(format!("Группы создаются только в OU, не во встроенных контейнерах: {ou}"));
            }
        }
        self.archive_ou = self.archive_ou.trim().to_string();
        if !self.archive_ou.is_empty() {
            let a = &self.archive_ou;
            if !is_dn(a) {
                return Err(format!("Это не DN: {a}"));
            }
            if !pult_ad::dn::is_creation_ou(a) {
                return Err(format!("Архивная OU — это OU, не встроенный контейнер: {a}"));
            }
            let overlap = |o: &&String| same_dn(o, a) || within(o, a) || within(a, o);
            if let Some(o) = self.create_ous.iter().chain(&self.group_ous).find(overlap) {
                return Err(format!("Архивная OU не должна пересекаться с OU для создания учёток и групп: {o}"));
            }
            // Уволенные — вне области изменений: архив не внутри OU пользователей и не шире их.
            if let Some(o) = self.user_ous.iter().find(overlap) {
                return Err(format!("Архивная OU не должна пересекаться с OU, где можно менять учётки: {o}"));
            }
        }
        for dn in self.user_ous.iter().chain(&self.groups) {
            if pult_ad::dn::in_builtin_container(dn) {
                return Err(format!("Встроенные контейнеры AD в области записи не допускаются: {dn}"));
            }
        }
        let mut suffixes: Vec<String> = Vec::new();
        for s in &self.upn_suffixes {
            let s = s.trim().trim_start_matches('@').to_lowercase();
            if s.is_empty() {
                continue;
            }
            if !crate::naming::is_upn_suffix(&s) {
                return Err(format!("Это не суффикс UPN: {s}"));
            }
            if !suffixes.contains(&s) {
                suffixes.push(s);
            }
        }
        self.upn_suffixes = suffixes;
        self.login_template = self.login_template.trim().to_string();
        if !self.login_template.is_empty() {
            crate::naming::check_template(&self.login_template)?;
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ou_scope() {
        assert!(within("CN=Иванов,OU=Users,DC=x,DC=y", "OU=Users,DC=x,DC=y"));
        assert!(within("CN=a,OU=Sub,OU=Users,DC=x", "ou=users, dc=x"), "вложенные OU и регистр");
        assert!(!within("OU=Users,DC=x", "OU=Users,DC=x"), "сама OU — не учётка внутри");
        assert!(!within("CN=a,OU=Admins,DC=x", "OU=Users,DC=x"));
        assert!(!within("CN=a,OU=NotUsers,DC=x", "OU=Users,DC=x"), "только целые части DN");
        assert!(!within("CN=a,DC=x", ""));
        // Экранированная запятая — часть имени, а не граница DN.
        assert!(!within(r"CN=a,OU=Admins\,OU=Users,DC=x", "OU=Users,DC=x"), "OU «Admins,OU=Users» в корне");
        assert!(!within(r"CN=a\,OU=Users,DC=x", "OU=Users,DC=x"), "объект «a,OU=Users» в корне");
        assert!(within(r"CN=Smith\, John,OU=Users,DC=x", "OU=Users,DC=x"));
        assert!(same_dn(r"CN=Smith\, John,OU=G,DC=x", r"cn=smith\, john, ou=g, dc=x"));
        assert!(!same_dn(r"CN=G\,OU=Groups,DC=x", "CN=G,OU=Groups,DC=x"));
    }

    #[test]
    fn validation() {
        let s = DirectorySettings { user_ous: vec![" OU=A,DC=x ".into(), String::new()], ..Default::default() };
        assert_eq!(s.validate().unwrap().user_ous, vec!["OU=A,DC=x"]);
        let bad = DirectorySettings { groups: vec!["Бухгалтерия".into()], ..Default::default() };
        assert!(bad.validate().is_err());
        // Встроенные контейнеры — ни в области учёток, ни в группах (ADR-0007).
        for s in [
            DirectorySettings { user_ous: vec!["CN=Users,DC=x".into()], ..Default::default() },
            DirectorySettings { groups: vec!["CN=Domain Admins,CN=Users,DC=x".into()], ..Default::default() },
        ] {
            assert!(s.clone().validate().is_err(), "{s:?}");
        }
        let raw = DirectorySettings {
            user_ous: vec!["DC=x".into()],
            groups: vec!["CN=Domain Admins,CN=Users,DC=x".into(), "CN=Buh,OU=Groups,DC=x".into()],
            ..Default::default()
        };
        assert!(raw.user_allowed("CN=a,OU=Staff,DC=x"));
        assert!(!raw.user_allowed("CN=Administrator,CN=Users,DC=x"), "встроенный контейнер внутри области");
        assert!(!raw.group_allowed("CN=Domain Admins,CN=Users,DC=x"));
        assert!(raw.group_allowed("CN=Buh,OU=Groups,DC=x"));
        for bad in ["CN=a\n,DC=x", "=a,DC=x", ""] {
            assert!(!is_dn(bad), "{bad:?}");
        }
        assert!(is_dn(r"CN=Smith\, John,OU=G,DC=x"));
        let a = DirectorySettings {
            attributes: vec!["TITLE".into(), " title".into(), String::new()],
            ..Default::default()
        };
        assert_eq!(a.validate().unwrap().attributes, vec!["title"]);
        for bad in ["mail", "userPrincipalName", "member", "x"] {
            let s = DirectorySettings { attributes: vec![bad.into()], ..Default::default() };
            assert!(s.validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn creation_scope() {
        assert!(DirectorySettings::default().create_requires_approval, "по умолчанию — через согласование");
        let s: DirectorySettings = serde_json::from_value(serde_json::json!({"user_ous": []})).unwrap();
        assert!(s.create_requires_approval, "старые настройки без поля — тоже через согласование");
        let s = DirectorySettings { create_ous: vec!["OU=New,OU=Staff,DC=x".into()], ..Default::default() };
        assert!(s.create_allowed("OU=New,OU=Staff,DC=x"));
        assert!(s.create_allowed("ou=Sales, ou=new, ou=staff, dc=x"), "вложенная OU");
        assert!(!s.create_allowed("OU=Staff,DC=x"), "родительская — нет");
        assert!(!s.create_allowed("CN=Users,DC=x"));
        assert!(!DirectorySettings::default().create_allowed("OU=New,OU=Staff,DC=x"), "пусто — нельзя");
        // Встроенный контейнер не проходит, даже если его вписали в настройки в обход проверки.
        let raw = DirectorySettings { create_ous: vec!["CN=Users,DC=x".into()], ..Default::default() };
        assert!(!raw.create_allowed("CN=Users,DC=x"));
        for bad in ["CN=Users,DC=x", "OU=Domain Controllers,DC=x", "DC=x", "CN=Staff,DC=x"] {
            let s = DirectorySettings { create_ous: vec![bad.into()], ..Default::default() };
            assert!(s.validate().is_err(), "{bad}");
        }
        let s = DirectorySettings {
            upn_suffixes: vec![" @Corp.Local ".into(), "corp.local".into(), String::new()],
            login_template: " {last}.{f} ".into(),
            ..Default::default()
        }
        .validate()
        .unwrap();
        assert_eq!((s.upn_suffixes.clone(), s.template()), (vec!["corp.local".to_string()], "{last}.{f}"));
        assert_eq!(s.upn_choices("DC=x,DC=y"), ["corp.local"]);
        assert_eq!(DirectorySettings::default().upn_choices("DC=corp,DC=local"), ["corp.local"]);
        assert_eq!(DirectorySettings::default().template(), "{f}.{last}");
        for bad in [
            DirectorySettings { upn_suffixes: vec!["corp local".into()], ..Default::default() },
            DirectorySettings { group_ous: vec!["CN=Users,DC=x".into()], ..Default::default() },
            DirectorySettings { group_ous: vec!["CN=Groups,DC=x".into()], ..Default::default() },
            DirectorySettings { login_template: "{x}".into(), ..Default::default() },
        ] {
            assert!(bad.validate().is_err());
        }
    }

    #[test]
    fn archive_area() {
        let s = DirectorySettings {
            user_ous: vec!["OU=Staff,DC=x".into()],
            create_ous: vec!["OU=New,OU=Staff,DC=x".into()],
            archive_ou: " OU=Fired,DC=x ".into(),
            ..Default::default()
        }
        .validate()
        .unwrap();
        assert_eq!(s.archive_ou, "OU=Fired,DC=x");
        assert!(s.user_allowed("CN=a,OU=Sales,OU=Staff,DC=x"));
        assert!(!s.user_allowed("CN=a,OU=Fired,DC=x"), "в архиве — только чтение и возврат");
        assert!(s.in_archive("cn=a, ou=fired, dc=x"));
        assert!(s.move_source_allowed("CN=a,OU=Fired,DC=x"), "возврат из архива");
        assert!(s.move_source_allowed("CN=a,OU=Sales,OU=Staff,DC=x"));
        assert!(!s.move_source_allowed("CN=a,OU=Other,DC=x"), "вне области");
        assert!(!s.move_source_allowed("CN=Administrator,CN=Users,DC=x"));
        // Цель: OU области, OU создания (и вложенные); не родитель области, не встроенный контейнер и не архив —
        // в архив переносит только увольнение.
        for ok in ["OU=Staff,DC=x", "OU=Sales,OU=Staff,DC=x", "OU=New,OU=Staff,DC=x"] {
            assert!(s.move_target_allowed(ok), "{ok}");
        }
        for bad in
            ["DC=x", "OU=Other,DC=x", "CN=Users,DC=x", "CN=Sub,OU=Staff,DC=x", "OU=Fired,DC=x", "OU=Sub,OU=Fired,DC=x"]
        {
            assert!(!s.move_target_allowed(bad), "{bad}");
        }
        assert!(!DirectorySettings::default().in_archive("CN=a,OU=Fired,DC=x"), "пусто — архива нет");
        // Встроенный контейнер, не OU, пересечение с OU пользователей, создания или групп — отказ.
        for (users, archive) in [
            ("OU=Staff,DC=x", "OU=Staff,DC=x"),
            ("OU=Staff,DC=x", "OU=Fired,OU=Staff,DC=x"),
            ("OU=Fired,OU=Staff,DC=x", "OU=Staff,DC=x"),
            ("DC=x", "OU=Fired,DC=x"),
        ] {
            let s =
                DirectorySettings { user_ous: vec![users.into()], archive_ou: archive.into(), ..Default::default() };
            assert!(s.validate().is_err(), "{users} / {archive}");
        }
        for (archive, create, groups) in [
            ("CN=Users,DC=x", "", ""),
            ("CN=Fired,DC=x", "", ""),
            ("OU=New,OU=Staff,DC=x", "OU=New,OU=Staff,DC=x", ""),
            ("OU=Fired,OU=New,DC=x", "OU=New,DC=x", ""),
            ("OU=Staff,DC=x", "OU=New,OU=Staff,DC=x", ""),
            ("OU=Fired,DC=x", "", "OU=Fired,DC=x"),
            ("не DN", "", ""),
        ] {
            let s = DirectorySettings {
                archive_ou: archive.into(),
                create_ous: [create].into_iter().filter(|v| !v.is_empty()).map(String::from).collect(),
                group_ous: [groups].into_iter().filter(|v| !v.is_empty()).map(String::from).collect(),
                ..Default::default()
            };
            assert!(s.validate().is_err(), "{archive} / {create} / {groups}");
        }
        let s: DirectorySettings = serde_json::from_value(serde_json::json!({"user_ous": []})).unwrap();
        assert!(s.archive_ou.is_empty(), "старые настройки без поля");
    }

    #[test]
    fn group_area() {
        let d = DirectorySettings::default();
        assert!(!d.group_create_requires_approval, "создание группы по умолчанию — без согласования");
        assert!(!d.group_create_allowed("OU=Groups,DC=x"), "пусто — нельзя");
        let s = DirectorySettings {
            group_ous: vec!["OU=Groups,OU=Pult,DC=x".into()],
            groups: vec!["CN=Buh,OU=Other,DC=x".into()],
            ..Default::default()
        }
        .validate()
        .unwrap();
        assert!(s.group_create_allowed("OU=Groups,OU=Pult,DC=x"));
        assert!(s.group_create_allowed("ou=Sales, ou=groups, ou=pult, dc=x"), "вложенная OU");
        assert!(!s.group_create_allowed("OU=Pult,DC=x"), "родительская — нет");
        assert!(s.in_group_ou("CN=Kassa,OU=Sales,OU=Groups,OU=Pult,DC=x"));
        assert!(!s.in_group_ou("OU=Groups,OU=Pult,DC=x"), "сама OU — не группа внутри");
        assert!(s.group_allowed("CN=Kassa,OU=Groups,OU=Pult,DC=x"), "группа в OU групп — для состава разрешена");
        assert!(s.group_allowed("CN=Buh,OU=Other,DC=x"), "явный список работает как раньше");
        assert!(!s.group_allowed("CN=Kassa,OU=Other,DC=x"));
        // Встроенный контейнер не проходит, даже если его вписали в обход проверки.
        let raw = DirectorySettings { group_ous: vec!["DC=x".into()], ..Default::default() };
        assert!(!raw.group_allowed("CN=Domain Admins,CN=Users,DC=x"));
        assert!(!raw.group_create_allowed("CN=Users,DC=x"));
        let s: DirectorySettings = serde_json::from_value(serde_json::json!({"user_ous": []})).unwrap();
        assert!(s.group_ous.is_empty() && !s.group_create_requires_approval, "старые настройки без полей");
    }
}
