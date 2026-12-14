# Changelog

## 0.1.6

- Replies no longer fail with "is not a valid address" when the other person's name has brackets, a colon or an address in it (`Ana (Acme)`, `john@x.com`).
- When a message cannot be sent, the reason stays on screen until the next message instead of vanishing after six seconds.

## 0.1.5

- Long messages scroll all the way to the end: the last lines no longer hide under the status bar.

## 0.1.4

- Archiving and other actions no longer freeze for seconds on large mailboxes while mail is syncing.
- Screening a new sender as important, notification or reference moves the conversation to that view instead of archiving it.
- `e` on a new sender accepts them to the inbox and archives the conversation.

## 0.1.3

- The empty-section banner stays centred: a long status message no longer pushes the layout sideways.
- When a status message and the key hints do not both fit, the message takes the line and the hints return when it clears.

## 0.1.2

- A slow message can no longer reappear after you have moved on: pressing `j` or `Esc` while one is loading now wins.
- Archived conversations no longer pop back into the list for a moment, and a slow search cannot replace a newer one.
- New mail shows in the list before its contents finish downloading.
- The list refreshes faster, and scrolling does less work.
- Uses less memory while downloading mail.

## 0.1.1

- Dark mode for mail: messages follow the app's dark theme, pictures stay as sent. `o` shows a message in its original colours.
- Messages with attachments show their text first, then the rest.
- In search results, Blocked and Spam, the message under the cursor is loaded ahead of time (only when plugged in).

## 0.1.0

First public release.

- Keyboard-driven mail for Gmail and any IMAP server, several accounts in one unified inbox.
- Senders sorted into important, inbox, notifications, reference and new; blocking, with Blocked and Spam views.
- Remind me later, compose and reply with a 6-second undo, attachments, full-text search.
- Signed and notarized; updates itself from GitHub releases when you ask.
