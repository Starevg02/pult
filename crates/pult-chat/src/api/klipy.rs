//! Поиск GIF в KLIPY (klipy.com). По правилам KLIPY запросы и сами анимации идут из браузера сотрудника
//! прямо к KLIPY: портал не проксирует и не хранит их копии. Портал выдаёт браузеру ключ приложения и
//! обезличенный номер сотрудника, а в переписке хранит ссылку на анимацию (зашифрованной, как текст).
//! Поиск включается ключом в настройках «Сообщений»; пока ключа нет — к KLIPY никто не обращается,
//! и политика CSP их адресов не пропускает. «Избранное» — GIF из KLIPY, отмеченные сотрудником: тоже только
//! ссылки, видит и меняет их только он сам.

use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Адреса, с которых KLIPY отдаёт анимации (раздел Network Requirements их документации).
pub const KLIPY_MEDIA: [&str; 3] =
    ["https://static.klipy.com/", "https://static1.klipy.com/", "https://static2.klipy.com/"];
/// Адрес API KLIPY: к нему обращается браузер.
pub const KLIPY_API: &str = "https://api.klipy.com";
/// Предел длины ссылки на анимацию.
const URL_MAX: usize = 500;
/// Предел подписи GIF (её показывают как альтернативный текст).
const TITLE_MAX: usize = 200;
/// Предел стороны анимации в пикселях.
const SIDE_MAX: u32 = 4096;
/// GIF в избранном одного сотрудника.
pub const FAVORITES_MAX: i64 = 200;
/// Отправок GIF от одного сотрудника в минуту: каждая рассылает событие участникам.
const SENDS_PER_MINUTE: u32 = 20;
static SENT: LazyLock<Mutex<HashMap<Uuid, (Instant, u32)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
/// Изменений избранного от одного сотрудника в минуту.
const FAVORITES_PER_MINUTE: u32 = 60;
static FAVORED: LazyLock<Mutex<HashMap<Uuid, (Instant, u32)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Включён ли поиск KLIPY и когда это проверено: `(секунды Unix << 2) | состояние`, где состояние 0 — ещё не
/// читали настройки, 1 — нет, 2 — да.
static KLIPY_STATE: AtomicU64 = AtomicU64::new(0);
/// Через сколько секунд перечитать настройки: ключ могли убрать в другой копии сервера или восстановлением базы.
const RECHECK_SECS: u64 = 30;

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn routes<S>() -> OpenApiRouter<S>
where
    S: Clone + Send + Sync + 'static,
    Core: FromRef<S>,
{
    OpenApiRouter::new()
        .routes(routes!(klipy_config))
        .routes(routes!(klipy_send))
        .routes(routes!(favorites_list, favorite_add))
        .routes(routes!(favorite_remove))
}

/// Запомнить, включён ли поиск KLIPY (после сохранения настроек).
pub(super) fn remember(on: bool) {
    KLIPY_STATE.store((now_secs() << 2) | if on { 2 } else { 1 }, Ordering::Relaxed);
}

/// Включён ли поиск KLIPY — для политики CSP на каждом ответе, поэтому настройки перечитываются не чаще раза
/// в [`RECHECK_SECS`]. Отправка GIF проверяет сами настройки, а не это значение.
pub async fn klipy_enabled(core: &Core) -> bool {
    let v = KLIPY_STATE.load(Ordering::Relaxed);
    if v & 3 != 0 && now_secs().saturating_sub(v >> 2) < RECHECK_SECS {
        return v & 3 == 2;
    }
    match settings::load::<ChatSettings>(&core.db).await {
        Ok(cfg) => {
            remember(!cfg.klipy_key.is_empty());
            !cfg.klipy_key.is_empty()
        }
        // База недоступна — без внешних адресов; прочитаем в следующий раз.
        Err(_) => false,
    }
}

/// Ключ приложения KLIPY: латиница, цифры, `-` и `_`.
pub(super) fn valid_key(key: &str) -> bool {
    (8..=128).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Ссылка на анимацию: только серверы KLIPY и только безопасные знаки (её вставляют в `<img src>`).
pub(super) fn valid_url(url: &str) -> bool {
    let Some(rest) = KLIPY_MEDIA.iter().find_map(|p| url.strip_prefix(p)) else { return false };
    url.len() <= URL_MAX
        && !rest.is_empty()
        && !rest.contains("..")
        && !["%2e", "%2f", "%5c"].iter().any(|e| rest.to_ascii_lowercase().contains(e))
        && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._~%-?&=+".contains(&b))
}

pub(super) fn valid_slug(slug: &str) -> bool {
    (1..=200).contains(&slug.len()) && slug.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Подпись без управляющих знаков и подмены направления текста, не длиннее [`TITLE_MAX`].
fn clean_gif_title(s: &str) -> String {
    // Сначала отрезать лишнее: подпись приходит в теле запроса и может быть очень длинной.
    let clean: String =
        s.chars().take(TITLE_MAX * 4).filter(|c| !c.is_control() && !pult_core::files::is_spoofing(*c)).collect();
    clean.trim().chars().take(TITLE_MAX).collect()
}

/// GIF из запроса: подпись очищена, ссылка, номер и размеры проверены.
fn checked_gif(g: ChatKlipyGif) -> ApiResult<ChatKlipyGif> {
    let g = ChatKlipyGif { title: clean_gif_title(&g.title), ..g };
    if !valid_slug(&g.slug)
        || !valid_url(&g.url)
        || !(1..=SIDE_MAX).contains(&g.width)
        || !(1..=SIDE_MAX).contains(&g.height)
    {
        return Err(ApiError::bad_request("invalid_gif", "Этот GIF не получается отправить."));
    }
    Ok(g)
}

/// Поиск включён (ключ задан) — иначе 404; заодно обновляет признак для CSP.
async fn require_enabled(core: &Core) -> ApiResult<ChatSettings> {
    let cfg: ChatSettings = settings::load(&core.db).await?;
    remember(!cfg.klipy_key.is_empty());
    if cfg.klipy_key.is_empty() {
        return Err(ApiError::NotFound);
    }
    Ok(cfg)
}

/// Ответ — на сообщение этого же чата.
async fn check_reply(core: &Core, chat: Uuid, reply_to: Option<Uuid>) -> ApiResult<()> {
    if let Some(r) = reply_to {
        let found: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM chat_messages WHERE id = $1 AND chat_id = $2)")
                .bind(r)
                .bind(chat)
                .fetch_one(&core.db)
                .await?;
        if !found {
            return Err(ApiError::bad_request("invalid_reply", "Сообщение, на которое вы отвечаете, не найдено."));
        }
    }
    Ok(())
}

/// GIF из базы годится для показа: ссылка по-прежнему только на серверы KLIPY (проверка и при чтении — на случай
/// правки базы или импорта).
pub(super) fn shown_gif(g: ChatKlipyGif) -> Option<ChatKlipyGif> {
    (valid_url(&g.url) && valid_slug(&g.slug)).then_some(g)
}

/// Что нужно браузеру для поиска KLIPY.
#[derive(Serialize, ToSchema)]
pub struct ChatKlipyConfig {
    /// Ключ приложения KLIPY (по их правилам он и так виден в запросах браузера).
    pub app_key: String,
    /// Обезличенный постоянный номер сотрудника для KLIPY: без ключа портала его не вычислить и не связать
    /// с учёткой.
    pub customer_id: String,
}

/// GIF из KLIPY в сообщении.
#[derive(Serialize, Deserialize, Clone, ToSchema)]
pub struct ChatKlipyGif {
    pub slug: String,
    pub title: String,
    /// Анимация на серверах KLIPY.
    pub url: String,
    pub width: u32,
    pub height: u32,
}

/// Отправить GIF из KLIPY.
#[derive(Deserialize, ToSchema)]
pub struct ChatKlipySend {
    #[serde(flatten)]
    pub gif: ChatKlipyGif,
    /// Ответ на сообщение этого чата.
    #[serde(default)]
    pub reply_to: Option<Uuid>,
}

/// Поиск GIF в KLIPY для браузера; 404 — поиск выключен (ключа нет).
#[utoipa::path(get, path = "/api/chat/klipy", tag = "chat",
    responses((status = 200, body = ChatKlipyConfig), (status = 404, body = pult_core::error::ErrorBody)))]
async fn klipy_config(State(core): State<Core>, user: CurrentUser) -> ApiResult<Json<ChatKlipyConfig>> {
    let cfg = require_enabled(&core).await?;
    let customer_id = core.secrets.pseudonym("klipy-customer", user.user_id.as_bytes());
    Ok(Json(ChatKlipyConfig { app_key: cfg.klipy_key, customer_id }))
}

/// Отправить GIF из KLIPY: сообщение без текста со ссылкой на анимацию. Анимацию браузеры участников
/// грузят с серверов KLIPY; если её там уберут, в переписке останется подпись.
#[utoipa::path(post, path = "/api/chat/{id}/klipy", tag = "chat", params(("id" = Uuid, Path)), request_body = ChatKlipySend,
    responses((status = 201, body = ChatMessage), (status = 400, body = pult_core::error::ErrorBody),
              (status = 404, body = pult_core::error::ErrorBody)))]
async fn klipy_send(
    State(core): State<Core>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
    Json(b): Json<ChatKlipySend>,
) -> ApiResult<(StatusCode, Json<ChatMessage>)> {
    require_enabled(&core).await?;
    let m = membership(&core.db, id, user.user_id).await?;
    if !m.active() {
        return Err(ApiError::Refused {
            code: "read_only",
            message: "Вы вышли из чата — история доступна только для чтения.".into(),
        });
    }
    m.require_unlocked()?;
    let g = checked_gif(b.gif)?;
    check_reply(&core, id, b.reply_to).await?;
    if !within_minute(&SENT, user.user_id, SENDS_PER_MINUTE) {
        return Err(slow_down());
    }
    let blob = encrypt(&core, &serde_json::to_string(&g).map_err(|e| ApiError::Internal(e.to_string()))?)?;
    let mut tx = core.db.begin().await?;
    let mid: Uuid = sqlx::query_scalar(
        "INSERT INTO chat_messages (chat_id, author_id, body, reply_to, gif) VALUES ($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(id)
    .bind(user.user_id)
    .bind(encrypt(&core, "")?)
    .bind(b.reply_to)
    .bind(blob)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("UPDATE chats SET last_message_at = now() WHERE id = $1").bind(id).execute(&mut *tx).await?;
    sqlx::query("UPDATE chat_members SET last_read_at = now() WHERE chat_id = $1 AND user_id = $2")
        .bind(id)
        .bind(user.user_id)
        .execute(&mut *tx)
        .await?;
    changed(&mut tx, id, &[]).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(one_message(&core, id, mid, user.user_id, true).await?)))
}

/// Избранное: новые сверху. GIF, ссылка которого больше не проходит проверку, не показывается.
#[utoipa::path(get, path = "/api/chat/klipy/favorites", tag = "chat", responses((status = 200, body = Vec<ChatKlipyGif>)))]
async fn favorites_list(State(core): State<Core>, user: CurrentUser) -> ApiResult<Json<Vec<ChatKlipyGif>>> {
    let rows: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT gif FROM chat_klipy_favorites WHERE user_id = $1 ORDER BY created_at DESC, slug")
            .bind(user.user_id)
            .fetch_all(&core.db)
            .await?;
    let mut out = Vec::with_capacity(rows.len());
    for blob in rows {
        // Запись, которую не расшифровать (например, после смены ключа), не ломает весь список.
        let Ok(text) = decrypt(&core, &blob) else {
            tracing::warn!(user = %user.user_id, "запись избранного KLIPY не расшифровывается");
            continue;
        };
        if let Some(g) = serde_json::from_str::<ChatKlipyGif>(&text).ok().and_then(shown_gif) {
            out.push(g);
        }
    }
    Ok(Json(out))
}

/// Добавить GIF из KLIPY в избранное; уже добавленный поднимается наверх.
#[utoipa::path(put, path = "/api/chat/klipy/favorites", tag = "chat", request_body = ChatKlipyGif,
    responses((status = 204), (status = 400, body = pult_core::error::ErrorBody), (status = 404, body = pult_core::error::ErrorBody)))]
async fn favorite_add(
    State(core): State<Core>,
    user: CurrentUser,
    Json(b): Json<ChatKlipyGif>,
) -> ApiResult<StatusCode> {
    require_enabled(&core).await?;
    let g = checked_gif(b)?;
    if !within_minute(&FAVORED, user.user_id, FAVORITES_PER_MINUTE) {
        return Err(slow_down());
    }
    let blob = encrypt(&core, &serde_json::to_string(&g).map_err(|e| ApiError::Internal(e.to_string()))?)?;
    let mut tx = core.db.begin().await?;
    // Блокировка по сотруднику: две вкладки не обойдут предел одновременным добавлением.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('chat_klipy_favorites:' || $1::text, 0))")
        .bind(user.user_id)
        .execute(&mut *tx)
        .await?;
    let (count, present): (i64, bool) = sqlx::query_as(
        "SELECT count(*), coalesce(bool_or(slug = $2), false) FROM chat_klipy_favorites WHERE user_id = $1",
    )
    .bind(user.user_id)
    .bind(&g.slug)
    .fetch_one(&mut *tx)
    .await?;
    if !present && count >= FAVORITES_MAX {
        return Err(ApiError::bad_request(
            "favorites_full",
            format!("В избранном уже {FAVORITES_MAX} GIF — уберите ненужные."),
        ));
    }
    sqlx::query(
        "INSERT INTO chat_klipy_favorites (user_id, slug, gif) VALUES ($1, $2, $3)
         ON CONFLICT (user_id, slug) DO UPDATE SET gif = EXCLUDED.gif, created_at = now()",
    )
    .bind(user.user_id)
    .bind(&g.slug)
    .bind(blob)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Убрать GIF из избранного (работает и при выключенном поиске).
#[utoipa::path(delete, path = "/api/chat/klipy/favorites/{slug}", tag = "chat", params(("slug" = String, Path)),
    responses((status = 204), (status = 404, body = pult_core::error::ErrorBody)))]
async fn favorite_remove(
    State(core): State<Core>,
    user: CurrentUser,
    Path(slug): Path<String>,
) -> ApiResult<StatusCode> {
    let n = sqlx::query("DELETE FROM chat_klipy_favorites WHERE user_id = $1 AND slug = $2")
        .bind(user.user_id)
        .bind(&slug)
        .execute(&core.db)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(ApiError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_only_from_klipy() {
        assert!(valid_url("https://static.klipy.com/ii/935d7ab9/14/af/um0L4dFH.gif"));
        assert!(valid_url("https://static2.klipy.com/ii/a/b.webp?x=1&y=2"));
        assert!(!valid_url("https://static.klipy.com/"));
        assert!(!valid_url("https://evil.example/static.klipy.com/a.gif"));
        assert!(!valid_url("https://static.klipy.com.evil.example/a.gif"));
        assert!(!valid_url("http://static.klipy.com/a.gif"));
        assert!(!valid_url("https://static.klipy.com/a\".gif"));
        assert!(!valid_url("https://static.klipy.com/../a.gif"));
        assert!(!valid_url("https://static.klipy.com/a b.gif"));
        assert!(!valid_url("https://static.klipy.com/%2E%2e/a.gif"));
        assert!(!valid_url("https://static.klipy.com/a%2fb%5Cc.gif"));
        assert!(valid_url("https://static.klipy.com/a%20b.gif"));
        assert!(!valid_url("javascript:alert(1)"));
    }

    #[test]
    fn keys_and_slugs() {
        assert!(valid_key("abcDEF123_-xyz"));
        assert!(!valid_key("short"));
        assert!(!valid_key("has space in key"));
        assert!(!valid_key("ключ-кириллицей"));
        assert!(valid_slug("hello-hi-662"));
        assert!(!valid_slug(""));
        assert!(!valid_slug("a/b"));
        assert_eq!(clean_gif_title("  Hi\u{0}\nthere "), "Hithere");
        assert_eq!(clean_gif_title("gif\u{202E}fig"), "giffig");
    }
}
