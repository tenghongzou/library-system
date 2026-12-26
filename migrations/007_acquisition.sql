ALTER TABLE staff DROP CONSTRAINT staff_roles_check, ADD CONSTRAINT staff_roles_check CHECK (roles <@ ARRAY['circ', 'catalog', 'acq', 'audit', 'admin']);

CREATE TABLE vendor (
    id       int GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    disabled boolean NOT NULL DEFAULT false,
    name     text NOT NULL UNIQUE,
    contact  text NOT NULL DEFAULT '',        -- 聯絡人、電話、Email
    note     text NOT NULL DEFAULT ''
);

-- 金額一律是新臺幣元
CREATE TABLE fund (
    id     int GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    year   smallint NOT NULL,
    amount bigint NOT NULL CHECK (amount >= 0),
    name   text NOT NULL,
    UNIQUE (year, name)
);

CREATE TABLE suggestion (
    id         bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    patron_id  bigint NOT NULL REFERENCES patron(id),
    status     smallint NOT NULL DEFAULT 0,   -- 0 待審 1 同意採購 2 婉拒
    created_at timestamptz NOT NULL DEFAULT now(),
    title      text NOT NULL,
    author     text NOT NULL DEFAULT '',
    number     text NOT NULL DEFAULT '',
    reason     text NOT NULL DEFAULT '',
    reply      text NOT NULL DEFAULT ''
);
CREATE INDEX suggestion_patron ON suggestion (patron_id, id);
CREATE INDEX suggestion_open ON suggestion (id) WHERE status = 0;

CREATE TABLE purchase (
    id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    vendor_id   int NOT NULL REFERENCES vendor(id),
    status      smallint NOT NULL DEFAULT 0,  -- 0 草稿 1 已下訂 2 結案 3 作廢
    staff_id    bigint REFERENCES staff(id),
    created_at  timestamptz NOT NULL DEFAULT now(),
    ordered_on  date,
    expected_on date,
    note        text NOT NULL DEFAULT ''
);
CREATE INDEX purchase_status ON purchase (status, id);
CREATE TABLE purchase_line (
    id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    purchase_id bigint NOT NULL REFERENCES purchase(id),
    record_id   bigint NOT NULL REFERENCES record(id),
    fund_id     int NOT NULL REFERENCES fund(id),
    branch_id   smallint NOT NULL REFERENCES branch(id),
    qty         int NOT NULL CHECK (qty > 0),
    price       int NOT NULL CHECK (price >= 0),             -- 預估單價
    received    int NOT NULL DEFAULT 0 CHECK (received >= 0),
    cancelled   int NOT NULL DEFAULT 0 CHECK (cancelled >= 0),
    invoiced    int NOT NULL DEFAULT 0 CHECK (invoiced >= 0),
    CHECK (received + cancelled <= qty),
    CHECK (invoiced + cancelled <= qty)
);
CREATE INDEX purchase_line_purchase ON purchase_line (purchase_id);
CREATE INDEX purchase_line_record ON purchase_line (record_id);
CREATE INDEX purchase_line_fund ON purchase_line (fund_id);

CREATE TABLE invoice (
    id        bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    vendor_id int NOT NULL REFERENCES vendor(id),
    on_date   date NOT NULL,
    number    text NOT NULL,
    UNIQUE (vendor_id, number)
);
-- 只增不改。沒有對應訂單的（期刊訂費、資料庫授權）只記說明
CREATE TABLE invoice_line (
    id         bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    invoice_id bigint NOT NULL REFERENCES invoice(id),
    line_id    bigint REFERENCES purchase_line(id),
    fund_id    int NOT NULL REFERENCES fund(id),
    staff_id   bigint REFERENCES staff(id),
    at         timestamptz NOT NULL DEFAULT now(),
    qty        int NOT NULL DEFAULT 1 CHECK (qty > 0),
    amount     bigint NOT NULL,                              -- 可為負數（退款、折讓）
    note       text NOT NULL DEFAULT ''
);
CREATE INDEX invoice_line_fund ON invoice_line (fund_id);

CREATE TABLE subscription (
    id          int GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    record_id   bigint NOT NULL REFERENCES record(id),
    vendor_id   int REFERENCES vendor(id),
    branch_id   smallint NOT NULL REFERENCES branch(id),
    freq        smallint NOT NULL,                           -- 見 src/serial.rs 的 FREQ
    per_volume  smallint NOT NULL DEFAULT 0,                 -- 每卷幾期，0 表示期號一直往上加
    claim_days  smallint NOT NULL DEFAULT 14,                -- 超過預定日幾天算逾期
    first_vol   int NOT NULL DEFAULT 0,                      -- 0 表示不用卷號
    first_no    int NOT NULL DEFAULT 1,
    anchor_seq  int NOT NULL DEFAULT 1,                      -- 推算出刊日的基準期
    anchor_date date NOT NULL,
    ends_on     date,
    disabled    boolean NOT NULL DEFAULT false,
    note        text NOT NULL DEFAULT ''
);
CREATE INDEX subscription_record ON subscription (record_id);
CREATE TABLE issue (
    id              bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    subscription_id int NOT NULL REFERENCES subscription(id),
    seq             int,                                     -- 增刊、不定期刊沒有順序
    vol             int NOT NULL DEFAULT 0,
    no              int NOT NULL DEFAULT 0,
    status          smallint NOT NULL DEFAULT 0,             -- 0 未到 1 已到 2 缺期 3 未出刊
    claims          smallint NOT NULL DEFAULT 0,
    expected_on     date NOT NULL,
    received_on     date,
    claimed_on      date,
    item_id         bigint REFERENCES item(id),
    label           text NOT NULL,
    UNIQUE (subscription_id, seq)
);
CREATE INDEX issue_sub ON issue (subscription_id, expected_on);
CREATE INDEX issue_due ON issue (expected_on) WHERE status = 0;

CREATE TABLE eresource (
    id        int GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    vendor_id int REFERENCES vendor(id),
    starts_on date,
    ends_on   date,                                          -- 授權到期日，過期後讀者看不到
    login     boolean NOT NULL DEFAULT true,                 -- 連線前要登入
    public    boolean NOT NULL DEFAULT true,
    max_users int,
    name      text NOT NULL UNIQUE,
    url       text NOT NULL,
    proxy     text NOT NULL DEFAULT '',                      -- 校外連線代理的網址前綴，例如 EZproxy
    about     text NOT NULL DEFAULT '',
    terms     text NOT NULL DEFAULT ''                       -- 授權條款重點，只有館員看得到
);
-- 平台上的期刊與書（KBART 清單），每次匯入整批取代
CREATE TABLE eholding (
    id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    resource_id int NOT NULL REFERENCES eresource(id) ON DELETE CASCADE,
    title       text NOT NULL,
    key         text NOT NULL,                               -- text::heading_key，供開頭查詢
    issn        text,
    eissn       text,
    coverage    text NOT NULL DEFAULT '',
    url         text NOT NULL
);
CREATE INDEX eholding_key ON eholding (key text_pattern_ops);
CREATE INDEX eholding_issn ON eholding (issn) WHERE issn IS NOT NULL;
CREATE INDEX eholding_eissn ON eholding (eissn) WHERE eissn IS NOT NULL;
CREATE INDEX eholding_resource ON eholding (resource_id);
-- 每月連線次數，不記是誰
CREATE TABLE eusage (
    resource_id int NOT NULL REFERENCES eresource(id) ON DELETE CASCADE,
    month       date NOT NULL,
    n           bigint NOT NULL,
    PRIMARY KEY (resource_id, month)
);
