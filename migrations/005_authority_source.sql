ALTER TABLE authority
    ADD COLUMN source     text,                            -- 匯入來源與其控制號；館員自建的為 NULL
    ADD COLUMN control_no text,
    ADD COLUMN edited     boolean NOT NULL DEFAULT true,   -- 館員建立或改過，重新匯入時不更動
    ADD CHECK ((source IS NULL) = (control_no IS NULL));
CREATE UNIQUE INDEX authority_control ON authority (source, control_no) WHERE control_no IS NOT NULL;

-- 權威檔本身的首選寫法（1XX）。顯示用的 preferred 可能是對應的漢字寫法，兩者不一定相同
ALTER TABLE authority_name ADD COLUMN heading boolean NOT NULL DEFAULT false;

-- 館員刪除或併掉的匯入權威，重新匯入時不要讓它復活
CREATE TABLE authority_skip (
    source     text NOT NULL,
    control_no text NOT NULL,
    PRIMARY KEY (source, control_no)
);

-- 匯入檔裡有兩筆以上共用的寫法（同名異人）。無法判斷屬於誰，所以誰都不給
CREATE TABLE authority_shared (
    kind smallint NOT NULL,
    key  text NOT NULL,
    PRIMARY KEY (kind, key)
);
