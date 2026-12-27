# insights-bot-telegram-rs

[English](README.md) · **正體中文**

用 Rust 開發的 Telegram 群組回顧機器人，可隨時或定時整理群組討論。展開回顧即可檢視詳細內容。在支援訊息連結的群組中，還能從引用連回原訊息。

<p align="center">
  <img src="docs/images/demo-zh-TW.gif" width="560" alt="附正體中文字幕的 Telegram 回顧示範，展示如何展開模型資訊及切換語言">
</p>

<details>
<summary>檢視靜態截圖</summary>

<p>
  <img src="docs/images/overview-zh.png" width="48%" alt="Telegram 的 12 小時群組回顧，三個區段都已摺疊">
  <img src="docs/images/models-zh.png" width="48%" alt="展開模型資訊，檢視產生、翻譯及校對回顧所用的模型">
</p>

</details>

| 指令 | 用途 |
| --- | --- |
| `/configure_recap` | 開啟回顧設定。管理員可啟用或停用回顧，並設定群組語言。只有群主能選擇回顧傳送到哪裡、每天產生幾次，以及是否釘選。機器人須為群組管理員。 |
| `/recap` | 自選時段，回顧群組討論。 |
| `/subscribe_recap` · `/unsubscribe_recap` | 在群組內訂閱或取消訂閱，定時回顧會以私訊送達。 |
| `/recap_forwarded_start` · `/recap_forwarded` | 在私訊中先用前一個指令開始收集，轉傳訊息給機器人後，再用後一個指令產生回顧。用 `/cancel` 可放棄這批訊息。 |
| `/start` · `/help` | 在私訊中檢視說明。使用 `/start` 時不帶參數。 |

[設定指南](docs/guide.zh-TW.md) · [設定範本](.env.example) · [更新日誌](CHANGELOG.md) · [MIT 授權](LICENSE)

原專案作者為 [Neko Ayaka](https://github.com/nekomeowww/insights-bot)。
