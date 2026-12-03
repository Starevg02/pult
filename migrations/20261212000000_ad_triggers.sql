-- Робот исполнения, этап Р4 (ADR-0008): триггеры по событиям синхронизации AD и сверка доступа.

-- ---------------------------------------------------------------- Учётки: что нужно триггерам

ALTER TABLE ad_accounts
    ADD COLUMN account_expires_at timestamptz NULL,
    ADD COLUMN ad_created_at      timestamptz NULL,
    -- adminCount = 1: привилегированная.
    ADD COLUMN is_protected       boolean     NOT NULL DEFAULT false,
    -- Когда синхронизация прочитала срок, вход и защиту; пусто — ещё не читала.
    ADD COLUMN facts_at           timestamptz NULL,
    -- Когда учётку включили (видела синхронизация или сделал Pult).
    ADD COLUMN enabled_at         timestamptz NULL,
    -- Когда отключение заметили; пусто — включена или отключена раньше, чем Pult стал это запоминать.
    ADD COLUMN disabled_at        timestamptz NULL,
    -- Когда синхронизация последний раз видела учётку включённой.
    ADD COLUMN enabled_seen_at    timestamptz NULL;
-- Новые атрибуты прочитает ближайшая синхронизация: она будет полной.
UPDATE ad_domains SET sync_state = '{}';

-- ---------------------------------------------------------------- События

-- Триггер включён и точка отсчёта снята: факты, которые были до неё, — история, а не события.
CREATE TABLE ad_trigger_state (
    kind        text        PRIMARY KEY CHECK (kind IN ('expired', 'inactive', 'disabled', 'missing')),
    -- Условия триггера (порог дней): сменились — точка отсчёта снимается заново.
    params      jsonb       NOT NULL DEFAULT '{}',
    baseline_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE ad_trigger_events (
    id          uuid        PRIMARY KEY DEFAULT uuid_v7(),
    -- `missing` — учётка пропала из выборки синхронизации: только отчёт.
    kind        text        NOT NULL CHECK (kind IN ('expired', 'inactive', 'disabled', 'missing')),
    account_id  uuid        NOT NULL REFERENCES ad_accounts (id) ON DELETE CASCADE,
    -- `baseline` — было до включения; `new` — заявка создаётся; `held` — сработала защита от лавины.
    status      text        NOT NULL CHECK (status IN ('baseline', 'new', 'report', 'held', 'ticket', 'dismissed')),
    -- С какого времени факт: срок учётки, последний вход, отключение; пусто — неизвестно.
    since       timestamptz NULL,
    ticket_id   uuid        NULL REFERENCES tickets (id) ON DELETE SET NULL,
    -- Почему вместо заявки — отчёт.
    error       text        NULL,
    detected_at timestamptz NOT NULL DEFAULT now(),
    decided_by  uuid        NULL REFERENCES users (id),
    decided_at  timestamptz NULL,
    -- Факта больше нет: появится снова — новое событие.
    gone_at     timestamptz NULL
);
-- Один факт — одно событие.
CREATE UNIQUE INDEX ad_trigger_events_open ON ad_trigger_events (kind, account_id) WHERE gone_at IS NULL;
CREATE INDEX ad_trigger_events_recent ON ad_trigger_events (detected_at DESC);

ALTER TABLE scenario_runs DROP CONSTRAINT scenario_runs_source_check;
ALTER TABLE scenario_runs ADD CONSTRAINT scenario_runs_source_check
    CHECK (source IN ('manual', 'template', 'form', 'rule', 'trigger'));

-- ---------------------------------------------------------------- Сверка доступа

-- «Доступ есть в AD, но не выдан через Pult»: последняя проверка группы ресурса.
CREATE TABLE access_reconciliations (
    resource_id  uuid        PRIMARY KEY REFERENCES access_resources (id) ON DELETE CASCADE,
    -- `unchecked` — группу не удалось прочитать: список ниже — с прошлой удачной проверки.
    status       text        NOT NULL CHECK (status IN ('ok', 'unchecked')),
    reason       text        NULL,
    group_dn     text        NOT NULL,
    attempt_at   timestamptz NOT NULL DEFAULT now(),
    checked_at   timestamptz NULL,
    -- Участники, которых нет среди учёток (вложенные группы, компьютеры, контакты): их состав не раскрывается.
    others       integer     NOT NULL DEFAULT 0,
    other_names  text[]      NOT NULL DEFAULT '{}',
    -- О каком наборе расхождений владелец уже знает.
    notified_key text        NULL
);

CREATE TABLE access_reconciliation_items (
    resource_id   uuid        NOT NULL REFERENCES access_reconciliations (resource_id) ON DELETE CASCADE,
    account_id    uuid        NOT NULL REFERENCES ad_accounts (id) ON DELETE CASCADE,
    first_seen_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (resource_id, account_id)
);

-- ---------------------------------------------------------------- Типовые сценарии триггеров (выключены)

ALTER TABLE scenarios DROP CONSTRAINT scenarios_code_check;
ALTER TABLE scenarios ADD CONSTRAINT scenarios_code_check
    CHECK (code IN ('onboarding', 'offboarding', 'transfer', 'temporary', 'access_cleanup', 'account_disable'));

CREATE OR REPLACE FUNCTION pg_temp.t(ru text, en text, zh text) RETURNS text LANGUAGE sql STABLE AS $$
    SELECT CASE coalesce((SELECT value->>'default_locale' FROM settings WHERE key = 'locale'), 'ru')
           WHEN 'en' THEN en WHEN 'zh' THEN zh ELSE ru END
$$;

-- Форма сценария — поле «Сотрудник»; категория выключена и в каталоге услуг не видна: заявку создаёт триггер.
CREATE OR REPLACE FUNCTION pg_temp.trigger_scenario(p_code text, p_name text, p_description text, p_category text,
                                                    p_sort integer, p_text text, p_steps jsonb)
RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    s uuid;
    c uuid;
    n text := p_name;
BEGIN
    IF EXISTS (SELECT 1 FROM scenarios WHERE lower(trim(name)) = lower(trim(n))) THEN
        n := n || ' (Pult)';
    END IF;
    INSERT INTO scenarios (code, name, description, is_active) VALUES (p_code, n, p_description, false)
        RETURNING id INTO s;
    INSERT INTO scenario_versions (scenario_id, version, steps, created_by) VALUES (s, 1,
        jsonb_build_array(jsonb_build_object(
            'kind', 'approval', 'title', pg_temp.t('Согласование второго инженера', 'Second engineer approval', '第二位工程师审批'),
            'params', jsonb_build_object('approver', jsonb_build_object('from', 'const', 'value', 'engineer'),
                                         'text', jsonb_build_object('from', 'const', 'value', p_text))))
        || p_steps
        || jsonb_build_array(
            jsonb_build_object('kind', 'access.revoke', 'title', pg_temp.t('Забрать доступ, выданный через Pult', 'Revoke access granted via Pult', '收回通过 Pult 授予的访问权限'),
                'params', jsonb_build_object('person', jsonb_build_object('from', 'field', 'key', 'who'),
                                             'all', jsonb_build_object('from', 'const', 'value', true))),
            jsonb_build_object('kind', 'resolve', 'title', pg_temp.t('Решить заявку', 'Resolve the ticket', '解决工单'), 'params', jsonb_build_object())),
        NULL);
    INSERT INTO ticket_categories (name, description, kind, form_schema, is_active, sort, scenario_id)
        VALUES (p_name, p_category, 'request',
                jsonb_build_array(jsonb_build_object('key', 'who', 'label', pg_temp.t('Сотрудник', 'Employee', '员工'),
                                                     'type', 'person', 'required', true, 'options', jsonb_build_array())),
                false, p_sort, s)
        RETURNING id INTO c;
    UPDATE scenarios SET category_id = c WHERE id = s;
END $$;

SELECT pg_temp.trigger_scenario(
    'access_cleanup',
    pg_temp.t('Отключён в AD: забрать доступ', 'Disabled in AD: revoke access', '已在 AD 中停用：收回访问权限'),
    pg_temp.t('Сценарий триггера: согласование инженером, затем робот забирает всё, что выдано сотруднику через Pult.', 'Trigger scenario: approval by an engineer, then the robot revokes everything granted to the employee via Pult.', '触发器场景：工程师审批后，机器人收回通过 Pult 授予该员工的所有访问权限。'),
    pg_temp.t('Учётку отключили в AD, а доступ остался.', 'The account was disabled in AD but access remains.', '账户已在 AD 中停用，但访问权限仍然存在。'),
    150,
    pg_temp.t('Забрать весь доступ: {{field.who}}.', 'Revoke all access: {{field.who}}.', '收回所有访问权限：{{field.who}}。'),
    '[]');

SELECT pg_temp.trigger_scenario(
    'account_disable',
    pg_temp.t('Учётка не используется: отключить', 'Unused account: disable', '未使用的账户：停用'),
    pg_temp.t('Сценарий триггера: согласование инженером, затем робот отключает учётку и забирает доступ.', 'Trigger scenario: approval by an engineer, then the robot disables the account and revokes access.', '触发器场景：工程师审批后，机器人停用账户并收回访问权限。'),
    pg_temp.t('Учётка истекла или давно не используется.', 'The account has expired or has not been used for a long time.', '账户已过期或长期未使用。'),
    160,
    pg_temp.t('Отключить учётку и забрать доступ: {{field.who}}.', 'Disable the account and revoke access: {{field.who}}.', '停用账户并收回访问权限：{{field.who}}。'),
    jsonb_build_array(jsonb_build_object('kind', 'ad.disable', 'title', pg_temp.t('Отключить учётку', 'Disable the account', '停用账户'),
        'params', jsonb_build_object('person', jsonb_build_object('from', 'field', 'key', 'who')))));
