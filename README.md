# Horizon Live Translator（全伺服器即時繁體中文翻譯模組）

> **給剛踏入外服的玩家：**
> 這是一個定位為「**臨時輔助機翻**」的 Horizon（Rust 版 Minecraft）原生模組。
> 製作它的初衷很單純——讓你在探索新的國外伺服器（如 Hypixel SkyBlock、The Pit 或各種外服 RPG／小遊戲）時，至少能比較輕鬆地看懂介面、物品與 NPC 的大致意思，**不至於因為「英文看不懂」這個理由就被直接勸退**。
> 等你玩出興趣、確定沒棄坑之後，隨時都能在遊戲內一鍵切換成品質更高的 AI 翻譯 API，或改用其他更精準的翻譯方案；**如果想要針對特定伺服器做專屬的精翻工具，也歡迎隨時聯繫／諮詢我幫忙客製！**

---

## 基本資訊

| 項目 | 內容 |
| --- | --- |
| **Mod ID** | `live_translator` |
| **版本** | `0.1.0` |
| **模組類型** | Horizon **Native Mod（原生客戶端模組）** |
| **適用端** | 純客戶端（`client`，不影響伺服器協定與發包） |
| **支援遊戲版本** | Minecraft `26.4.1` |
| **對應 Horizon 版本** | `0342a42bd8279d6d5ba4b06ef6f3271b797f5667`（Nightly 2026-12-25） |
| **目前支援語言** | 繁體中文（`zh-TW`），架構已預留未來擴充多語系 |
| **外部依賴** | **零外部 Rust crate 依賴**（使用系統內建 `curl`，建置僅需約 4～5 秒） |
| **授權條款** | MIT License |

---

## 主要功能

* **通用所有伺服器**：不只限於 Hypixel SkyBlock，任何英文伺服器都能即裝即用。
* **涵蓋範圍**：伺服器聊天訊息、系統通知、NPC 對話、ActionBar、物品名稱與所有 Lore Tooltip、NPC 名稱與頭頂浮空字。
* **不干擾遊戲原生選單**：只翻譯伺服器送來的文字，完全不動 Minecraft 原生設定選單與按鈕。
* **不翻譯玩家 ID 與稱號**：自動識別線上玩家名單與 `[VIP]`、`[MVP++]`、`[VVIP]` 等稱號；進出大廳等重複通知自動模板化共用快取，**0ms 即時顯示不閃英文**。
* **台灣繁中遊戲術語校正**：內建常見 Minecraft 詞彙校正（例如修正機翻常見的 `船首→弓箭`、`損壞→傷害`、`交易傷害→造成傷害`、`末影→終界`、`下界→地獄`）。
* **本地永久快取＋背景非同步翻譯**：翻過一次即寫入本地快取，之後零延遲、不卡畫面。
* **免費免 Key 開箱即用**：預設使用公開免費翻譯端點（Google 免費端點＋MyMemory 免費自動備援），**完全不需要任何個人 API Key**；若想要更高品質翻譯，也支援一鍵切換雲端 AI API。

---

## 遊戲內快捷鍵

| 快捷鍵 | 功能 |
| --- | --- |
| **`F8`** | 即時切換「繁體中文翻譯 / 英文原文」（左下角會顯示狀態提示，方便查 Wiki 或交易） |
| **`F9`** | 免重啟直接重新載入設定檔 `translator.toml` |

---

## 遊戲內 `/tr` 指令完整說明

以下指令皆為**純本機客戶端指令**（具備聊天框 Tab 自動補齊），**絕不會傳送給伺服器**，設定變更後會自動寫入本機設定檔並立即生效：

| 指令 | 說明 | 使用範例 |
| --- | --- | --- |
| `/tr` | 顯示目前開關狀態、翻譯後端、模型、Key 狀態、快取筆數與設定檔路徑 | `/tr` |
| `/tr open` | 直接使用系統預設編輯器（記事本等）開啟設定檔 `translator.toml` | `/tr open` |
| `/tr toggle` | 切換翻譯開／關（與按 `F8` 相同） | `/tr toggle` |
| `/tr reload` | 重新載入設定檔 `translator.toml`（與按 `F9` 相同） | `/tr reload` |
| `/tr provider <名稱>` | 切換翻譯後端並自動存檔（見下方支援列表） | `/tr provider gemini` |
| `/tr model <模型名稱>` | 設定雲端 AI 模型名稱並自動存檔 | `/tr model gemini-2.5-flash` |
| `/tr key <API_KEY>` | 設定本機 API Key（僅存於本機設定檔；輸入 `clear` 可清除） | `/tr key AIzaSy...` 或 `/tr key clear` |
| `/tr url <端點網址>` | 自訂 `openai_compatible` 後端的 API 端點網址 | `/tr url https://api.deepseek.com/v1/chat/completions` |

### 支援的翻譯後端（`provider`）

| 後端名稱 | 說明 | 是否需要 API Key |
| --- | --- | --- |
| `google_free` | **預設**。Google 免費網頁端點，若遇 IP 限流會自動熔斷並切換至 `mymemory` | 不需要 |
| `mymemory` | 直接使用 MyMemory 免費翻譯端點 | 不需要 |
| `gemini` | Google Gemini API（有免費額度，遊戲語氣自然、品質高） | 需要 |
| `openai_compatible` | 支援 OpenAI / DeepSeek / Groq / OpenRouter 等相容端點 | 需要 |
| `deepl` | DeepL API（Free / Pro） | 需要 |

### 快速範例：在遊戲內 3 秒切換成 Gemini API
如果你之後想升級成更自然的 AI 翻譯，進遊戲後直接在聊天框依序輸入：
```text
/tr provider gemini
/tr model gemini-2.5-flash
/tr key 你的Gemini_API_Key
```
馬上生效，完全不用手動找資料夾也不用重開遊戲！

---

## 安裝方式（Horizon Launcher）

### 方法一：直接從 GitHub 安裝（推薦）
1. 打開 **Horizon Launcher** → 進入 **Mods** 頁面 → 點擊 **Add from GitHub**。
2. 貼上本專案的 GitHub 網址並同意啟用 Native Code。
3. 點擊 **Build**（約 4～5 秒完成），接著按 **Play** 啟動遊戲即可！

或使用啟動器指令列：
```sh
horizon-launcher mods add-github https://github.com/vtlinneverdie-max/horizon-live-translator --trust-native-code
horizon-launcher native-build --trust-native-code
```

### 方法二：手動安裝 Release `.hmod`
1. 至本專案 **Releases** 頁面下載 `live_translator-0.1.0.hmod`。
2. 放入遊戲資料夾下的 `horizon-native-mods/`（Windows 預設位於 `%APPDATA%\horizon\horizon-native-mods\`）。
3. 打開 Horizon Launcher → **Mods** 啟用 **Horizon Live Translator** 並點擊 **Build**。

---

## 設定檔與快取位置

* **設定檔**：`%APPDATA%\horizon\config\translator.toml`（遊戲內輸入 `/tr open` 可直接開啟）
* **本地快取**：`%APPDATA%\horizon\config\translator_cache.json`（想重置翻譯紀錄直接刪除此檔即可）

---

## 客製化與聯絡

如果你在某個特定伺服器玩得很有興趣，需要針對該伺服器的專有名詞、任務或系統製作更精準的專屬翻譯工具，歡迎開 **GitHub Issue** 或直接聯繫我討論！
