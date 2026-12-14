//! Local store: SQLite + FTS5. Everything the UI shows comes from here, never from the network.
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

const SCHEMA: &str = "
PRAGMA journal_mode=WAL;
PRAGMA synchronous=NORMAL;
PRAGMA journal_size_limit=16777216; -- hand a big write-ahead log back to the disk after it is checkpointed
PRAGMA foreign_keys=ON;
CREATE TABLE IF NOT EXISTS accounts(
  id INTEGER PRIMARY KEY, email TEXT UNIQUE NOT NULL, name TEXT NOT NULL DEFAULT '',
  host TEXT NOT NULL, port INTEGER NOT NULL, username TEXT NOT NULL, signature TEXT NOT NULL DEFAULT '');
CREATE TABLE IF NOT EXISTS folders(
  id INTEGER PRIMARY KEY, account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  name TEXT NOT NULL, role TEXT NOT NULL DEFAULT '',   -- inbox|archive|trash|spam|sent|''
  uidvalidity INTEGER NOT NULL DEFAULT 0,
  uid_high INTEGER NOT NULL DEFAULT 0,                 -- newest uid synced
  uid_low INTEGER NOT NULL DEFAULT 0,                  -- backfill cursor; 1 = fully synced
  UNIQUE(account_id, name));
CREATE TABLE IF NOT EXISTS messages(
  id INTEGER PRIMARY KEY, account_id INTEGER NOT NULL, folder_id INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
  uid INTEGER NOT NULL, message_id TEXT NOT NULL DEFAULT '', thread_key TEXT NOT NULL DEFAULT '',
  subject TEXT NOT NULL DEFAULT '', from_name TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
  to_addrs TEXT NOT NULL DEFAULT '', date INTEGER NOT NULL DEFAULT 0, size INTEGER NOT NULL DEFAULT 0,
  seen INTEGER NOT NULL DEFAULT 0, flagged INTEGER NOT NULL DEFAULT 0, list_unsub TEXT NOT NULL DEFAULT '',
  snippet TEXT NOT NULL DEFAULT '', body_text TEXT, body_html TEXT,
  cc_addrs TEXT NOT NULL DEFAULT '', reply_to TEXT NOT NULL DEFAULT '',   -- known once the body has been fetched
  attachments TEXT NOT NULL DEFAULT '',                                -- JSON [[name, bytes], ...], same

  hidden INTEGER NOT NULL DEFAULT 0,                   -- 1 while a move op is pending (optimistic UI)
  snooze INTEGER NOT NULL DEFAULT 0,                   -- remind me: out of every view until this time, then back on top
  UNIQUE(folder_id, uid));
CREATE INDEX IF NOT EXISTS messages_list ON messages(folder_id, hidden, date DESC);
CREATE INDEX IF NOT EXISTS messages_from ON messages(from_addr);
CREATE INDEX IF NOT EXISTS messages_thread ON messages(account_id, thread_key);
CREATE VIRTUAL TABLE IF NOT EXISTS fts USING fts5(subject, sender, body, tokenize='unicode61 remove_diacritics 2');
-- Durable action queue. Every user action is a row; bulk actions are many rows sharing a job.
CREATE TABLE IF NOT EXISTS jobs(
  id INTEGER PRIMARY KEY, label TEXT NOT NULL, total INTEGER NOT NULL, created INTEGER NOT NULL,
  sender TEXT);                                        -- set when the job is a block, so undo lifts the block too
-- Screening. addr is 'a@b.com' or '@b.com' (whole domain); verdict is allow|block|spam|notify|news|important. No row = never screened.
-- Everyone you have exchanged mail with, for recipient autocomplete. People you wrote to rank first.
CREATE TABLE IF NOT EXISTS contacts(addr TEXT PRIMARY KEY, name TEXT NOT NULL DEFAULT '',
  sent INTEGER NOT NULL DEFAULT 0, received INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS senders(addr TEXT PRIMARY KEY, verdict TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS ops(
  id INTEGER PRIMARY KEY, job_id INTEGER NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
  account_id INTEGER NOT NULL, message_id INTEGER NOT NULL, folder TEXT NOT NULL, uid INTEGER NOT NULL,
  action TEXT NOT NULL,                                -- archive|done (read + archive)|trash|spam|seen|unseen|flag|unflag
  not_before INTEGER NOT NULL, error TEXT,
  tries INTEGER NOT NULL DEFAULT 0);                   -- attempts the server refused or the connection cut short
CREATE INDEX IF NOT EXISTS ops_acct ON ops(account_id, not_before);
";

/// Seconds an action stays undoable before it is sent to the server.
pub const UNDO_WINDOW: i64 = 6;
/// Further attempts a refused action gets, 30 s then 60 s apart, before the failure is shown.
const RETRIES: i64 = 2;

#[derive(Serialize, Clone)]
pub struct Account {
    pub id: i64,
    pub email: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    /// Appended to new drafts from this account.
    pub signature: String,
    /// One character shown wherever this account's mail appears ('' = the default for its position).
    pub icon: String,
}

#[derive(Serialize)]
pub struct Row {
    pub id: i64,
    pub account_id: i64,
    pub subject: String,
    pub from_name: String,
    pub from_addr: String,
    pub date: i64,
    pub seen: bool,
    pub flagged: bool,
    pub snippet: String,
    /// Sender has never been accepted, blocked, or written to.
    pub fresh: bool,
    /// Sender is marked important.
    pub important: bool,
    pub count: i64,
    /// When this conversation was asked to come back (0 = never snoozed). Past = it is a reminder now.
    pub snooze: i64,
}

#[derive(Serialize)]
pub struct Full {
    pub id: i64,
    pub account_id: i64,
    pub subject: String,
    pub from_name: String,
    pub from_addr: String,
    pub to_addrs: String,
    pub date: i64,
    pub list_unsub: String,
    pub body_text: Option<String>,
    pub body_html: Option<String>,
    pub message_id: String,
    pub thread_key: String,
    pub cc_addrs: String,
    pub reply_to: String,
    pub attachments: String,
}

#[derive(Serialize)]
pub struct Job {
    pub id: i64,
    pub label: String,
    pub total: i64,
    pub pending: i64,
    pub failed: i64,
}

/// Headers of one message as parsed from the server.
#[derive(Default)]
pub struct Header {
    pub uid: u32,
    pub message_id: String,
    pub thread_key: String,
    pub subject: String,
    pub from_name: String,
    pub from_addr: String,
    pub to_addrs: String,
    pub date: i64,
    pub size: u32,
    pub seen: bool,
    pub flagged: bool,
    pub list_unsub: String,
}

pub struct Op {
    pub id: i64,
    pub message_id: i64,
    pub folder: String,
    pub uid: u32,
    pub action: String,
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64
}

/// Search rows are keyed by (date, message id) packed into one integer, so "newest matches first" is just the
/// index's own order and a search never has to visit every match. Low 24 bits: message id; above: date.
// ponytail: 24 bits = 16.7M message ids. Widen the shift (and bump FTS_VERSION to rebuild) long before that.
const FTS_KEY: &str = "((MAX(date,0)<<24)|id)";
const SCHEMA_VERSION: i64 = 2;
const CONTACT_IN: &str = "INSERT INTO contacts(addr,name,received) VALUES(?1,?2,?3) ON CONFLICT(addr) DO UPDATE SET received=received+excluded.received, name=CASE WHEN excluded.name!='' THEN excluded.name ELSE name END";
const CONTACT_OUT: &str = "INSERT INTO contacts(addr,sent) VALUES(?1,1) ON CONFLICT(addr) DO UPDATE SET sent=sent+1";

fn recipients(to_addrs: &str) -> impl Iterator<Item = String> + '_ {
    to_addrs.split(',').map(|t| t.trim().to_lowercase()).filter(|t| t.contains('@'))
}

fn fts_key(date: i64, id: i64) -> i64 {
    (date.max(0) << 24) | id
}

pub fn open(path: &str) -> Result<Connection> {
    let c = Connection::open(path)?;
    c.execute_batch(SCHEMA)?;
    // Databases created before a column existed get it added.
    for (table, col) in [("messages", "cc_addrs"), ("messages", "reply_to"), ("messages", "attachments"), ("accounts", "signature"), ("accounts", "icon")] {
        if c.query_row("SELECT COUNT(*) FROM pragma_table_info(?) WHERE name=?", [table, col], |r| r.get::<_, i64>(0))? == 0 {
            c.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col} TEXT NOT NULL DEFAULT ''"))?;
        }
    }
    for (table, col) in [("messages", "snooze"), ("ops", "tries")] {
        if c.query_row("SELECT COUNT(*) FROM pragma_table_info(?) WHERE name=?", [table, col], |r| r.get::<_, i64>(0))? == 0 {
            c.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col} INTEGER NOT NULL DEFAULT 0"))?;
        }
    }
    let version: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let mut c = c;
    let tx = c.transaction()?;
    if version < 1 {
        // The search index is keyed by date; rebuild it from the stored mail.
        tx.execute_batch(&format!(
            "DELETE FROM fts;
             INSERT INTO fts(rowid,subject,sender,body) SELECT {FTS_KEY}, subject, from_name||' '||from_addr, COALESCE(body_text,'') FROM messages;"
        ))?;
    }
    if version < 2 {
        // Contacts from the mail already here: who wrote to you, and who you wrote to.
        tx.execute_batch("DELETE FROM contacts")?;
        tx.execute(
            "INSERT INTO contacts(addr,name,received) SELECT from_addr, MAX(from_name), COUNT(*) FROM messages
             WHERE from_addr LIKE '%@%' AND from_addr NOT IN (SELECT lower(email) FROM accounts) GROUP BY from_addr",
            [],
        )?;
        let sent: Vec<String> = tx
            .prepare("SELECT to_addrs FROM messages WHERE from_addr IN (SELECT lower(email) FROM accounts)")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut out = tx.prepare(CONTACT_OUT)?;
        for to in sent.iter().flat_map(|t| recipients(t)) {
            out.execute([to])?;
        }
    }
    tx.execute_batch(&format!("PRAGMA user_version={SCHEMA_VERSION}"))?;
    tx.commit()?;
    Ok(c)
}

/// A second, read-only connection for the UI: with WAL it reads freely while the sync task is mid-write.
pub fn open_reader(path: &str) -> Result<Connection> {
    Ok(Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?)
}

pub fn accounts(c: &Connection) -> Result<Vec<Account>> {
    let mut s = c.prepare("SELECT id,email,name,host,port,username,signature,icon FROM accounts ORDER BY id")?;
    let r = s
        .query_map([], |r| {
            Ok(Account { id: r.get(0)?, email: r.get(1)?, name: r.get(2)?, host: r.get(3)?, port: r.get(4)?, username: r.get(5)?, signature: r.get(6)?, icon: r.get(7)? })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(r)
}

pub fn add_account(c: &Connection, email: &str, name: &str, host: &str, port: u16, username: &str) -> Result<Account> {
    c.execute(
        "INSERT INTO accounts(email,name,host,port,username) VALUES(?,?,?,?,?)
         ON CONFLICT(email) DO UPDATE SET name=excluded.name, host=excluded.host, port=excluded.port, username=excluded.username",
        params![email, name, host, port, username],
    )?;
    Ok(accounts(c)?.into_iter().find(|a| a.email == email).unwrap())
}

pub fn set_icon(c: &Connection, account: i64, icon: &str) -> Result<()> {
    anyhow::ensure!(icon.chars().count() <= 2, "an icon is a single character");
    c.execute("UPDATE accounts SET icon=? WHERE id=?", params![icon, account])?;
    Ok(())
}

pub fn set_signature(c: &Connection, account: i64, text: &str) -> Result<()> {
    c.execute("UPDATE accounts SET signature=? WHERE id=?", params![text.trim_end(), account])?;
    Ok(())
}

/// Upsert a folder; returns (id, uidvalidity, uid_high, uid_low).
pub fn folder(c: &Connection, account: i64, name: &str, role: &str) -> Result<(i64, u32, u32, u32)> {
    c.execute(
        "INSERT INTO folders(account_id,name,role) VALUES(?,?,?) ON CONFLICT(account_id,name) DO UPDATE SET role=excluded.role",
        params![account, name, role],
    )?;
    Ok(c.query_row(
        "SELECT id,uidvalidity,uid_high,uid_low FROM folders WHERE account_id=? AND name=?",
        params![account, name],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?)
}

pub fn folder_by_role(c: &Connection, account: i64, role: &str) -> Result<Option<String>> {
    Ok(c.query_row("SELECT name FROM folders WHERE account_id=? AND role=?", params![account, role], |r| r.get(0)).optional()?)
}

/// The server renumbered the folder: local copies are invalid.
pub fn reset_folder(c: &Connection, folder_id: i64, uidvalidity: u32) -> Result<()> {
    c.execute(&format!("DELETE FROM fts WHERE rowid IN (SELECT {FTS_KEY} FROM messages WHERE folder_id=?)"), [folder_id])?;
    c.execute("DELETE FROM messages WHERE folder_id=?", [folder_id])?;
    c.execute("UPDATE folders SET uidvalidity=?, uid_high=0, uid_low=0 WHERE id=?", params![uidvalidity, folder_id])?;
    Ok(())
}

pub fn set_cursor(c: &Connection, folder_id: i64, high: u32, low: u32) -> Result<()> {
    c.execute("UPDATE folders SET uid_high=MAX(uid_high,?), uid_low=? WHERE id=?", params![high, low, folder_id])?;
    Ok(())
}

/// `me` is the account's address: anyone you have written to is a known sender.
pub fn insert_headers(c: &mut Connection, account: i64, folder_id: i64, me: &str, hs: &[Header]) -> Result<()> {
    let tx = c.transaction()?;
    {
        let mut ins = tx.prepare(
            "INSERT OR IGNORE INTO messages(account_id,folder_id,uid,message_id,thread_key,subject,from_name,from_addr,to_addrs,date,size,seen,flagged,list_unsub)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        )?;
        let mut fts = tx.prepare("INSERT INTO fts(rowid,subject,sender,body) VALUES(?,?,?,'')")?;
        let mut known = tx.prepare("INSERT OR IGNORE INTO senders(addr,verdict) VALUES(?,'allow')")?;
        let (mut contact_in, mut contact_out) = (tx.prepare(CONTACT_IN)?, tx.prepare(CONTACT_OUT)?);
        // Whoever lands in Spam or Trash is not someone to suggest when you type an address.
        let junk: bool = tx.query_row("SELECT role IN ('trash','spam') FROM folders WHERE id=?", [folder_id], |r| r.get(0))?;
        for h in hs {
            let mine = h.from_addr.eq_ignore_ascii_case(me);
            if mine {
                for to in recipients(&h.to_addrs) {
                    known.execute([to])?;
                }
            }
            let n = ins.execute(params![
                account, folder_id, h.uid, h.message_id, h.thread_key, h.subject, h.from_name, h.from_addr, h.to_addrs, h.date, h.size, h.seen,
                h.flagged, h.list_unsub
            ])?;
            if n == 1 {
                fts.execute(params![fts_key(h.date, tx.last_insert_rowid()), h.subject, format!("{} {}", h.from_name, h.from_addr)])?;
                if mine {
                    for to in recipients(&h.to_addrs) {
                        contact_out.execute([to])?;
                    }
                } else if !junk && h.from_addr.contains('@') {
                    contact_in.execute(params![h.from_addr, h.from_name, 1])?;
                }
            }
        }
    }
    tx.commit()?;
    Ok(())
}

/// Reconcile a folder with the server's current (uid, seen, flagged) list: drop what is gone, refresh flags.
pub fn reconcile(c: &mut Connection, folder_id: i64, live: &[(u32, bool, bool)]) -> Result<()> {
    let tx = c.transaction()?;
    tx.execute_batch("CREATE TEMP TABLE IF NOT EXISTS live(uid INTEGER PRIMARY KEY, seen INTEGER, flagged INTEGER); DELETE FROM live;")?;
    {
        let mut ins = tx.prepare("INSERT OR REPLACE INTO live VALUES(?,?,?)")?;
        for (u, s, f) in live {
            ins.execute(params![u, s, f])?;
        }
    }
    let gone = "folder_id=?1 AND uid NOT IN (SELECT uid FROM live) AND uid <= (SELECT uid_high FROM folders WHERE id=?1)";
    tx.execute(&format!("DELETE FROM fts WHERE rowid IN (SELECT {FTS_KEY} FROM messages WHERE {gone})"), [folder_id])?;
    tx.execute(&format!("DELETE FROM messages WHERE {gone}"), [folder_id])?;
    drop_orphans(&tx)?;
    // Don't clobber flags the user just changed locally and that are still queued.
    tx.execute(
        "UPDATE messages SET seen=(SELECT seen FROM live WHERE live.uid=messages.uid), flagged=(SELECT flagged FROM live WHERE live.uid=messages.uid)
         WHERE folder_id=? AND uid IN (SELECT uid FROM live) AND id NOT IN (SELECT message_id FROM ops)",
        [folder_id],
    )?;
    tx.commit()?;
    Ok(())
}

/// What only the full message reveals.
#[derive(Default)]
pub struct Body {
    pub text: String,
    pub html: Option<String>,
    pub cc: String,
    pub reply_to: String,
    /// JSON [[name, bytes], ...]
    pub attachments: String,
}

pub fn set_body(c: &Connection, id: i64, b: &Body) -> Result<()> {
    let text = &b.text;
    let snippet: String = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect();
    c.execute(
        "UPDATE messages SET body_text=?, body_html=?, snippet=?, cc_addrs=?, reply_to=?, attachments=? WHERE id=?",
        params![text, b.html, snippet, b.cc, b.reply_to, b.attachments, id],
    )?;
    c.execute(&format!("UPDATE fts SET body=? WHERE rowid=(SELECT {FTS_KEY} FROM messages WHERE id=?)"), params![text, id])?;
    Ok(())
}

/// Messages in a folder that still need their body, newest first: (id, uid).
pub fn missing_bodies(c: &Connection, folder_id: i64, max_size: u32, limit: u32) -> Result<Vec<(i64, u32)>> {
    let mut s = c.prepare("SELECT id,uid FROM messages WHERE folder_id=? AND body_text IS NULL AND size<=? ORDER BY date DESC LIMIT ?")?;
    let r = s.query_map(params![folder_id, max_size, limit], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    Ok(r)
}

/// A message's sender verdict: the address's own if it has one, else its domain's, else NULL (never screened).
const VERDICT: &str = "COALESCE((SELECT verdict FROM senders WHERE addr=m.from_addr), (SELECT verdict FROM senders WHERE addr=substr(m.from_addr, instr(m.from_addr,'@'))))";
const ROW: &str = "m.id, m.account_id, m.subject, m.from_name, m.from_addr, m.date, m.seen, m.flagged, m.snippet";

fn row(r: &rusqlite::Row, count: i64) -> rusqlite::Result<Row> {
    Ok(Row {
        id: r.get(0)?,
        account_id: r.get(1)?,
        subject: r.get(2)?,
        from_name: r.get(3)?,
        from_addr: r.get(4)?,
        date: r.get(5)?,
        seen: r.get(6)?,
        flagged: r.get(7)?,
        snippet: r.get(8)?,
        fresh: r.get(9)?,
        important: r.get(10)?,
        count,
        snooze: 0,
    })
}

// ponytail: returns the whole view; fine at inbox-zero sizes. Page it if a view routinely holds 10k+ conversations.
/// One view of the inbox, one row per thread (its newest message). `account` None = all accounts.
/// Every message is in exactly one view, decided by its sender's verdict:
/// "important", "inbox" (accepted senders: the catch-all), "notify", "news" (reference), "new" (never screened:
/// quarantined until you decide). "all" ignores verdicts.
/// Two more look outside the inbox: "spam" is the server's spam folder, "blocked" is Trash mail from senders you blocked.
/// A snoozed conversation is in none of them until its time comes (or a new message arrives in it); meanwhile it
/// is in "later". Once back it sorts by its reminder time, so it lands on top.
// ponytail: snooze lives only in this database: the mail stays in the server's inbox, so other clients still show
// it, and a rebuilt database forgets the reminder (the mail simply reappears). Move to a server folder if that bites.
pub fn inbox(c: &Connection, account: Option<i64>, view: &str) -> Result<Vec<Row>> {
    inbox_at(c, account, view, now())
}

pub fn inbox_at(c: &Connection, account: Option<i64>, view: &str, now: i64) -> Result<Vec<Row>> {
    // With exactly one MIN/MAX aggregate, SQLite takes the bare columns from that row: the thread's newest message.
    let sql = format!(
        "SELECT {ROW}, {VERDICT} IS NULL, IFNULL({VERDICT}='important',0), COUNT(*), MAX(m.date), SUM(m.seen)=COUNT(*), m.snooze
         FROM folders f CROSS JOIN messages m ON m.folder_id=f.id -- CROSS JOIN pins the order: inbox rows only, never a scan of all mail
         WHERE f.role=CASE ?2 WHEN 'spam' THEN 'spam' WHEN 'blocked' THEN 'trash' ELSE 'inbox' END AND m.hidden=0 AND (?1 IS NULL OR m.account_id=?1)
           AND CASE ?2 WHEN 'all' THEN 1 WHEN 'later' THEN 1 WHEN 'spam' THEN 1 WHEN 'blocked' THEN IFNULL({VERDICT}='block',0) WHEN 'new' THEN {VERDICT} IS NULL WHEN 'inbox' THEN IFNULL({VERDICT}='allow',0) ELSE IFNULL({VERDICT}=?2,0) END
         GROUP BY m.account_id, m.thread_key HAVING (SUM(m.snooze<=?3)=0) = (?2='later') -- hidden only while every message is snoozed
         ORDER BY MAX(m.date) DESC, m.id DESC"
    );
    let mut s = c.prepare(&sql)?;
    let mut r: Vec<Row> = s
        .query_map(params![account, view, now], |r| {
            let mut x = row(r, r.get(11)?)?;
            x.seen = r.get(13)?; // thread is unread if any message is
            x.snooze = r.get(14)?; // the newest message's: a reply that arrived since has none, and wins
            Ok(x)
        })?
        .collect::<rusqlite::Result<_>>()?;
    // Stable, so rows that were never snoozed keep the order above.
    if view == "later" {
        r.sort_by_key(|x| x.snooze); // soonest reminder first
    } else {
        r.sort_by_key(|x| std::cmp::Reverse(x.date.max(x.snooze)));
    }
    Ok(r)
}

/// "Remind me": hide whole threads (one message id each) until `until`; 0 brings them straight back.
pub fn snooze(c: &mut Connection, ids: &[i64], until: i64) -> Result<()> {
    let all = expand_threads(c, ids)?;
    let tx = c.transaction()?;
    for id in all {
        tx.execute("UPDATE messages SET snooze=? WHERE id=?", [until, id])?;
    }
    tx.commit()?;
    Ok(())
}

/// When the next snoozed conversation comes back, if any is waiting.
pub fn next_wake(c: &Connection) -> Result<Option<i64>> {
    Ok(c.query_row("SELECT MIN(m.snooze) FROM folders f CROSS JOIN messages m ON m.folder_id=f.id WHERE f.role='inbox' AND m.hidden=0 AND m.snooze>?", [now()], |r| r.get(0))?)
}

/// A cheap summary of everything the list shows for an account. If it is unchanged after a sync pass,
/// the UI has nothing to redraw and is left asleep.
pub fn fingerprint(c: &Connection, account: i64) -> Result<String> {
    Ok(c.query_row(
        "SELECT COUNT(*)||'/'||TOTAL(m.seen)||'/'||TOTAL(m.flagged)||'/'||TOTAL(m.hidden)||'/'||TOTAL(m.body_text IS NOT NULL)||'/'||IFNULL(MAX(m.id),0)
                ||'/'||(SELECT COUNT(*) FROM ops)||'/'||(SELECT COUNT(*) FROM senders)
         FROM folders f CROSS JOIN messages m ON m.folder_id=f.id WHERE f.role='inbox' AND f.account_id=?1",
        // Filter the folder, not m.account_id: that lets SQLite walk messages_thread over every message the account has
        // (15 s on a 400k-message Gmail, holding the write lock the UI's actions wait on).
        [account],
        |r| r.get(0),
    )?)
}

/// Conversations waiting in each view, keyed by view name (views with nothing are absent).
pub fn view_counts(c: &Connection, account: Option<i64>) -> Result<std::collections::HashMap<String, i64>> {
    let sql = format!(
        "SELECT CASE IFNULL({VERDICT},'new') WHEN 'allow' THEN 'inbox' ELSE IFNULL({VERDICT},'new') END, COUNT(DISTINCT m.account_id||'/'||m.thread_key)
         FROM folders f CROSS JOIN messages m ON m.folder_id=f.id
         WHERE f.role='inbox' AND m.hidden=0 AND m.snooze<=?2 AND (?1 IS NULL OR m.account_id=?1) GROUP BY 1"
    );
    let r = c.prepare(&sql)?.query_map(params![account, now()], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    Ok(r)
}

/// Turn free text into a safe FTS5 prefix query: every word quoted, last word prefix-matched.
pub fn fts_query(q: &str) -> String {
    let words: Vec<String> = q.split_whitespace().map(|w| format!("\"{}\"", w.replace('"', ""))).filter(|w| w.len() > 2).collect();
    if words.is_empty() { String::new() } else { format!("{}*", words.join(" ")) }
}

/// Full-text search over everything synced, deduplicated across folders (Gmail keeps a copy in All Mail).
pub fn search(c: &Connection, q: &str, limit: u32) -> Result<Vec<Row>> {
    let q = fts_query(q);
    if q.is_empty() {
        return Ok(vec![]);
    }
    let sql = format!(
        // Take the newest few hundred matches straight off the index (its order is date order), then load only those.
        "WITH hits AS (SELECT rowid & 16777215 AS id FROM fts WHERE fts MATCH ?1 ORDER BY rowid DESC LIMIT ?2*3)
         SELECT {ROW}, 0, 0 FROM hits JOIN messages m ON m.id=hits.id
         WHERE m.hidden=0 AND m.folder_id NOT IN (SELECT id FROM folders WHERE role IN ('trash','spam'))
         GROUP BY m.account_id, CASE WHEN m.message_id='' THEN m.id ELSE m.message_id END
         ORDER BY m.date DESC LIMIT ?2"
    );
    let mut s = c.prepare(&sql)?;
    let r = s.query_map(params![q, limit], |r| row(r, 1))?.collect::<rusqlite::Result<_>>()?;
    Ok(r)
}

pub fn full(c: &Connection, id: i64) -> Result<Full> {
    Ok(c.query_row(
        "SELECT id,account_id,subject,from_name,from_addr,to_addrs,date,list_unsub,body_text,body_html,message_id,thread_key,cc_addrs,reply_to,attachments FROM messages WHERE id=?",
        [id],
        |r| {
            Ok(Full {
                id: r.get(0)?,
                account_id: r.get(1)?,
                subject: r.get(2)?,
                from_name: r.get(3)?,
                from_addr: r.get(4)?,
                to_addrs: r.get(5)?,
                date: r.get(6)?,
                list_unsub: r.get(7)?,
                body_text: r.get(8)?,
                body_html: r.get(9)?,
                message_id: r.get(10)?,
                thread_key: r.get(11)?,
                cc_addrs: r.get(12)?,
                reply_to: r.get(13)?,
                attachments: r.get(14)?,
            })
        },
    )?)
}

/// Recipient autocomplete: (name, address), people you have written to first, then by how often they write.
pub fn contacts(c: &Connection, q: &str, limit: u32) -> Result<Vec<(String, String)>> {
    let q = q.trim().to_lowercase().replace(['%', '_'], "");
    if q.is_empty() {
        return Ok(vec![]);
    }
    let r = c
        .prepare(
            "SELECT name, addr FROM contacts WHERE addr LIKE ?1||'%' OR name LIKE ?1||'%' OR name LIKE '% '||?1||'%' OR addr LIKE '%@'||?1||'%'
             ORDER BY sent DESC, received DESC LIMIT ?2",
        )?
        .query_map(params![q, limit], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(r)
}

/// (account_id, folder name, uid) for a message.
pub fn size(c: &Connection, id: i64) -> Result<u32> {
    Ok(c.query_row("SELECT size FROM messages WHERE id=?", [id], |r| r.get(0))?)
}

/// The account to fetch a message's body through, if it has none yet and is small enough to fetch unasked.
pub fn needs_body(c: &Connection, id: i64, max_size: u32) -> Result<Option<i64>> {
    Ok(c.query_row("SELECT account_id FROM messages WHERE id=? AND body_text IS NULL AND size<=?", params![id, max_size], |r| r.get(0)).optional()?)
}

pub fn locate(c: &Connection, id: i64) -> Result<(i64, String, u32)> {
    Ok(c.query_row("SELECT m.account_id,f.name,m.uid FROM messages m JOIN folders f ON f.id=m.folder_id WHERE m.id=?", [id], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    })?)
}

/// Inbox message ids of whole threads, given one message id per thread.
pub fn expand_threads(c: &Connection, ids: &[i64]) -> Result<Vec<i64>> {
    let mut out = vec![];
    let mut s = c.prepare(
        "SELECT m.id FROM messages m JOIN folders f ON f.id=m.folder_id, messages x
         WHERE x.id=? AND m.account_id=x.account_id AND m.thread_key=x.thread_key AND f.role='inbox' AND m.hidden=0",
    )?;
    for id in ids {
        let before = out.len();
        for r in s.query_map([id], |r| r.get(0))? {
            out.push(r?);
        }
        if out.len() == before {
            out.push(*id); // not in the inbox (e.g. a search hit): act on just that message
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Queue an action on messages: applied locally right now, sent to the server after the undo window.
/// Returns the job id and the accounts that have work.
pub fn enqueue(c: &mut Connection, label: &str, ids: &[i64], action: &str, delay: i64) -> Result<(i64, Vec<i64>)> {
    enqueue_for(c, label, ids, action, delay, None)
}

fn enqueue_for(c: &mut Connection, label: &str, ids: &[i64], action: &str, delay: i64, sender: Option<&str>) -> Result<(i64, Vec<i64>)> {
    if ids.is_empty() {
        return Ok((0, vec![]));
    }
    let tx = c.transaction()?;
    tx.execute("INSERT INTO jobs(label,total,created,sender) VALUES(?,?,?,?)", params![label, ids.len() as i64, now(), sender])?;
    let job = tx.last_insert_rowid();
    let mut accounts = vec![];
    {
        let mut ins = tx.prepare(
            "INSERT INTO ops(job_id,account_id,message_id,folder,uid,action,not_before)
             SELECT ?1,m.account_id,m.id,f.name,m.uid,?2,?3 FROM messages m JOIN folders f ON f.id=m.folder_id WHERE m.id=?4",
        )?;
        let local = match action {
            "archive" | "trash" | "spam" | "inbox" => "UPDATE messages SET hidden=1 WHERE id=?", // "inbox": back out of Trash or Spam
            "done" => "UPDATE messages SET hidden=1, seen=1 WHERE id=?",
            "seen" => "UPDATE messages SET seen=1 WHERE id=?",
            "unseen" => "UPDATE messages SET seen=0 WHERE id=?",
            "flag" => "UPDATE messages SET flagged=1 WHERE id=?",
            "unflag" => "UPDATE messages SET flagged=0 WHERE id=?",
            _ => anyhow::bail!("unknown action {action}"),
        };
        let mut upd = tx.prepare(local)?;
        let mut acct = tx.prepare("SELECT account_id FROM messages WHERE id=?")?;
        for id in ids {
            ins.execute(params![job, action, now() + delay, id])?;
            upd.execute([id])?;
            if let Some(a) = acct.query_row([id], |r| r.get::<_, i64>(0)).optional()? {
                if !accounts.contains(&a) {
                    accounts.push(a);
                }
            }
        }
    }
    tx.commit()?;
    Ok((job, accounts))
}

/// Undo the most recent job whose ops have not been sent yet. Returns its label.
pub fn undo(c: &mut Connection) -> Result<Option<String>> {
    let tx = c.transaction()?;
    let job: Option<(i64, String, Option<String>)> = tx
        .query_row(
            "SELECT j.id,j.label,j.sender FROM jobs j WHERE (SELECT COUNT(*) FROM ops WHERE job_id=j.id AND not_before>?1 AND tries=0)=j.total ORDER BY j.id DESC LIMIT 1",
            [now()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((job, label, sender)) = job else { return Ok(None) };
    if let Some(s) = sender {
        tx.execute("DELETE FROM senders WHERE addr=?", [s])?;
    }
    tx.execute("UPDATE messages SET hidden=0 WHERE id IN (SELECT message_id FROM ops WHERE job_id=? AND action IN ('archive','done','trash','spam','inbox'))", [job])?;
    for (a, col, v) in [("seen", "seen", 0), ("unseen", "seen", 1), ("flag", "flagged", 0), ("unflag", "flagged", 1)] {
        tx.execute(&format!("UPDATE messages SET {col}={v} WHERE id IN (SELECT message_id FROM ops WHERE job_id=? AND action='{a}')"), [job])?;
    }
    tx.execute("DELETE FROM jobs WHERE id=?", [job])?;
    tx.commit()?;
    Ok(Some(label))
}

/// The screening key for a message's sender: the address, or '@domain' for the whole domain.
pub fn sender_key(c: &Connection, id: i64, domain: bool) -> Result<String> {
    let addr: String = c.query_row("SELECT from_addr FROM messages WHERE id=?", [id], |r| r.get(0))?;
    let at = addr.find('@').ok_or_else(|| anyhow::anyhow!("this message has no sender address"))?;
    Ok(if domain { addr[at..].to_string() } else { addr })
}

/// Record a non-blocking verdict for a sender: "allow", "notify", "news" or "important".
pub fn set_verdict(c: &Connection, key: &str, verdict: &str) -> Result<()> {
    c.execute("INSERT OR REPLACE INTO senders(addr,verdict) VALUES(?,?)", [key, verdict])?;
    Ok(())
}

/// Inbox mail from senders with the given blocking verdict ("block" or "spam"), optionally for one account.
fn blocked_inbox(c: &Connection, account: Option<i64>, verdict: &str) -> Result<Vec<i64>> {
    let r = c
        .prepare(
            "SELECT m.id FROM folders f CROSS JOIN messages m ON m.folder_id=f.id
             WHERE f.role='inbox' AND m.hidden=0 AND (?1 IS NULL OR m.account_id=?1)
               AND m.id NOT IN (SELECT message_id FROM ops WHERE error IS NOT NULL) -- a move that failed is shown, not queued again on every sync
               AND EXISTS(SELECT 1 FROM senders s WHERE s.verdict=?2 AND (s.addr=m.from_addr OR s.addr=substr(m.from_addr, instr(m.from_addr,'@'))))",
        )?
        .query_map(params![account, verdict], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(r)
}

/// Where each blocking verdict sends mail. A plain block is your preference, so Trash; "spam" also reports
/// the sender to the provider by filing their mail in Spam.
const BLOCKS: [(&str, &str); 2] = [("block", "trash"), ("spam", "spam")];

/// Block a sender or domain and sweep their mail out of every inbox, as one undoable job.
/// `report` also files it as spam. Returns the accounts with work.
pub fn block(c: &mut Connection, key: &str, report: bool) -> Result<Vec<i64>> {
    let (verdict, action) = BLOCKS[report as usize];
    c.execute("INSERT OR REPLACE INTO senders(addr,verdict) VALUES(?,?)", [key, verdict])?;
    let ids = blocked_inbox(c, None, verdict)?;
    let label = if report { format!("Blocked and reported {key}") } else { format!("Blocked {key}") };
    Ok(enqueue_for(c, &label, &ids, action, UNDO_WINDOW, Some(key))?.1)
}

/// Called after each sync: new mail from blocked senders leaves the inbox immediately. Returns how many.
pub fn apply_blocks(c: &mut Connection, account: i64) -> Result<usize> {
    let mut n = 0;
    for (verdict, action) in BLOCKS {
        let ids = blocked_inbox(c, Some(account), verdict)?;
        enqueue(c, "Blocked sender", &ids, action, 0)?;
        n += ids.len();
    }
    Ok(n)
}

/// Ops ready to send for an account, grouped by the caller. Also returns seconds until the next op matures.
pub fn due_ops(c: &Connection, account: i64, limit: u32) -> Result<(Vec<Op>, Option<i64>)> {
    let t = now();
    let mut s = c.prepare(
        "SELECT id,message_id,folder,uid,action FROM ops WHERE account_id=? AND not_before<=? AND error IS NULL ORDER BY action,folder,id LIMIT ?",
    )?;
    let ops = s
        .query_map(params![account, t, limit], |r| Ok(Op { id: r.get(0)?, message_id: r.get(1)?, folder: r.get(2)?, uid: r.get(3)?, action: r.get(4)? }))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next: Option<i64> =
        c.query_row("SELECT MIN(not_before) FROM ops WHERE account_id=? AND not_before>? AND error IS NULL", params![account, t], |r| r.get(0))?;
    Ok((ops, next.map(|n| n - t)))
}

/// Queued or failed actions whose message is no longer where they found it (a later attempt moved it, or it was
/// deleted elsewhere) have nothing left to do or report. Jobs left empty go with them.
fn drop_orphans(c: &Connection) -> Result<()> {
    c.execute_batch(
        "DELETE FROM ops WHERE NOT EXISTS(SELECT 1 FROM messages m JOIN folders f ON f.id=m.folder_id WHERE m.id=ops.message_id AND m.uid=ops.uid AND f.name=ops.folder);
         DELETE FROM jobs WHERE id NOT IN (SELECT job_id FROM ops);",
    )?;
    Ok(())
}

/// Mark ops finished. Moves delete the local row. A failure is tried again later (most are a dropped connection
/// or a passing server error); once out of attempts it is recorded and the message un-hidden, so nothing is silently lost.
pub fn finish_ops(c: &mut Connection, ops: &[Op], error: Option<&str>) -> Result<()> {
    let tx = c.transaction()?;
    for o in ops {
        let moved = matches!(o.action.as_str(), "archive" | "done" | "trash" | "spam" | "inbox");
        match error {
            None => {
                if moved {
                    tx.execute(&format!("DELETE FROM fts WHERE rowid=(SELECT {FTS_KEY} FROM messages WHERE id=?)"), [o.message_id])?;
                    tx.execute("DELETE FROM messages WHERE id=?", [o.message_id])?;
                }
                tx.execute("DELETE FROM ops WHERE id=?", [o.id])?;
            }
            Some(e) => {
                let again = tx.execute("UPDATE ops SET tries=tries+1, not_before=?1+30*(tries+1) WHERE id=?2 AND tries<?3", params![now(), o.id, RETRIES])?;
                if again == 0 {
                    if moved {
                        tx.execute("UPDATE messages SET hidden=0 WHERE id=?", [o.message_id])?;
                    }
                    tx.execute("UPDATE ops SET error=? WHERE id=?", params![e, o.id])?;
                }
            }
        }
    }
    drop_orphans(&tx)?;
    tx.commit()?;
    Ok(())
}

pub fn jobs(c: &Connection) -> Result<Vec<Job>> {
    let mut s = c.prepare(
        "SELECT j.id,j.label,j.total,
           (SELECT COUNT(*) FROM ops WHERE job_id=j.id AND error IS NULL),
           (SELECT COUNT(*) FROM ops WHERE job_id=j.id AND error IS NOT NULL)
         FROM jobs j ORDER BY j.id",
    )?;
    let r = s
        .query_map([], |r| Ok(Job { id: r.get(0)?, label: r.get(1)?, total: r.get(2)?, pending: r.get(3)?, failed: r.get(4)? }))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(r)
}

/// Drop a job's failed ops (dismiss the error).
pub fn clear_job(c: &Connection, job: i64) -> Result<()> {
    c.execute("DELETE FROM jobs WHERE id=?", [job])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fresh in-memory database for every test: no state leaks between runs.
    fn db() -> Connection {
        let mut c = open(":memory:").unwrap();
        let a = add_account(&c, "me@x.com", "Me", "imap.x.com", 993, "me@x.com").unwrap();
        let (inbox, ..) = folder(&c, a.id, "INBOX", "inbox").unwrap();
        let (all, ..) = folder(&c, a.id, "All", "archive").unwrap();
        let h = |uid, subject: &str, thread: &str, mid: &str, date| Header {
            uid,
            subject: subject.into(),
            thread_key: thread.into(),
            message_id: mid.into(),
            from_name: "Sales Bot".into(),
            from_addr: "bot@cold.io".into(),
            date,
            ..Default::default()
        };
        insert_headers(&mut c, a.id, inbox, "me@x.com", &[h(1, "Quick question", "t1", "m1", 10), h(2, "Re: Quick question", "t1", "m2", 20), h(3, "Invoice", "t3", "m3", 15)])
            .unwrap();
        insert_headers(&mut c, a.id, all, "me@x.com", &[h(7, "Quick question", "t1", "m1", 10)]).unwrap();
        set_cursor(&c, inbox, 3, 1).unwrap();
        c
    }

    #[test]
    fn inbox_groups_threads_newest_first() {
        let c = db();
        let rows = inbox(&c, None, "all").unwrap();
        assert_eq!(rows.iter().map(|r| (r.subject.as_str(), r.count)).collect::<Vec<_>>(), [("Re: Quick question", 2), ("Invoice", 1)]);
    }

    #[test]
    fn snoozed_threads_hide_then_return_on_top() {
        let mut c = db();
        let subjects = |c: &Connection, view, now| inbox_at(c, None, view, now).unwrap().into_iter().map(|r| r.subject).collect::<Vec<_>>();
        let invoice = inbox(&c, None, "all").unwrap()[1].id;
        snooze(&mut c, &[invoice], 100).unwrap();
        assert_eq!(subjects(&c, "all", 50), ["Re: Quick question"]);
        assert_eq!(subjects(&c, "later", 50), ["Invoice"]);
        assert_eq!(subjects(&c, "all", 100), ["Invoice", "Re: Quick question"]); // due: back, above newer mail
        assert!(subjects(&c, "later", 100).is_empty());
        // A whole thread snoozes together, and a reply arriving meanwhile brings it back early.
        let thread = inbox_at(&c, None, "all", 100).unwrap()[1].id;
        snooze(&mut c, &[thread], 500).unwrap();
        assert_eq!(subjects(&c, "all", 200), ["Invoice"]);
        let (inbox_id, ..) = folder(&c, 1, "INBOX", "inbox").unwrap();
        let reply = Header { uid: 9, subject: "Re: Re: Quick question".into(), thread_key: "t1".into(), message_id: "m9".into(), from_addr: "bot@cold.io".into(), date: 150, ..Default::default() };
        insert_headers(&mut c, 1, inbox_id, "me@x.com", &[reply]).unwrap();
        assert_eq!(subjects(&c, "all", 200), ["Re: Re: Quick question", "Invoice"]);
        snooze(&mut c, &[invoice], 0).unwrap(); // cancelled: sorts by its own date again
        assert_eq!(subjects(&c, "all", 200), ["Re: Re: Quick question", "Invoice"]);
        assert_eq!(inbox_at(&c, None, "all", 200).unwrap()[1].snooze, 0);
    }

    #[test]
    fn search_is_prefix_safe_and_deduplicated() {
        let c = db();
        assert_eq!(search(&c, "quick ques", 50).unwrap().len(), 2); // m1 once (not twice via All), plus m2
        assert_eq!(search(&c, "bot@cold.io", 50).unwrap().len(), 3);
        assert!(search(&c, "\" OR (", 50).unwrap().is_empty()); // hostile input must not be a syntax error
    }

    #[test]
    fn archive_hides_then_undo_restores_then_finish_deletes() {
        let mut c = db();
        let first = inbox(&c, None, "all").unwrap()[0].id;
        let ids = expand_threads(&c, &[first]).unwrap();
        assert_eq!(ids.len(), 2);
        enqueue(&mut c, "Archived", &ids, "archive", 60).unwrap();
        assert_eq!(inbox(&c, None, "all").unwrap().len(), 1);
        assert_eq!(undo(&mut c).unwrap().as_deref(), Some("Archived"));
        assert_eq!(inbox(&c, None, "all").unwrap().len(), 2);
        assert_eq!(undo(&mut c).unwrap(), None);

        enqueue(&mut c, "Archived", &ids, "archive", 0).unwrap();
        let (ops, _) = due_ops(&c, 1, 100).unwrap();
        assert_eq!(ops.len(), 2);
        assert_eq!(undo(&mut c).unwrap(), None); // already due: too late to undo
        finish_ops(&mut c, &ops, None).unwrap();
        assert!(jobs(&c).unwrap().is_empty());
        assert_eq!(search(&c, "quick", 50).unwrap().len(), 1); // only the All Mail copy remains
    }

    #[test]
    fn failed_move_comes_back_and_reconcile_drops_remote_deletes() {
        let mut c = db();
        let id = inbox(&c, None, "all").unwrap()[1].id;
        enqueue(&mut c, "Trashed", &[id], "trash", 0).unwrap();
        fail(&mut c, RETRIES + 1);
        assert_eq!(inbox(&c, None, "all").unwrap().len(), 2);
        assert_eq!(jobs(&c).unwrap()[0].failed, 1);

        // The message then goes away on the server (moved from another device): the failure has nothing left to report.
        let inbox_id: i64 = c.query_row("SELECT id FROM folders WHERE role='inbox'", [], |r| r.get(0)).unwrap();
        reconcile(&mut c, inbox_id, &[(2, true, false)]).unwrap();
        let rows = inbox(&c, None, "all").unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].seen);
        assert!(jobs(&c).unwrap().is_empty());
    }

    /// Run whatever is due and have the server refuse it, `times` over, skipping the pauses between attempts.
    fn fail(c: &mut Connection, times: i64) {
        for _ in 0..times {
            c.execute("UPDATE ops SET not_before=0 WHERE error IS NULL", []).unwrap();
            let (ops, _) = due_ops(c, 1, 100).unwrap();
            assert!(!ops.is_empty(), "nothing left to attempt");
            finish_ops(c, &ops, Some("NO")).unwrap();
        }
    }

    #[test]
    fn a_refused_action_is_tried_again_before_it_is_reported() {
        let mut c = db();
        let id = inbox(&c, None, "all").unwrap()[1].id;
        enqueue(&mut c, "Trashed", &[id], "trash", 0).unwrap();
        // A passing failure (dropped connection, server hiccup): still out of the list, not an error, due again shortly, and past undoing.
        fail(&mut c, 1);
        assert_eq!(inbox(&c, None, "all").unwrap().len(), 1);
        assert_eq!(jobs(&c).unwrap()[0].failed, 0);
        let (due, next) = due_ops(&c, 1, 100).unwrap();
        assert!(due.is_empty() && next.is_some_and(|s| s > 0));
        assert_eq!(undo(&mut c).unwrap(), None);
        // The next attempt works: done, nothing to report.
        c.execute("UPDATE ops SET not_before=0", []).unwrap();
        let (ops, _) = due_ops(&c, 1, 100).unwrap();
        finish_ops(&mut c, &ops, None).unwrap();
        assert!(jobs(&c).unwrap().is_empty());
        assert_eq!(inbox(&c, None, "all").unwrap().len(), 1);
    }

    #[test]
    fn a_database_from_before_retries_gains_the_column() {
        let path = std::env::temp_dir().join(format!("zero-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let old = "CREATE TABLE ops(id INTEGER PRIMARY KEY, job_id INTEGER NOT NULL, account_id INTEGER NOT NULL, message_id INTEGER NOT NULL,
                   folder TEXT NOT NULL, uid INTEGER NOT NULL, action TEXT NOT NULL, not_before INTEGER NOT NULL, error TEXT)";
        Connection::open(&path).unwrap().execute_batch(old).unwrap();
        let c = open(path.to_str().unwrap()).unwrap();
        c.execute("UPDATE ops SET tries=tries+1", []).unwrap();
        drop(c);
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    #[test]
    fn a_block_that_keeps_failing_is_reported_once_not_queued_forever() {
        let mut c = db();
        c.execute("INSERT INTO senders(addr,verdict) VALUES('bot@cold.io','block')", []).unwrap();
        assert_eq!(apply_blocks(&mut c, 1).unwrap(), 3);
        fail(&mut c, RETRIES + 1);
        assert_eq!(apply_blocks(&mut c, 1).unwrap(), 0); // back in the inbox with the failure shown, not swept again every sync
        assert_eq!(jobs(&c).unwrap().iter().map(|j| j.failed).collect::<Vec<_>>(), [3]);
        // Dismissing the failure lets the next sync try afresh.
        clear_job(&c, jobs(&c).unwrap()[0].id).unwrap();
        assert_eq!(apply_blocks(&mut c, 1).unwrap(), 3);
    }

    #[test]
    fn moving_back_to_the_inbox_finishes_or_comes_back() {
        let mut c = db();
        let (trash, ..) = folder(&c, 1, "Trash", "trash").unwrap();
        insert_headers(&mut c, 1, trash, "me@x.com", &[Header { uid: 1, from_addr: "bot@cold.io".into(), thread_key: "j1".into(), message_id: "j1".into(), ..Default::default() }]).unwrap();
        block(&mut c, "bot@cold.io", false).unwrap();
        c.execute("DELETE FROM jobs", []).unwrap(); // only the Trash copy matters here
        let id = inbox(&c, None, "blocked").unwrap()[0].id;
        enqueue(&mut c, "Moved to inbox", &[id], "inbox", 0).unwrap();
        fail(&mut c, RETRIES + 1);
        assert_eq!(inbox(&c, None, "blocked").unwrap().len(), 1); // refused for good: visible again where it was
        clear_job(&c, jobs(&c).unwrap()[0].id).unwrap();
        enqueue(&mut c, "Moved to inbox", &[id], "inbox", 0).unwrap();
        let (ops, _) = due_ops(&c, 1, 100).unwrap();
        finish_ops(&mut c, &ops, None).unwrap();
        assert_eq!(c.query_row("SELECT COUNT(*) FROM messages WHERE id=?", [id], |r| r.get::<_, i64>(0)).unwrap(), 0); // it left Trash
    }

    #[test]
    fn block_sweeps_inbox_catches_new_mail_and_undo_lifts_it() {
        let mut c = db();
        assert!(inbox(&c, None, "new").unwrap().iter().all(|r| r.fresh) && inbox(&c, None, "inbox").unwrap().is_empty());
        let id = inbox(&c, None, "all").unwrap()[0].id;
        let key = sender_key(&c, id, false).unwrap();
        assert_eq!(key, "bot@cold.io");

        block(&mut c, &key, false).unwrap();
        assert!(inbox(&c, None, "all").unwrap().is_empty());
        assert!(undo(&mut c).unwrap().unwrap().contains("bot@cold.io"));
        assert_eq!(inbox(&c, None, "all").unwrap().len(), 2);
        assert_eq!(apply_blocks(&mut c, 1).unwrap(), 0); // the block itself is gone, not just the sweep

        // Whole-domain block also catches a different address that arrives later.
        assert_eq!(sender_key(&c, id, true).unwrap(), "@cold.io");
        block(&mut c, "@cold.io", false).unwrap();
        let later = Header { uid: 9, from_addr: "other@cold.io".into(), thread_key: "t9".into(), message_id: "m9".into(), ..Default::default() };
        insert_headers(&mut c, 1, 1, "me@x.com", &[later]).unwrap();
        assert_eq!(apply_blocks(&mut c, 1).unwrap(), 1);
        assert!(inbox(&c, None, "all").unwrap().is_empty());
        assert_eq!(due_ops(&c, 1, 100).unwrap().0.iter().filter(|o| o.action == "trash").count(), 1);

        // Block-and-report files the sender's mail as spam instead.
        let pest = Header { uid: 10, from_addr: "x@pest.io".into(), thread_key: "t10".into(), message_id: "m10".into(), ..Default::default() };
        insert_headers(&mut c, 1, 1, "me@x.com", &[pest]).unwrap();
        block(&mut c, "x@pest.io", true).unwrap();
        assert!(inbox(&c, None, "all").unwrap().is_empty());
        assert_eq!(c.query_row("SELECT action FROM ops WHERE uid=10", [], |r| r.get::<_, String>(0)).unwrap(), "spam");
    }

    #[test]
    fn blocked_and_spam_views_read_trash_and_spam() {
        let mut c = db();
        let (trash, ..) = folder(&c, 1, "Trash", "trash").unwrap();
        let (spam, ..) = folder(&c, 1, "Junk", "spam").unwrap();
        let h = |uid, from: &str| Header { uid, from_name: "Zed".into(), from_addr: from.into(), subject: "zebra offer".into(), thread_key: format!("j{uid}"), message_id: format!("j{uid}"), ..Default::default() };
        block(&mut c, "bot@cold.io", false).unwrap();
        insert_headers(&mut c, 1, trash, "me@x.com", &[h(1, "bot@cold.io"), h(2, "zed@deleted.io")]).unwrap();
        insert_headers(&mut c, 1, spam, "me@x.com", &[h(1, "zed@scam.io")]).unwrap();
        let from = |c: &Connection, view| inbox(c, None, view).unwrap().into_iter().map(|r| r.from_addr).collect::<Vec<_>>();
        assert_eq!(from(&c, "blocked"), ["bot@cold.io"]); // mail you merely deleted is not "blocked"
        assert_eq!(from(&c, "spam"), ["zed@scam.io"]);
        assert!(search(&c, "zebra", 10).unwrap().is_empty() && contacts(&c, "zed", 10).unwrap().is_empty());
        // Back to the inbox: gone from the view at once, queued as a move out of Spam, and z undoes it.
        let id = inbox(&c, None, "spam").unwrap()[0].id;
        enqueue(&mut c, "Moved to inbox", &[id], "inbox", 60).unwrap();
        assert!(from(&c, "spam").is_empty());
        assert_eq!(c.query_row("SELECT folder||'/'||action FROM ops WHERE message_id=?", [id], |r| r.get::<_, String>(0)).unwrap(), "Junk/inbox");
        undo(&mut c).unwrap();
        assert_eq!(from(&c, "spam"), ["zed@scam.io"]);
    }

    #[test]
    fn accepted_and_written_to_senders_are_not_new() {
        let mut c = db();
        let friend = |uid, from: &str, to: &str| Header { uid, from_addr: from.into(), to_addrs: to.into(), thread_key: format!("f{uid}"), message_id: format!("f{uid}"), date: 99, ..Default::default() };
        insert_headers(&mut c, 1, 1, "me@x.com", &[friend(20, "ana@friend.org", "me@x.com"), friend(21, "luis@work.com", "me@x.com")]).unwrap();
        assert_eq!(inbox(&c, None, "new").unwrap().len(), 4);
        set_verdict(&c, "ana@friend.org", "allow").unwrap();
        insert_headers(&mut c, 1, 2, "me@x.com", &[friend(30, "me@x.com", "Luis@Work.com, x@y.z")]).unwrap(); // I wrote to Luis
        let new: Vec<_> = inbox(&c, None, "new").unwrap().into_iter().map(|r| r.from_addr).collect();
        assert_eq!(new, ["bot@cold.io", "bot@cold.io"]);

        // Every conversation sits in exactly one view, chosen by its sender's verdict.
        let views = |c: &Connection| ["important", "inbox", "notify", "news", "new"].map(|v| inbox(c, None, v).unwrap().len());
        assert_eq!(views(&c), [0, 2, 0, 0, 2]); // ana (accepted) + luis (written to) in the inbox; the bot quarantined
        set_verdict(&c, "bot@cold.io", "notify").unwrap();
        assert_eq!(views(&c), [0, 2, 2, 0, 0]);
        set_verdict(&c, "bot@cold.io", "news").unwrap();
        assert_eq!(views(&c), [0, 2, 0, 2, 0]);
        set_verdict(&c, "ana@friend.org", "important").unwrap();
        assert_eq!(views(&c), [1, 1, 0, 2, 0]);
        assert!(inbox(&c, None, "important").unwrap()[0].important);
        let counts = view_counts(&c, None).unwrap();
        assert_eq!((counts["important"], counts["inbox"], counts["news"], counts.get("new")), (1, 1, 2, None));
        // An address's own verdict beats its domain's.
        set_verdict(&c, "@cold.io", "notify").unwrap();
        assert_eq!(views(&c), [1, 1, 0, 2, 0]);
        set_verdict(&c, "bot@cold.io", "allow").unwrap();
        assert_eq!(inbox(&c, None, "all").unwrap().len(), 4);

        // Autocomplete: the person I wrote to outranks people who only write to me; matches name or address.
        let names = |q: &str| contacts(&c, q, 8).unwrap().into_iter().map(|(_, a)| a).collect::<Vec<_>>();
        assert_eq!(names("lu"), ["luis@work.com"]);
        assert_eq!(names("work"), ["luis@work.com"]);
        assert_eq!(names("sales"), ["bot@cold.io"]); // by display name
        assert!(names("me@x").is_empty() && names("%").is_empty()); // never myself; wildcards are not a query
    }
}
