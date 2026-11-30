-- Робот исполнения, этап Р1 (ADR-0008): типы ресурсов, автоматическая выдача и отзыв доступа после
-- согласования владельцем, временный доступ, история выдачи. Принтеры для принт-сервера (П0).

-- ---------------------------------------------------------------- Робот

-- Системная роль «Робот»: явный список разрешений, людям не выдаётся. Суперадминистратором робот не бывает.
INSERT INTO roles (code, name, is_system) VALUES ('robot', 'Робот', true) ON CONFLICT (code) DO NOTHING;
INSERT INTO role_permissions (role_id, permission)
SELECT r.id, p FROM roles r CROSS JOIN unnest(ARRAY['directory.group.add_member', 'directory.group.remove_member']) AS p
 WHERE r.code = 'robot'
ON CONFLICT DO NOTHING;
-- Роль робота людям не выдаётся — и в обход API тоже.
CREATE FUNCTION user_roles_no_robot() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM roles WHERE id = NEW.role_id AND code = 'robot') THEN
        RAISE EXCEPTION 'роль «Робот» людям не выдаётся' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER user_roles_no_robot BEFORE INSERT OR UPDATE ON user_roles
    FOR EACH ROW EXECUTE FUNCTION user_roles_no_robot();

-- Операцию каталога запросил пользователь или робот (тогда `requested_by` пусто).
ALTER TABLE directory_operations ALTER COLUMN requested_by DROP NOT NULL;
ALTER TABLE directory_operations ADD COLUMN robot boolean NOT NULL DEFAULT false;
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_robot_check CHECK (robot = (requested_by IS NULL));

-- ---------------------------------------------------------------- Ресурсы

-- Типы: группа AD, принтер (группа PRN-…), папка или диск, программа, внешний (расширение), ручной.
-- «Прочее» с группой AD становится папкой (выдача той же группой — доступ не теряется), без группы —
-- «ручным»: его выдаёт человек по пункту чек-листа.
ALTER TABLE access_resources DROP CONSTRAINT access_resources_kind_check;
UPDATE access_resources SET kind = CASE WHEN group_dn IS NOT NULL THEN 'share' ELSE 'manual' END WHERE kind = 'other';
ALTER TABLE access_resources ADD CONSTRAINT access_resources_kind_check
    CHECK (kind IN ('ad_group', 'printer', 'share', 'application', 'external', 'manual'));
ALTER TABLE access_resources
    -- Для показа: путь папки (`\\сервер\папка`) или очередь принтера (`\\сервер\очередь`).
    ADD COLUMN path         text NULL CHECK (path IS NULL OR length(path) BETWEEN 1 AND 500),
    -- Программа: название в «Программах и компонентах» — по нему проверяется инвентаризация ПК.
    ADD COLUMN program      text NULL CHECK (program IS NULL OR length(program) BETWEEN 1 AND 300),
    -- Внешний ресурс: расширение (ADR-0005), которое получает вебхук «выдать/забрать доступ».
    ADD COLUMN extension_id uuid NULL REFERENCES extensions (id) ON DELETE SET NULL;
ALTER TABLE access_resources ADD CONSTRAINT access_resources_printer_check
    CHECK (kind <> 'printer' OR group_dn IS NOT NULL);
ALTER TABLE access_resources ADD CONSTRAINT access_resources_nogroup_check
    CHECK (kind NOT IN ('external', 'manual') OR group_dn IS NULL);

-- ---------------------------------------------------------------- Выдача

ALTER TABLE access_requests DROP CONSTRAINT access_requests_status_check;
ALTER TABLE access_requests ADD CONSTRAINT access_requests_status_check
    CHECK (status IN ('new', 'pending', 'approved', 'rejected', 'done', 'revoked'));
ALTER TABLE access_requests
    -- Временный доступ: когда робот заберёт его сам; за день до этого — уведомление.
    ADD COLUMN expires_at          timestamptz NULL,
    ADD COLUMN expiry_warned_at    timestamptz NULL,
    -- Шаг выдачи: выдать или забрать. `dispatched_at` пусто — шаг ждёт очереди робота, иначе — выполняется
    -- (операция каталога, вебхук расширения или пункт чек-листа).
    ADD COLUMN pending             text        NULL CHECK (pending IN ('grant', 'revoke')),
    ADD COLUMN dispatched_at       timestamptz NULL,
    -- Номер шага: ключ идемпотентности операции робота (`robot:<запрос>:<шаг>:<номер>`).
    ADD COLUMN step_seq            integer     NOT NULL DEFAULT 0,
    -- Последняя ошибка выдачи или отзыва.
    ADD COLUMN error               text        NULL,
    ADD COLUMN revoke_reason       text        NULL CHECK (revoke_reason IN ('employee', 'owner', 'admin', 'expired')),
    ADD COLUMN revoke_requested_by uuid        NULL REFERENCES users (id),
    ADD COLUMN revoke_comment      text        NULL,
    ADD COLUMN revoke_operation_id uuid        NULL REFERENCES directory_operations (id),
    ADD COLUMN revoked_at          timestamptz NULL,
    -- Ручной ресурс: пункт чек-листа текущего шага.
    ADD COLUMN item_id             uuid        NULL REFERENCES ticket_checklist_items (id) ON DELETE SET NULL,
    -- Внешний ресурс: токен ответа расширения (SHA-256 и зашифрованный — для повторной доставки).
    ADD COLUMN callback_hash       bytea       NULL CHECK (callback_hash IS NULL OR length(callback_hash) = 32),
    ADD COLUMN callback_secret     bytea       NULL,
    -- Токен ответа действует ограниченное время: без ответа шаг завершается ошибкой.
    ADD COLUMN callback_expires_at timestamptz NULL,
    -- Чем выдан доступ: тип ресурса, группа и расширение на момент выдачи. Отзыв идёт тем же путём,
    -- даже если ресурс потом изменили.
    ADD COLUMN granted_kind        text        NULL,
    ADD COLUMN granted_group_dn    text        NULL,
    ADD COLUMN granted_extension_id uuid       NULL REFERENCES extensions (id) ON DELETE SET NULL,
    -- Попытки отзыва по сроку (повтор — не чаще раза в час, не больше трёх).
    ADD COLUMN revoke_attempts     integer     NOT NULL DEFAULT 0;
-- Выданное раньше: путь выдачи — по текущему ресурсу.
UPDATE access_requests q SET granted_kind = r.kind, granted_group_dn = r.group_dn, granted_extension_id = r.extension_id
  FROM access_resources r WHERE r.id = q.resource_id AND q.status = 'done';
ALTER TABLE access_requests ADD CONSTRAINT access_requests_dispatch_check
    CHECK (dispatched_at IS NULL OR pending IS NOT NULL);
CREATE INDEX access_requests_queue ON access_requests (updated_at) WHERE pending IS NOT NULL AND dispatched_at IS NULL;
CREATE INDEX access_requests_expiry ON access_requests (expires_at) WHERE status = 'done' AND expires_at IS NOT NULL;
CREATE INDEX access_requests_revoke_op ON access_requests (revoke_operation_id) WHERE revoke_operation_id IS NOT NULL;
CREATE INDEX access_requests_item ON access_requests (item_id) WHERE item_id IS NOT NULL;
CREATE UNIQUE INDEX access_requests_callback ON access_requests (callback_hash) WHERE callback_hash IS NOT NULL;
CREATE INDEX access_requests_owned ON access_requests (resource_id) WHERE status IN ('done', 'revoked');

-- История выдачи: поставлено роботу, выдано, забрано, ошибка, предупреждение о сроке.
CREATE TABLE access_events (
    id           uuid        PRIMARY KEY DEFAULT uuid_v7(),
    request_id   uuid        NOT NULL REFERENCES access_requests (id) ON DELETE CASCADE,
    action       text        NOT NULL CHECK (action IN ('queued', 'grant', 'granted', 'revoke', 'revoked', 'failed',
                                                         'expiry_warning', 'expired')),
    -- Кто: пользователь, робот или никто (система, расширение).
    by_user      uuid        NULL REFERENCES users (id) ON DELETE SET NULL,
    robot        boolean     NOT NULL DEFAULT false,
    operation_id uuid        NULL REFERENCES directory_operations (id),
    details      jsonb       NOT NULL DEFAULT '{}',
    created_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX access_events_request ON access_events (request_id, created_at);
-- Лимит робота: шаги за последний час.
CREATE INDEX access_events_robot ON access_events (created_at) WHERE robot AND action IN ('grant', 'revoke');

-- ---------------------------------------------------------------- Чек-лист

ALTER TABLE ticket_checklist_items DROP CONSTRAINT ticket_checklist_items_action_check;
ALTER TABLE ticket_checklist_items ADD CONSTRAINT ticket_checklist_items_action_check
    CHECK (action IN ('directory.enable', 'directory.disable', 'directory.add_member', 'printers.room'));

-- «Новый сотрудник»: принтеры кабинета из «Оборудования» — пока нет принт-сервера.
UPDATE ticket_templates
   SET checklist = checklist || jsonb_build_array(jsonb_build_object(
           'title', CASE name WHEN 'New employee' THEN 'Connect the office printers'
                              WHEN '新员工' THEN '连接办公室打印机'
                              ELSE 'Подключить принтеры кабинета' END,
           'action', 'printers.room', 'is_required', false))
 WHERE name IN ('Новый сотрудник', 'New employee', '新员工')
   AND NOT checklist @> '[{"action": "printers.room"}]';

-- ---------------------------------------------------------------- Принтеры (П0)

-- Тип оборудования с особым смыслом: `printer` — принтеры для принт-сервера и чек-листа кабинета.
ALTER TABLE asset_types ADD COLUMN code text NULL;
CREATE UNIQUE INDEX asset_types_code ON asset_types (code) WHERE code IS NOT NULL;
UPDATE asset_types SET code = 'printer'
 WHERE id = (SELECT id FROM asset_types WHERE name IN ('Принтер / МФУ', 'Printer / MFP', '打印机 / 多功能一体机')
              ORDER BY created_at LIMIT 1);
-- Новые поля принтера: MAC-адрес, очередь на принт-сервере, группа AD.
UPDATE asset_types t
   SET fields = t.fields || (
       SELECT coalesce(jsonb_agg(f), '[]'::jsonb) FROM (
           SELECT jsonb_build_object('key', k, 'type', 'text', 'label',
                      CASE l WHEN 'en' THEN en WHEN 'zh' THEN zh ELSE ru END) AS f
             FROM (VALUES ('mac', 'MAC-адрес', 'MAC address', 'MAC 地址', 1),
                          ('queue', 'Очередь печати', 'Print queue', '打印队列', 2),
                          ('group_dn', 'Группа AD', 'AD group', 'AD 组', 3)) AS v(k, ru, en, zh, n)
                  CROSS JOIN (SELECT coalesce((SELECT value->>'default_locale' FROM settings WHERE key = 'locale'), 'ru') AS l) x
            WHERE NOT t.fields @> jsonb_build_array(jsonb_build_object('key', k))
            ORDER BY n) y)
 WHERE t.code = 'printer';
CREATE INDEX assets_room ON assets (lower(trim(room))) WHERE room IS NOT NULL;
