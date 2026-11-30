-- Избранное KLIPY вместо «Мои GIF»: сотрудник отмечает GIF из KLIPY звёздочкой и отправляет его из вкладки
-- «Избранное». Хранится только ссылка на анимацию KLIPY (зашифрованной, как в сообщениях), сами файлы портал
-- не хранит. Подборка загруженных GIF («Мои GIF») убрана вместе с содержимым; GIF, уже отправленные в
-- переписку, остаются вложениями сообщений.
DROP TABLE chat_gifs;

CREATE TABLE chat_klipy_favorites (
    user_id    uuid        NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    slug       text        NOT NULL CHECK (length(slug) BETWEEN 1 AND 200),
    gif        bytea       NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, slug)
);
CREATE INDEX chat_klipy_favorites_user ON chat_klipy_favorites (user_id, created_at DESC);
