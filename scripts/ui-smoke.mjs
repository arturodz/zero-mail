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
  const mk = (i) => ({ id: i, account_id: 1, thread_key: "t" + i, subject: "Subject " + i, from_name: i % 2 ? "Cold Caller" : "", from_addr: "sdr" + i + "@outbound.io", date: 1796292000 - i * 3600, seen: i % 3 === 0, flagged: i === 2, snippet: "snippet " + i, count: i === 1 ? 3 : 1 });
  let rows = Array.from({ length: 5000 }, (_, i) => mk(i + 1));
  window.calls = [];
  const cbs = {};
  window.__TAURI_INTERNALS__ = {
    transformCallback: (f) => { const id = Math.random(); cbs[id] = f; return id; },
    unregisterCallback: () => {},
    invoke: async (cmd, args) => {
      window.calls.push([cmd, args]);
      if (cmd === "set_signature") { window.signature = args.text; return null; }
      if (cmd === "accounts") return [{ id: 1, email: "a@x.com", name: "A", signature: window.signature ?? "" }, { id: 2, email: "b@y.com", name: "B", signature: "" }];
      if (cmd === "inbox") return rows;
      if (cmd === "search") return rows.filter((r) => r.subject.includes(args.query)).slice(0, 200);
      if (cmd === "jobs") return []; if (cmd === "counts") return { inbox: rows.length, new: 2 }; if (cmd === "screen") return "x@y.z";
      if (cmd === "message") { const r = rows.find((x) => x.id === args.id); return { ...r, to_addrs: "a@x.com, team@work.com", cc_addrs: "boss@work.com, b@y.com", reply_to: "", message_id: "m" + r.id, attachments: r.id === 6 ? '[["deck.pdf",2048]]' : "", list_unsub: "", body_text: "hi", body_html: '<p id="b">Hello <a href="https://example.com/x">link</a><img src="https://t.co/p.gif"><script>parent.hacked=1</' + 'script></p>' }; }
      if (cmd === "act") { if (["archive", "done", "trash", "spam"].includes(args.action)) rows = rows.filter((r) => !args.ids.includes(r.id)); setTimeout(() => window.dispatchEvent(new Event("mock-changed"))); return null; }
      if (cmd === "undo") return "Archived";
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

// Virtualized: 5000 conversations, only a screenful in the DOM.
assert.ok((await page.$$(".row")).length < 60);
assert.equal(await cursorText(), "Subject 1");
assert.equal(await page.$$eval("#tabs button", (b) => b.length), 3);
assert.deepEqual(await page.$$eval("#views button", (b) => b.map((x) => x.dataset.view + ":" + x.getAttribute("aria-current"))), ["important:false", "inbox:true", "notify:false", "news:false", "new:false"]);
step("list renders virtualized, with account tabs");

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

// Filing a sender (n / l / p) also marks the conversation in front of you done.
await page.keyboard.press("g"); await page.keyboard.press("g");
await page.waitForSelector(".row.cursor .subject");
const filedRow = await cursorText();
await page.keyboard.press("n");
await page.waitForFunction((t) => document.querySelector(".row.cursor .subject")?.textContent !== t, filedRow);
const lastScreen = await page.evaluate(() => window.calls.filter((c) => c[0] === "screen").at(-1)[1]);
assert.equal(lastScreen.verdict, "notify");
assert.deepEqual((await acts()).at(-1), ["done", [lastScreen.id]]);
step("n files the sender and marks the conversation done");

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
assert.deepEqual(await page.evaluate(() => window.calls.filter((c) => c[0] === "send_mail").at(-1)[1].files), [{ name: "notes.txt", data: "aGVsbG8=" }]);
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
const sent = await page.evaluate(() => window.calls.filter((c) => c[0] === "send_mail").at(-1)[1]);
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
const re = await page.evaluate(() => window.calls.filter((c) => c[0] === "send_mail").at(-1)[1]);
assert.ok(re.body.startsWith("ok\n\nOn ") && typeof re.replyTo === "number" && /@outbound\.io>?$/.test(re.to));
await page.keyboard.press("Escape");
await page.waitForSelector("#reader", { state: "hidden" });
step("reply all: recipients, quote, threading");

await page.keyboard.press("Meta+2");
await page.waitForFunction(() => window.calls.filter((c) => c[0] === "inbox").at(-1)[1].account === 2);
step("cmd+2 switches account");

assert.deepEqual(errors.filter((e) => !/Content Security Policy|Content-Security-Policy|t\.co|sandboxed/.test(e)), []);
console.log("UI smoke test passed");
await browser.close();
