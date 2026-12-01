-- ADR-0007, этап 4: перенос учётки между OU (`user.move`) и увольнение (`user.offboard`: отключить, убрать из
-- групп, описание, архивная OU — всегда через согласование). Удаления учётки нет: её удаляет администратор домена.

ALTER TABLE directory_operations DROP CONSTRAINT directory_operations_kind_check;
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_kind_check
    CHECK (kind IN ('group.add_member', 'group.remove_member', 'user.unlock', 'user.enable', 'user.disable',
                    'user.reset_password', 'user.update', 'user.set_flags', 'user.create',
                    'group.create', 'group.update', 'group.delete', 'user.move', 'user.offboard'));

-- Куда перенести (`{"move_to": {…}}`); что записать и сделанные шаги увольнения (`{"offboard": {…}}`).
ALTER TABLE directory_operations DROP CONSTRAINT directory_operations_params_check;
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_params_check
    CHECK ((kind IN ('user.update', 'user.set_flags', 'user.create', 'group.create', 'group.update',
                     'group.delete', 'user.move', 'user.offboard')) = (params IS NOT NULL));

ALTER TABLE directory_operations DROP CONSTRAINT directory_operations_approval_kind_check;
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_approval_kind_check
    CHECK (approval IS NULL OR kind IN ('user.create', 'group.create', 'group.update', 'group.delete',
                                        'user.offboard'));
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_offboard_check
    CHECK (kind <> 'user.offboard' OR approval IS NOT NULL);

-- Одно незавершённое увольнение на учётку: второй параллельный запрос (или повтор) получает нарушение индекса.
CREATE UNIQUE INDEX directory_operations_offboard_active ON directory_operations (account_id)
    WHERE kind = 'user.offboard' AND status IN ('approval', 'queued', 'running');

-- Чек-лист: «Уволить в AD» — открывает форму увольнения; выполняется, когда увольнение выполнено.
ALTER TABLE ticket_checklist_items DROP CONSTRAINT ticket_checklist_items_action_check;
ALTER TABLE ticket_checklist_items ADD CONSTRAINT ticket_checklist_items_action_check
    CHECK (action IN ('directory.enable', 'directory.disable', 'directory.add_member', 'printers.room',
                      'directory.create_user', 'directory.offboard'));

-- Доступ, забранный при увольнении.
ALTER TABLE access_requests DROP CONSTRAINT access_requests_revoke_reason_check;
ALTER TABLE access_requests ADD CONSTRAINT access_requests_revoke_reason_check
    CHECK (revoke_reason IN ('employee', 'owner', 'admin', 'expired', 'scenario', 'offboard'));

-- «Увольнение сотрудника»: пункт «Отключить учётную запись в AD» заменяется увольнением в AD (отключение,
-- группы, описание, архивная OU). Только в стандартных шаблонах и только пункт с этим действием.
UPDATE ticket_templates t SET checklist = (
    SELECT coalesce(jsonb_agg(CASE WHEN i->>'action' = 'directory.disable'
                                   THEN i || jsonb_build_object(
                                       'action', 'directory.offboard',
                                       'title', CASE t.name WHEN 'Employee leaving'
                                                            THEN 'Offboard in AD: disable, remove from groups, move to the archive'
                                                            WHEN '员工离职' THEN '在 AD 中办理离职：停用、移出组、移至存档'
                                                            ELSE 'Уволить в AD: отключить, убрать из групп, перенести в архив' END)
                                   ELSE i END ORDER BY n), '[]'::jsonb)
      FROM jsonb_array_elements(t.checklist) WITH ORDINALITY AS x(i, n))
 WHERE t.name IN ('Увольнение сотрудника', 'Employee leaving', '员工离职')
   AND t.checklist @> '[{"action": "directory.disable"}]';

-- Шаблона нет (удалили) — добавляется с одним пунктом.
INSERT INTO ticket_templates (name, title, description, checklist, sort)
SELECT 'Увольнение сотрудника', 'Увольнение: ФИО, последний рабочий день',
       'ФИО:\nПоследний рабочий день:\nКому передать почту и файлы:',
       '[{"title": "Уволить в AD: отключить, убрать из групп, перенести в архив", "assignee_id": null,
          "is_required": true, "action": "directory.offboard"}]', 20
 WHERE NOT EXISTS (SELECT 1 FROM ticket_templates
                    WHERE name IN ('Увольнение сотрудника', 'Employee leaving', '员工离职')
                       OR checklist @> '[{"action": "directory.offboard"}]');
