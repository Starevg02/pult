-- ADR-0007, этап 2: создание учётки AD (`user.create`), согласование, профили учётки, пункт чек-листа.

ALTER TABLE directory_operations DROP CONSTRAINT directory_operations_kind_check;
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_kind_check
    CHECK (kind IN ('group.add_member', 'group.remove_member', 'user.unlock', 'user.enable', 'user.disable',
                    'user.reset_password', 'user.update', 'user.set_flags', 'user.create'));

-- `approval` — ждёт согласования (только `user.create`).
ALTER TABLE directory_operations DROP CONSTRAINT directory_operations_status_check;
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_status_check
    CHECK (status IN ('approval', 'queued', 'running', 'done', 'failed'));

-- У создания учётки до записи нет: связь появляется после успеха.
ALTER TABLE directory_operations ALTER COLUMN account_id DROP NOT NULL;
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_account_check
    CHECK (kind = 'user.create' OR account_id IS NOT NULL);

-- Что создать: `{"create": {…}}`.
ALTER TABLE directory_operations DROP CONSTRAINT directory_operations_params_check;
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_params_check
    CHECK ((kind IN ('user.update', 'user.set_flags', 'user.create')) = (params IS NOT NULL));

ALTER TABLE directory_operations
    -- DN новой учётки: запоминается до записи в AD — повтор продолжает с ним, дубля нет.
    ADD COLUMN created_dn       text        NULL,
    -- Для кого создаём (кнопка в карточке сотрудника): после создания учётка связывается с ним.
    ADD COLUMN for_person_id    uuid        NULL REFERENCES persons (id) ON DELETE SET NULL,
    -- Согласование: пусто — не требовалось.
    ADD COLUMN approval         text        NULL CHECK (approval IN ('pending', 'approved', 'rejected')),
    ADD COLUMN decided_by       uuid        NULL REFERENCES users (id),
    ADD COLUMN decided_at       timestamptz NULL,
    ADD COLUMN decision_comment text        NULL,
    -- Номер повтора: ключ фоновой задачи (`directory:<операция>:<номер>`).
    ADD COLUMN attempt          integer     NOT NULL DEFAULT 0,
    -- objectGUID созданной учётки: пишется сразу после add. Повтор продолжает только с этой учёткой.
    ADD COLUMN created_guid     text        NULL,
    -- Временный пароль создания (зашифрован): задаётся до записи, при повторе тот же; показывается
    -- (переходит в `secret`) только после успеха.
    ADD COLUMN create_secret    bytea       NULL,
    -- Пароль этой операцией уже задан в AD: повтор его не меняет.
    ADD COLUMN password_set     boolean     NOT NULL DEFAULT false;
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_approval_kind_check
    CHECK (approval IS NULL OR kind = 'user.create');
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_waiting_check
    CHECK ((status = 'approval') = (approval IS NOT DISTINCT FROM 'pending'));
CREATE INDEX directory_operations_approval ON directory_operations (created_at) WHERE status = 'approval';
CREATE INDEX directory_operations_person ON directory_operations (for_person_id) WHERE for_person_id IS NOT NULL;
-- Две выполняемые операции не займут один DN или логин: вторая подберёт другие имена.
CREATE UNIQUE INDEX directory_operations_created_dn ON directory_operations (lower(created_dn))
    WHERE created_dn IS NOT NULL AND status IN ('queued', 'running');
CREATE UNIQUE INDEX directory_operations_created_login ON directory_operations (lower(params #>> '{create,login}'))
    WHERE kind = 'user.create' AND created_dn IS NOT NULL AND status IN ('queued', 'running');
-- Для одного сотрудника — одно незавершённое создание учётки.
CREATE UNIQUE INDEX directory_operations_person_active ON directory_operations (for_person_id)
    WHERE kind = 'user.create' AND for_person_id IS NOT NULL AND status IN ('approval', 'queued', 'running');

-- Профили учётки: подразделение / должность → OU, группы, атрибуты, суффикс UPN.
CREATE TABLE directory_profiles (
    id            uuid        PRIMARY KEY DEFAULT uuid_v7(),
    name          text        NOT NULL CHECK (length(name) BETWEEN 1 AND 200),
    department_id uuid        NULL REFERENCES departments (id) ON DELETE SET NULL,
    position_id   uuid        NULL REFERENCES positions (id) ON DELETE SET NULL,
    ou            text        NOT NULL DEFAULT '',
    groups        text[]      NOT NULL DEFAULT '{}',
    attributes    jsonb       NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(attributes) = 'object'),
    upn_suffix    text        NOT NULL DEFAULT '',
    is_active     boolean     NOT NULL DEFAULT true,
    sort          integer     NOT NULL DEFAULT 0,
    created_at    timestamptz NOT NULL DEFAULT now(),
    updated_at    timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX directory_profiles_name ON directory_profiles (lower(name));
CREATE TRIGGER directory_profiles_touch BEFORE UPDATE ON directory_profiles
    FOR EACH ROW EXECUTE FUNCTION touch_updated_at();

-- Чек-лист: «Создать учётку AD» — открывает форму создания; выполняется, когда учётка создана.
ALTER TABLE ticket_checklist_items DROP CONSTRAINT ticket_checklist_items_action_check;
ALTER TABLE ticket_checklist_items ADD CONSTRAINT ticket_checklist_items_action_check
    CHECK (action IN ('directory.enable', 'directory.disable', 'directory.add_member', 'printers.room',
                      'directory.create_user'));

-- «Новый сотрудник»: создание учётки — первым пунктом.
UPDATE ticket_templates
   SET checklist = jsonb_build_array(jsonb_build_object(
           'title', CASE name WHEN 'New employee' THEN 'Create the AD account'
                              WHEN '新员工' THEN '创建 AD 账户'
                              ELSE 'Создать учётку AD' END,
           'action', 'directory.create_user', 'is_required', true)) || checklist
 WHERE name IN ('Новый сотрудник', 'New employee', '新员工')
   AND NOT checklist @> '[{"action": "directory.create_user"}]';

-- Старый пункт «Учётная запись в AD» (включить существующую учётку) в «Новом сотруднике» заменён созданием.
-- Убирается только из стандартных шаблонов и только пункт с этим действием.
UPDATE ticket_templates t SET checklist = (
    SELECT coalesce(jsonb_agg(i ORDER BY n), '[]'::jsonb)
      FROM jsonb_array_elements(t.checklist) WITH ORDINALITY AS x(i, n)
     WHERE i->>'action' IS DISTINCT FROM 'directory.enable')
 WHERE t.name IN ('Новый сотрудник', 'New employee', '新员工')
   AND t.checklist @> '[{"action": "directory.enable"}]';
