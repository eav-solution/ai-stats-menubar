# AI Stats Menubar

A small macOS menu bar app that shows how much of your AI subscription limits you have used
(5-hour, weekly, monthly) and when each one resets.

Written in Rust. The menu bar shows the numbers directly; click it for a popover with gauges,
reset countdowns and a projection of whether the quota lasts until reset.

<p align="center">
  <img src="docs/menubar.png" width="411" alt="Menu bar showing Claude and ChatGPT usage percentages with time left until reset">
</p>
<p align="center">
  <img src="docs/popover.png" width="426" alt="Popover with 5-hour and weekly gauges, reset countdowns and quota projections for Claude and ChatGPT">
</p>

## Providers

| Provider | How it signs in |
|---|---|
| Claude | Claude Code login (`claude auth login`) |
| ChatGPT / Codex | `codex login` |
| GitHub Copilot | `gh auth login` |
| Gemini CLI | `gemini` Google login |
| Cursor | Cursor app login |
| Antigravity | `agy` CLI 1.5.22 or later |
| Grok | `grok login` |
| z.ai GLM Coding Plan, Kimi Code, MiniMax Coding Plan | Subscription key pasted in Settings |

Claude, ChatGPT and Copilot have been tested against live accounts. The others are covered only by
parser tests with sample responses, so reports from real accounts are welcome.

Turn providers on or off, and choose which appear in the menu bar, in Settings (gear icon or `⌘,`).

## Install

Download the DMG from the [latest release](https://github.com/eav-solution/ai-stats-menubar/releases/latest),
open it and drag the app to Applications. It is signed and notarized by Apple. Needs macOS 14 or later
on Apple Silicon; on an Intel Mac, build from source.

To start it at login, add it in System Settings > General > Login Items.

## Build

Needs macOS 14 or later and a Rust toolchain.

```bash
./make-app.sh             # build "AI Stats Menubar.app"
./make-app.sh --install   # build, copy to /Applications, start at login
./make-app.sh --release   # sign, notarize and package a DMG (needs a Developer ID)
```

Print the numbers in a terminal instead:

```bash
cargo run --release -- --cli
cargo run --release -- --watch 120
```

## Privacy

- The app reads logins already on your Mac and sends each one only to its own provider.
- Expired Claude and Gemini logins are refreshed and written back to where their CLIs keep them.
- Pasted keys are stored in the macOS Keychain.
- There is no telemetry and no server.

## Caveats

Most usage endpoints are undocumented and can change without notice. Check that your provider's terms
allow this kind of access. This project is not affiliated with or endorsed by any provider; names and
logos belong to their owners and only identify the services.

## Credits

Endpoint details were learned from [CodexBar](https://github.com/steipete/CodexBar).
Provider logos come from [LobeHub Icons](https://github.com/lobehub/lobe-icons) (MIT, see
[THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md)).

## License

[MIT](LICENSE)
