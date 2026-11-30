-- ADR-0007, этап 1: убрать из группы, правка атрибутов учётки, флаги учётки.
ALTER TABLE directory_operations DROP CONSTRAINT directory_operations_kind_check;
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_kind_check
    CHECK (kind IN ('group.add_member', 'group.remove_member', 'user.unlock', 'user.enable', 'user.disable',
                    'user.reset_password', 'user.update', 'user.set_flags'));

ALTER TABLE directory_operations DROP CONSTRAINT directory_operations_check;
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_group_check
    CHECK ((kind IN ('group.add_member', 'group.remove_member')) = (group_dn IS NOT NULL));

-- Что менять: `{"attributes": {"title": "…"}}` для `user.update`, `{"flags": {…}}` для `user.set_flags`.
ALTER TABLE directory_operations ADD COLUMN params jsonb NULL;
ALTER TABLE directory_operations ADD CONSTRAINT directory_operations_params_check
    CHECK ((kind IN ('user.update', 'user.set_flags')) = (params IS NOT NULL));
