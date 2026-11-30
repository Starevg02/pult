//! Вложения: белый список типов, проверка содержимого, хранение по sha256.

use crate::{HelpdeskState, settings::HelpdeskSettings};
use pult_core::{ApiError, ApiResult, Core};
use ring::digest;
use std::path::PathBuf;
use uuid::Uuid;

pub use pult_core::files::{check_type, clean_name, is_inline_image};

pub fn path_of(st: &HelpdeskState, sha: &str) -> PathBuf {
    st.files_dir.join(&sha[..2]).join(sha)
}

/// Сохраняет файл. Одинаковое содержимое лежит на диске один раз.
pub async fn store(
    core: &Core,
    st: &HelpdeskState,
    name: &str,
    data: &[u8],
    uploaded_by: Option<Uuid>,
) -> ApiResult<Uuid> {
    let cfg: HelpdeskSettings = pult_core::settings::load(&core.db).await?;
    if data.is_empty() {
        return Err(ApiError::bad_request("invalid_file", "Файл пустой."));
    }
    if data.len() as u64 > u64::from(cfg.max_file_mb) * 1024 * 1024 {
        return Err(ApiError::bad_request("file_too_large", format!("Файл больше {} МБ.", cfg.max_file_mb)));
    }
    let name = clean_name(name);
    let mime = check_type(&name, data).map_err(|m| ApiError::bad_request("invalid_file", m))?;
    let sha: String = digest::digest(&digest::SHA256, data).as_ref().iter().map(|b| format!("{b:02x}")).collect();
    let path = path_of(st, &sha);
    // Та же блокировка, что у уборки (`jobs::files_gc`): иначе уборка могла бы удалить с диска содержимое,
    // которое мы только что сочли уже записанным, до того как появилась наша строка в `files`.
    let mut tx = core.db.begin().await?;
    lock_content(&mut tx, &sha).await?;
    if !path.exists() {
        let dir = path.parent().ok_or_else(|| ApiError::internal("путь файла"))?;
        tokio::fs::create_dir_all(dir).await.map_err(ApiError::internal)?;
        let tmp = dir.join(format!("{sha}.{}.tmp", Uuid::now_v7()));
        tokio::fs::write(&tmp, data).await.map_err(ApiError::internal)?;
        tokio::fs::rename(&tmp, &path).await.map_err(ApiError::internal)?;
    }
    let id = sqlx::query_scalar(
        "INSERT INTO files (sha256, size, mime, original_name, uploaded_by) VALUES ($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(&sha)
    .bind(data.len() as i64)
    .bind(mime)
    .bind(&name)
    .bind(uploaded_by)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

/// Блокировка содержимого файла (по sha256) до конца транзакции: запись на диск и удаление с диска.
pub(crate) async fn lock_content(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, sha: &str) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('file:' || $1, 0))")
        .bind(sha)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
