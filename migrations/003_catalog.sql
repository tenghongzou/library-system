ALTER TABLE staff DROP CONSTRAINT staff_roles_check, ADD CONSTRAINT staff_roles_check CHECK (roles <@ ARRAY['circ', 'catalog', 'audit', 'admin']);

-- 本館改過或刪除的書目，重新匯入時略過，免得覆蓋館員的成果
ALTER TABLE record ADD COLUMN edited boolean NOT NULL DEFAULT false;

-- 每次修改或刪除前的內容
CREATE TABLE record_version (
    id         bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    record_id  bigint NOT NULL REFERENCES record(id),
    parent_id  bigint,
    unit_count bigint NOT NULL,
    staff_id   bigint,                    -- 把它改掉的人
    at         timestamptz NOT NULL DEFAULT now(),
    marc       bytea NOT NULL
);
CREATE INDEX record_version_record ON record_version (record_id, id);
