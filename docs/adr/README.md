# 架構決策紀錄（ADR）

記錄影響全系統、日後不容易改的決定：當時的背景、選了什麼、付出什麼代價。

| 編號 | 決定 |
|---|---|
| 0001 | [使用 Rust、PostgreSQL 與內嵌的 Tantivy](0001-rust-postgres-tantivy.md) |
| 0002 | [PostgreSQL 是唯一真相，索引可拋棄](0002-database-is-truth.md) |
| 0003 | [借閱狀態放在小表，館藏表不分割](0003-small-loan-table.md) |
| 0004 | [三種登錄方式並存](0004-three-levels.md) |
| 0005 | [保存 MARC 原文，權威控制只在顯示時套用](0005-authority-at-read-time.md) |
| 0006 | [搜尋先取候選再重排，大量命中時估計總數](0006-approximate-search.md) |
| 0007 | [借還的稽核不記讀者](0007-circulation-audit-privacy.md) |
| 0008 | [登入狀態存在資料庫，不用 JWT](0008-server-side-sessions.md) |
| 0009 | [每日邏輯備份，加上每週還原演練](0009-backup-and-drill.md) |
| 0010 | [自行實作 MARC 21、SIP2 與 Z39.50](0010-own-protocols.md) |
| 0011 | [伺服器端產生 HTML，不用前端框架](0011-server-rendered-html.md) |

推翻舊決定時不要改寫原文：新增一份 ADR，並把舊的狀態改為「由 NNNN 取代」。
