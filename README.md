# insights-bot-telegram-rs

**English** · [正體中文](README.zh-TW.md)

A Telegram bot written in Rust that recaps group chats on demand or on a schedule. Expand a recap for details. In groups that support message links, citations take you back to the original messages.

<p align="center">
  <img src="docs/images/demo-en.gif" width="560" alt="A Telegram recap with English captions showing how to expand Model info and switch languages">
</p>

<details>
<summary>View still screenshots</summary>

<p>
  <img src="docs/images/overview-en.png" width="48%" alt="A 12-hour Telegram recap with all three sections collapsed">
  <img src="docs/images/models-en.png" width="48%" alt="Model info expanded to show which models generated, translated and checked the recap">
</p>

</details>

| Command | What it does |
| --- | --- |
| `/configure_recap` | Requires the bot to be a group admin. Group admins can enable or disable recaps and set the group language. Only the group owner can choose how recaps are delivered, how many run each day and whether to pin them. |
| `/recap` | Pick a time range and get a recap of the group conversation. |
| `/subscribe_recap` · `/unsubscribe_recap` | Subscribe or unsubscribe in the group. Scheduled recaps arrive by private message. |
| `/recap_forwarded_start` · `/recap_forwarded` | In a private chat, run the first command to start a batch, forward messages to the bot, then run the second to generate the recap. Use `/cancel` to discard the batch. |
| `/start` · `/help` | Show help in a private chat. Send `/start` without any parameters. |

[Setup guide](docs/guide.md) · [Configuration](.env.example) · [Changelog](CHANGELOG.md) · [MIT license](LICENSE)

Original project by [Neko Ayaka](https://github.com/nekomeowww/insights-bot).
