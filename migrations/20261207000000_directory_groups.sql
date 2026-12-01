-- ADR-0007, этап 3: группы AD — создание, описание и владелец, удаление пустой группы; зеркало групп и участников.

ALTER TABLE directory_operations DROP CONSTRAINT directory_operations_kind_check;
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_kind_check
    CHECK (kind IN ('group.add_member', 'group.remove_member', 'user.unlock', 'user.enable', 'user.disable',
                    'user.reset_password', 'user.update', 'user.set_flags', 'user.create',
                    'group.create', 'group.update', 'group.delete'));

-- Операции над группой — без учётки.
ALTER TABLE directory_operations DROP CONSTRAINT directory_operations_account_check;
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_account_check
    CHECK (kind IN ('user.create', 'group.create', 'group.update', 'group.delete') OR account_id IS NOT NULL);

-- Что создать (`{"group": {…}}`), какую группу менять или удалять (`{"group_target": {…}}`) и как.
ALTER TABLE directory_operations DROP CONSTRAINT directory_operations_params_check;
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_params_check
    CHECK ((kind IN ('user.update', 'user.set_flags', 'user.create', 'group.create', 'group.update',
                     'group.delete')) = (params IS NOT NULL));

-- Согласование: создание учётки и группы, смена владельца группы (по настройке), удаление группы (всегда).
ALTER TABLE directory_operations DROP CONSTRAINT directory_operations_approval_kind_check;
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_approval_kind_check
    CHECK (approval IS NULL OR kind IN ('user.create', 'group.create', 'group.update', 'group.delete'));

-- Когда операцию взяли в работу: вторая доставка задачи не считает её прерванной, пока не истёк тайм-аут.
ALTER TABLE directory_operations ADD COLUMN started_at timestamptz NULL;
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_group_delete_check
    CHECK (kind <> 'group.delete' OR approval IS NOT NULL);

-- Одна незавершённая операция создания группы на DN и на sAMAccountName: второй запрос — отказ.
CREATE UNIQUE INDEX directory_operations_group_dn ON directory_operations (lower(target_dn))
    WHERE kind = 'group.create' AND status IN ('approval', 'queued', 'running');
CREATE UNIQUE INDEX directory_operations_group_sam ON directory_operations (lower(params #>> '{group,sam}'))
    WHERE kind = 'group.create' AND status IN ('approval', 'queued', 'running');
CREATE INDEX directory_operations_target ON directory_operations (lower(target_dn), created_at DESC)
    WHERE kind IN ('group.create', 'group.update', 'group.delete');

-- Зеркало групп AD: только группы области — в OU групп и явно разрешённые; группы вне области не хранятся.
-- Список перечитывается из AD при открытии, если зеркало пустое или устарело (`ad_domains.groups_synced_at`),
-- и кнопкой «Обновить из AD»; удалённые и переименованные вне Pult группы при этом убираются (по objectGUID).
-- Группа с участниками — при открытии (не чаще раза в минуту), после операций — точечно.
CREATE TABLE ad_groups (
    id               uuid        PRIMARY KEY DEFAULT uuid_v7(),
    domain_id        uuid        NOT NULL REFERENCES ad_domains (id) ON DELETE CASCADE,
    object_guid      uuid        NOT NULL UNIQUE,
    dn               text        NOT NULL,
    -- `pult_ad::dn::key(dn)`: сравнение DN и «внутри OU» в SQL так же, как в Rust.
    dn_key           text        NOT NULL DEFAULT '',
    cn               text        NOT NULL DEFAULT '',
    sam_account_name text        NOT NULL DEFAULT '',
    group_type       bigint      NOT NULL DEFAULT 0,
    description      text        NOT NULL DEFAULT '',
    managed_by       text        NOT NULL DEFAULT '',
    object_sid       text        NULL,
    -- По SID, adminCount, имени (и вложенности, если читали с проверкой): Pult такую группу не меняет.
    privileged       boolean     NOT NULL DEFAULT false,
    -- Прямых участников; NULL — состав не читался или не хранится (привилегированная, слишком большая).
    member_count     integer     NULL,
    is_missing       boolean     NOT NULL DEFAULT false,
    members_read_at  timestamptz NULL,
    synced_at        timestamptz NOT NULL DEFAULT now(),
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_at       timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ad_groups_dn ON ad_groups (lower(dn));
CREATE INDEX ad_groups_dn_key ON ad_groups (dn_key);
CREATE INDEX ad_groups_name ON ad_groups (lower(cn), lower(sam_account_name)) WHERE NOT is_missing;
CREATE TRIGGER ad_groups_touch BEFORE UPDATE ON ad_groups FOR EACH ROW EXECUTE FUNCTION touch_updated_at();

-- Когда список групп последний раз перечитывали из AD.
ALTER TABLE ad_domains ADD COLUMN groups_synced_at timestamptz NULL;

-- Прямые участники группы (DN как в `member`): учётки, группы, прочие объекты.
CREATE TABLE ad_group_members (
    group_id uuid NOT NULL REFERENCES ad_groups (id) ON DELETE CASCADE,
    dn       text NOT NULL
);
CREATE UNIQUE INDEX ad_group_members_pk ON ad_group_members (group_id, lower(dn));
CREATE INDEX ad_group_members_dn ON ad_group_members (lower(dn));

-- Ресурс «Запроса доступа» с новой группой: ждёт операцию `group.create` и включается после её успеха.
ALTER TABLE access_resources ADD COLUMN group_operation_id uuid NULL REFERENCES directory_operations (id);
CREATE INDEX access_resources_group_operation ON access_resources (group_operation_id)
    WHERE group_operation_id IS NOT NULL;
