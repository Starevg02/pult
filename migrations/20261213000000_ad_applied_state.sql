-- Состояние учётки, которое портал применил к пользователю и сотруднику (вход, архив справочника). Синхронизация
-- сравнивает с ним: `is_enabled` раньше неё меняют операции «Отключить» и «Включить» и чтение карточки.
ALTER TABLE ad_accounts ADD COLUMN applied_active boolean NOT NULL DEFAULT false;

-- Заполненная база: как есть, никого не отправляем в архив. Исключение — включённая учётка, у которой остались следы
-- отключения: их вернёт ближайшая полная синхронизация. Архив, куда отправил человек, не тронут.
UPDATE ad_accounts a
   SET applied_active = true
 WHERE a.is_enabled AND NOT a.is_missing
   AND NOT EXISTS (SELECT 1 FROM users u WHERE u.ad_account_id = a.id AND NOT u.is_active)
   AND NOT EXISTS (SELECT 1 FROM persons p
                    WHERE p.ad_account_id = a.id AND p.is_archived AND p.archived_reason = 'ad_disabled');
