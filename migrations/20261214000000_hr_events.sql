-- Кадровые события из внешнего источника (ADR-0008, этап Р5): приём, увольнение и перевод — по API или из CSV.

-- Ключи кадровой системы: право только подавать события. В базе — хеш.
CREATE TABLE hr_keys (
    id                uuid        PRIMARY KEY DEFAULT uuid_v7(),
    name              text        NOT NULL,
    key_hash          bytea       NOT NULL UNIQUE,
    created_by        uuid        NOT NULL REFERENCES users (id),
    created_at        timestamptz NOT NULL DEFAULT now(),
    expires_at        timestamptz NOT NULL,
    revoked_at        timestamptz NULL,
    last_used_at      timestamptz NULL,
    -- Администраторам сообщили, что создатель ключа отключён.
    owner_alerted_at  timestamptz NULL,
    -- Ограничение частоты: начало минуты и число запросов в ней.
    window_started_at timestamptz NOT NULL DEFAULT now(),
    window_count      integer     NOT NULL DEFAULT 0
);

-- Табельный номер → сотрудник справочника. Связывает человек или выполненный приём, по ФИО не подбирается.
-- У сотрудника может быть несколько номеров (совместительство).
CREATE TABLE hr_employees (
    employee_id text        PRIMARY KEY,
    person_id   uuid        NOT NULL REFERENCES persons (id) ON DELETE CASCADE,
    linked_by   uuid        NULL REFERENCES users (id),
    linked_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX hr_employees_person ON hr_employees (person_id);

CREATE TABLE hr_events (
    id           uuid        PRIMARY KEY DEFAULT uuid_v7(),
    -- Ключ события в кадровой системе: повтор второй заявки не создаёт.
    event_id     text        NOT NULL UNIQUE,
    kind         text        NOT NULL CHECK (kind IN ('hire', 'dismissal', 'transfer')),
    employee_id  text        NOT NULL,
    -- Только нужное сценарию; у увольнения — ФИО и дата.
    data         jsonb       NOT NULL,
    -- Растёт с каждым изменением данных: заявка создаётся по той версии, которую проверили.
    revision     integer     NOT NULL DEFAULT 1,
    -- `new` — проверяется; `review` — нужен человек; `held` — сработала защита от лавины.
    status       text        NOT NULL DEFAULT 'new'
                             CHECK (status IN ('new', 'review', 'held', 'ticket', 'cancelled', 'dismissed')),
    -- Почему нужен человек.
    reason       text        NULL,
    -- Причину снимает подтверждение человека (тёзка, другая фамилия); иначе её нужно устранить.
    needs_confirm boolean    NOT NULL DEFAULT false,
    -- Кого касается событие; у приёма — новый сотрудник, когда его учётка создана.
    person_id    uuid        NULL REFERENCES persons (id) ON DELETE SET NULL,
    -- Руководитель, выбранный при разборе.
    manager_person_id uuid   NULL REFERENCES persons (id) ON DELETE SET NULL,
    -- Пришло после начала изменений в AD: данные или {"cancelled": true}. Ничего не откатывается.
    late         jsonb       NULL,
    source       text        NOT NULL CHECK (source IN ('api', 'csv')),
    key_id       uuid        NULL REFERENCES hr_keys (id),
    ticket_id    uuid        NULL REFERENCES tickets (id) ON DELETE SET NULL,
    -- Когда по событию создана заявка (или сработала защита от лавины): счёт за сутки.
    queued_at    timestamptz NULL,
    -- Какие причины разбора человек уже подтвердил.
    confirmed    text[]      NOT NULL DEFAULT '{}',
    -- Администратор пропустил через защиту от лавины.
    released_at  timestamptz NULL,
    -- Кто подавал и разбирал событие: шаги его заявки согласует кто-то другой.
    involved     uuid[]      NOT NULL DEFAULT '{}',
    received_at  timestamptz NOT NULL DEFAULT now(),
    updated_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX hr_events_received ON hr_events (received_at DESC);
CREATE INDEX hr_events_ticket ON hr_events (ticket_id);
CREATE INDEX hr_events_employee ON hr_events (employee_id);

-- Отмена пришла раньше события: когда придёт само событие, заявки не будет.
CREATE TABLE hr_cancellations (
    event_id    text        PRIMARY KEY,
    received_at timestamptz NOT NULL DEFAULT now()
);

ALTER TABLE scenario_runs DROP CONSTRAINT scenario_runs_source_check;
ALTER TABLE scenario_runs ADD CONSTRAINT scenario_runs_source_check
    CHECK (source IN ('manual', 'template', 'form', 'rule', 'trigger', 'hr'));
