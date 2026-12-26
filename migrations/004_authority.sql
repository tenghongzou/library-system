-- 權威控制：同一個人、團體、主題或地名的各種寫法歸在一起。
-- 書目的 MARC 原文不改，顯示與搜尋時才套用，所以改名一次就對所有書目生效。
CREATE TABLE authority (
    id         bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    kind       smallint NOT NULL,                      -- 編號見 src/marc.rs 的 HEADINGS
    note       text NOT NULL DEFAULT '',
    updated_at timestamptz NOT NULL DEFAULT now()
);

-- 主鍵保證一種寫法只屬於一筆權威，比對時不會有兩個答案
CREATE TABLE authority_name (
    kind         smallint NOT NULL,
    key          text NOT NULL,                        -- text::heading_key 算出的比對用寫法
    authority_id bigint NOT NULL REFERENCES authority(id) ON DELETE CASCADE,
    preferred    boolean NOT NULL,
    text         text NOT NULL,
    PRIMARY KEY (kind, key)
);
CREATE INDEX authority_name_of ON authority_name (authority_id);
CREATE UNIQUE INDEX authority_name_preferred ON authority_name (authority_id) WHERE preferred;
CREATE INDEX authority_name_prefix ON authority_name (key text_pattern_ops);

-- 寫法的歸屬有變動，用到這些寫法的書目要重新索引
CREATE TABLE authority_queue (
    kind  smallint NOT NULL,
    key   text NOT NULL,
    token bigint NOT NULL DEFAULT nextval('index_token'),
    PRIMARY KEY (kind, key)
);
