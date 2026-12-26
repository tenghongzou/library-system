-- 休館日曆。每週固定休館，加上個別日期（branch_id 為 NULL 表示全部館）
CREATE TABLE closed_weekday (
    branch_id smallint NOT NULL REFERENCES branch(id),
    dow       smallint NOT NULL CHECK (dow BETWEEN 0 AND 6),   -- 0 是星期日
    PRIMARY KEY (branch_id, dow)
);
CREATE TABLE closed_day (
    id        int GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    branch_id smallint REFERENCES branch(id),
    day       date NOT NULL,
    note      text NOT NULL DEFAULT '',
    UNIQUE NULLS NOT DISTINCT (day, branch_id)
);
CREATE FUNCTION is_closed(b smallint, d date) RETURNS boolean LANGUAGE sql STABLE AS $$
    SELECT EXISTS (SELECT 1 FROM closed_weekday WHERE branch_id = b AND dow = extract(dow FROM d)) OR EXISTS (SELECT 1 FROM closed_day WHERE day = d AND (branch_id = b OR branch_id IS NULL))
$$;
-- 當天或之後第一個開館日。找 120 天還沒有就用原日期，避免設定錯誤時借不出去
-- 每次借書都會呼叫，所以先直接查表（多數日子都開館），真的休館才逐日往後找
CREATE FUNCTION next_open(b smallint, d date) RETURNS date LANGUAGE plpgsql STABLE AS $$ BEGIN
    IF NOT EXISTS (SELECT 1 FROM closed_weekday WHERE branch_id = b AND dow = extract(dow FROM d))
       AND NOT EXISTS (SELECT 1 FROM closed_day WHERE day = d AND (branch_id = b OR branch_id IS NULL)) THEN
        RETURN d;
    END IF;
    FOR n IN 1..120 LOOP
        IF NOT is_closed(b, d + n) THEN RETURN d + n; END IF;
    END LOOP;
    RETURN d;
END $$;
-- a 之後到 z（含）有幾個開館日。最多算兩年，罰款早已到上限
CREATE FUNCTION open_days(b smallint, a date, z date) RETURNS int LANGUAGE sql STABLE AS $$
    SELECT count(*)::int FROM generate_series(1, least(z - a, 731)) n WHERE NOT is_closed(b, a + n)
$$;

-- 兩步驟驗證
ALTER TABLE staff
    ADD COLUMN totp_secret bytea,
    ADD COLUMN totp_on     boolean NOT NULL DEFAULT false,
    ADD COLUMN totp_step   bigint NOT NULL DEFAULT 0;            -- 用過的最後一個時段，同一組驗證碼不能用兩次
CREATE TABLE staff_recovery (
    staff_id  bigint NOT NULL REFERENCES staff(id),
    code_hash bytea NOT NULL,
    PRIMARY KEY (staff_id, code_hash)
);
ALTER TABLE session ADD COLUMN pending boolean NOT NULL DEFAULT false;  -- 密碼正確，還沒輸入驗證碼

CREATE TABLE setting (
    key   text PRIMARY KEY,
    value text NOT NULL
);

CREATE TABLE backup_run (
    id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    kind        text NOT NULL,                                 -- backup 備份、drill 還原演練
    ok          boolean,                                       -- NULL 表示進行中
    started_at  timestamptz NOT NULL DEFAULT now(),
    finished_at timestamptz,
    bytes       bigint,
    detail      text NOT NULL DEFAULT ''
);
