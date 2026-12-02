-- Робот исполнения, этап Р3 (ADR-0008): типовые сценарии — приём, увольнение, перевод, временный сотрудник или
-- подрядчик. Поставляются выключенными вместе со своими категориями каталога услуг (тоже выключены): администратор
-- проверяет шаги, сохраняет сценарий (версия получает автора — от его имени идут автозапуски) и включает оба.
-- Тексты — на языке установки; на новой установке их переводит мастер (starter.rs).

-- Типовой сценарий: код поставки. Копия и свой сценарий — без кода.
ALTER TABLE scenarios ADD COLUMN code text NULL UNIQUE CHECK (code IN ('onboarding', 'offboarding', 'transfer', 'temporary'));

-- Условие шага: ключ поля формы — шаг выполняется, только если поле заполнено (иначе пропускается).
ALTER TABLE scenario_run_steps ADD COLUMN run_if text NULL;

CREATE FUNCTION pg_temp.t(ru text, en text, zh text) RETURNS text LANGUAGE sql STABLE AS $$
    SELECT CASE coalesce((SELECT value->>'default_locale' FROM settings WHERE key = 'locale'), 'ru')
           WHEN 'en' THEN en WHEN 'zh' THEN zh ELSE ru END
$$;

-- Сценарий с категорией: занятое название получает пометку «(Pult)».
CREATE FUNCTION pg_temp.typical(p_code text, p_name text, p_description text, p_category text, p_sort integer,
                                p_form jsonb, p_steps jsonb) RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    s uuid;
    c uuid;
    n text := p_name;
BEGIN
    IF EXISTS (SELECT 1 FROM scenarios WHERE code = p_code) THEN
        RETURN;
    END IF;
    IF EXISTS (SELECT 1 FROM scenarios WHERE lower(trim(name)) = lower(trim(n))) THEN
        n := n || ' (Pult)';
    END IF;
    INSERT INTO scenarios (code, name, description, is_active) VALUES (p_code, n, p_description, false)
        RETURNING id INTO s;
    INSERT INTO scenario_versions (scenario_id, version, steps, created_by) VALUES (s, 1, p_steps, NULL);
    INSERT INTO ticket_categories (name, description, kind, form_schema, is_active, sort, scenario_id)
        VALUES (p_name, p_category, 'request', p_form, false, p_sort, s)
        RETURNING id INTO c;
    UPDATE scenarios SET category_id = c WHERE id = s;
END $$;

-- onboarding
SELECT pg_temp.typical(
    'onboarding',
    pg_temp.t('Приём сотрудника', 'Employee onboarding', '员工入职'),
    pg_temp.t('Типовой сценарий: согласование руководителем и инженером, учётка AD накануне выхода, карточка, срок (для временного), принтеры кабинета, рабочее место.', 'Shipped scenario: approval by the manager and an engineer, the AD account the day before the start, the account card, expiry (if temporary), room printers, workplace.', '预置场景：主管和工程师审批，入职前一天创建 AD 账户，账户信息，有效期（临时员工），办公室打印机，工位。'),
    pg_temp.t('Новый сотрудник: учётка AD, доступ, рабочее место.', 'New employee: AD account, access, workplace.', '新员工：AD 账户、访问权限、工位。'),
    110,
    jsonb_build_array(
        jsonb_build_object('key', 'last_name', 'label', pg_temp.t('Фамилия', 'Last name', '姓'), 'type', 'text', 'required', true, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'first_name', 'label', pg_temp.t('Имя', 'First name', '名'), 'type', 'text', 'required', true, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'middle_name', 'label', pg_temp.t('Отчество', 'Middle name', '父称'), 'type', 'text', 'required', false, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'profile', 'label', pg_temp.t('Подразделение (профиль учётки)', 'Department (account profile)', '部门（账户配置文件）'), 'type', 'text', 'required', true, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'position', 'label', pg_temp.t('Должность', 'Position', '职位'), 'type', 'text', 'required', true, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'room', 'label', pg_temp.t('Кабинет', 'Room', '房间'), 'type', 'text', 'required', false, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'manager', 'label', pg_temp.t('Руководитель', 'Manager', '主管'), 'type', 'person', 'required', true, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'start', 'label', pg_temp.t('Дата выхода', 'Start date', '入职日期'), 'type', 'date', 'required', true, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'end', 'label', pg_temp.t('Последний рабочий день (если работает временно)', 'Last working day (if temporary)', '最后工作日（如为临时）'), 'type', 'date', 'required', false, 'options', jsonb_build_array())),
    jsonb_build_array(
        jsonb_build_object('kind', 'approval', 'title', pg_temp.t('Согласование руководителя', 'Manager approval', '主管审批'), 'params', jsonb_build_object('approver', jsonb_build_object('from', 'const', 'value', 'manager'), 'manager', jsonb_build_object('from', 'field', 'key', 'manager'), 'text', jsonb_build_object('from', 'const', 'value', pg_temp.t('Приём: {{field.last_name}} {{field.first_name}}, {{field.position}}, профиль «{{field.profile}}», кабинет {{field.room}}, выход {{field.start}}.', 'Onboarding: {{field.last_name}} {{field.first_name}}, {{field.position}}, profile “{{field.profile}}”, room {{field.room}}, starts {{field.start}}.', '入职：{{field.last_name}} {{field.first_name}}，{{field.position}}，配置文件“{{field.profile}}”，办公室 {{field.room}}，入职日期 {{field.start}}。')))),
        jsonb_build_object('kind', 'approval', 'title', pg_temp.t('Согласование второго инженера', 'Second engineer approval', '第二位工程师审批'), 'params', jsonb_build_object('approver', jsonb_build_object('from', 'const', 'value', 'engineer'), 'text', jsonb_build_object('from', 'const', 'value', pg_temp.t('Приём: {{field.last_name}} {{field.first_name}}, {{field.position}}, профиль «{{field.profile}}», кабинет {{field.room}}, выход {{field.start}}.', 'Onboarding: {{field.last_name}} {{field.first_name}}, {{field.position}}, profile “{{field.profile}}”, room {{field.room}}, starts {{field.start}}.', '入职：{{field.last_name}} {{field.first_name}}，{{field.position}}，配置文件“{{field.profile}}”，办公室 {{field.room}}，入职日期 {{field.start}}。')))),
        jsonb_build_object('kind', 'wait_date', 'title', pg_temp.t('Дождаться дня перед выходом', 'Wait for the day before the start', '等待入职前一天'), 'params', jsonb_build_object('date', jsonb_build_object('from', 'field', 'key', 'start'), 'offset_days', jsonb_build_object('from', 'const', 'value', -1))),
        jsonb_build_object('kind', 'ad.create_user', 'title', pg_temp.t('Создать учётку AD', 'Create the AD account', '创建 AD 账户'), 'params', jsonb_build_object('last_name', jsonb_build_object('from', 'field', 'key', 'last_name'), 'first_name', jsonb_build_object('from', 'field', 'key', 'first_name'), 'middle_name', jsonb_build_object('from', 'field', 'key', 'middle_name'), 'profile', jsonb_build_object('from', 'field', 'key', 'profile'))),
        jsonb_build_object('kind', 'ad.update', 'title', pg_temp.t('Заполнить карточку в AD', 'Fill in the AD account card', '填写 AD 账户信息'), 'params', jsonb_build_object('person', jsonb_build_object('from', 'ticket', 'key', 'new_account'), 'profile', jsonb_build_object('from', 'field', 'key', 'profile'), 'position', jsonb_build_object('from', 'field', 'key', 'position'), 'office', jsonb_build_object('from', 'field', 'key', 'room'), 'manager', jsonb_build_object('from', 'field', 'key', 'manager'))),
        jsonb_build_object('kind', 'ad.account_expires', 'title', pg_temp.t('Срок действия учётки', 'Account expiry', '账户有效期'), 'params', jsonb_build_object('person', jsonb_build_object('from', 'ticket', 'key', 'new_account'), 'date', jsonb_build_object('from', 'field', 'key', 'end'), 'offset_days', jsonb_build_object('from', 'const', 'value', 1)), 'when', 'end'),
        jsonb_build_object('kind', 'access.room_printers', 'title', pg_temp.t('Принтеры кабинета', 'Room printers', '办公室打印机'), 'params', jsonb_build_object('person', jsonb_build_object('from', 'ticket', 'key', 'new_account'), 'room', jsonb_build_object('from', 'field', 'key', 'room')), 'when', 'room'),
        jsonb_build_object('kind', 'checklist', 'title', pg_temp.t('Выдать ПК и временный пароль', 'Hand over the PC and temporary password', '交付电脑和临时密码'), 'params', jsonb_build_object('title', jsonb_build_object('from', 'const', 'value', pg_temp.t('Выдать ПК и временный пароль', 'Hand over the PC and temporary password', '交付电脑和临时密码')), 'password', jsonb_build_object('from', 'const', 'value', true))),
        jsonb_build_object('kind', 'checklist', 'title', pg_temp.t('Рабочее место: ПК, монитор, телефон', 'Workstation: PC, monitor, phone', '工位：电脑、显示器、电话'), 'params', jsonb_build_object('title', jsonb_build_object('from', 'const', 'value', pg_temp.t('Рабочее место: ПК, монитор, телефон', 'Workstation: PC, monitor, phone', '工位：电脑、显示器、电话')))),
        jsonb_build_object('kind', 'notify', 'title', pg_temp.t('Сообщить заявителю', 'Notify the requester', '通知申请人'), 'params', jsonb_build_object('to', jsonb_build_object('from', 'const', 'value', 'requester'), 'text', jsonb_build_object('from', 'const', 'value', pg_temp.t('Заявка #{{ticket.number}}: учётка для {{field.last_name}} {{field.first_name}} создана, рабочее место готово.', 'Ticket #{{ticket.number}}: the account for {{field.last_name}} {{field.first_name}} is created and the workplace is ready.', '工单 #{{ticket.number}}：已为 {{field.last_name}} {{field.first_name}} 创建账户，工位已就绪。')))),
        jsonb_build_object('kind', 'resolve', 'title', pg_temp.t('Решить заявку', 'Resolve the ticket', '解决工单'), 'params', jsonb_build_object())));

-- offboarding
SELECT pg_temp.typical(
    'offboarding',
    pg_temp.t('Увольнение сотрудника', 'Employee leaving', '员工离职'),
    pg_temp.t('Типовой сценарий: согласование инженером, на следующий день после последнего рабочего — увольнение в AD (отключение, группы, архив, доступ), оборудование.', 'Shipped scenario: approval by an engineer; the day after the last working day — offboarding in AD (disable, groups, archive, access), equipment.', '预置场景：工程师审批；最后工作日次日在 AD 中办理离职（停用、组、存档、访问权限），收回设备。'),
    pg_temp.t('Последний рабочий день: учётка отключается, доступ забирается.', 'Last working day: the account is disabled and access is revoked.', '最后工作日：停用账户并收回访问权限。'),
    120,
    jsonb_build_array(
        jsonb_build_object('key', 'who', 'label', pg_temp.t('Сотрудник', 'Employee', '员工'), 'type', 'person', 'required', true, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'last_day', 'label', pg_temp.t('Последний рабочий день', 'Last working day', '最后工作日'), 'type', 'date', 'required', true, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'handover', 'label', pg_temp.t('Кому передать почту и файлы', 'Who takes over mail and files', '邮件和文件移交给谁'), 'type', 'text', 'required', false, 'options', jsonb_build_array())),
    jsonb_build_array(
        jsonb_build_object('kind', 'approval', 'title', pg_temp.t('Согласование второго инженера', 'Second engineer approval', '第二位工程师审批'), 'params', jsonb_build_object('approver', jsonb_build_object('from', 'const', 'value', 'engineer'), 'text', jsonb_build_object('from', 'const', 'value', pg_temp.t('Увольнение: {{field.who}}, последний рабочий день {{field.last_day}}.', 'Offboarding: {{field.who}}, last working day {{field.last_day}}.', '离职：{{field.who}}，最后工作日 {{field.last_day}}。')))),
        jsonb_build_object('kind', 'wait_date', 'title', pg_temp.t('Дождаться дня после последнего рабочего', 'Wait for the day after the last working day', '等待最后工作日的次日'), 'params', jsonb_build_object('date', jsonb_build_object('from', 'field', 'key', 'last_day'), 'offset_days', jsonb_build_object('from', 'const', 'value', 1))),
        jsonb_build_object('kind', 'ad.offboard', 'title', pg_temp.t('Уволить в AD: отключить, убрать из групп, перенести в архив', 'Offboard in AD: disable, remove from groups, move to the archive', '在 AD 中办理离职：停用、移出组、移至存档'), 'params', jsonb_build_object('person', jsonb_build_object('from', 'field', 'key', 'who'), 'date', jsonb_build_object('from', 'field', 'key', 'last_day'))),
        jsonb_build_object('kind', 'checklist', 'title', pg_temp.t('Забрать оборудование', 'Collect equipment', '收回设备'), 'params', jsonb_build_object('title', jsonb_build_object('from', 'const', 'value', pg_temp.t('Забрать оборудование', 'Collect equipment', '收回设备')))),
        jsonb_build_object('kind', 'checklist', 'title', pg_temp.t('Передать почту и файлы', 'Hand over mail and files', '移交邮件和文件'), 'params', jsonb_build_object('title', jsonb_build_object('from', 'const', 'value', pg_temp.t('Передать почту и файлы: {{field.handover}}', 'Hand over mail and files: {{field.handover}}', '移交邮件和文件：{{field.handover}}'))), 'when', 'handover'),
        jsonb_build_object('kind', 'notify', 'title', pg_temp.t('Сообщить заявителю', 'Notify the requester', '通知申请人'), 'params', jsonb_build_object('to', jsonb_build_object('from', 'const', 'value', 'requester'), 'text', jsonb_build_object('from', 'const', 'value', pg_temp.t('Заявка #{{ticket.number}}: учётка отключена и перенесена в архив, доступ забран, оборудование принято.', 'Ticket #{{ticket.number}}: the account is disabled and moved to the archive, access is revoked, equipment is collected.', '工单 #{{ticket.number}}：账户已停用并移至存档，访问权限已收回，设备已收回。')))),
        jsonb_build_object('kind', 'resolve', 'title', pg_temp.t('Решить заявку', 'Resolve the ticket', '解决工单'), 'params', jsonb_build_object())));

-- transfer
SELECT pg_temp.typical(
    'transfer',
    pg_temp.t('Перевод сотрудника', 'Employee transfer', '员工调岗'),
    pg_temp.t('Типовой сценарий: согласование новым руководителем и инженером, в дату перевода — смена профиля (группы), карточка в AD, принтеры нового кабинета.', 'Shipped scenario: approval by the new manager and an engineer; on the transfer date — profile change (groups), the AD account card, printers of the new room.', '预置场景：新主管和工程师审批；调岗日期当天更换配置文件（组）、更新 AD 账户信息、新办公室的打印机。'),
    pg_temp.t('Новое подразделение, должность, руководитель или кабинет.', 'New department, position, manager or room.', '新部门、职位、主管或办公室。'),
    130,
    jsonb_build_array(
        jsonb_build_object('key', 'who', 'label', pg_temp.t('Сотрудник', 'Employee', '员工'), 'type', 'person', 'required', true, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'profile', 'label', pg_temp.t('Новое подразделение (профиль учётки)', 'New department (account profile)', '新部门（账户配置文件）'), 'type', 'text', 'required', true, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'position', 'label', pg_temp.t('Новая должность', 'New position', '新职位'), 'type', 'text', 'required', false, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'manager', 'label', pg_temp.t('Новый руководитель', 'New manager', '新主管'), 'type', 'person', 'required', true, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'room', 'label', pg_temp.t('Новый кабинет', 'New room', '新办公室'), 'type', 'text', 'required', false, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'date', 'label', pg_temp.t('Дата перевода', 'Transfer date', '调岗日期'), 'type', 'date', 'required', true, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'old_profile', 'label', pg_temp.t('Прежнее подразделение (профиль учётки), если в справочнике уже новое', 'Previous department (account profile), if the directory already shows the new one', '原部门（账户配置文件），如果通讯录中已是新部门'), 'type', 'text', 'required', false, 'options', jsonb_build_array())),
    jsonb_build_array(
        jsonb_build_object('kind', 'approval', 'title', pg_temp.t('Согласование руководителя', 'Manager approval', '主管审批'), 'params', jsonb_build_object('approver', jsonb_build_object('from', 'const', 'value', 'manager'), 'manager', jsonb_build_object('from', 'field', 'key', 'manager'), 'text', jsonb_build_object('from', 'const', 'value', pg_temp.t('Перевод: {{field.who}} — профиль «{{field.profile}}», должность {{field.position}}, кабинет {{field.room}}, с {{field.date}}.', 'Transfer: {{field.who}} — profile “{{field.profile}}”, position {{field.position}}, room {{field.room}}, from {{field.date}}.', '调岗：{{field.who}}——配置文件“{{field.profile}}”，职位 {{field.position}}，办公室 {{field.room}}，自 {{field.date}} 起。')))),
        jsonb_build_object('kind', 'approval', 'title', pg_temp.t('Согласование второго инженера', 'Second engineer approval', '第二位工程师审批'), 'params', jsonb_build_object('approver', jsonb_build_object('from', 'const', 'value', 'engineer'), 'text', jsonb_build_object('from', 'const', 'value', pg_temp.t('Перевод: {{field.who}} — профиль «{{field.profile}}», должность {{field.position}}, кабинет {{field.room}}, с {{field.date}}.', 'Transfer: {{field.who}} — profile “{{field.profile}}”, position {{field.position}}, room {{field.room}}, from {{field.date}}.', '调岗：{{field.who}}——配置文件“{{field.profile}}”，职位 {{field.position}}，办公室 {{field.room}}，自 {{field.date}} 起。')))),
        jsonb_build_object('kind', 'wait_date', 'title', pg_temp.t('Дождаться даты перевода', 'Wait for the transfer date', '等待调岗日期'), 'params', jsonb_build_object('date', jsonb_build_object('from', 'field', 'key', 'date'))),
        jsonb_build_object('kind', 'ad.change_profile', 'title', pg_temp.t('Сменить профиль: группы', 'Change the profile: groups', '更换配置文件：组'), 'params', jsonb_build_object('person', jsonb_build_object('from', 'field', 'key', 'who'), 'profile', jsonb_build_object('from', 'field', 'key', 'profile'), 'old_profile', jsonb_build_object('from', 'field', 'key', 'old_profile'))),
        jsonb_build_object('kind', 'ad.update', 'title', pg_temp.t('Изменить карточку в AD', 'Update the AD account card', '更新 AD 账户信息'), 'params', jsonb_build_object('person', jsonb_build_object('from', 'field', 'key', 'who'), 'profile', jsonb_build_object('from', 'field', 'key', 'profile'), 'position', jsonb_build_object('from', 'field', 'key', 'position'), 'office', jsonb_build_object('from', 'field', 'key', 'room'), 'manager', jsonb_build_object('from', 'field', 'key', 'manager'))),
        jsonb_build_object('kind', 'access.room_printers', 'title', pg_temp.t('Принтеры нового кабинета', 'Printers of the new room', '新办公室的打印机'), 'params', jsonb_build_object('person', jsonb_build_object('from', 'field', 'key', 'who'), 'room', jsonb_build_object('from', 'field', 'key', 'room')), 'when', 'room'),
        jsonb_build_object('kind', 'notify', 'title', pg_temp.t('Сообщить заявителю', 'Notify the requester', '通知申请人'), 'params', jsonb_build_object('to', jsonb_build_object('from', 'const', 'value', 'requester'), 'text', jsonb_build_object('from', 'const', 'value', pg_temp.t('Заявка #{{ticket.number}}: перевод выполнен — группы, карточка в AD и принтеры обновлены.', 'Ticket #{{ticket.number}}: the transfer is done — groups, the AD account card and printers are updated.', '工单 #{{ticket.number}}：调岗已完成——组、AD 账户信息和打印机已更新。')))),
        jsonb_build_object('kind', 'resolve', 'title', pg_temp.t('Решить заявку', 'Resolve the ticket', '解决工单'), 'params', jsonb_build_object())));

-- temporary
SELECT pg_temp.typical(
    'temporary',
    pg_temp.t('Временный сотрудник или подрядчик', 'Temporary employee or contractor', '临时员工或承包商'),
    pg_temp.t('Типовой сценарий: учётка создаётся накануне начала работы, перестаёт действовать после последнего дня и отключается.', 'Shipped scenario: the account is created the day before work starts, stops working after the last day and is disabled.', '预置场景：开始工作前一天创建账户，最后一天之后失效并被停用。'),
    pg_temp.t('Учётка на срок работы: после последнего дня она перестаёт действовать.', 'An account for the term of work: it stops working after the last day.', '按工作期限开通的账户：最后一天之后失效。'),
    140,
    jsonb_build_array(
        jsonb_build_object('key', 'last_name', 'label', pg_temp.t('Фамилия', 'Last name', '姓'), 'type', 'text', 'required', true, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'first_name', 'label', pg_temp.t('Имя', 'First name', '名'), 'type', 'text', 'required', true, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'middle_name', 'label', pg_temp.t('Отчество', 'Middle name', '父称'), 'type', 'text', 'required', false, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'profile', 'label', pg_temp.t('Подразделение (профиль учётки)', 'Department (account profile)', '部门（账户配置文件）'), 'type', 'text', 'required', true, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'manager', 'label', pg_temp.t('Ответственный', 'Responsible', '负责人'), 'type', 'person', 'required', true, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'start', 'label', pg_temp.t('Дата выхода', 'Start date', '入职日期'), 'type', 'date', 'required', true, 'options', jsonb_build_array()),
        jsonb_build_object('key', 'end', 'label', pg_temp.t('Последний рабочий день', 'Last working day', '最后工作日'), 'type', 'date', 'required', true, 'options', jsonb_build_array())),
    jsonb_build_array(
        jsonb_build_object('kind', 'approval', 'title', pg_temp.t('Согласование руководителя', 'Manager approval', '主管审批'), 'params', jsonb_build_object('approver', jsonb_build_object('from', 'const', 'value', 'manager'), 'manager', jsonb_build_object('from', 'field', 'key', 'manager'), 'text', jsonb_build_object('from', 'const', 'value', pg_temp.t('Временная учётка: {{field.last_name}} {{field.first_name}}, профиль «{{field.profile}}», с {{field.start}} по {{field.end}}.', 'Temporary account: {{field.last_name}} {{field.first_name}}, profile “{{field.profile}}”, from {{field.start}} to {{field.end}}.', '临时账户：{{field.last_name}} {{field.first_name}}，配置文件“{{field.profile}}”，自 {{field.start}} 至 {{field.end}}。')))),
        jsonb_build_object('kind', 'approval', 'title', pg_temp.t('Согласование второго инженера', 'Second engineer approval', '第二位工程师审批'), 'params', jsonb_build_object('approver', jsonb_build_object('from', 'const', 'value', 'engineer'), 'text', jsonb_build_object('from', 'const', 'value', pg_temp.t('Временная учётка: {{field.last_name}} {{field.first_name}}, профиль «{{field.profile}}», с {{field.start}} по {{field.end}}.', 'Temporary account: {{field.last_name}} {{field.first_name}}, profile “{{field.profile}}”, from {{field.start}} to {{field.end}}.', '临时账户：{{field.last_name}} {{field.first_name}}，配置文件“{{field.profile}}”，自 {{field.start}} 至 {{field.end}}。')))),
        jsonb_build_object('kind', 'wait_date', 'title', pg_temp.t('Дождаться дня перед выходом', 'Wait for the day before the start', '等待入职前一天'), 'params', jsonb_build_object('date', jsonb_build_object('from', 'field', 'key', 'start'), 'offset_days', jsonb_build_object('from', 'const', 'value', -1))),
        jsonb_build_object('kind', 'ad.create_user', 'title', pg_temp.t('Создать учётку AD', 'Create the AD account', '创建 AD 账户'), 'params', jsonb_build_object('last_name', jsonb_build_object('from', 'field', 'key', 'last_name'), 'first_name', jsonb_build_object('from', 'field', 'key', 'first_name'), 'middle_name', jsonb_build_object('from', 'field', 'key', 'middle_name'), 'profile', jsonb_build_object('from', 'field', 'key', 'profile'))),
        jsonb_build_object('kind', 'ad.update', 'title', pg_temp.t('Заполнить карточку в AD', 'Fill in the AD account card', '填写 AD 账户信息'), 'params', jsonb_build_object('person', jsonb_build_object('from', 'ticket', 'key', 'new_account'), 'profile', jsonb_build_object('from', 'field', 'key', 'profile'), 'manager', jsonb_build_object('from', 'field', 'key', 'manager'))),
        jsonb_build_object('kind', 'ad.account_expires', 'title', pg_temp.t('Срок действия учётки', 'Account expiry', '账户有效期'), 'params', jsonb_build_object('person', jsonb_build_object('from', 'ticket', 'key', 'new_account'), 'date', jsonb_build_object('from', 'field', 'key', 'end'), 'offset_days', jsonb_build_object('from', 'const', 'value', 1))),
        jsonb_build_object('kind', 'checklist', 'title', pg_temp.t('Выдать ПК и временный пароль', 'Hand over the PC and temporary password', '交付电脑和临时密码'), 'params', jsonb_build_object('title', jsonb_build_object('from', 'const', 'value', pg_temp.t('Выдать ПК и временный пароль', 'Hand over the PC and temporary password', '交付电脑和临时密码')), 'password', jsonb_build_object('from', 'const', 'value', true))),
        jsonb_build_object('kind', 'notify', 'title', pg_temp.t('Сообщить заявителю', 'Notify the requester', '通知申请人'), 'params', jsonb_build_object('to', jsonb_build_object('from', 'const', 'value', 'requester'), 'text', jsonb_build_object('from', 'const', 'value', pg_temp.t('Заявка #{{ticket.number}}: учётка для {{field.last_name}} {{field.first_name}} создана и действует по {{field.end}} включительно.', 'Ticket #{{ticket.number}}: the account for {{field.last_name}} {{field.first_name}} is created and is valid through {{field.end}}.', '工单 #{{ticket.number}}：已为 {{field.last_name}} {{field.first_name}} 创建账户，有效期至 {{field.end}}（含）。')))),
        jsonb_build_object('kind', 'wait_date', 'title', pg_temp.t('Дождаться окончания работы', 'Wait for the end of work', '等待工作结束'), 'params', jsonb_build_object('date', jsonb_build_object('from', 'field', 'key', 'end'), 'offset_days', jsonb_build_object('from', 'const', 'value', 1))),
        jsonb_build_object('kind', 'ad.disable', 'title', pg_temp.t('Отключить учётку', 'Disable the account', '停用账户'), 'params', jsonb_build_object('person', jsonb_build_object('from', 'ticket', 'key', 'new_account'))),
        jsonb_build_object('kind', 'resolve', 'title', pg_temp.t('Решить заявку', 'Resolve the ticket', '解决工单'), 'params', jsonb_build_object('text', jsonb_build_object('from', 'const', 'value', pg_temp.t('Срок работы закончился: учётка отключена.', 'The term of work has ended: the account is disabled.', '工作期限已结束：账户已停用。'))))));
