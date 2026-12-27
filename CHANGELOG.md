# Changelog

## [v0.1.0](https://github.com/zeta987/insights-bot-telegram-rs/releases/tag/v0.1.0) - 2026-12-27

- Generate Telegram group recaps on demand or on a schedule. Expand a recap for details. In groups that support message links, citations take you back to the original messages. In private chats, start a batch with `/recap_forwarded_start`, forward messages, then run `/recap_forwarded` to summarize them.
- Use `/subscribe_recap` and `/unsubscribe_recap` in a group to start or stop receiving scheduled recaps by private message. The bot checks your membership before each private delivery. If it cannot confirm your membership, it skips that delivery and keeps your subscription. It removes your subscription to that group only after two checks both confirm that you are no longer a member.
- Admins can set the group language to English, Traditional Chinese or Simplified Chinese in `/configure_recap`. Members can open reviewed translations without changing the public recap.
- Manual recaps can reuse existing recaps from the same group and language within the selected time range. When a message is edited, the bot updates stored quotes and stops reusing affected recaps.
- Media descriptions are off by default. You can also enable MTProto checks to leave deleted messages out of recaps. If the checks are off, interrupted or timed out, the bot keeps using its locally saved messages, some of which may have been deleted from Telegram.

<details>
<summary>正體中文</summary>

- 可隨時產生 Telegram 群組回顧，也能設定排程。展開回顧即可檢視詳細內容。在支援訊息連結的群組中，還能從引用連回原訊息。在私訊中先用 `/recap_forwarded_start` 開始收集，轉傳訊息後再用 `/recap_forwarded` 整理回顧。
- 在群組內用 `/subscribe_recap` 訂閱，或用 `/unsubscribe_recap` 取消訂閱，定時回顧會以私訊送達。每次傳送私訊前，機器人都會確認你仍在群組內。若無法確認，就會略過該次私訊並保留訂閱。兩次檢查都確認你已不在群組後，才會移除你對該群組的訂閱。
- 管理員可在 `/configure_recap` 將群組語言設為英文、正體中文或簡體中文。成員可自行開啟校對過的譯文，群組原文不會改變。
- 手動回顧可沿用所選時段內同一群組、同一語言的既有回顧內容。編輯訊息後，機器人會更新已儲存的引用，且不再沿用受影響的舊回顧。
- 媒體描述預設關閉。另可啟用 MTProto 檢查，排除已在 Telegram 刪除的訊息。若停用這項檢查，或檢查中斷、逾時，回顧會保留本機已儲存的訊息。

</details>
