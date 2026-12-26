-- 金額一律是新臺幣元（整數）
ALTER TABLE patron_type
    ADD COLUMN max_holds  int NOT NULL DEFAULT 10,
    ADD COLUMN debt_limit int NOT NULL DEFAULT 100;           -- 未繳費用達到這個金額就不能再借
ALTER TABLE loan_rule
    ADD COLUMN fine_per_day int NOT NULL DEFAULT 5 CHECK (fine_per_day >= 0),
    ADD COLUMN fine_cap     int NOT NULL DEFAULT 300 CHECK (fine_cap >= 0);

-- 讀者登入。沒有密碼的讀者仍可在櫃檯借書
ALTER TABLE patron
    ADD COLUMN email        text,
    ADD COLUMN pw_hash      text,
    ADD COLUMN must_change  boolean NOT NULL DEFAULT true,
    ADD COLUMN failed       smallint NOT NULL DEFAULT 0,
    ADD COLUMN locked_until timestamptz;
CREATE INDEX patron_name ON patron (name text_pattern_ops);
CREATE TABLE patron_session (
    token_hash bytea PRIMARY KEY,
    patron_id  bigint NOT NULL REFERENCES patron(id),
    created_at timestamptz NOT NULL DEFAULT now(),
    last_seen  timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX patron_session_patron ON patron_session (patron_id);

-- 已通知到哪個階段：0 未通知、1 即將到期、2 逾期、3 逾期 7 天、4 逾期 30 天。續借後歸零
ALTER TABLE loan ADD COLUMN noticed smallint NOT NULL DEFAULT 0;
CREATE INDEX loan_due ON loan (due_at);

ALTER TABLE audit ADD COLUMN via text;                        -- 讀者自助、自助機名稱；館員操作為 NULL

-- 只放進行中的預約，結束就刪除：是小表，也不留下讀者的閱讀紀錄
CREATE TABLE hold (
    id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    record_id   bigint NOT NULL REFERENCES record(id),
    want_item   bigint REFERENCES item(id),                   -- 指定某一件（期刊某期、套書某冊）；NULL 表示任一件
    patron_id   bigint REFERENCES patron(id),
    item_id     bigint UNIQUE REFERENCES item(id),            -- 已保留的那一件
    branch_id   smallint NOT NULL REFERENCES branch(id),      -- 取書館
    status      smallint NOT NULL DEFAULT 0,                  -- 0 等候 1 調撥中 2 可取書 3 已取消，等館員從預約架取下
    placed_at   timestamptz NOT NULL DEFAULT now(),
    ready_until timestamptz,
    CHECK ((status = 0) = (item_id IS NULL)),
    CHECK ((status = 3) = (patron_id IS NULL)),
    CHECK ((status = 2) = (ready_until IS NOT NULL))
);
CREATE UNIQUE INDEX hold_once ON hold (patron_id, record_id, coalesce(want_item, 0)) WHERE patron_id IS NOT NULL;
CREATE INDEX hold_queue ON hold (record_id, id);
CREATE INDEX hold_ready ON hold (ready_until) WHERE status = 2;

CREATE TABLE fee (
    id         bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    patron_id  bigint NOT NULL REFERENCES patron(id),
    item_id    bigint REFERENCES item(id),
    kind       smallint NOT NULL,                             -- 1 逾期 2 遺失賠償 3 其他
    amount     int NOT NULL CHECK (amount > 0),
    balance    int NOT NULL CHECK (balance BETWEEN 0 AND amount),
    created_at timestamptz NOT NULL DEFAULT now(),
    note       text NOT NULL DEFAULT ''
);
CREATE INDEX fee_patron ON fee (patron_id, id);
CREATE INDEX fee_unpaid ON fee (patron_id) INCLUDE (balance) WHERE balance > 0;
-- 每次收款或減免一列，只增不改
CREATE TABLE fee_tx (
    id       bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    fee_id   bigint NOT NULL REFERENCES fee(id),
    staff_id bigint REFERENCES staff(id),
    at       timestamptz NOT NULL DEFAULT now(),
    amount   int NOT NULL CHECK (amount > 0),
    waived   boolean NOT NULL,
    via      text
);
CREATE INDEX fee_tx_fee ON fee_tx (fee_id);

CREATE TABLE notice (
    id         bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    patron_id  bigint NOT NULL REFERENCES patron(id),
    created_at timestamptz NOT NULL DEFAULT now(),
    sent_at    timestamptz,
    next_try   timestamptz NOT NULL DEFAULT now(),
    tries      smallint NOT NULL DEFAULT 0,
    subject    text NOT NULL,
    body       text NOT NULL,
    error      text
);
CREATE INDEX notice_patron ON notice (patron_id, id);
CREATE INDEX notice_unsent ON notice (next_try) WHERE sent_at IS NULL AND tries < 6;

-- 自助借還機
CREATE TABLE sip_terminal (
    id        smallint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    branch_id smallint NOT NULL REFERENCES branch(id),
    disabled  boolean NOT NULL DEFAULT false,
    username  text NOT NULL UNIQUE CHECK (username ~ '^[a-z0-9][a-z0-9._-]{1,31}$'),
    pw_hash   text NOT NULL,
    last_seen timestamptz
);

-- 可查詢的外館（Z39.50），供編目抓書目
CREATE TABLE z_target (
    id   smallint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name text NOT NULL UNIQUE,
    host text NOT NULL,
    port int NOT NULL CHECK (port BETWEEN 1 AND 65535),
    db   text NOT NULL
);
INSERT INTO z_target (name, host, port, db) VALUES ('美國國會圖書館', 'lx2.loc.gov', 210, 'LCDB');
