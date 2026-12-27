<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/logo-dark.svg">
    <img src="assets/brand/logo.svg" alt="館藏查詢" width="330">
  </picture>
</p>

<h3 align="center">以 2 億件館藏為目標的圖書館管理系統</h3>

<p align="center">
  Rust 單一執行檔 · PostgreSQL · 內嵌 Tantivy 搜尋 · MIT
</p>

圖書、期刊、地圖、手稿、照片、影音與檔案用同一套模型管理，涵蓋查詢、流通、編目、權威控制、採訪與電子資源。介面是繁體中文。

> **English:** An integrated library system designed for 200 million+ items: OPAC, circulation, MARC 21 cataloguing, authority control, acquisitions, serials, SIP2 and Z39.50. A single Rust binary with PostgreSQL and embedded Tantivy search. The UI and documentation are in Traditional Chinese.

![搜尋「臺灣」，結果包含檔案全宗、地圖與圖書](docs/images/search.png)

> [!NOTE]
> 這是個人作品，**沒有在真實的圖書館使用過**。如果你要盡快讓圖書館上線，請先考慮 [Koha](https://koha-community.org) 或 [FOLIO](https://folio.org)。

## 實測規模

2 億件館藏、4,265 萬筆書目（265 萬筆真實 MARC，其餘合成），一台桌上型電腦（i7-13700K、64 GB RAM、消費級 SSD）：

| 項目 | 結果 |
|---|---|
| 書名三詞查詢，8 個同時 | 479 次/秒，p95 77 ms |
| 高頻詞加類型篩選，8 個同時 | 143 次/秒，p95 177 ms（**目標 300，未達標**） |
| 借書，32 個同時連線 | 1,730–4,387 次/秒，p95 7–14 ms（不含 HTTP） |
| 重建全部搜尋索引 | 171 秒，2.5 GB |
| 備份／還原並核對 | 5 分鐘／20 分鐘 |

測試方式與解讀注意事項在[手冊](docs/manual.md#效能實測)。

## 功能

| | |
|---|---|
| **查詢** | 繁簡互通、依類型／語言／年代篩選、作者與主題的各種寫法都查得到、即時在架狀態 |
| **流通** | 借還續借、預約與調撥、逾期費用、休館日順延、到期通知、讀者自助 |
| **編目** | MARC 21 編輯與簡易表單、修改歷史、從外館抓書目、匯入 MARC／MARCXML／MADS 權威檔 |
| **採訪** | 訂單、預算、驗收核銷、讀者薦購、期刊點收與催缺、電子資源與 KBART |
| **連接** | SIP2 自助借還機、Z39.50（伺服器與用戶端） |
| **管理** | 角色權限、稽核紀錄、兩步驟驗證、自動備份與每週還原演練 |

<table>
  <tr>
    <td><img src="docs/images/desk.png" alt="借還書：掃描後提示放到預約架，保留給指定讀者"></td>
    <td><img src="docs/images/record.png" alt="書目頁：各館的在架狀態與索書號"></td>
  </tr>
  <tr>
    <td align="center">借還書：需要另外處理的書用整塊底色標示</td>
    <td align="center">書目頁：先看能不能借到，再看索書號</td>
  </tr>
  <tr>
    <td><img src="docs/images/catalog.png" alt="以文字編輯 MARC 欄位"></td>
    <td><img src="docs/images/hold.png" alt="替讀者搜尋書名並預約"></td>
  </tr>
  <tr>
    <td align="center">編目：直接編輯 MARC 21</td>
    <td align="center">替讀者預約</td>
  </tr>
</table>

![手機版與深色模式](docs/images/mobile.png)

畫面中的讀者與館員都是虛構的，書目來自美國國會圖書館的公開資料，另有少數示範資料。

## 快速開始

需要 Rust 1.90 以上與 Docker。

```sh
git clone https://github.com/tenghongzou/library-system && cd library-system
cp .env.example .env                      # 改掉裡面的密碼
docker compose up -d --wait               # PostgreSQL 18，只綁本機
cargo run --release -- admin 帳號          # 建立第一個管理員，印出臨時密碼
cargo run --release -- serve              # http://127.0.0.1:8095，館員由頁尾登入
```

要有書目可查，可以匯入任何 UTF-8 的 MARC 21 檔，例如美國國會圖書館的 [MDSConnect](https://www.loc.gov/cds/products/marcDist.php)：

```sh
cargo run --release -- import --source loc 檔案.mrc.gz
```

> [!WARNING]
> 對外開放前必須有 HTTPS，並在反向代理限制登入頻率。`docker-compose.yml` 是開發用設定，會用到最多 10 GB 記憶體。詳見[手冊](docs/manual.md#帳號權限與稽核)。

## 架構

```mermaid
flowchart LR
  subgraph 使用者
    R[讀者瀏覽器]
    L[館員瀏覽器]
    K[自助借還機]
    Z[其他圖書館]
  end
  subgraph app["library-system（單一執行檔）"]
    W[網站與 API<br>axum + maud]
    S[SIP2]
    X[Z39.50]
    T[(Tantivy 索引<br>可隨時重建)]
    B[背景工作<br>索引、通知、備份]
  end
  P[(PostgreSQL<br>唯一真相)]
  R & L -->|HTTPS| W
  K --> S
  Z <--> X
  W & S & X --> P
  W & X --> T
  P -->|index_queue| B --> T
```

- **PostgreSQL 是唯一真相**，搜尋索引壞了可以重建，而且借還完全不依賴它。
- **借還只動小表**，兩億列的館藏表不會因為借還而膨脹。
- **MARC 原文完整保存**，權威控制只在顯示與建索引時套用，不改寫書目。
- **借還稽核不記讀者**，不能從稽核查出誰借了什麼。

每個決定的背景、放棄的方案與代價，寫在 [ADR](docs/adr/README.md)。

## 文件

- [使用與維運手冊](docs/manual.md)：設定、流通、編目、採訪、備份還原、效能與限制
- [架構決策紀錄（ADR）](docs/adr/README.md)

## 測試

```sh
cargo test --release
```

需要 `.env` 的資料庫，會自建 `library_test_*` 資料庫；備份測試需要能執行 `pg_dump`（見 `LIBRARY_PG_TOOLS`）。

## 已知限制

- SIP2 只以協定模擬測試，**沒有接過實體機器**；無障礙只做過自動掃描與鍵盤操作，沒有用報讀軟體實聽。
- 尚未支援 MARC-8 編碼與 CMARC，會拒收並說明原因。
- 採訪、期刊與電子資源沒有在大量資料下測過。
- 備份檔沒有加密；最多可能遺失一天的異動。

完整清單在[手冊](docs/manual.md#已知限制)。

## 授權

[MIT](LICENSE)。內含的第三方素材各自適用原授權：[jieba 詞典](assets/licenses/jieba-MIT.txt)（MIT）、[OpenCC 繁簡對照](assets/licenses/OpenCC-Apache-2.0.txt)（Apache-2.0）、[Lucide 圖示](assets/icons/LICENSE)（ISC，部分 MIT）。標誌上的文字由思源黑體（OFL 1.1）轉為外框。
