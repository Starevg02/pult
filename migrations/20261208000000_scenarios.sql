-- Робот исполнения, этап Р2 (ADR-0008): сценарии «сценарий → шаги». Сценарий — фиксированный набор шагов без
-- кода; запуск закрепляет версию шагов. Каждый шаг — своя задача очереди со своим ключом идемпотентности.

-- ---------------------------------------------------------------- Сценарии и версии

CREATE TABLE scenarios (
    id          uuid        PRIMARY KEY DEFAULT uuid_v7(),
    name        text        NOT NULL CHECK (length(trim(name)) BETWEEN 1 AND 200),
    description text        NOT NULL DEFAULT '' CHECK (length(description) <= 2000),
    -- Категория каталога услуг: поля её формы — источники параметров шагов (типы проверяются при сохранении).
    category_id uuid        NULL REFERENCES ticket_categories (id) ON DELETE SET NULL,
    is_active   boolean     NOT NULL DEFAULT true,
    -- Текущая версия шагов: новые запуски берут её, начатые доходят по своей.
    version     integer     NOT NULL DEFAULT 1 CHECK (version >= 1),
    created_at  timestamptz NOT NULL DEFAULT now(),
    updated_at  timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX scenarios_name ON scenarios (lower(trim(name)));
CREATE TRIGGER scenarios_touch BEFORE UPDATE ON scenarios FOR EACH ROW EXECUTE FUNCTION touch_updated_at();

-- Версия шагов неизменна. Автор версии — от его имени (в пределах его прав) робот выполняет автозапуски.
CREATE TABLE scenario_versions (
    scenario_id uuid        NOT NULL REFERENCES scenarios (id) ON DELETE CASCADE,
    version     integer     NOT NULL,
    steps       jsonb       NOT NULL CHECK (jsonb_typeof(steps) = 'array'),
    created_by  uuid        NULL REFERENCES users (id),
    created_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (scenario_id, version)
);

-- ---------------------------------------------------------------- Запуски

CREATE TABLE scenario_runs (
    id           uuid        PRIMARY KEY DEFAULT uuid_v7(),
    scenario_id  uuid        NOT NULL,
    version      integer     NOT NULL,
    ticket_id    uuid        NOT NULL REFERENCES tickets (id) ON DELETE CASCADE,
    status       text        NOT NULL DEFAULT 'running'
                             CHECK (status IN ('running', 'waiting', 'stopped', 'failed', 'done', 'cancelled')),
    -- Откуда запущен: вручную, шаблоном заявки, формой каталога услуг, правилом автоматизации.
    source       text        NOT NULL CHECK (source IN ('manual', 'template', 'form', 'rule')),
    started_by   uuid        NULL REFERENCES users (id),
    -- От чьего имени действует робот: запустивший вручную, автор версии (автозапуск) или нажавший «Продолжить».
    acting_user  uuid        NOT NULL REFERENCES users (id),
    current_step integer     NOT NULL DEFAULT 0,
    error        text        NULL,
    created_at   timestamptz NOT NULL DEFAULT now(),
    updated_at   timestamptz NOT NULL DEFAULT now(),
    finished_at  timestamptz NULL,
    FOREIGN KEY (scenario_id, version) REFERENCES scenario_versions (scenario_id, version)
);
CREATE INDEX scenario_runs_ticket ON scenario_runs (ticket_id, created_at);
-- Один незавершённый запуск сценария на заявку.
CREATE UNIQUE INDEX scenario_runs_active ON scenario_runs (ticket_id, scenario_id)
    WHERE status IN ('running', 'waiting', 'stopped');
CREATE TRIGGER scenario_runs_touch BEFORE UPDATE ON scenario_runs FOR EACH ROW EXECUTE FUNCTION touch_updated_at();

CREATE TABLE scenario_run_steps (
    id                uuid        PRIMARY KEY DEFAULT uuid_v7(),
    run_id            uuid        NOT NULL REFERENCES scenario_runs (id) ON DELETE CASCADE,
    position          integer     NOT NULL CHECK (position >= 1),
    kind              text        NOT NULL,
    title             text        NOT NULL,
    params            jsonb       NOT NULL DEFAULT '{}',
    status            text        NOT NULL DEFAULT 'pending'
                                  CHECK (status IN ('pending', 'queued', 'running', 'waiting', 'done', 'failed',
                                                    'skipped', 'cancelled')),
    -- Попытка: «Продолжить» после ошибки — следующая; задача шага несёт номер попытки (`scenario-step:<шаг>:<n>`).
    attempt           integer     NOT NULL DEFAULT 0,
    idempotency_key   text        NULL UNIQUE,
    -- Связи: операции каталога, запросы доступа, пункт чек-листа.
    operation_ids     uuid[]      NOT NULL DEFAULT '{}',
    checklist_item_id uuid        NULL REFERENCES ticket_checklist_items (id) ON DELETE SET NULL,
    -- Согласование шага (`approval`) или массового шага: кто согласует и решение.
    approval          text        NULL CHECK (approval IN ('pending', 'approved', 'rejected')),
    approver_kind     text        NULL CHECK (approver_kind IN ('manager', 'resource_owner', 'engineer', 'mass')),
    approver_person   uuid        NULL REFERENCES persons (id),
    -- Кто не может согласовать шаг: заявитель, запустивший, тот, от чьего имени действует робот, и сами сотрудники,
    -- которых касаются шаги запуска (без самосогласования).
    approval_excluded uuid[]      NOT NULL DEFAULT '{}',
    decided_by        uuid        NULL REFERENCES users (id),
    decided_at        timestamptz NULL,
    decision_comment  text        NULL,
    -- Ожидание даты.
    wait_until        timestamptz NULL,
    result            jsonb       NULL,
    error             text        NULL,
    started_at        timestamptz NULL,
    finished_at       timestamptz NULL,
    UNIQUE (run_id, position)
);
CREATE INDEX scenario_run_steps_queued ON scenario_run_steps (status) WHERE status IN ('queued', 'waiting');
CREATE INDEX scenario_run_steps_item ON scenario_run_steps (checklist_item_id) WHERE checklist_item_id IS NOT NULL;
CREATE INDEX scenario_run_steps_approval ON scenario_run_steps (approver_person) WHERE approval = 'pending';

-- ---------------------------------------------------------------- Связи с заявками, каталогом и выдачей

ALTER TABLE ticket_templates ADD COLUMN scenario_id uuid NULL REFERENCES scenarios (id) ON DELETE SET NULL;
ALTER TABLE ticket_categories ADD COLUMN scenario_id uuid NULL REFERENCES scenarios (id) ON DELETE SET NULL;

-- Операция робота от имени человека: права — пересечение роли «Робот» и прав этого человека.
ALTER TABLE directory_operations ADD COLUMN on_behalf_of uuid NULL REFERENCES users (id);
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_on_behalf_check
    CHECK (on_behalf_of IS NULL OR robot);
-- Операции шага сценария ищутся по префиксу ключа `robot:scn:<шаг>:`.
CREATE INDEX directory_operations_robot_key ON directory_operations (idempotency_key text_pattern_ops) WHERE robot;

-- Запросы доступа шага сценария: у заявки их может быть несколько (запрос из формы «Запрос доступа» — один).
ALTER TABLE access_requests DROP CONSTRAINT access_requests_ticket_id_key;
ALTER TABLE access_requests
    ADD COLUMN scenario_step_id uuid NULL REFERENCES scenario_run_steps (id),
    ADD COLUMN revoke_step_id   uuid NULL REFERENCES scenario_run_steps (id),
    ADD COLUMN on_behalf_of     uuid NULL REFERENCES users (id);
CREATE UNIQUE INDEX access_requests_ticket ON access_requests (ticket_id) WHERE scenario_step_id IS NULL;
CREATE INDEX access_requests_scenario_step ON access_requests (scenario_step_id) WHERE scenario_step_id IS NOT NULL;
CREATE INDEX access_requests_revoke_step ON access_requests (revoke_step_id) WHERE revoke_step_id IS NOT NULL;
ALTER TABLE access_requests DROP CONSTRAINT access_requests_revoke_reason_check;
ALTER TABLE access_requests ADD CONSTRAINT access_requests_revoke_reason_check
    CHECK (revoke_reason IN ('employee', 'owner', 'admin', 'expired', 'scenario'));
