// Drives the built UI with a fake backend and checks every key flow. Runs in WebKit by default, the engine
// the app really uses (Chrome hides bugs: it fires parent listeners inside sandboxed frames, WebKit does not).
// Run through scripts/test-ui.sh.
import { chromium, webkit } from "playwright-core";
import assert from "node:assert/strict";
const browser = await (process.env.ENGINE === "chrome" ? chromium.launch({ channel: "chrome", headless: true }) : webkit.launch());
const page = await browser.newPage({ viewport: { width: 1100, height: 700 } });
const errors = [];
page.on("pageerror", (e) => errors.push(String(e)));
page.on("console", (m) => m.type() === "error" && errors.push(m.text()));
await page.addInitScript(() => {
  const mk = (i) => ({ id: i, account_id: 1, subject: "Subject " + i, from_name: i % 2 ? "Cold Caller" : "", from_addr: "sdr" + i + "@outbound.io", date: 1796292000 - i * 3600, seen: i % 3 === 0, flagged: i === 2, snippet: "snippet " + i, count: i === 1 ? 3 : 1 });
  let rows = Array.from({ length: 5000 }, (_, i) => mk(i + 1));
  window.calls = [];
  const cbs = {};
  window.__TAURI_INTERNALS__ = {
    transformCallback: (f) => { const id = Math.random(); cbs[id] = f; return id; },
    unregisterCallback: () => {},
    invoke: async (cmd, args) => {
      window.calls.push([cmd, args]);
      if (cmd === "send_mail" && window.failSend) { window.failSend = false; await new Promise((r) => (window.releaseSend = r)); throw "server said no"; }
      if (cmd === "set_signature") { window.signature = args.text; return null; }
      if (cmd === "accounts") return [{ id: 1, email: "a@x.com", name: "A", signature: window.signature ?? "" }, { id: 2, email: "b@y.com", name: "B", signature: "" }];
      if (cmd === "inbox") return rows;
      if (cmd === "search" && args.query === window.holdQuery) await new Promise((resolve) => { window.releaseSearch = resolve; });
      if (cmd === "search") return rows.filter((r) => r.subject.includes(args.query)).slice(0, 200);
      if (cmd === "jobs") return []; if (cmd === "counts") return { inbox: rows.length, new: 2 }; if (cmd === "screen") return "x@y.z";
      if (cmd === "message" && window.holdMessage) {
        window.holdMessage = false;
        await new Promise((resolve) => { window.releaseMessage = resolve; });
      }
      if (cmd === "message") { const r = rows.find((x) => x.id === args.id); return { ...r, to_addrs: "a@x.com, team@work.com", cc_addrs: "boss@work.com, b@y.com", reply_to: "", message_id: "m" + r.id, attachments: r.id === 6 ? '[["deck.pdf",2048]]' : "", list_unsub: "", body_text: "hi", body_html: '<p id="b">Hello <a href="https://example.com/x">link</a><img src="https://t.co/p.gif"><script>parent.hacked=1</' + 'script></p>' }; }
      if (cmd === "act") { if (["archive", "done", "trash", "spam"].includes(args.action)) rows = rows.filter((r) => !args.ids.includes(r.id)); setTimeout(() => window.dispatchEvent(new Event("mock-changed"))); return null; }
      if (cmd === "undo") return "Archived";
      if (cmd === "update") return args.install || !window.newRelease ? null : "9.9.9";
      if (cmd === "contacts") return args.query.toLowerCase().startsWith("an") ? [["Ana Torres", "ana@friend.org"], ["", "andy@work.com"]] : [];
      if (cmd === "plugin:event|listen") { if (args.event === "changed") window.addEventListener("mock-changed", () => cbs[args.handler]({ event: "changed", payload: null, id: 1 })); return 1; }
      return null;
    },
  };
  window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: () => {} };
});
await page.goto(process.argv[2]);
await page.waitForSelector(".row");
const cursorText = () => page.$eval(".row.cursor .subject", (e) => e.textContent);
const cursorIs = (t) => page.waitForFunction((t) => document.querySelector(".row.cursor .subject")?.textContent === t, t, { timeout: 5000 });
const subjectIs = (t) => page.waitForFunction((t) => document.querySelector("#r-subject").textContent === t, t, { timeout: 5000 });
const acts = () => page.evaluate(() => window.calls.filter((c) => c[0] === "act").map((c) => [c[1].action, c[1].ids]));
const step = (name) => console.log("ok:", name);
// A send leaves 6 seconds after cmd+enter (the undo window): wait for the next one to actually go out.
let sends = 0;
const lastSend = async () => { await page.waitForFunction((n) => window.calls.filter((c) => c[0] === "send_mail").length > n, sends, { timeout: 10000 }); sends++; return page.evaluate(() => window.calls.filter((c) => c[0] === "send_mail").at(-1)[1]); };

// Virtualized: 5000 conversations, only a screenful in the DOM.
assert.ok((await page.$$(".row")).length < 60);
assert.equal(await cursorText(), "Subject 1");
assert.equal(await page.$$eval("#tabs button", (b) => b.length), 0); // unified: no per-account tabs
assert.deepEqual(await page.$$eval("#views button", (b) => b.map((x) => x.dataset.view + ":" + x.getAttribute("aria-current"))), ["important:false", "inbox:true", "notify:false", "news:false", "new:false", "later:false"]);
step("list renders virtualized, unified across accounts");

await page.keyboard.press("j"); await page.keyboard.press("j"); await page.keyboard.press("k");
assert.equal(await cursorText(), "Subject 2");
await page.keyboard.press("Shift+G");
assert.equal(await cursorText(), "Subject 5000");
await page.keyboard.press("g"); await page.keyboard.press("g");
assert.equal(await cursorText(), "Subject 1");
step("j / k / G / g g");

await page.keyboard.press("e");
await cursorIs("Subject 2");
assert.deepEqual((await acts()).at(-1), ["archive", [1]]);
assert.match(await page.textContent("#toast"), /undo/i);
step("e archives and the next conversation slides under the cursor");

await page.keyboard.press("x"); await page.keyboard.press("x"); await page.keyboard.press("#");
await cursorIs("Subject 4");
assert.deepEqual((await acts()).at(-1), ["trash", [2, 3]]);
step("x x # trashes a selection");

await page.keyboard.press("Enter");
await page.waitForSelector("#reader:not([hidden])");
await subjectIs("Subject 4");
assert.deepEqual((await acts()).at(-1), ["seen", [4]]);
// The message frame must end above the footer, or the last lines of a long mail can never be scrolled into view.
assert.ok(await page.evaluate(() => document.querySelector("#r-body").getBoundingClientRect().bottom <= document.querySelector("footer").getBoundingClientRect().top + 1), "message frame runs under the footer");
const frame = page.frameLocator("#r-body");
assert.equal((await frame.locator("#b").innerText()).trim(), "Hello link");
assert.equal(await page.evaluate(() => window.hacked), undefined);
assert.equal(await frame.locator("img").evaluate((i) => i.naturalWidth), 0);
assert.match(await page.textContent("#r-note"), /images blocked/i);
step("reader opens, marks read, runs no scripts, blocks remote images");

await frame.locator("#b").click({ position: { x: 2, y: 2 } });
await page.keyboard.press("j");
await subjectIs("Subject 5");
await page.keyboard.press("e");
await subjectIs("Subject 6");
assert.deepEqual((await acts()).filter((a) => a[0] === "archive").at(-1), ["archive", [5]]);
await page.keyboard.press("Escape");
await page.waitForSelector("#reader", { state: "hidden" });
assert.equal(await cursorText(), "Subject 6");
step("keys work after clicking inside a message; e archives and advances; Esc returns");

// A slow read must lose to the next navigation, including Escape before the reader first appears.
for (const key of ["j", "Escape"]) {
  await page.evaluate(() => { window.holdMessage = true; window.releaseMessage = null; });
  await page.keyboard.press("Enter");
  await page.waitForFunction(() => !!window.releaseMessage);
  await page.keyboard.press(key);
  if (key === "j") await subjectIs("Subject 7");
  await page.evaluate(async () => { window.releaseMessage(); await new Promise((r) => setTimeout(r, 0)); });
  if (key === "j") {
    assert.equal(await page.textContent("#r-subject"), "Subject 7");
    await page.keyboard.press("Escape");
  }
  assert.ok(await page.locator("#reader").isHidden());
}
step("a slow reader response cannot reverse a later navigation or Escape");

const before = (await acts()).length;
await page.keyboard.press("/");
await page.keyboard.type("Subject 49");
await page.waitForFunction(() => document.querySelectorAll(".row").length > 0 && [...document.querySelectorAll(".row .subject")].every((s) => s.textContent.includes("Subject 49")));
assert.equal((await acts()).length, before);
await page.keyboard.press("Enter"); await page.keyboard.press("j");
assert.equal(await cursorText(), "Subject 490");
await page.keyboard.press("Escape");
await page.waitForFunction(() => document.querySelector("#search").value === "" && document.querySelector(".row .subject")?.textContent === "Subject 4");
step("search: typing is not treated as commands, Esc returns to the inbox");

// An older search can finish after the user has already chosen another query.
await page.evaluate(() => { window.holdQuery = "Subject 71"; });
await page.fill("#search", "Subject 71");
await page.waitForFunction(() => !!window.releaseSearch);
await page.fill("#search", "Subject 82");
await cursorIs("Subject 82");
await page.evaluate(async () => { window.releaseSearch(); await new Promise((r) => setTimeout(r, 0)); });
assert.equal(await cursorText(), "Subject 82");
await page.keyboard.press("Enter");
await page.keyboard.press("Escape");
await page.waitForFunction(() => document.querySelector("#search").value === "" && document.querySelector(".row .subject")?.textContent === "Subject 4");
step("late search results cannot replace the current list");

await page.keyboard.press("Meta+k");
await page.waitForSelector("#palette[open]");
await page.keyboard.type("undo"); await page.keyboard.press("Enter");
await page.waitForFunction(() => /Undone: Archived/.test(document.querySelector("#toast").textContent));
await page.keyboard.press("Meta+k"); await page.keyboard.type("add acc"); await page.keyboard.press("Enter");
await page.waitForSelector("#setup:not([hidden])");
await page.keyboard.type("me@gmail.com");
assert.equal(await page.inputValue('[name="host"]'), "imap.gmail.com");
await page.keyboard.press("Escape"); await page.keyboard.press("Escape");
await page.waitForSelector("#list:not([hidden])");
step("palette runs commands; add-account form guesses the server");

// New senders: filing (n / l / p) moves the conversation to that view without archiving it.
const lastScreen = () => page.evaluate(() => window.calls.filter((c) => c[0] === "screen").at(-1)[1]);
await page.keyboard.press("g"); await page.keyboard.press("s");
await page.waitForFunction(() => document.body.dataset.view === "new");
await page.waitForSelector(".row.cursor .subject");
const actsBeforeFiling = (await acts()).length;
const filedRow = await cursorText();
await page.keyboard.press("n");
await page.waitForFunction((t) => document.querySelector(".row.cursor .subject")?.textContent !== t, filedRow);
assert.equal((await lastScreen()).verdict, "notify");
assert.equal((await acts()).length, actsBeforeFiling, "filing a sender must not archive");
step("n files a new sender: the conversation leaves new senders, not archived");

// e on a new sender: the sender goes to the inbox and the conversation is archived.
await page.keyboard.press("e");
await page.waitForFunction(() => /→ inbox, archived/.test(document.querySelector("#toast").textContent));
const accepted = await lastScreen();
assert.equal(accepted.verdict, "allow");
assert.deepEqual((await acts()).at(-1), ["archive", [accepted.id]]);
await page.keyboard.press("g"); await page.keyboard.press("i");
await page.waitForFunction(() => document.body.dataset.view === "inbox");
step("e on a new sender accepts them to the inbox and archives");

// Signature: set from the palette, then it is in new drafts under the cursor and above the quote in replies.
await page.keyboard.press("Meta+k"); await page.keyboard.type("signature"); await page.keyboard.press("Enter");
await page.waitForSelector("#sig[open]");
await page.keyboard.type("Arturo\nZero Mail");
await page.keyboard.press("Meta+Enter");
await page.waitForSelector("#sig", { state: "hidden" });
assert.deepEqual(await page.evaluate(() => window.calls.filter((c) => c[0] === "set_signature").at(-1)[1]), { account: 1, text: "Arturo\nZero Mail" });
await page.keyboard.press("c");
await page.waitForSelector("#compose:not([hidden])");
assert.equal(await page.inputValue('[name="body"]'), "\n\n-- \nArturo\nZero Mail");
await page.keyboard.press("Escape");
await page.waitForSelector("#compose", { state: "hidden" });
await page.evaluate(() => { window.signature = ""; });
await page.keyboard.press("Meta+k"); await page.keyboard.type("signature"); await page.keyboard.press("Enter");
await page.waitForSelector("#sig[open]");
await page.keyboard.press("Meta+a"); await page.keyboard.press("Backspace"); await page.keyboard.press("Meta+Enter");
await page.waitForSelector("#sig", { state: "hidden" });
step("signature: saved from the palette, added to new drafts, removable");

// Dropping a file on the window starts a draft with it attached; cmd+enter sends it along.
const drop = await page.evaluateHandle(() => { const dt = new DataTransfer(); dt.items.add(new File(["hello"], "notes.txt", { type: "text/plain" })); return dt; });
await page.dispatchEvent("main", "dragover", { dataTransfer: drop });
await page.waitForSelector("body.dropping");
await page.dispatchEvent("main", "drop", { dataTransfer: drop });
await page.waitForSelector("#c-files button");
assert.match(await page.textContent("#c-files"), /notes\.txt 5 B/);
assert.equal(await page.evaluate(() => document.body.classList.contains("dropping")), false);
await page.click('[name="to"]'); await page.keyboard.type("x@y.z");
await page.keyboard.press("Meta+Enter");
await page.waitForSelector("#compose", { state: "hidden" });
assert.deepEqual((await lastSend()).files, [{ name: "notes.txt", data: "aGVsbG8=" }]);
step("drag and drop: a dropped file starts a draft and is sent as an attachment");

// Compose: autocomplete a recipient, type, send. Keys typed in a draft are text, never commands.
await page.keyboard.press("c");
await page.waitForSelector("#compose:not([hidden])");
await page.keyboard.type("an");
await page.waitForSelector("#c-suggest li");
await page.keyboard.press("ArrowDown"); await page.keyboard.press("ArrowUp"); await page.keyboard.press("Enter");
assert.equal(await page.inputValue('[name="to"]'), "Ana Torres <ana@friend.org>, ");
await page.keyboard.press("Tab"); await page.keyboard.press("Tab"); await page.keyboard.press("Tab");
await page.keyboard.type("hello e j #");
await page.keyboard.press("Tab");
await page.keyboard.type("body text");
const actsBefore = (await acts()).length;
await page.keyboard.press("Escape");
await page.waitForFunction(() => /esc again/.test(document.querySelector("#toast").textContent));
assert.equal(await page.isVisible("#compose"), true);
await page.keyboard.press("Meta+Enter");
await page.waitForSelector("#compose", { state: "hidden" });
const sent = await lastSend();
assert.deepEqual([sent.to, sent.subject, sent.body, sent.replyTo, sent.account], ["Ana Torres <ana@friend.org>, ", "hello e j #", "body text", null, 1]);
assert.equal((await acts()).length, actsBefore);
step("compose: autocomplete, typing is text, guarded discard, cmd+enter sends");

// Reply all from an open message: sender in To, everyone else but me in Cc, quoted text, threaded.
await page.keyboard.press("Enter");
await page.waitForSelector("#reader:not([hidden])");
const openSubject = await page.textContent("#r-subject");
await page.keyboard.press("Shift+R");
await page.waitForSelector("#compose:not([hidden])");
assert.equal(await page.inputValue('[name="cc"]'), "team@work.com, boss@work.com");
assert.equal(await page.inputValue('[name="subject"]'), "Re: " + openSubject);
assert.match(await page.inputValue('[name="body"]'), /wrote:\n> hi$/);
await page.keyboard.type("ok");
await page.keyboard.press("Meta+Enter");
await page.waitForSelector("#compose", { state: "hidden" });
const re = await lastSend();
assert.ok(re.body.startsWith("ok\n\nOn ") && typeof re.replyTo === "number" && /@outbound\.io>?$/.test(re.to));
await page.keyboard.press("Escape");
await page.waitForSelector("#reader", { state: "hidden" });
step("reply all: recipients, quote, threading");

// Sending never holds the window: the draft closes at once, and a failed send hands it back intact.
await page.evaluate(() => { window.failSend = true; });
await page.keyboard.press("c");
await page.waitForSelector("#compose:not([hidden])");
await page.keyboard.type("an"); await page.waitForSelector("#c-suggest li"); await page.keyboard.press("Enter");
await page.fill('[name="body"]', "slow one");
await page.keyboard.press("Meta+Enter");
await page.waitForSelector("#compose", { state: "hidden" });
assert.match(await page.textContent("#status"), /sending/);
await page.keyboard.press("j"); // the list answers while the send is still out
await page.waitForFunction(() => window.releaseSend, null, { timeout: 10000 });
await page.evaluate(() => window.releaseSend());
await page.waitForSelector("#compose:not([hidden])");
assert.match(await page.textContent("#toast"), /not sent: server said no/);
assert.deepEqual([await page.inputValue('[name="to"]'), await page.inputValue('[name="body"]')], ["Ana Torres <ana@friend.org>, ", "slow one"]);
assert.equal(await page.textContent("#status"), "");
await page.keyboard.press("Escape"); await page.keyboard.press("Escape");
await page.waitForSelector("#compose", { state: "hidden" });
step("send runs in the background; a failed send reopens the draft");

// z inside the undo window: nothing is sent and the draft is back.
const sendsBefore = await page.evaluate(() => window.calls.filter((c) => c[0] === "send_mail").length);
await page.keyboard.press("c");
await page.waitForSelector("#compose:not([hidden])");
await page.keyboard.type("an"); await page.waitForSelector("#c-suggest li"); await page.keyboard.press("Enter");
await page.fill('[name="body"]', "too hasty");
await page.keyboard.press("Meta+Enter");
await page.waitForSelector("#compose", { state: "hidden" });
assert.match(await page.textContent("#toast"), /z to undo/);
await page.keyboard.press("e"); // reply-then-archive: the send still has first claim on z
await page.keyboard.press("z");
await page.waitForSelector("#compose:not([hidden])");
assert.equal(await page.inputValue('[name="body"]'), "too hasty");
await page.keyboard.press("Escape"); await page.keyboard.press("Escape");
await page.waitForSelector("#compose", { state: "hidden" });
await page.waitForTimeout(6500);
assert.equal(await page.evaluate(() => window.calls.filter((c) => c[0] === "send_mail").length), sendsBefore);
assert.equal(await page.textContent("#status"), "");
step("z within 6 seconds calls a send back");

// Two accounts: every row says whose it is, an account gets an icon, and new mail starts from the default you pick.
assert.equal(await page.$$eval(".row .acct", (b) => b.length), await page.$$eval(".row", (b) => b.length));
await page.keyboard.press("Meta+k"); await page.keyboard.type("account icon"); await page.keyboard.press("Enter");
await page.keyboard.type("b@y"); await page.keyboard.press("Enter");
await page.keyboard.type("work"); await page.keyboard.press("Enter");
await page.waitForFunction(() => window.calls.some((c) => c[0] === "set_icon"));
assert.deepEqual(await page.evaluate(() => window.calls.find((c) => c[0] === "set_icon")[1]), { account: 2, icon: "◆" });
await page.waitForSelector("#palette:not([open])", { state: "attached" });
await page.keyboard.press("Meta+k"); await page.keyboard.type("default account"); await page.keyboard.press("Enter");
await page.keyboard.type("b@y"); await page.keyboard.press("Enter");
await page.waitForFunction(() => /written from b@y\.com/.test(document.querySelector("#toast").textContent));
await page.keyboard.press("c");
await page.waitForSelector("#compose:not([hidden])");
assert.equal(await page.inputValue('[name="from"]'), "2");
await page.keyboard.press("Meta+Shift+f");
assert.equal(await page.inputValue('[name="from"]'), "1");
await page.keyboard.press("Escape");
await page.waitForSelector("#compose", { state: "hidden" });
step("accounts: icon on every row, icon picker, default account for new mail, cmd+shift+f switches sender");

// Remind me: h asks when, the conversation leaves until then, z brings it back. The clock is pinned to Thu Dec 3 2026, 10:00.
await page.clock.setFixedTime(new Date(2026, 11, 3, 10, 0));
await page.keyboard.press("h");
await page.waitForSelector("#palette[open]");
assert.deepEqual(await page.$$eval("#p-list li", (l) => l.map((x) => x.firstChild.textContent)), ["Later today", "Tonight", "Tomorrow", "This weekend", "Next week", "Next month"]);
const fmt = (ms) => page.evaluate((ms) => new Intl.DateTimeFormat(undefined, { weekday: "short", month: "short", day: "numeric", hour: "numeric", minute: "2-digit" }).format(ms), ms);
for (const [text, ...ymdhm] of [["2h", 2026, 11, 3, 12, 0], ["tomorrow 3pm", 2026, 11, 4, 15, 0], ["fri", 2026, 11, 4, 8, 0], ["thursday", 2026, 11, 10, 8, 0], ["next week", 2026, 11, 7, 8, 0], ["weekend", 2026, 11, 5, 8, 0],
  ["dec 12 9:30", 2026, 11, 12, 9, 30], ["9am", 2026, 11, 4, 9, 0], ["3d", 2026, 11, 6, 8, 0], ["jan 5", 2027, 0, 5, 8, 0], ["in 2 weeks at noon", 2026, 11, 17, 12, 0], ["tonight", 2026, 11, 3, 19, 0]]) {
  await page.fill("#p-input", text);
  assert.equal(await page.textContent("#p-list li kbd"), await fmt(new Date(...ymdhm).getTime()), text);
}
for (const text of ["blah", "5", "today", "tomorrow blah"]) {
  await page.fill("#p-input", text);
  assert.match(await page.textContent("#p-list li"), /^try:/, text);
}
const snoozed = await cursorText();
await page.fill("#p-input", "tomorrow 3pm");
await page.keyboard.press("Enter");
await page.waitForFunction((t) => document.querySelector(".row.cursor .subject")?.textContent !== t, snoozed);
const snoozes = () => page.evaluate(() => window.calls.filter((c) => c[0] === "snooze").map((c) => c[1]));
assert.deepEqual((await snoozes()).map((c) => [c.ids.length, c.until]), [[1, new Date(2026, 11, 4, 15, 0).getTime() / 1000]]);
assert.match(await page.textContent("#toast"), /z to undo/);
await page.keyboard.press("z");
await page.waitForFunction(() => /back in the inbox/.test(document.querySelector("#toast").textContent));
assert.equal((await snoozes()).at(-1).until, 0);
await page.keyboard.press("g"); await page.keyboard.press("h");
await page.waitForFunction(() => document.querySelector('#views [data-view="later"]').getAttribute("aria-current") === "true");
await page.keyboard.press("g"); await page.keyboard.press("i");
step("h: reads times, snoozes, z brings it back, g h shows what is waiting");

await page.keyboard.press("Meta+2");
await page.waitForFunction(() => window.calls.filter((c) => c[0] === "inbox").at(-1)[1].account === 2);
assert.match(await page.textContent("#tabs button"), /only b@y\.com/);
await page.keyboard.press("Meta+0");
await page.waitForFunction(() => window.calls.filter((c) => c[0] === "inbox").at(-1)[1].account === null && !document.querySelector("#tabs button"));
step("cmd+2 narrows to one account and says so; cmd+0 is the unified inbox again");

await page.keyboard.press("Meta+k"); await page.keyboard.type("go to spam"); await page.keyboard.press("Enter");
await page.waitForFunction(() => window.calls.filter((c) => c[0] === "inbox").at(-1)[1].view === "spam" && document.body.dataset.view === "spam");
await page.keyboard.press("a"); // not spam: accept the sender and fetch the mail back
await page.waitForFunction(() => /back to the inbox/.test(document.querySelector("#toast").textContent));
assert.equal((await acts()).at(-1)[0], "inbox");
await page.keyboard.press("Meta+k"); await page.keyboard.type("go to blocked"); await page.keyboard.press("Enter");
await page.waitForFunction(() => window.calls.filter((c) => c[0] === "inbox").at(-1)[1].view === "blocked");
await page.keyboard.press("Escape");
await page.waitForFunction(() => document.body.dataset.view === "inbox");
step("cmd+k: go to spam and go to blocked; a brings a conversation back to the inbox");

await page.evaluate(() => (window.newRelease = true));
await page.keyboard.press("Meta+k"); await page.keyboard.type("check for updates"); await page.keyboard.press("Enter");
await page.waitForFunction(() => /Zero 9\.9\.9 is out/.test(document.querySelector("#status").textContent)); // asked quietly, nothing installed yet
assert.ok(await page.evaluate(() => !window.calls.some((c) => c[0] === "update" && c[1].install)));
await page.keyboard.press("Meta+k"); await page.keyboard.type("update zero"); await page.keyboard.press("Enter");
await page.waitForFunction(() => window.calls.some((c) => c[0] === "update" && c[1].install));
step("a new release shows as a line in the status bar; it installs only when asked");

// A long message in a narrow window takes the status line from the key hints; nothing gets wider than the window.
await page.setViewportSize({ width: 700, height: 700 });
await page.keyboard.press("Meta+k"); await page.keyboard.type("check for updates"); await page.keyboard.press("Enter");
await page.waitForFunction(() => document.querySelector("footer").classList.contains("tight"));
assert.ok(await page.locator("#hint").isHidden());
assert.equal(await page.evaluate(() => document.querySelector("main").clientWidth), 700);
await page.setViewportSize({ width: 1100, height: 700 });
step("a long status message replaces the key hints instead of pushing the layout");

assert.deepEqual(errors.filter((e) => !/Content Security Policy|Content-Security-Policy|t\.co|sandboxed/.test(e)), []);
console.log("UI smoke test passed");
await browser.close();
