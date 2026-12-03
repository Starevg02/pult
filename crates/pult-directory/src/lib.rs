//! Каталог AD: запись в домен типизированными операциями (ADR-0002).
//!
//! Правила:
//! - по умолчанию только чтение; каждая операция записи — своё разрешение и ограничение областью
//!   (разрешённые OU для учёток, разрешённые группы для участия, разрешённые атрибуты) — [`zones`];
//!   набор операций — ADR-0007;
//! - запрос операции: основание (комментарий и, по настройке, заявка), подтверждение в интерфейсе;
//! - выполняет фоновая задача под отдельной учёткой записи с делегированными правами;
//!   ключ идемпотентности: повторный запрос и повторная доставка задачи не выполняют операцию дважды;
//! - результат проверяется повторным чтением, в аудит пишется «было/стало»;
//! - пароль — только по LDAPS, временный пароль показывается запросившему один раз;
//! - нет обходных путей: API и очередь проверяют одни и те же разрешения ([`ops::authorize`]);
//! - робот исполнения (ADR-0008) запрашивает операции так же, со своей ролью «Робот» и явным списком разрешений.
//!
//! Вход, сессии, роли, аудит, очередь и пул контроллеров — из ядра и `pult-ad`/`pult-people`.

pub mod api;
pub mod create;
pub mod group_mirror;
pub mod group_ops;
pub mod groups;
pub mod naming;
pub mod offboard;
pub mod ops;
pub mod profiles;
pub mod report;
pub mod revert;
pub mod zones;

use pult_core::Permission;

pub mod perm {
    use pult_core::{
        Permission,
        rbac::{ROLE_ENGINEER, ROLE_ROBOT, ROLE_SUPERADMIN},
    };

    pub const VIEW: Permission = Permission {
        code: "directory.account.view",
        description: "Видеть состояние учёток AD и операции каталога",
        default_roles: &[ROLE_ENGINEER, ROLE_SUPERADMIN],
    };
    pub const ADD_MEMBER: Permission = Permission {
        code: "directory.group.add_member",
        description: "Добавлять учётки в разрешённые группы AD",
        default_roles: &[ROLE_SUPERADMIN, ROLE_ROBOT],
    };
    pub const REMOVE_MEMBER: Permission = Permission {
        code: "directory.group.remove_member",
        description: "Убирать учётки из разрешённых групп AD",
        default_roles: &[ROLE_SUPERADMIN, ROLE_ROBOT],
    };
    pub const EDIT: Permission = Permission {
        code: "directory.user.edit",
        description: "Править разрешённые атрибуты учёток AD (ФИО, должность, отдел, телефоны) в разрешённых OU",
        default_roles: &[ROLE_SUPERADMIN],
    };
    pub const FLAGS: Permission = Permission {
        code: "directory.user.flags",
        description: "Менять флаги учёток AD в разрешённых OU: пароль не истекает, сменить при входе, срок действия",
        default_roles: &[ROLE_SUPERADMIN],
    };
    pub const UNLOCK: Permission = Permission {
        code: "directory.user.unlock",
        description: "Разблокировать учётки AD в разрешённых OU",
        default_roles: &[ROLE_SUPERADMIN],
    };
    pub const ENABLE: Permission = Permission {
        code: "directory.user.enable",
        description: "Включать и отключать учётки AD в разрешённых OU",
        default_roles: &[ROLE_SUPERADMIN],
    };
    pub const RESET_PASSWORD: Permission = Permission {
        code: "directory.user.reset_password",
        description: "Сбрасывать пароль учёток AD в разрешённых OU",
        default_roles: &[ROLE_SUPERADMIN],
    };
    pub const CREATE: Permission = Permission {
        code: "directory.user.create",
        description: "Создавать учётки AD в разрешённых OU (по настройке — после согласования вторым человеком)",
        default_roles: &[ROLE_SUPERADMIN],
    };
    pub const GROUP_MANAGE: Permission = Permission {
        code: "directory.group.manage",
        description: "Создавать, изменять (описание, владелец) и удалять группы AD в «OU для групп» (удаление — после согласования вторым человеком)",
        default_roles: &[ROLE_SUPERADMIN],
    };
    pub const MOVE: Permission = Permission {
        code: "directory.user.move",
        description: "Переносить учётки AD между разрешёнными OU (не в архивную OU)",
        default_roles: &[ROLE_SUPERADMIN],
    };
    /// Возврат уволенного из архивной OU — отдельное право: роли «Робот» его не выдают.
    pub const RESTORE: Permission = Permission {
        code: "directory.user.restore",
        description: "Возвращать учётки AD из архивной OU уволенных в разрешённые OU",
        default_roles: &[ROLE_SUPERADMIN],
    };
    pub const OFFBOARD: Permission = Permission {
        code: "directory.user.offboard",
        description: "Увольнять в AD: отключить учётку, убрать из групп, записать описание и перенести в архивную OU (после согласования вторым человеком)",
        default_roles: &[ROLE_SUPERADMIN],
    };
    /// Отчёт «Изменения AD» (ADR-0007, этап 5): видеть все операции каталога за период и выгружать их.
    pub const REPORT: Permission = Permission {
        code: "directory.report",
        description: "Смотреть и выгружать отчёт «Изменения AD»",
        default_roles: &[ROLE_SUPERADMIN],
    };
    pub const MANAGE: Permission = Permission {
        code: "directory.manage",
        description: "Настраивать запись в AD: учётку записи, разрешённые OU и группы",
        default_roles: &[ROLE_SUPERADMIN],
    };
}

pub fn permissions() -> Vec<Permission> {
    vec![
        perm::VIEW,
        perm::ADD_MEMBER,
        perm::REMOVE_MEMBER,
        perm::UNLOCK,
        perm::ENABLE,
        perm::RESET_PASSWORD,
        perm::EDIT,
        perm::FLAGS,
        perm::CREATE,
        perm::GROUP_MANAGE,
        perm::MOVE,
        perm::RESTORE,
        perm::OFFBOARD,
        perm::REPORT,
        perm::MANAGE,
    ]
}

/// Имя фоновой задачи «выполнить операцию каталога».
pub const JOB: &str = "directory.operation";

/// Модуль для сервера: маршруты и разрешения.
pub struct DirectoryModule;

impl<S> pult_core::Module<S> for DirectoryModule
where
    S: Clone + Send + Sync + 'static,
    pult_core::Core: axum::extract::FromRef<S>,
    pult_people::PeopleState: axum::extract::FromRef<S>,
{
    fn name(&self) -> &'static str {
        "directory"
    }

    fn routes(&self) -> utoipa_axum::router::OpenApiRouter<S> {
        use utoipa_axum::routes;
        utoipa_axum::router::OpenApiRouter::new()
            .routes(routes!(api::get_directory_config, api::put_directory_config))
            .routes(routes!(api::create_operation, api::list_operations))
            .routes(routes!(api::get_operation))
            .routes(routes!(revert::api::revert_operation))
            .routes(routes!(report::api::ad_changes_report))
            .routes(routes!(report::api::ad_changes_csv))
            .routes(routes!(api::reveal_password))
            .routes(routes!(api::person_account))
            .routes(routes!(create::api::create_options))
            .routes(routes!(create::api::preview_user))
            .routes(routes!(create::api::create_user))
            .routes(routes!(create::api::list_account_approvals))
            .routes(routes!(create::api::decide_account_creation))
            .routes(routes!(create::api::retry_account_creation))
            .routes(routes!(group_mirror::api::ad_list_groups, group_ops::api::ad_create_group))
            .routes(routes!(group_mirror::api::ad_get_group))
            .routes(routes!(group_mirror::api::ad_refresh_groups))
            .routes(routes!(group_mirror::api::ad_group_members))
            .routes(routes!(group_mirror::api::list_principals))
            .routes(routes!(group_ops::api::group_options))
            .routes(routes!(group_ops::api::ad_update_group))
            .routes(routes!(group_ops::api::ad_delete_group))
            .routes(routes!(profiles::list_profiles, profiles::create_profile))
            .routes(routes!(profiles::update_profile, profiles::delete_profile))
    }

    fn permissions(&self) -> Vec<Permission> {
        permissions()
    }
}
