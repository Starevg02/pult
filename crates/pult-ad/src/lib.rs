//! Клиент Active Directory: вход (bind), поиск, синхронизация, переключение между DC.
//!
//! Клиент AD: bind по LDAPS к обоим DC и переключение,
//! полная (постранично) и инкрементальная (по `uSNChanged`) синхронизация.
//!
//! Правила (ADR-0002):
//! - подключение только LDAPS или StartTLS — незащищённый режим не выражается типами;
//! - пароль живёт только в памяти на время bind и не попадает в логи и ошибки;
//! - неверный пароль не повторяется на другом DC (не удваиваем счётчик блокировки в домене).

pub mod config;
pub mod create;
pub mod dn;
pub mod errors;
pub mod escape;
pub mod failover;
pub mod group;
pub mod pool;
pub mod relocate;
pub mod sync;
pub mod write;

pub use config::{AdConfig, ConfigError, DcEndpoint, TlsMode};
pub use create::{CreateFailure, Created, Found, FreeNames, NewAccount, OnProgress, Progress, Resume, Stage};
pub use errors::{AdError, BindFailure};
pub use group::{
    GroupApplied, GroupChange, GroupCreated, GroupDeleted, GroupFailure, GroupNames, GroupState, GroupUsage, NewGroup,
    OwnerCheck,
};
pub use pool::{AuthenticatedUser, DcCheck, DcPool, connection_hint};
pub use relocate::Moved;
pub use sync::{AdAccount, AdComputer, SyncBatch};
pub use write::{AccountState, Applied, Change, Flags};
