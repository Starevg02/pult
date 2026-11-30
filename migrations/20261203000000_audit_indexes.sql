-- Индексы по итогам аудита 30.11.2026: ночная уборка и списки не должны читать таблицы целиком.

-- Уборка очереди задач (`pult_jobs::prune`): завершённые и упавшие — по времени.
CREATE INDEX IF NOT EXISTS jobs_finished ON jobs (updated_at) WHERE status IN ('done', 'failed');

-- Уборка прочитанных уведомлений и ссылок из писем (`retention`).
CREATE INDEX IF NOT EXISTS notifications_read ON notifications (read_at) WHERE read_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS ticket_tokens_created ON ticket_tokens (created_at);

-- Вложения чата по чату (панель «Файлы»), файлы по содержимому (уборка и повторное использование копий).
CREATE INDEX IF NOT EXISTS chat_files_chat ON chat_files (chat_id, message_id);
CREATE INDEX IF NOT EXISTS files_sha256 ON files (sha256);
