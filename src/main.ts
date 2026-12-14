import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { openUrl } from "@tauri-apps/plugin-opener";

type Account = { id: number; email: string; name: string; signature: string; icon: string };
type Row = { id: number; account_id: number; subject: string; from_name: string; from_addr: string; date: number; seen: boolean; flagged: boolean; snippet: string; fresh: boolean; important: boolean; count: number; snooze: number };
type Full = { id: number; account_id: number; message_id: string; cc_addrs: string; reply_to: string; attachments: string; subject: string; from_name: string; from_addr: string; to_addrs: string; date: number; list_unsub: string; body_text: string | null; body_html: string | null };
type Job = { id: number; label: string; total: number; pending: number; failed: number };
type Command = { name: string; keys: string; run: () => void };

const $ = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;
const list = $("list"), spacer = $("spacer"), empty = $("empty"), reader = $("reader"), setup = $<HTMLFormElement>("setup");
const searchBox = $<HTMLInputElement>("search"), palette = $<HTMLDialogElement>("palette"), pInput = $<HTMLInputElement>("p-input"), pList = $("p-list");
const frame = $<HTMLIFrameElement>("r-body");
const compose = $<HTMLFormElement>("compose"), suggest = $("c-suggest"), picker = $<HTMLInputElement>("c-pick");
// Block letters for the wordmark and the empty-section banners; each letter is coloured separately.
const BLOCK: Record<string, string[]> = {
  "Z": ["███████╗", "╚══███╔╝", "  ███╔╝ ", " ███╔╝  ", "███████╗", "╚══════╝"],
  "E": ["███████╗", "██╔════╝", "█████╗  ", "██╔══╝  ", "███████╗", "╚══════╝"],
  "R": ["██████╗ ", "██╔══██╗", "██████╔╝", "██╔══██╗", "██║  ██║", "╚═╝  ╚═╝"],
  "O": [" ██████╗ ", "██╔═══██╗", "██║   ██║", "██║   ██║", "╚██████╔╝", " ╚═════╝ "],
  "P": ["██████╗ ", "██╔══██╗", "██████╔╝", "██╔═══╝ ", "██║     ", "╚═╝     "],
  "H": ["██╗  ██╗", "██║  ██║", "███████║", "██╔══██║", "██║  ██║", "╚═╝  ╚═╝"],
  "W": ["██╗    ██╗", "██║    ██║", "██║ █╗ ██║", "██║███╗██║", "╚███╔███╔╝", " ╚══╝╚══╝ "],
  "S": ["███████╗", "██╔════╝", "███████╗", "╚════██║", "███████║", "╚══════╝"],
  "N": ["███╗   ██╗", "████╗  ██║", "██╔██╗ ██║", "██║╚██╗██║", "██║ ╚████║", "╚═╝  ╚═══╝"],
  "A": [" █████╗ ", "██╔══██╗", "███████║", "██╔══██║", "██║  ██║", "╚═╝  ╚═╝"],
  "D": ["██████╗ ", "██╔══██╗", "██║  ██║", "██║  ██║", "██████╔╝", "╚═════╝ "],
  "U": ["██╗   ██╗", "██║   ██║", "██║   ██║", "██║   ██║", "╚██████╔╝", " ╚═════╝ "],
  "?": ["██████╗ ", "╚════██╗", "  ▄███╔╝", "  ▀▀══╝ ", "  ██╗   ", "  ╚═╝   "],
};
function logo(word = "ZERO") {
  const pre = document.createElement("pre");
  pre.className = "logo";
  pre.setAttribute("role", "img");
  pre.setAttribute("aria-label", word);
  for (let line = 0; line < 6; line++) {
    [...word].forEach((ch, i) => pre.append(el("span", "zero"[i % 4], BLOCK[ch][line])));
    pre.append("\n");
  }
  return pre;
}
const ROW = 28; // must match .row height in styles.css

let accounts: Account[] = [];
let account: number | null = null; // null = all accounts
let rows: Row[] = [];
let cursor = 0;
const selected = new Set<number>();
let open: Full | null = null;
let readerRequest: symbol | null = null;
let asIs = localStorage.getItem("mailAsIs") === "1"; // show mail in its own colours even when the app is dark
let frameToken = ""; // identifies our relay script in the current message frame
// Senders you have approved remote images for. ponytail: localStorage; move to the database if it should follow you across machines.
const imagesOk = new Set<string>(JSON.parse(localStorage.getItem("imageSenders") ?? "[]"));
let query = "";
// Every conversation is in exactly one view, by its sender: important, inbox (accepted senders), notifications,
// reference, or new senders (quarantined until you decide).
// "later" holds what you asked to be reminded of, until its time comes.
type View = "important" | "inbox" | "notify" | "news" | "new" | "later" | "blocked" | "spam";
let view: View = "inbox";
let waiting: Partial<Record<View | "wake", number>> = {}; // conversations in each view; wake = when the next reminder is due (unix seconds)
let wakeTimer = 0;
const statuses = new Map<number, string>();
let jobs: Job[] = [];

// ---------- data ----------

let refresh = 0;
async function reload(initialCounts?: typeof waiting) {
  const request = ++refresh;
  const [nextRows, counts, nextJobs] = await Promise.all([
    query ? invoke<Row[]>("search", { query }) : invoke<Row[]>("inbox", { account, view }),
    initialCounts ?? invoke<typeof waiting>("counts", { account }),
    invoke<Job[]>("jobs"),
  ]);
  if (request !== refresh) return;
  const keep = rows[cursor]?.id;
  rows = nextRows;
  waiting = counts;
  jobs = nextJobs;
  // One timer, set for the next reminder: nothing ticks in between.
  clearTimeout(wakeTimer);
  if (waiting.wake) wakeTimer = setTimeout(reloadSoon, Math.min(Math.max(0, waiting.wake * 1000 - Date.now()) + 1000, 2 ** 31 - 1));
  renderViews();
  const at = rows.findIndex((r) => r.id === keep);
  cursor = Math.max(0, Math.min(at >= 0 ? at : cursor, rows.length - 1));
  if (selected.size) {
    const visible = new Set(rows.map((r) => r.id));
    for (const id of selected) if (!visible.has(id)) selected.delete(id);
  }
  render();
  renderStatus();
  // The open message may have just received its body, or been removed by an action.
  if (open) {
    if (!rows.some((r) => r.id === open!.id)) rows[cursor] ? openMessage() : closeReader();
    else if (open.body_text === null || open.body_html === null) openMessage(); // nothing yet, or only the text of a heavy message
  }
}

// The first change shows at once; a burst (sync, a bulk job) is folded into one refresh every 150 ms.
let reloadTimer = 0;
let lastReload = 0;
let stale = false;
function reloadSoon() {
  // A window you cannot see does no work; it catches up the moment it is shown again.
  if (document.hidden) { stale = true; return; }
  if (reloadTimer) return;
  reloadTimer = setTimeout(() => { reloadTimer = 0; lastReload = performance.now(); void reload(); }, Math.max(0, 150 - (performance.now() - lastReload)));
}

function targets(): number[] {
  return selected.size ? [...selected] : rows[cursor] ? [rows[cursor].id] : [];
}

// Things that leave the list leave it now; the backend catches up. Waiting for it made quick follow-up keys hit stale rows.
function leave(ids: number[]) {
  ++refresh; // An earlier snapshot could put these rows straight back.
  const gone = new Set(ids);
  const next = rows.slice(cursor).find((r) => !gone.has(r.id)) ?? rows.slice(0, cursor).reverse().find((r) => !gone.has(r.id));
  rows = rows.filter((r) => !gone.has(r.id));
  cursor = next ? rows.indexOf(next) : 0;
  render();
  if (readerRequest) rows[cursor] ? void openMessage() : closeReader();
}

async function act(action: string, ids = targets(), quiet = false) {
  if (!ids.length) return;
  selected.clear();
  lastSnooze = null; // z now belongs to this newer action (a send still waiting keeps first claim on z: it is the one that cannot be fixed later)
  if (["archive", "done", "trash", "spam", "inbox"].includes(action)) leave(ids);
  await invoke("act", { ids, action });
  if (!quiet) toast("Z to undo");
}

async function screen(verdict: "allow" | "notify" | "news" | "important" | "block" | "block_domain" | "block_spam") {
  const r = rows[cursor];
  if (!r) return;
  try {
    const who = await invoke<string>("screen", { id: r.id, verdict });
    // Filing a sender moves the conversation to that view, still in the inbox: sorting is not the same as being done with it.
    const filed = { notify: "notifications", news: "reference", important: "important" }[verdict as string];
    if (view === "new" && !query) leave([r.id]); // it now belongs to another view; the backend agrees on the next refresh
    const rescued = verdict === "allow" && !query && (view === "blocked" || view === "spam"); // accepting from Trash or Spam also fetches the mail back
    if (rescued) await act("inbox", [r.id], true);
    toast(filed ? `${who} → ${filed}`
      : rescued ? `accepted ${who}, back to the inbox  ·  z to undo`
      : verdict === "allow" ? `accepted ${who}`
      : `${verdict === "block_spam" ? "blocked and reported" : "blocked"} ${who}  ·  z to undo`);
    return who;
  } catch (err) {
    toast(String(err));
  }
}

// Archiving a new sender's mail also answers the screening question: the sender goes to the inbox.
async function archive() {
  const r = rows[cursor];
  if (view !== "new" || query || !r) return act("archive");
  const who = await screen("allow");
  if (!who) return;
  await act("archive", [r.id], true);
  toast(`${who} → inbox, archived  ·  z brings the mail back`);
}

// ---------- remind me ----------

const WEEKDAYS = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"], MONTHS = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
/** "2h", "tomorrow 3pm", "fri", "dec 12 9:30", "next week" -> epoch ms. "now" -> 0. Unreadable or in the past -> null. */
// ponytail: English words, month-name dates only (no 12/25: day-first and month-first readers would disagree).
function parseWhen(text: string, now = new Date()): number | null {
  let s = ` ${text.toLowerCase().replace(/,/g, " ")} `.replace(/\b(remind me|in|at|on|next|this|the)\b/g, " ");
  if (s.trim() === "now") return 0;
  const d = new Date(now);
  let dated = false, timed = false;
  const take = (re: RegExp, f: (m: RegExpMatchArray) => void) => { const m = s.match(re); if (m) { s = s.replace(re, " "); f(m); } };
  const days = (n: number) => { d.setDate(d.getDate() + n); dated = true; };
  const at = (h: number, min = 0) => { d.setHours(h, min, 0, 0); timed = true; };
  take(/\b(\d+)\s*(months?|mo|minutes?|mins?|m|hours?|hrs?|h|days?|d|weeks?|wks?|w)\b/, (m) => {
    const n = Number(m[1]), u = m[2];
    if (u.startsWith("mo")) { d.setMonth(d.getMonth() + n); dated = true; }
    else if (u[0] === "m" || u[0] === "h") { d.setTime(d.getTime() + n * (u[0] === "m" ? 60_000 : 3_600_000)); dated = timed = true; }
    else days(u[0] === "d" ? n : n * 7);
  });
  take(/\b(noon|morning|afternoon|evening|tonight)\b/, (m) => { at({ noon: 12, morning: 8, afternoon: 13, evening: 18, tonight: 19 }[m[1]]!); dated ||= m[1] === "tonight"; });
  take(/\b(\d{1,2})(?::(\d\d))?\s*(am|pm)\b|\b(\d{1,2}):(\d\d)\b/, (m) => (m[3] ? at((Number(m[1]) % 12) + (m[3] === "pm" ? 12 : 0), Number(m[2] ?? 0)) : at(Number(m[4]), Number(m[5]))));
  take(/\btoday\b/, () => days(0));
  take(/\b(tomorrow|tmrw|tmw|tom)\b/, () => days(1));
  take(/\bmonth\b/, () => { d.setMonth(d.getMonth() + 1, 1); dated = true; });
  take(/\bweekend\b/, () => days((6 - d.getDay() + 7) % 7 || 7));
  take(/\bweek\b/, () => days((1 - d.getDay() + 7) % 7 || 7));
  take(new RegExp(`\\b(${MONTHS.join("|")})[a-z]*\\.?\\s*(\\d{1,2})\\b|\\b(\\d{1,2})\\s*(${MONTHS.join("|")})[a-z]*`), (m) => {
    d.setMonth(MONTHS.indexOf(m[1] ?? m[4]), Number(m[2] ?? m[3]));
    dated = true;
    if (new Date(d).setHours(0, 0, 0, 0) < new Date(now).setHours(0, 0, 0, 0)) d.setFullYear(d.getFullYear() + 1); // "jan 5" in December
  });
  take(new RegExp(`\\b(${WEEKDAYS.join("|")})[a-z]*\\b`), (m) => days((WEEKDAYS.indexOf(m[1]) - d.getDay() + 7) % 7 || 7));
  if (s.trim() || !(dated || timed)) return null; // something left over that was not understood
  if (!timed) d.setHours(8, 0, 0, 0);
  if (!dated && d <= now) d.setDate(d.getDate() + 1); // "9am" said after 9: tomorrow
  return d > now ? d.getTime() : null;
}

const remindFmt = new Intl.DateTimeFormat(undefined, { weekday: "short", month: "short", day: "numeric", hour: "numeric", minute: "2-digit" });
let lastSnooze: { ids: number[]; at: number } | null = null; // for z

/** Take conversations out of every view until `until` (unix seconds); 0 brings them back now. */
async function snooze(until: number, ids: number[]) {
  selected.clear();
  if (!query && until > 0 !== (view === "later")) leave(ids);
  await invoke("snooze", { ids, until });
  lastSnooze = until ? { ids, at: Date.now() } : null;
  toast(until ? `back ${remindFmt.format(until * 1000)}  ·  z to undo` : "back in the inbox");
}

function remindPrompt() {
  const ids = targets();
  if (!ids.length) return;
  const item = (name: string, t: number): Command => ({ name, keys: t ? remindFmt.format(t) : "", run: () => void snooze(Math.floor(t / 1000), ids) });
  const presets = [["Later today", "3h"], ["Tonight", "tonight"], ["Tomorrow", "tomorrow"], ["This weekend", "weekend"], ["Next week", "next week"], ["Next month", "next month"]];
  openPalette((q) => {
    if (!q.trim()) return [...(view === "later" ? [item("Bring back now", 0)] : []), ...presets.flatMap(([label, text]) => { const t = parseWhen(text); return t ? [item(label, t)] : []; })];
    const t = parseWhen(q);
    return t === null ? [{ name: "try: 2h · tomorrow 3pm · fri · dec 12 9:30 · now", keys: "", run: remindPrompt }] : [item(t ? "Remind me" : "Bring back now", t)];
  }, "remind me: 2h, tomorrow 3pm, fri, dec 12");
}

// ---------- list ----------

const day = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric" });
const time = new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" });
const longDate = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" });
function when(ts: number) {
  const d = new Date(ts * 1000), now = new Date();
  if (d.toDateString() === now.toDateString()) return time.format(d);
  return d.getFullYear() === now.getFullYear() ? day.format(d) : d.toLocaleDateString();
}

// What an empty section shows: [banner word (letters must be in BLOCK), caption].
const EMPTY: Record<string, [string, string]> = {
  inbox: ["ZERO", "inbox zero"],
  important: ["PHEW", "nothing important waiting"],
  notify: ["SHHH", "no notifications · the robots are asleep"],
  news: ["NADA", "no reference mail"],
  new: ["WHO?", "no new senders · nobody is knocking"],
  later: ["ZZZ", "no reminders set · future you owes nothing"],
  blocked: ["NOPE", "nothing from blocked senders in Trash"],
  spam: ["WOW", "no spam · enjoy it while it lasts"],
  search: ["HUH?", "no results"],
};

function el(tag: string, cls: string, text: string) {
  const e = document.createElement(tag);
  e.className = cls;
  e.textContent = text; // message data only ever enters the page as text
  return e;
}

// Only the rows on screen exist in the DOM, so 100k results scroll like 20.
// Inbox mail is downloaded as it arrives; search hits and Trash/Spam are not. Resting on one for a moment fetches
// it and the next two, so Enter usually opens a message that is already here.
let warmTimer = 0;
function warm() {
  const ids = rows.slice(cursor, cursor + 3).map((r) => r.id);
  if (ids.length) void invoke("prefetch", { ids }); // a no-op on battery; asked again once plugged in is not worth tracking
}
let shownRows = ""; // which slice of the list is in the DOM
function render() {
  const viewing = !open && setup.hidden;
  clearTimeout(warmTimer);
  if (viewing && (query || view === "blocked" || view === "spam")) warmTimer = setTimeout(warm, 150);
  list.hidden = !viewing;
  empty.hidden = !viewing || rows.length > 0;
  const blank = query ? "search" : !accounts.length ? "" : view;
  if (empty.dataset.text !== blank) {
    empty.dataset.text = blank;
    const [word, says] = EMPTY[blank] ?? ["", ""];
    empty.replaceChildren(...(word ? [logo(word)] : []), says);
  }
  const where = !compose.hidden ? "compose" : query ? "search" : view;
  document.body.dataset.view = where;
  $("mode").textContent = { important: "important", inbox: "inbox", notify: "notifications", news: "reference", new: "new senders", later: "later", blocked: "blocked", spam: "spam", search: "search", compose: "compose" }[where];
  const keys = !compose.hidden ? `⌘↵ send|⌘⇧a attach${accounts.length > 1 ? "|⌘⇧f from" : ""}|esc discard` : (view === "new" ? "a accept|e archive, sender → inbox|p important|n notification|l reference|b block|! block+spam"
    : view === "inbox" ? "e done|h remind me|b block|n notification|l reference|p important"
    : view === "later" ? "h change time|e done"
    : view === "blocked" ? "a unblock, back to inbox|esc inbox"
    : view === "spam" ? "a not spam, back to inbox|esc inbox"
    : "e done|h remind me|a move sender to inbox") + "|c compose|r reply|⌘k commands";
  const hint = $("hint");
  if (hint.dataset.keys !== keys) {
    hint.dataset.keys = keys;
    hint.replaceChildren(...keys.split("|").flatMap((k) => [el("kbd", "", k.split(" ")[0]), k.slice(k.indexOf(" ") + 1)]));
  }
  spacer.style.height = `${rows.length * ROW}px`;
  renderRows();
}

function renderRows(scrolling = false) {
  const first = Math.max(0, Math.floor(list.scrollTop / ROW) - 5);
  const last = Math.min(rows.length, Math.ceil((list.scrollTop + list.clientHeight) / ROW) + 5);
  const range = `${first}-${last}`;
  if (scrolling && range === shownRows) return;
  shownRows = range;
  const out: HTMLElement[] = [];
  for (let i = first; i < last; i++) {
    const r = rows[i];
    const row = el("div", "row" + (r.seen ? "" : " unread") + (i === cursor ? " cursor" : "") + (selected.has(r.id) ? " selected" : ""), "");
    row.style.top = `${i * ROW}px`;
    row.setAttribute("role", "option");
    row.setAttribute("aria-selected", String(i === cursor));
    row.dataset.i = String(i);
    // One flag per row, most specific first: + selected, * starred, R reminder that came back, ! important sender, ? new sender, N unread.
    const later = view === "later" && !query;
    const flag = selected.has(r.id) ? ["m-sel", "+"] : r.flagged ? ["m-star", "*"] : r.snooze && !later ? ["m-remind", "R"] : r.important ? ["m-important", "!"] : r.fresh ? ["m-new", "?"] : r.seen ? ["", ""] : ["m-unread", "N"];
    const subject = el("span", "", "");
    subject.append(el("span", "subject", r.subject || "(no subject)"), r.snippet ? ` ${r.snippet}` : "");
    row.append(
      el("span", "mark " + flag[0], flag[1]),
      ...(accounts.length > 1 ? [badge(r.account_id)] : []), // whose mail this is
      el("span", "from" + (r.important ? " f-important" : r.fresh ? " f-new" : ""), (r.from_name || r.from_addr) + (r.count > 1 ? ` (${r.count})` : "")),
      subject,
      el("span", "date", when(later ? r.snooze : r.date)), // in "later": when it comes back
    );
    out.push(row);
  }
  spacer.replaceChildren(...out);
}

function move(delta: number) {
  if (!rows.length) return;
  cursor = Math.max(0, Math.min(rows.length - 1, cursor + delta));
  if (readerRequest) return void openMessage();
  const top = cursor * ROW;
  if (top < list.scrollTop) list.scrollTop = top;
  else if (top + ROW > list.scrollTop + list.clientHeight) list.scrollTop = top + ROW - list.clientHeight;
  render();
}

// ---------- reader ----------

function size(bytes: number) {
  return bytes < 1024 ? `${bytes} B` : bytes < 1048576 ? `${Math.round(bytes / 1024)} KB` : `${(bytes / 1048576).toFixed(1)} MB`;
}

function escapeHtml(s: string) {
  return s.replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]!);
}

async function openMessage() {
  const r = rows[cursor];
  if (!r) return closeReader();
  const request = readerRequest = Symbol();
  let m: Full;
  try {
    m = await invoke<Full>("message", { id: r.id });
  } catch (error) {
    if (readerRequest === request) { closeReader(); toast(String(error)); }
    return;
  }
  if (readerRequest !== request) return;
  if (rows[cursor]?.id !== r.id) return closeReader();
  open = m;
  const showImages = imagesOk.has(m.from_addr);
  if (!r.seen) void act("seen", [r.id], true);
  $("r-subject").textContent = m.subject || "(no subject)";
  $("r-meta").replaceChildren(
    ...([["from", `${m.from_name} <${m.from_addr}>`.trim()], ["to", m.to_addrs || "undisclosed"], ["date", longDate.format(new Date(m.date * 1000))]] as const).map(([k, v]) => {
      const line = el("div", "", "");
      line.append(el("span", "k", k + ":"), el("span", "", v));
      return line;
    }),
  );
  if (accounts.length > 1) {
    const line = el("div", "", "");
    const who = el("span", "", "");
    who.append(badge(m.account_id), " " + (accounts.find((a) => a.id === m.account_id)?.email ?? ""));
    line.append(el("span", "k", "via:"), who);
    $("r-meta").append(line);
  }
  const files: [string, number][] = m.attachments ? JSON.parse(m.attachments) : [];
  if (files.length) {
    const line = el("div", "", "");
    const names = el("span", "", "");
    names.append(...files.map(([name, bytes], index) => {
      const b = el("button", "", name);
      b.title = "Save to Downloads";
      b.append(el("span", "size", ` ${size(bytes)}`));
      b.onclick = () => void invoke("save_attachments", { id: m.id, index });
      return b;
    }));
    line.append(el("span", "k", "files:"), names);
    $("r-meta").append(line);
  }
  // Mail is designed for a white page. Its own dark-mode rules would paint light text on our white reader, so switch them off.
  const light = (h: string) => h.replace(/prefers-color-scheme\s*:\s*dark/gi, "prefers-color-scheme:none");
  const html = light(m.body_html ?? "") || (m.body_text ? `<pre style="white-space:pre-wrap;font:inherit">${escapeHtml(m.body_text)}</pre>` : "");
  const blocked = !showImages && /<img[^>]+src\s*=\s*["']?https?:/i.test(html);
  const note = $("r-note");
  const partial = m.body_text !== null && m.body_html === null;
  note.hidden = !blocked && !partial && m.body_text !== null;
  note.textContent = m.body_text === null ? "Loading…" : partial ? "Text first: the rest of this message is still loading…" : "Remote images blocked (they tell senders you opened this). Press I to load them, now and for this sender from here on.";
  // The frame is sandboxed into its own origin and its CSP allows exactly one script: our relay, which forwards
  // keys and link clicks to the app. Nothing in the mail itself can run, and remote loads stay off unless asked for.
  // (Listening from outside the frame is not an option: WebKit will not fire parent listeners in a sandboxed frame.)
  frameToken = crypto.randomUUID();
  const relay = `<script nonce="${frameToken}">addEventListener("keydown",e=>{if(!["ArrowDown","ArrowUp"," ","PageDown","PageUp","Home","End"].includes(e.key))parent.postMessage({zero:"${frameToken}",key:e.key,meta:e.metaKey,ctrl:e.ctrlKey,alt:e.altKey},"*")});addEventListener("message",e=>{const d=e.data;if(d&&d.zero==="${frameToken}")scrollBy(0,d.page?d.page*innerHeight*.85:d.line*60)});addEventListener("click",e=>{const a=e.target.closest&&e.target.closest("a[href]");if(a){e.preventDefault();parent.postMessage({zero:"${frameToken}",href:a.href},"*")}});</` + `script>`;
  // Replacing the frame's document destroys whatever had focus in it; take focus back first so no keystroke is lost mid-load.
  if (document.activeElement === frame) frame.blur();
  const img = showImages ? "img-src data: cid: https: http:;" : "img-src data: cid:;";
  // Dark mode: the whole frame is inverted from outside (styles.css), which turns any mail's white page dark without
  // parsing its styles; pictures are inverted a second time in here so they come out as they were.
  // ponytail: CSS background images stay inverted, and mail designed dark turns light (o shows the original). Rewrite colours per element if that bites.
  const dark = !asIs && matchMedia("(prefers-color-scheme: dark)").matches;
  frame.classList.toggle("inverted", dark);
  frame.srcdoc = `<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'nonce-${frameToken}'; style-src 'unsafe-inline'; font-src data:; ${img}">${relay}
<style>:root{color-scheme:only light !important}body{background:#fff;font:14px/1.5 -apple-system,system-ui,sans-serif;color:#1b1b1f;margin:16px 0;overflow-wrap:anywhere}img{max-width:100%;height:auto}${dark ? "img,video{filter:invert(1) hue-rotate(180deg)}" : ""}</style>${html}`;
  reader.hidden = false;
  list.hidden = true;
  empty.hidden = true;
}

// Keys pressed and links clicked inside the message arrive here (see the relay script in openMessage).
window.addEventListener("message", (e) => {
  if (e.source !== frame.contentWindow || e.data?.zero !== frameToken) return;
  const d = e.data as { key?: string; meta?: boolean; ctrl?: boolean; alt?: boolean; href?: string };
  if (d.href) { if (/^(https?|mailto):/i.test(d.href)) void openUrl(d.href); }
  else if (d.key) onKey({ key: d.key, metaKey: !!d.meta, ctrlKey: !!d.ctrl, altKey: !!d.alt, target: document.body, preventDefault() {} } as unknown as KeyboardEvent);
});

function closeReader() {
  readerRequest = null;
  open = null;
  reader.hidden = true;
  list.hidden = false;
  frame.srcdoc = "";
  list.focus(); // the hidden message frame must not keep the keyboard
  render();
  list.scrollTop = Math.max(0, cursor * ROW - list.clientHeight / 2);
}

// ---------- accounts, status ----------

// Each account has a one-character icon in its own colour, shown wherever its mail appears.
const GLYPHS: [string, string][] = [["⌂", "personal"], ["◆", "work"], ["λ", "dev"], ["$", "billing"], ["♥\uFE0E", "family"], ["★", "main"], ["▲", "side project"], ["●", "dot"], ["■", "block"]];
const TINTS = ["blue", "magenta", "cyan", "orange", "yellow", "green"]; // by position: an account keeps its colour
const glyphOf = (a: Account) => a.icon || "●■▲◆★"[accounts.indexOf(a) % 5];
function badge(id: number) {
  const a = accounts.find((x) => x.id === id);
  const s = el("span", "acct", a ? glyphOf(a) : "");
  if (a) { s.style.color = `var(--${TINTS[accounts.indexOf(a) % TINTS.length]})`; s.title = a.email; }
  return s;
}
// New mail is written from the account tab you are on; under "all", from the default you picked (else the first).
let defaultAccount = Number(localStorage.getItem("defaultAccount")) || null;
const defaultId = () => accounts.find((a) => a.id === defaultAccount)?.id ?? accounts[0].id;
const composeAccount = () => account ?? defaultId();

function pickAccount(prompt: string, then: (a: Account) => void) {
  if (accounts.length === 1) return then(accounts[0]);
  openPalette((q) => accounts.filter((a) => a.email.toLowerCase().includes(q)).map((a) => ({ name: `${glyphOf(a)}  ${a.email}`, keys: a.id === defaultId() ? "default" : "", run: () => then(a) })), prompt);
}
function pickIcon(a: Account) {
  openPalette((q) => GLYPHS.filter(([, name]) => name.includes(q)).map(([g, name]) => ({
    name: `${g}  ${name}`,
    keys: g === a.icon ? "current" : "",
    run: async () => {
      await invoke("set_icon", { account: a.id, icon: g });
      accounts = await invoke<Account[]>("accounts");
      renderTabs();
      render();
      toast(`${a.email} is now ${g}`);
    },
  })), `icon for ${a.email}`);
}

function renderTabs() {
  // One inbox for every account; the icon on each row says whose it is. ⌘1…9 narrows to one account for a
  // moment, and only then does the title bar say so (⌘0 or a click goes back to everything).
  document.body.classList.toggle("multi", accounts.length > 1);
  const only = accounts.find((a) => a.id === account);
  const chip = el("button", "", "");
  if (only) {
    chip.append(badge(only.id), `only ${only.email} ×`);
    chip.title = "Showing one account. ⌘0 shows all";
    chip.setAttribute("aria-current", "true");
    chip.onclick = () => switchAccount(0);
  }
  $("tabs").replaceChildren(...(only ? [chip] : []));
}

// Where you are: one tab per view, with what is waiting in the filed ones.
function renderViews() {
  const tabs: [View, string, string][] = [
    ["important", "important", "g p"],
    ["inbox", "inbox", "g i"],
    ["notify", "notifications", "g n"],
    ["news", "reference", "g l"],
    ["new", "new senders", "g s"],
    ["later", "later", "g h"],
  ];
  $("views").replaceChildren(
    ...(accounts.length ? tabs : []).map(([id, label, keys]) => {
      const b = el("button", "", label);
      b.dataset.view = id;
      if (waiting[id]) b.append(el("span", "n", String(waiting[id])));
      b.title = `Shortcut: ${keys}`;
      b.setAttribute("aria-current", String(id === view && !query));
      b.onclick = () => goView(id);
      return b;
    }),
  );
}

function switchAccount(index: number) {
  if (index > accounts.length) return;
  if (readerRequest) closeReader();
  account = index === 0 ? null : accounts[index - 1].id;
  clearSearch();
  cursor = 0;
  list.scrollTop = 0;
  renderTabs();
  void reload();
}

function renderStatus() {
  const s = $("status");
  const parts: HTMLElement[] = [];
  if (newVersion) parts.push(el("span", "", `Zero ${newVersion} is out · ⌘K update  `));
  if (outgoing) parts.push(el("span", "", `sending${outgoing > 1 ? ` ${outgoing}` : ""}…  `));
  for (const j of jobs) {
    // Single actions inside their undo window are noise; show real background work and every failure.
    if (j.failed) parts.push(el("span", "bad", `${j.label}: ${j.failed} failed (⌘K → Dismiss failed actions)  `));
    else if (j.total > 1) parts.push(el("span", "", `${j.label}: ${j.total - j.pending}/${j.total}  `));
  }
  for (const a of accounts) {
    const t = statuses.get(a.id);
    if (t) parts.push(el("span", t.startsWith("Offline") ? "bad" : "", `${accounts.length > 1 ? a.email + ": " : ""}${t}  `));
  }
  s.replaceChildren(...parts);
}

let toastTimer = 0;
function toast(text: string) {
  const line = $("toast").parentElement!;
  $("toast").textContent = text;
  line.classList.remove("tight");
  line.classList.toggle("tight", line.scrollWidth > line.clientWidth); // no room for both: the message wins over the key hints
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { $("toast").textContent = ""; line.classList.remove("tight"); }, 6000);
}

function showSetup() {
  readerRequest = null;
  open = null;
  reader.hidden = true;
  list.hidden = true;
  empty.hidden = true;
  setup.hidden = false;
  (setup.elements.namedItem("email") as HTMLInputElement).focus();
}

const HOSTS: Record<string, string> = { "gmail.com": "imap.gmail.com", "googlemail.com": "imap.gmail.com", "icloud.com": "imap.mail.me.com", "me.com": "imap.mail.me.com", "outlook.com": "outlook.office365.com", "hotmail.com": "outlook.office365.com", "fastmail.com": "imap.fastmail.com", "zoho.com": "imap.zoho.com", "zohomail.com": "imap.zoho.com", "yahoo.com": "imap.mail.yahoo.com" };
setup.addEventListener("input", (e) => {
  const f = setup.elements, t = e.target as HTMLInputElement;
  if (t.name !== "email") return;
  const domain = t.value.split("@")[1]?.toLowerCase() ?? "";
  // ponytail: guesses imap.<domain>; Google Workspace domains need imap.gmail.com typed in. Add MX lookup if this annoys.
  (f.namedItem("host") as HTMLInputElement).value = domain ? (HOSTS[domain] ?? `imap.${domain}`) : "";
});
setup.addEventListener("submit", async (e) => {
  e.preventDefault();
  const v = Object.fromEntries(new FormData(setup)) as Record<string, string>;
  const button = setup.querySelector("button")!;
  button.disabled = true;
  $("setup-error").textContent = "Connecting…";
  try {
    await invoke("add_account", { email: v.email.trim(), name: v.name.trim(), host: v.host.trim(), port: Number(v.port), username: v.email.trim(), password: v.password });
    setup.reset();
    setup.hidden = true;
    list.hidden = false;
    $("setup-error").textContent = "";
    await start();
  } catch (err) {
    $("setup-error").textContent = String(err);
  } finally {
    button.disabled = false;
  }
});
$("app-pw").addEventListener("click", (e) => { e.preventDefault(); void openUrl((e.currentTarget as HTMLAnchorElement).href); });

// ---------- compose ----------

type Upload = { name: string; bytes: number; data: string };
const MAX_ATTACH = 25 * 1048576; // what most servers accept for a whole message
let draftFiles: Upload[] = [];
let replyTo: number | null = null;
type Draft = { from: string; to: string; cc: string; bcc: string; subject: string; body: string; replyTo: number | null; files: Upload[] };
let outgoing = 0; // sends in flight, shown in the status line
const UNDO_SEND = 6000; // ms a send waits before it actually leaves
let undoSend: (() => void) | null = null; // set while the newest send can still be called back with z
let unsent: Draft | null = null; // a send that failed while you were busy in another draft; reopens when that one closes
let pristine = ""; // the draft as opened, to tell whether there is anything to lose
let discardArmed = -Infinity; // when Esc was last pressed on a draft worth keeping
const field = (name: string) => compose.elements.namedItem(name) as HTMLInputElement;
const draftText = () => ["to", "cc", "bcc", "subject", "body"].map((n) => field(n).value).join("\u0000") + draftFiles.length;

function openCompose(d: { from?: number; to?: string; cc?: string; subject?: string; body?: string; reply?: number } = {}) {
  if (!accounts.length) return;
  field("from").replaceChildren(...accounts.map((a) => { const o = el("option", "", `${glyphOf(a)} ${a.email}`) as HTMLOptionElement; o.value = String(a.id); return o; }));
  field("from").value = String(d.from ?? composeAccount());
  $("c-from").hidden = accounts.length < 2;
  field("to").value = d.to ?? "";
  field("cc").value = d.cc ?? "";
  field("bcc").value = "";
  field("subject").value = d.subject ?? "";
  // The signature goes under what you are about to type, above any quoted mail.
  const sig = signatureBlock(Number(field("from").value));
  field("body").value = (sig ? `\n\n${sig}` : "") + (d.body ?? "");
  replyTo = d.reply ?? null;
  draftFiles = [];
  renderFiles();
  pristine = draftText();
  discardArmed = -Infinity;
  compose.hidden = false;
  render();
  const start = d.to ? field("body") : field("to");
  start.focus();
  start.setSelectionRange(0, 0);
}

// "-- " on its own line is the long-standing marker mail programs use to recognise (and fold away) a signature.
function signatureBlock(accountId: number) {
  const text = accounts.find((a) => a.id === accountId)?.signature ?? "";
  return text ? `-- \n${text}` : "";
}
// Switching the sending account swaps its signature, if the old one is still in the draft untouched.
let composeFrom = 0;
compose.addEventListener("focusin", () => { composeFrom = Number(field("from").value); });
compose.addEventListener("change", (e) => {
  if ((e.target as HTMLElement).getAttribute("name") !== "from") return;
  const before = signatureBlock(composeFrom), after = signatureBlock(Number(field("from").value));
  if (before && field("body").value.includes(before)) field("body").value = field("body").value.replace(before, after);
  composeFrom = Number(field("from").value);
});

const sigDialog = $<HTMLDialogElement>("sig");
const sigAccount = sigDialog.querySelector("select")!, sigText = sigDialog.querySelector("textarea")!;
function editSignature() {
  if (!accounts.length) return;
  sigAccount.replaceChildren(...accounts.map((a) => { const o = el("option", "", a.email) as HTMLOptionElement; o.value = String(a.id); return o; }));
  sigAccount.value = String(account ?? accounts[0].id);
  $("sig-for").hidden = accounts.length < 2;
  sigText.value = accounts.find((a) => String(a.id) === sigAccount.value)?.signature ?? "";
  sigDialog.showModal();
  sigText.focus();
}
sigAccount.addEventListener("change", () => { sigText.value = accounts.find((a) => String(a.id) === sigAccount.value)?.signature ?? ""; });
sigDialog.addEventListener("keydown", async (e) => {
  if (!((e.metaKey || e.ctrlKey) && e.key === "Enter")) return;
  e.preventDefault();
  await invoke("set_signature", { account: Number(sigAccount.value), text: sigText.value });
  accounts = await invoke<Account[]>("accounts");
  sigDialog.close();
  toast(sigText.value.trim() ? "signature saved" : "signature removed");
});

function closeCompose() {
  compose.hidden = true;
  suggestions = [];
  renderSuggest();
  render();
  list.focus();
  if (unsent) { const d = unsent; unsent = null; restoreDraft(d); }
}

/** Put a draft that could not be sent back on screen, exactly as it was. */
function restoreDraft(d: Draft) {
  if (!compose.hidden) { unsent = d; return; } // do not trample the draft being written; it reopens after
  openCompose({ from: Number(d.from), reply: d.replyTo ?? undefined });
  for (const n of ["to", "cc", "bcc", "subject", "body"] as const) field(n).value = d[n];
  draftFiles = d.files;
  renderFiles();
  field("body").focus();
}

const mailbox = (name: string, addr: string) => (name ? `${name.replace(/[<>,;"]/g, "").trim()} <${addr}>` : addr);
const addrs = (list: string) => list.split(",").map((x) => x.trim().toLowerCase()).filter(Boolean);

async function reply(mode: "reply" | "all" | "forward") {
  const id = open?.id ?? rows[cursor]?.id;
  if (!id) return;
  const m = await invoke<Full>("message", { id });
  const text = (m.body_text ?? "").trimEnd();
  const date = longDate.format(new Date(m.date * 1000));
  const subject = (prefix: string, has: RegExp) => (has.test(m.subject) ? m.subject : `${prefix} ${m.subject}`);
  if (mode === "forward") {
    // ponytail: forwards the text only; the original's attachments are not carried over.
    return openCompose({ from: m.account_id, subject: subject("Fwd:", /^fwd?:/i), body: `\n\n---------- Forwarded message ----------\nfrom: ${mailbox(m.from_name, m.from_addr)}\ndate: ${date}\nsubject: ${m.subject}\nto: ${m.to_addrs}\n\n${text}` });
  }
  const mine = new Set(accounts.map((a) => a.email.toLowerCase()));
  const to = m.reply_to || mailbox(m.from_name, m.from_addr);
  const already = new Set([m.from_addr, ...addrs(m.reply_to)]);
  const others = [...new Set([...addrs(m.to_addrs), ...addrs(m.cc_addrs)])].filter((x) => !mine.has(x) && !already.has(x));
  openCompose({
    from: m.account_id,
    to,
    cc: mode === "all" ? others.join(", ") : "",
    subject: subject("Re:", /^re:/i),
    body: `\n\nOn ${date}, ${m.from_name || m.from_addr} wrote:\n${text.split("\n").map((l) => "> " + l).join("\n")}`,
    reply: m.id,
  });
}

// The draft closes at once and the send carries on behind you; if it fails, the draft comes back with the reason.
// It waits out the undo window first: z in that time cancels it and reopens the draft.
// ponytail: waiting and in flight only in memory, so quitting within seconds of sending loses it. Queue sends in the database if that happens.
async function sendDraft() {
  const v = (n: string) => field(n).value;
  if (![v("to"), v("cc"), v("bcc")].some((x) => x.trim())) { toast("add a recipient"); return field("to").focus(); }
  const d: Draft = { from: v("from"), to: v("to"), cc: v("cc"), bcc: v("bcc"), subject: v("subject"), body: v("body"), replyTo, files: draftFiles };
  outgoing++;
  closeCompose();
  renderStatus();
  toast("sending  ·  z to undo");
  const undone = await new Promise<boolean>((done) => {
    const timer = setTimeout(() => done(false), UNDO_SEND);
    const undo = (undoSend = () => { clearTimeout(timer); done(true); });
    setTimeout(() => { if (undoSend === undo) undoSend = null; }, UNDO_SEND);
  });
  if (undone) {
    outgoing--;
    renderStatus();
    restoreDraft(d);
    return toast("send undone");
  }
  try {
    await invoke("send_mail", { account: Number(d.from), to: d.to, cc: d.cc, bcc: d.bcc, subject: d.subject, body: d.body, replyTo: d.replyTo, files: d.files.map(({ name, data }) => ({ name, data })) });
    toast("sent");
  } catch (err) {
    restoreDraft(d);
    toast(`not sent: ${err}`);
  } finally {
    outgoing--;
    renderStatus();
  }
}

function renderFiles() {
  $("c-files").replaceChildren(
    ...(draftFiles.length ? [el("span", "", "files:   ")] : []),
    ...draftFiles.map((f, i) => {
      const b = el("button", "", f.name) as HTMLButtonElement;
      b.type = "button";
      b.title = "Remove";
      b.append(el("span", "size", ` ${size(f.bytes)} ×`));
      b.onclick = () => { draftFiles.splice(i, 1); renderFiles(); };
      return b;
    }),
  );
}

async function attach(files: File[]) {
  for (const f of files) {
    if (draftFiles.reduce((n, x) => n + x.bytes, f.size) > MAX_ATTACH) { toast(`${f.name} would take the message over 25 MB`); continue; }
    const buf = new Uint8Array(await f.arrayBuffer());
    let bin = "";
    for (let i = 0; i < buf.length; i += 0x8000) bin += String.fromCharCode(...buf.subarray(i, i + 0x8000));
    draftFiles.push({ name: f.name, bytes: f.size, data: btoa(bin) });
  }
  renderFiles();
  field("body").focus();
}
picker.addEventListener("change", async () => { await attach([...(picker.files ?? [])]); picker.value = ""; });

// Drop files anywhere on the window: onto a draft they attach to it, otherwise they start a new one.
const hasFiles = (e: DragEvent) => !!e.dataTransfer && [...e.dataTransfer.types].includes("Files");
window.addEventListener("dragover", (e) => { if (hasFiles(e)) { e.preventDefault(); document.body.classList.add("dropping"); } });
window.addEventListener("dragleave", (e) => { if (!e.relatedTarget) document.body.classList.remove("dropping"); });
window.addEventListener("drop", (e) => {
  document.body.classList.remove("dropping");
  if (!hasFiles(e)) return;
  e.preventDefault(); // otherwise the web view would navigate to the dropped file
  if (compose.hidden) openCompose();
  if (!compose.hidden) void attach([...e.dataTransfer!.files]);
});

// Recipient autocomplete from everyone you have exchanged mail with.
let suggestions: [string, string][] = [];
let suggestIndex = 0;
let suggestFor: HTMLInputElement | null = null;
function renderSuggest() {
  suggest.hidden = !suggestions.length;
  if (suggestions.length && suggestFor) suggestFor.closest("label")!.after(suggest);
  suggest.replaceChildren(
    ...suggestions.map(([name, addr], i) => {
      const li = el("li", "", name || addr);
      if (name) li.append(el("span", "addr", addr));
      li.setAttribute("role", "option");
      li.setAttribute("aria-selected", String(i === suggestIndex));
      li.onmousedown = (e) => { e.preventDefault(); suggestIndex = i; acceptSuggest(); };
      return li;
    }),
  );
}
function acceptSuggest() {
  const pick = suggestions[suggestIndex];
  if (!pick || !suggestFor) return;
  const parts = suggestFor.value.split(",");
  parts[parts.length - 1] = (parts.length > 1 ? " " : "") + mailbox(pick[0], pick[1]);
  suggestFor.value = parts.join(",") + ", ";
  suggestions = [];
  renderSuggest();
}
compose.addEventListener("input", async (e) => {
  const t = e.target as HTMLInputElement;
  if (!["to", "cc", "bcc"].includes(t.name)) return;
  suggestFor = t;
  const token = t.value.split(",").pop()!.trim();
  const found = token ? await invoke<[string, string][]>("contacts", { query: token }) : [];
  if (suggestFor !== t || t.value.split(",").pop()!.trim() !== token) return; // a newer keystroke owns the list
  suggestions = found;
  suggestIndex = 0;
  renderSuggest();
});
compose.addEventListener("focusout", () => { suggestions = []; renderSuggest(); });
compose.addEventListener("submit", (e) => e.preventDefault());

function composeKey(e: KeyboardEvent) {
  const mod = e.metaKey || e.ctrlKey;
  if (suggestions.length) {
    if (e.key === "ArrowDown" || e.key === "ArrowUp") { suggestIndex = (suggestIndex + (e.key === "ArrowDown" ? 1 : suggestions.length - 1)) % suggestions.length; renderSuggest(); return e.preventDefault(); }
    if (e.key === "Enter" || e.key === "Tab") { acceptSuggest(); return e.preventDefault(); }
    if (e.key === "Escape") { suggestions = []; renderSuggest(); return e.preventDefault(); }
  }
  if (mod && e.key === "Enter") { void sendDraft(); return e.preventDefault(); }
  if (mod && e.shiftKey && e.key.toLowerCase() === "f") { // send from the next account
    const f = field("from") as unknown as HTMLSelectElement;
    f.selectedIndex = (f.selectedIndex + 1) % f.options.length;
    f.dispatchEvent(new Event("change", { bubbles: true }));
    return e.preventDefault();
  }
  if (mod && e.shiftKey && e.key.toLowerCase() === "a") { picker.click(); return e.preventDefault(); }
  if (e.key === "Enter" && e.target instanceof HTMLInputElement) return e.preventDefault(); // Enter in a header field is not "send"
  if (e.key === "Escape") {
    e.preventDefault();
    // A draft with something in it takes two presses to throw away.
    if (draftText() === pristine || performance.now() - discardArmed < 3000) return closeCompose();
    discardArmed = performance.now();
    toast("esc again to discard this draft");
  }
}

// ---------- search ----------

let searchTimer = 0;
searchBox.addEventListener("input", () => {
  clearTimeout(searchTimer);
  searchTimer = setTimeout(() => {
    query = searchBox.value.trim();
    cursor = 0;
    list.scrollTop = 0;
    selected.clear();
    if (readerRequest) closeReader();
    void reload();
  }, 40);
});
function clearSearch() {
  searchBox.value = "";
  query = "";
  selected.clear();
}

// ---------- commands ----------

const commands: Command[] = [
  { name: "Next conversation", keys: "j", run: () => move(1) },
  { name: "Previous conversation", keys: "k", run: () => move(-1) },
  { name: "Open conversation", keys: "Enter", run: () => void openMessage() },
  { name: "Back to list", keys: "Escape", run: back },
  { name: "Archive (from new senders: also accepts the sender to the inbox)", keys: "e", run: () => void archive() },
  { name: "Trash", keys: "#", run: () => void act("trash") },
  { name: "Block sender and report as spam", keys: "!", run: () => void screen("block_spam") },
  { name: "Mark this message as spam (no block)", keys: "", run: () => void act("spam") },
  { name: "Toggle read", keys: "u", run: () => { const r = rows[cursor]; if (r) void act(r.seen ? "unseen" : "seen", targets(), true); } },
  { name: "Mark all as read (everything in this view)", keys: "", run: () => void act("seen", rows.filter((r) => !r.seen).map((r) => r.id)) },
  { name: "Mark all as done (read and archive everything in this view)", keys: "", run: () => void act("done", rows.map((r) => r.id)) },
  { name: "Toggle star", keys: "s", run: () => { const r = rows[cursor]; if (r) void act(r.flagged ? "unflag" : "flag", targets(), true); } },
  { name: "Select conversation", keys: "x", run: () => { const r = rows[cursor]; if (!r) return; selected.has(r.id) ? selected.delete(r.id) : selected.add(r.id); move(1); } },
  { name: "Select all", keys: "⌘a", run: () => { rows.forEach((r) => selected.add(r.id)); render(); } },
  { name: "Undo", keys: "z", run: async () => { if (undoSend) { const u = undoSend; undoSend = null; return u(); } if (lastSnooze && Date.now() - lastSnooze.at < 6000) return void snooze(0, lastSnooze.ids); const label = await invoke<string | null>("undo"); toast(label ? `Undone: ${label}` : "Nothing to undo"); } },
  { name: "Remind me later", keys: "h", run: remindPrompt },
  { name: "Undo send", keys: "", run: () => { if (undoSend) { const u = undoSend; undoSend = null; u(); } else toast("nothing waiting to send"); } },
  { name: "Search", keys: "/", run: () => { searchBox.focus(); searchBox.select(); } },
  { name: "Compose", keys: "c", run: () => openCompose() },
  { name: "Reply", keys: "r", run: () => void reply("reply") },
  { name: "Reply all", keys: "R", run: () => void reply("all") },
  { name: "Forward", keys: "f", run: () => void reply("forward") },
  { name: "Save attachments to Downloads", keys: "d", run: () => { const id = open?.id ?? rows[cursor]?.id; if (id) void invoke("save_attachments", { id, index: null }); } },
  { name: "Accept sender", keys: "a", run: () => void screen("allow") },
  { name: "Mark sender as important", keys: "p", run: () => void screen("important") },
  { name: "Mark sender as notification", keys: "n", run: () => void screen("notify") },
  { name: "Mark sender as reference (newsletters, reading)", keys: "l", run: () => void screen("news") },
  { name: "Block sender", keys: "b", run: () => void screen("block") },
  { name: "Block sender's whole domain", keys: "", run: () => void screen("block_domain") },
  { name: "Go to important", keys: "g p", run: () => goView("important") },
  { name: "Go to inbox", keys: "g i", run: () => goView("inbox") },
  { name: "Go to notifications", keys: "g n", run: () => goView("notify") },
  { name: "Go to reference", keys: "g l", run: () => goView("news") },
  { name: "Go to new senders", keys: "g s", run: () => goView("new") },
  { name: "Go to later (reminders waiting)", keys: "g h", run: () => goView("later") },
  { name: "Go to blocked (mail from blocked senders, in Trash)", keys: "", run: () => goView("blocked") },
  { name: "Go to spam", keys: "", run: () => goView("spam") },
  { name: "Check for updates", keys: "", run: () => void checkUpdate(true) },
  { name: "Update Zero and restart", keys: "", run: () => void installUpdate() },
  { name: "Go to top", keys: "g g", run: () => move(-rows.length) },
  { name: "Go to bottom", keys: "G", run: () => move(rows.length) },
  { name: "Show mail in its original colours / dark (toggle)", keys: "o", run: () => { asIs = !asIs; localStorage.setItem("mailAsIs", asIs ? "1" : "0"); if (open) void openMessage(); } },
  { name: "Load remote images (always for this sender)", keys: "i", run: () => { if (open) { imagesOk.add(open.from_addr); localStorage.setItem("imageSenders", JSON.stringify([...imagesOk])); void openMessage(); } } },
  { name: "Add account", keys: "", run: showSetup },
  { name: "Edit signature", keys: "", run: editSignature },
  { name: "Set account icon", keys: "", run: () => { const a = accounts.find((x) => x.id === account); a ? pickIcon(a) : pickAccount("icon for which account", pickIcon); } },
  { name: "Set default account for new mail", keys: "", run: () => pickAccount("write new mail from", (a) => { defaultAccount = a.id; localStorage.setItem("defaultAccount", String(a.id)); toast(`new mail is written from ${a.email}`); }) },
  { name: "Dismiss failed actions", keys: "", run: async () => { for (const j of jobs) if (j.failed && j.pending === 0) await invoke("clear_job", { id: j.id }); } },
  { name: "Command palette", keys: "⌘k", run: () => openPalette() },
  ...Array.from({ length: 10 }, (_, i) => ({ name: i ? `Show only account ${i}` : "Show all accounts (unified inbox)", keys: `⌘${i}`, run: () => switchAccount(i) })),
];
const byKeys = new Map(commands.filter((c) => c.keys).map((c) => [c.keys, c]));

function goView(to: View) {
  view = to;
  renderViews();
  clearSearch();
  cursor = 0;
  list.scrollTop = 0;
  if (readerRequest) closeReader();
  void reload();
}

function back() {
  if (!setup.hidden && accounts.length) { setup.hidden = true; list.hidden = false; render(); }
  else if (readerRequest) closeReader();
  else if (selected.size) { selected.clear(); render(); }
  else if (query) { clearSearch(); void reload(); }
  else if (view !== "inbox") goView("inbox");
}

let chord = "";
let chordTimer = 0;
function onKey(e: KeyboardEvent) {
  if (palette.open || sigDialog.open) return;
  if (!compose.hidden) return composeKey(e);
  const typing = e.target instanceof HTMLInputElement;
  if (e.key === "Escape") {
    if (typing) (e.target as HTMLElement).blur();
    if (e.target === searchBox) list.focus();
    else back();
    return e.preventDefault();
  }
  if (e.target === searchBox && (e.key === "Enter" || e.key === "ArrowDown")) { searchBox.blur(); return e.preventDefault(); }
  // In a message, arrows / space / page keys scroll it; j and k still step to the next and previous conversation.
  const scroll: Record<string, object> = { ArrowDown: { line: 1 }, ArrowUp: { line: -1 }, " ": { page: e.shiftKey ? -1 : 1 }, PageDown: { page: 1 }, PageUp: { page: -1 } };
  if (open && !typing && !e.metaKey && scroll[e.key]) {
    frame.contentWindow?.postMessage({ zero: frameToken, ...scroll[e.key] }, "*");
    return e.preventDefault();
  }
  let key = e.key === "ArrowDown" ? "j" : e.key === "ArrowUp" ? "k" : e.key;
  if (e.metaKey || e.ctrlKey) key = "⌘" + key.toLowerCase();
  else if (typing || e.altKey) return;
  const cmd = byKeys.get(chord ? `${chord} ${key}` : key);
  clearTimeout(chordTimer);
  if (cmd) { chord = ""; e.preventDefault(); return void cmd.run(); }
  // First half of a two-key command such as "g i".
  chord = !chord && [...byKeys.keys()].some((k) => k.startsWith(key + " ")) ? key : "";
  if (chord) { e.preventDefault(); chordTimer = setTimeout(() => (chord = ""), 1200); }
}
window.addEventListener("keydown", onKey);

// ---------- palette ----------

let pMatches: Command[] = [];
let pIndex = 0;
const commandMatches = (q: string) => commands.filter((c) => c.name.toLowerCase().includes(q) && !(c.name.startsWith("Show only account") && Number(c.keys.slice(1)) > accounts.length));
let pSource = commandMatches; // what the prompt lists for the text typed: commands, or times for "remind me"
function openPalette(source = commandMatches, placeholder = "command") {
  pSource = source;
  pInput.placeholder = placeholder;
  pInput.value = "";
  pIndex = 0;
  if (!palette.open) palette.showModal();
  renderPalette();
}
function renderPalette() {
  pMatches = pSource(pInput.value.toLowerCase());
  pIndex = Math.min(pIndex, Math.max(0, pMatches.length - 1));
  pList.replaceChildren(
    ...pMatches.map((c, i) => {
      const li = el("li", "", c.name);
      li.setAttribute("role", "option");
      li.setAttribute("aria-selected", String(i === pIndex));
      li.append(el("kbd", "", c.keys));
      li.onclick = () => { palette.close(); c.run(); };
      return li;
    }),
  );
  pList.children[pIndex]?.scrollIntoView({ block: "nearest" });
}
pInput.addEventListener("input", () => { pIndex = 0; renderPalette(); });
pInput.addEventListener("keydown", (e) => {
  if (e.key === "ArrowDown" || e.key === "ArrowUp") { pIndex = (pIndex + (e.key === "ArrowDown" ? 1 : pMatches.length - 1)) % Math.max(1, pMatches.length); renderPalette(); e.preventDefault(); }
  else if (e.key === "Enter") { const c = pMatches[pIndex]; palette.close(); c?.run(); e.preventDefault(); }
});

// ---------- boot ----------

list.addEventListener("scroll", () => renderRows(true), { passive: true });
window.addEventListener("resize", () => render());
document.addEventListener("visibilitychange", () => { if (!document.hidden && stale) { stale = false; reloadSoon(); } });
list.addEventListener("click", (e) => {
  const row = (e.target as Element).closest<HTMLElement>(".row");
  if (!row) return;
  cursor = Number(row.dataset.i);
  void openMessage();
});

async function start() {
  accounts = await invoke<Account[]>("accounts");
  renderTabs();
  if (!accounts.length) return showSetup();
  // Open on what matters: important mail if any is waiting, otherwise the inbox.
  const counts = await invoke<typeof waiting>("counts", { account });
  if (counts.important) view = "important";
  await reload(counts);
}

document.documentElement.classList.toggle("mac", navigator.userAgent.includes("Mac")); // leaves room for the window controls
searchBox.placeholder = "/ search";
void listen("changed", reloadSoon);

// Updates ask, they never interrupt: a new release shows as one quiet line in the status bar until you say yes.
// ponytail: looks at launch and once a day. Mail in an open draft is lost on the restart; the command says so.
let newVersion = "";
async function checkUpdate(asked = false) {
  try {
    newVersion = (await invoke<string | null>("update", { install: false })) ?? "";
    renderStatus();
    if (asked) toast(newVersion ? `Zero ${newVersion} is out  ·  ⌘K → update` : "Zero is up to date");
  } catch (err) {
    if (asked) toast(`update check failed: ${err}`);
  }
}
async function installUpdate() {
  if (!newVersion) return void checkUpdate(true);
  if (!compose.hidden) return toast("send or discard your draft first");
  if (outgoing) return toast("still sending  ·  try again in a moment"); // the restart would drop a send that has not left yet
  toast(`downloading Zero ${newVersion}…  it restarts by itself`);
  try { await invoke("update", { install: true }); } catch (err) { toast(`update failed: ${err}`); }
}
void checkUpdate();
setInterval(() => void checkUpdate(), 864e5);
void listen<string>("notice", (e) => toast(e.payload));
void listen<[number, string]>("status", (e) => { statuses.set(e.payload[0], e.payload[1]); renderStatus(); });
void start();
