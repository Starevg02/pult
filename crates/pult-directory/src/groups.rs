//! Группы AD — только чтение учёткой чтения: есть ли группа, DN по имени. Для сверки «Оборудование ↔ группы»
//! и импорта ресурсов; в AD ничего не пишется.

use pult_ad::{AdError, DcPool, write::GroupQuery};
use pult_core::{ApiError, ApiResult, Core};
use pult_people::domain;
use std::time::Duration;

/// Пул контроллеров текущего домена с учёткой чтения. `None` — домен не настроен.
async fn reader(core: &Core) -> ApiResult<Option<DcPool>> {
    let Some(dom) = domain::current(&core.db).await? else { return Ok(None) };
    let cfg = dom.to_config(core)?;
    DcPool::new(cfg).map(Some).map_err(unavailable)
}

fn unavailable(e: AdError) -> ApiError {
    ApiError::Unavailable { code: "ad_unavailable", message: e.to_string() }
}

/// Найдена ли группа.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// DN — как его вернул AD.
    One(String),
    Missing,
    /// Под этим именем несколько групп.
    Ambiguous,
}

/// Сверка многих групп за один запрос — не дольше этого.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(60);

/// Группы AD: проверка по DN и поиск по имени через одно подключение к домену.
pub struct Groups {
    pool: DcPool,
}

impl Groups {
    /// `None` — домен AD не настроен.
    pub async fn open(core: &Core) -> ApiResult<Option<Self>> {
        Ok(reader(core).await?.map(|pool| Self { pool }))
    }

    /// Есть ли группа с таким DN.
    pub async fn exists(&self, dn: &str) -> ApiResult<bool> {
        self.pool.group_exists(dn).await.map_err(unavailable)
    }

    /// Много групп за раз — одно подключение к DC и общий таймаут: по DN или по имени.
    pub async fn resolve_all(&self, items: &[String]) -> ApiResult<Vec<Found>> {
        let qs: Vec<GroupQuery> = items
            .iter()
            .map(|s| {
                let s = s.trim();
                if crate::zones::is_dn(s) && s.contains('=') {
                    GroupQuery::Dn(s.to_string())
                } else {
                    GroupQuery::Name(s.to_string())
                }
            })
            .collect();
        if qs.is_empty() {
            return Ok(Vec::new());
        }
        let found = self.pool.lookup_groups(&qs, LOOKUP_TIMEOUT).await.map_err(unavailable)?;
        Ok(found
            .into_iter()
            .map(|dns| match dns.as_slice() {
                [] => Found::Missing,
                [one] => Found::One(one.clone()),
                _ => Found::Ambiguous,
            })
            .collect())
    }

    /// Группа по DN или по имени (`cn`, `sAMAccountName`).
    pub async fn resolve(&self, name_or_dn: &str) -> ApiResult<Found> {
        let s = name_or_dn.trim();
        if crate::zones::is_dn(s) && s.contains('=') {
            return Ok(if self.exists(s).await? { Found::One(s.to_string()) } else { Found::Missing });
        }
        let dns = self.pool.group_dns_by_name(s).await.map_err(unavailable)?;
        Ok(match dns.as_slice() {
            [] => Found::Missing,
            [one] => Found::One(one.clone()),
            _ => Found::Ambiguous,
        })
    }
}
