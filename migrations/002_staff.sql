CREATE TABLE staff (
    id           bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    branch_id    smallint NOT NULL REFERENCES branch(id),
    failed       smallint NOT NULL DEFAULT 0,          -- 連續登入失敗次數，成功後歸零
    must_change  boolean NOT NULL DEFAULT true,        -- 使用臨時密碼，下次登入要先更改
    disabled     boolean NOT NULL DEFAULT false,       -- 帳號不刪除，稽核紀錄才找得到人
    locked_until timestamptz,
    created_at   timestamptz NOT NULL DEFAULT now(),
    username     text NOT NULL UNIQUE CHECK (username ~ '^[a-z0-9][a-z0-9._-]{1,31}$'),
    name         text NOT NULL,
    pw_hash      text NOT NULL,
    roles        text[] NOT NULL CHECK (roles <@ ARRAY['circ', 'audit', 'admin'])  -- 名稱見 src/auth.rs
);

-- 只存權杖的雜湊，資料庫外洩也不能拿來冒用
CREATE TABLE session (
    token_hash bytea PRIMARY KEY,
    staff_id   bigint NOT NULL REFERENCES staff(id),
    created_at timestamptz NOT NULL DEFAULT now(),
    last_seen  timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX session_staff ON session (staff_id);

-- 借還紀錄只記館員與條碼，不記讀者：否則 loan_history 去識別化後，仍可從這裡查出誰借了什麼
CREATE TABLE audit (
    id       bigint GENERATED ALWAYS AS IDENTITY,
    at       timestamptz NOT NULL DEFAULT now(),
    staff_id bigint,                                   -- NULL 表示主機指令，或登入失敗
    ip       inet,
    action   text NOT NULL,
    target   text NOT NULL,
    detail   text NOT NULL DEFAULT ''
) PARTITION BY RANGE (at);
CREATE INDEX audit_id ON audit (id);
CREATE INDEX audit_staff ON audit (staff_id, id);
CREATE INDEX audit_action ON audit (action, id);
CREATE INDEX audit_target ON audit (target, id);
CREATE TABLE audit_default PARTITION OF audit DEFAULT;

-- 防止程式錯誤或誤下指令改到紀錄。擁有資料庫管理權限的人仍可移除此觸發器。
CREATE FUNCTION audit_readonly() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION '稽核紀錄不可修改或刪除'; END $$;
CREATE TRIGGER audit_readonly BEFORE UPDATE OR DELETE ON audit FOR EACH ROW EXECUTE FUNCTION audit_readonly();
CREATE TRIGGER audit_no_truncate BEFORE TRUNCATE ON audit FOR EACH STATEMENT EXECUTE FUNCTION audit_readonly();
