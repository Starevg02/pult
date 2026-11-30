-- Принтеры ПК и сетевые ярлыки и диски вошедших пользователей из инвентаризации агента (робот, этап Р1;
-- ADR-0008: агент только читает). NULL — агент старой версии их не собирает («нет данных»), пустой массив —
-- принтеров или ярлыков нет. Заменяются вместе с остальными сведениями ПК, история не копится.
ALTER TABLE device_inventory
    -- [{"name": "\\print01\305-HP", "port": "IP_10.0.0.21", "ip": "10.0.0.21", "driver": "…", "network": true,
    --   "default": false, "shared": false, "share_name": null, "user": "ivanov"}]
    ADD COLUMN printers      jsonb NULL CHECK (printers IS NULL OR jsonb_typeof(printers) = 'array'),
    -- [{"kind": "shortcut" | "drive", "name": "Склад", "target": "\\fs01\sklad", "user": null}]
    ADD COLUMN network_links jsonb NULL CHECK (network_links IS NULL OR jsonb_typeof(network_links) = 'array');
