# Zero

A minimal, terminal-flavoured, keyboard-driven mail client for getting to inbox zero. Inspired by Superhuman; fast and easy on the battery.

Works with Gmail and any IMAP server, several accounts in one unified inbox. Tauri v2: a Rust core (IMAP sync, SQLite + full-text search, action queue, SMTP) with a small TypeScript UI. No framework, no telemetry, no server of ours in between: your mail goes from your provider to your disk.

```
███████╗███████╗██████╗  ██████╗
╚══███╔╝██╔════╝██╔══██╗██╔═══██╗
  ███╔╝ █████╗  ██████╔╝██║   ██║
 ███╔╝  ██╔══╝  ██╔══██╗██║   ██║
███████╗███████╗██║  ██║╚██████╔╝
╚══════╝╚══════╝╚═╝  ╚═╝ ╚═════╝
```

## Install

Download [Zero.dmg](https://github.com/arturodz/zero-mail/releases/latest/download/Zero.dmg) (macOS, Apple silicon and Intel; signed and notarized) and drag Zero to Applications. When a new release is out, Zero says so in one line of its status bar and updates when you ask (`⌘K` → *Update Zero and restart*).

## Principles

- **Keyboard first.** Every action has a key or a `⌘K` command. The mouse works, but you should never need it.
- **Minimal.** One window, one font, text and colour. Each colour means one thing.
- **Fast.** Everything on screen comes from a local database; a key press never waits on the network.
- **Battery friendly.** One sleeping connection per account, no polling, no redraw unless something you can see changed.
- **Inbox zero.** You sort senders, not messages; mail you never asked for waits outside the inbox until you decide.

## Run from source

```sh
npm install
npm run tauri dev
```

Add an account with its IMAP password; for Gmail and Google Workspace that is an [app password](https://myaccount.google.com/apppasswords) and the server is `imap.gmail.com`. Passwords are kept in the OS keychain, never on disk.

## Keys

`⌘K` lists every command. The ones worth knowing:

| Key | Does |
| --- | --- |
| `j` `k` | next / previous conversation |
| `Enter` `Esc` | open / back |
| `e` `#` | done (archive) / trash |
| `h` | remind me later: `2h`, `tomorrow 3pm`, `fri`, `dec 12` (in *later*: change the time, or `now`) |
| `c` `r` `R` `f` | compose / reply / reply all / forward |
| `⌘Enter` `⌘⇧A` | send (in the background; `z` within 6 seconds calls it back) / attach a file (in a draft) |
| `d` | save attachments to Downloads |
| `/` | search everything |
| `x` `⌘A` `z` | select / select all / undo (6 seconds) |
| `u` `s` `i` | toggle read / star / load images for this sender |
| `b` `!` | block sender (to Trash) / block and report (to Spam) |
| `p` `n` `l` `a` | sender is important / a notification / reference / back to normal |
| `g i` `g p` `g n` `g l` `g s` `g h` | inbox / important / notifications / reference / new senders / later |
| `⌘K` → *go to blocked* / *go to spam* | what blocking and the spam filter caught; `a` brings a conversation back to the inbox |
| `⌘1`…`⌘9` | show only one account (`⌘0` back to the unified inbox) |
| `⌘⇧F` | send from the next account (in a draft) |

## How it works

- **Local first.** Everything on screen comes from SQLite; the network only fills it in. Actions apply instantly and go through a durable queue (`jobs`/`ops`), so bulk actions survive a restart and report progress.
- **One IMAP connection per account**, asleep in IDLE until the server pushes. No polling.
- **Senders, not messages, get sorted.** A verdict per address or domain (`senders` table) decides whether mail is blocked, filed as notification or reference, or floated as important.
- **Reminders are local.** A snoozed conversation is hidden here until its time (or until someone replies), then returns on top marked `R`. It never leaves the server's inbox, so other mail apps still show it.
- **Mail is untrusted.** Messages render in a sandboxed frame with their own origin; a content security policy allows one script (a relay for keys and link clicks) and no remote loads until you ask.

## Test

```sh
npm test            # Rust unit tests, in-memory database
npm run test:imap   # the sync engine against a throwaway local Dovecot (brew install dovecot)
npm run test:ui     # every key flow in headless WebKit (npx playwright-core install webkit)
```

Every run starts from empty mailboxes and a fresh database.

## Release

```sh
scripts/release.sh 0.2.0
```

Write the notes under `## 0.2.0` in `CHANGELOG.md` first; they become the release notes. The script runs the tests, builds a universal app, has Apple sign and notarize it, and publishes a GitHub release with `Zero.dmg` plus the files installed copies update from (`Zero.app.tar.gz`, `latest.json`). Updates are verified against a key that never leaves the maintainer's machine.

## Not built yet

AI rules for classifying mail, Gmail address-book sync (contacts currently come from your mail history), HTML composing, drafts saved across restarts, Linux packaging.

## License

MIT
