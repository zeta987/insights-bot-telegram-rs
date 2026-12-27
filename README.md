# insights-bot-telegram-rs

**English** · [正體中文](README.zh-TW.md)

A Rust Telegram bot that recaps busy group chats on demand or on a schedule. Expand **Condensed summary** for the key points, or **Detailed summary** for topic breakdowns. In supergroups, **Detailed summary** includes inline numbered links when sources are available, letting you jump back to the original message for context.

<p align="center">
  <img src="docs/images/demo-en.gif" width="560" alt="Expand both summaries, follow citation 2 to the original message, view model information and switch languages. English captions.">
</p>

| Command | What it does |
| --- | --- |
| `/configure_recap` | Requires the bot to be a group admin. Group admins can enable or disable recaps and set the group language. Only the group owner can choose how recaps are delivered, how many run each day and whether to pin them. |
| `/recap` | Pick a time range and get a recap of the group conversation. |
| `/subscribe_recap` · `/unsubscribe_recap` | Subscribe or unsubscribe in the group. Scheduled recaps arrive by private message. |
| `/recap_forwarded_start` · `/recap_forwarded` | In a private chat, run the first command to start a batch, forward messages to the bot, then run the second to generate the recap. Use `/cancel` to discard the batch. |
| `/start` · `/help` | Show help in a private chat. Send `/start` without any parameters. |

[Setup guide](docs/guide.md) · [Configuration](.env.example) · [Changelog](CHANGELOG.md) · [MIT license](LICENSE)

Original project by [Neko Ayaka](https://github.com/nekomeowww/insights-bot).
