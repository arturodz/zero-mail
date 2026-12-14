//! One task and one IMAP connection per account. It drains the action queue, syncs, then sleeps in
//! IDLE until the server pushes or the app wakes it — no polling, so an idle app costs ~nothing.
use crate::db::{self, Account, Header, Op};
use anyhow::{anyhow, Context, Result};
use async_imap::types::{Flag, NameAttribute};
use futures::TryStreamExt;
use mail_parser::{HeaderValue, MessageParser};
use rusqlite::Connection;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio::time::timeout;

#[cfg(not(test))]
type Stream = tokio_native_tls::TlsStream<TcpStream>;
#[cfg(test)] // the local test server speaks plain TCP on localhost; real builds are always verified TLS
type Stream = TcpStream;
type Session = async_imap::Session<Stream>;

const CHUNK: u32 = 500; // headers per round trip
const PREVIEW: u32 = 48_000; // bytes of a heavy message fetched first, to show its text at once
const BODY_MAX: u32 = 1_000_000; // bigger bodies are fetched only when opened
const HEADERS: &str =
    "(UID FLAGS RFC822.SIZE INTERNALDATE BODY.PEEK[HEADER.FIELDS (FROM TO SUBJECT DATE MESSAGE-ID REFERENCES IN-REPLY-TO LIST-UNSUBSCRIBE)])";
const KEYCHAIN: &str = "zero-mail";

#[derive(Default)]
struct Worker {
    notify: Notify,
    dirty: AtomicBool,       // set by wake(): interrupts long backfills
    wanted: Mutex<Vec<i64>>, // message ids whose body the UI is waiting for
    files: Mutex<Vec<(i64, Option<u32>)>>, // attachments to save: (message id, which one or all)
}

pub struct Hub {
    pub db: Arc<Mutex<Connection>>,
    reader: Option<Mutex<Connection>>, // None in tests (an in-memory database has only one connection)
    last_status: Mutex<HashMap<i64, String>>,
    app: Option<AppHandle>, // None in tests
    workers: Mutex<HashMap<i64, Arc<Worker>>>,
}

pub fn set_password(email: &str, password: &str) -> Result<()> {
    Ok(keyring::Entry::new(KEYCHAIN, email)?.set_password(password)?)
}

pub fn password(email: &str) -> Result<String> {
    keyring::Entry::new(KEYCHAIN, email)?.get_password().context("no password in the keychain for this account")
}

pub async fn connect(host: &str, port: u16, user: &str, pass: &str) -> Result<Session> {
    let fut = async {
        let tcp = TcpStream::connect((host, port)).await?;
        // A server that vanished (sleep, a change of network) sends nothing, and a read would wait for it forever with
        // every queued action stuck behind it. The kernel probes a silent connection and fails it within ~90 s.
        // ponytail: fixed timings; lengthen the first if the probes ever show up in battery use.
        let probe = socket2::TcpKeepalive::new().with_time(Duration::from_secs(60)).with_interval(Duration::from_secs(10)).with_retries(3);
        socket2::SockRef::from(&tcp).set_tcp_keepalive(&probe)?;
        #[cfg(not(test))]
        let tcp = tokio_native_tls::TlsConnector::from(tokio_native_tls::native_tls::TlsConnector::new()?).connect(host, tcp).await?;
        let mut client = async_imap::Client::new(tcp);
        client.read_response().await?.ok_or_else(|| anyhow!("server closed the connection"))?;
        client.login(user, pass).await.map_err(|(e, _)| anyhow!("login failed: {e}"))
    };
    timeout(Duration::from_secs(30), fut).await.map_err(|_| anyhow!("connection timed out"))?
}

impl Hub {
    pub fn new(db: Connection, reader: Connection, app: AppHandle) -> Arc<Self> {
        Arc::new(Hub { db: Arc::new(Mutex::new(db)), reader: Some(Mutex::new(reader)), last_status: Default::default(), app: Some(app), workers: Default::default() })
    }

    /// Run a closure with the database. The lock is never held across an await.
    pub fn db<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        f(&mut self.db.lock().unwrap())
    }

    /// Read for the UI without waiting on the sync task's writes.
    pub fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        match &self.reader {
            Some(r) => f(&r.lock().unwrap()),
            None => f(&self.db.lock().unwrap()),
        }
    }

    pub fn changed(&self) {
        if let Some(app) = &self.app {
            let _ = app.emit("changed", ());
        }
    }

    fn status(&self, account: &Account, text: &str) {
        // Repeating the same status would only wake the window to repaint identical text.
        if self.last_status.lock().unwrap().insert(account.id, text.to_string()).as_deref() == Some(text) {
            return;
        }
        if let Some(app) = &self.app {
            let _ = app.emit("status", (account.id, text));
        }
    }

    pub fn start(self: &Arc<Self>, account: Account) {
        let w = Arc::new(Worker::default());
        self.workers.lock().unwrap().insert(account.id, w.clone());
        let hub = self.clone();
        tauri::async_runtime::spawn(async move {
            let mut backoff = 5;
            loop {
                let began = std::time::Instant::now();
                if let Err(e) = hub.session(&account, &w).await {
                    // A session that had been working is a fresh outage (waking from sleep, mostly): reconnect promptly.
                    if began.elapsed() > Duration::from_secs(120) {
                        backoff = 5;
                    }
                    hub.status(&account, &format!("Offline: {e}"));
                    // Retry on a wake (user action) or after a growing pause — never a tight loop.
                    let _ = timeout(Duration::from_secs(backoff), w.notify.notified()).await;
                    backoff = (backoff * 2).min(300);
                }
            }
        });
    }

    pub fn wake(&self, account: i64) {
        if let Some(w) = self.workers.lock().unwrap().get(&account) {
            w.dirty.store(true, Ordering::Relaxed);
            w.notify.notify_one();
        }
    }

    /// Ask for a message body now (the UI has it open).
    pub fn want(&self, account: i64, message: i64) {
        if let Some(w) = self.workers.lock().unwrap().get(&account) {
            w.wanted.lock().unwrap().push(message);
        }
        self.wake(account);
    }

    /// Ask for a message's attachments (one, or all) to be saved to Downloads.
    pub fn save(&self, account: i64, message: i64, index: Option<u32>) {
        if let Some(w) = self.workers.lock().unwrap().get(&account) {
            w.files.lock().unwrap().push((message, index));
        }
        self.wake(account);
    }

    fn notify(&self, text: &str) {
        if let Some(app) = &self.app {
            let _ = app.emit("notice", text);
        }
    }

    /// Download a message again and write its attachments into the Downloads folder.
    async fn save_files(&self, s: &mut Session, id: i64, index: Option<u32>) -> Result<()> {
        let (_, folder, uid) = self.db(|c| db::locate(c, id))?;
        s.select(&folder).await?;
        let fetched: Vec<_> = s.uid_fetch(uid.to_string(), "(UID BODY.PEEK[])").await?.try_collect().await?;
        let raw = fetched.first().and_then(|f| f.body()).ok_or_else(|| anyhow!("the message is no longer on the server"))?;
        let Some(app) = &self.app else { return Ok(()) };
        let dir = tauri::Manager::path(app).download_dir()?;
        let saved = save_attachments(raw, index, &dir)?;
        match saved.as_slice() {
            [] => self.notify("no attachments to save"),
            [one] => self.notify(&format!("saved {} to Downloads", one.file_name().unwrap_or_default().to_string_lossy())),
            many => self.notify(&format!("saved {} files to Downloads", many.len())),
        }
        if let Some(first) = saved.first() {
            let _ = tauri_plugin_opener::reveal_item_in_dir(first);
        }
        Ok(())
    }

    async fn session(&self, a: &Account, w: &Worker) -> Result<()> {
        self.status(a, "Connecting…");
        let mut s = connect(&a.host, a.port, &a.username, &password(&a.email)?).await?;
        self.discover(&mut s, a).await?;
        // Older mail for search, and sent mail so people you have written to count as known senders.
        // Trash and Spam only so "go to blocked" and "go to spam" have something to show.
        let mut background = vec![];
        for role in ["archive", "sent", "trash", "spam"] {
            if let Some(name) = self.db(|c| db::folder_by_role(c, a.id, role))? {
                background.push((name, role));
            }
        }
        let mut catching_up = false;
        let mut shown = String::new(); // what the UI last drew for this account
        let mut background_at: Option<std::time::Instant> = None;
        loop {
            w.dirty.store(false, Ordering::Relaxed);

            let wanted: Vec<i64> = std::mem::take(&mut *w.wanted.lock().unwrap());
            for id in wanted {
                if let Ok((_, folder, uid)) = self.db(|c| db::locate(c, id)) {
                    s.select(&folder).await?;
                    // A heavy message (attachments) shows its text first: the opening stretch holds the headers and,
                    // nearly always, the text part. html stays NULL, which tells the reader the rest is on its way.
                    if self.db(|c| db::size(c, id))? > PREVIEW * 3 {
                        let part: Vec<_> = s.uid_fetch(uid.to_string(), format!("(UID BODY.PEEK[]<0.{PREVIEW}>)")).await?.try_collect().await?;
                        if let Some(raw) = part.first().and_then(|f| f.body()) {
                            let b = db::Body { html: None, attachments: String::new(), ..parse_body(raw) };
                            if !b.text.trim().is_empty() {
                                self.db(|c| db::set_body(c, id, &b))?;
                                self.changed();
                            }
                        }
                    }
                    fetch_bodies(self, &mut s, &[(id, uid)]).await?;
                    self.changed();
                }
            }

            let files: Vec<_> = std::mem::take(&mut *w.files.lock().unwrap());
            for (id, index) in files {
                if let Err(e) = self.save_files(&mut s, id, index).await {
                    self.notify(&format!("could not save: {e}"));
                }
            }

            let (ran_ops, next_op) = self.run_ops(&mut s, a).await?;

            if catching_up || background_at.is_none() {
                self.status(a, "Syncing…");
            }
            // While a big inbox is still downloading, skip the full flag scan: once per pass would dwarf the real work.
            let mut more = self.sync_folder(&mut s, a, "INBOX", "inbox", !catching_up).await?;
            let (inbox_id, ..) = self.db(|c| db::folder(c, a.id, "INBOX", "inbox"))?;
            let todo = self.db(|c| db::missing_bodies(c, inbox_id, BODY_MAX, 100))?;
            more |= !todo.is_empty();
            more |= self.db(|c| db::apply_blocks(c, a.id))? > 0; // blocked mail goes out on the next pass
            // Most wake-ups change nothing you can see (a flag set elsewhere, a keepalive): then the window stays asleep.
            let now = self.db(|c| db::fingerprint(c, a.id))?;
            if now != shown {
                shown = now;
                self.changed();
            }
            // Show new headers before downloading bodies. A nonempty batch always gets another pass for its snippets.
            fetch_bodies(self, &mut s, &todo).await?;
            catching_up = more;
            if more {
                continue;
            }

            // Archive and sent mail only feed search and known contacts, so they are refreshed after your own actions
            // or every 10 minutes, not on every push from the server (each refresh is several round trips on the radio).
            let due = ran_ops || background_at.is_none_or(|t| t.elapsed() > Duration::from_secs(600));
            if due {
                background_at = Some(std::time::Instant::now());
            }
            for (name, role) in background.iter().filter(|_| due) {
                while !w.dirty.load(Ordering::Relaxed) && self.sync_folder(&mut s, a, name, role, matches!(*role, "trash" | "spam")).await? {} // those two empty themselves on the server: keep up
            }
            if w.dirty.load(Ordering::Relaxed) {
                continue;
            }

            self.status(a, "");
            s.select("INBOX").await?;
            let mut idle = s.idle();
            idle.init().await?;
            // Wake for the next queued action, else re-arm before servers drop idle clients (~29 min).
            let wait = Duration::from_secs(next_op.map_or(25 * 60, |n| n.clamp(1, 25 * 60) as u64));
            {
                let (push, _stop) = idle.wait_with_timeout(wait);
                tokio::select! {
                    r = push => { r?; }
                    _ = w.notify.notified() => {}
                }
            }
            s = timeout(Duration::from_secs(20), idle.done()).await.map_err(|_| anyhow!("connection lost"))??;
        }
    }

    /// Learn the server's folders and which one plays which role.
    async fn discover(&self, s: &mut Session, a: &Account) -> Result<()> {
        let names: Vec<_> = s.list(Some(""), Some("*")).await?.try_collect().await?;
        let mut found: HashMap<&str, String> = HashMap::new();
        for n in &names {
            if n.attributes().iter().any(|x| matches!(x, NameAttribute::NoSelect)) {
                continue;
            }
            let lower = n.name().to_lowercase();
            let by_attr = n.attributes().iter().find_map(|x| match x {
                NameAttribute::All | NameAttribute::Archive => Some("archive"),
                NameAttribute::Trash => Some("trash"),
                NameAttribute::Junk => Some("spam"),
                NameAttribute::Sent => Some("sent"),
                _ => None,
            });
            // Servers without SPECIAL-USE: fall back to the conventional names.
            let role = by_attr.or(match lower.rsplit(['/', '.']).next().unwrap_or("") {
                "archive" | "archives" | "all mail" => Some("archive"),
                "trash" | "deleted items" | "deleted messages" => Some("trash"),
                "junk" | "spam" | "junk email" => Some("spam"),
                "sent" | "sent items" | "sent mail" | "sent messages" => Some("sent"),
                _ => None,
            });
            if let Some(r) = role {
                if by_attr.is_some() || !found.contains_key(r) {
                    found.insert(r, n.name().to_string());
                }
            }
        }
        if !found.contains_key("archive") {
            let _ = s.create("Archive").await; // fails harmlessly if it exists
            found.insert("archive", "Archive".into());
        }
        self.db(|c| {
            c.execute("UPDATE folders SET role='' WHERE account_id=? AND role!='inbox'", [a.id])?;
            db::folder(c, a.id, "INBOX", "inbox")?;
            for (role, name) in &found {
                db::folder(c, a.id, name, role)?;
            }
            Ok(())
        })
    }

    /// Fetch new headers plus one chunk of older ones. Returns true while older mail remains.
    async fn sync_folder(&self, s: &mut Session, a: &Account, name: &str, role: &str, reconcile: bool) -> Result<bool> {
        let mb = s.select(name).await?;
        let validity = mb.uid_validity.unwrap_or(0);
        let next = mb.uid_next.ok_or_else(|| anyhow!("server did not report UIDNEXT for {name}"))?;
        let (id, stored_validity, mut high, mut low) = self.db(|c| db::folder(c, a.id, name, role))?;
        if stored_validity != validity {
            self.db(|c| db::reset_folder(c, id, validity))?;
            (high, low) = (0, 0);
        }
        let top = next - 1;
        let mut ranges = vec![];
        if high == 0 {
            low = top.saturating_sub(CHUNK - 1).max(1);
            if top > 0 {
                ranges.push((low, top));
            }
        } else {
            if top > high {
                ranges.push((high + 1, top));
            }
            if low > 1 {
                let from = low.saturating_sub(CHUNK).max(1);
                ranges.push((from, low - 1));
                low = from;
            }
        }
        for (from, to) in ranges {
            let fetched: Vec<_> = s.uid_fetch(format!("{from}:{to}"), HEADERS).await?.try_collect().await?;
            let headers: Vec<Header> = fetched
                .iter()
                .filter_map(|f| {
                    let uid = f.uid?;
                    let fallback_date = f.internal_date().map_or(0, |d| d.timestamp());
                    let (seen, flagged) = flags(f.flags());
                    Some(parse_header(uid, f.size.unwrap_or(0), seen, flagged, fallback_date, f.header().unwrap_or(b"")))
                })
                .collect();
            self.db(|c| db::insert_headers(c, a.id, id, &a.email, &headers))?;
        }
        self.db(|c| db::set_cursor(c, id, top, low.max(1)))?;
        if reconcile {
            let live: Vec<(u32, bool, bool)> = if mb.exists == 0 {
                vec![]
            } else {
                // ponytail: full flag scan per wake, O(inbox size). Use CONDSTORE/QRESYNC if the inbox stops being small.
                let all: Vec<_> = s.uid_fetch("1:*", "(UID FLAGS)").await?.try_collect().await?;
                all.iter().filter_map(|f| f.uid.map(|u| { let (s, fl) = flags(f.flags()); (u, s, fl) })).collect()
            };
            self.db(|c| db::reconcile(c, id, &live))?;
        } else if low > 1 {
            self.status(a, &format!("Indexing older mail… {}%", 100 - (low as u64 * 100 / top.max(1) as u64)));
        }
        Ok(low > 1)
    }

    /// Send matured actions, returning whether any ran and the delay until the next one.
    async fn run_ops(&self, s: &mut Session, a: &Account) -> Result<(bool, Option<i64>)> {
        let mut ran = false;
        loop {
            let (ops, next) = self.db(|c| db::due_ops(c, a.id, CHUNK))?;
            if ops.is_empty() {
                return Ok((ran, next));
            }
            ran = true;
            // due_ops is ordered by (action, folder): each run of equal keys is one IMAP command.
            let mut rest = &ops[..];
            while let Some(first) = rest.first() {
                let n = rest.iter().take_while(|o| o.action == first.action && o.folder == first.folder).count();
                let (batch, tail) = rest.split_at(n);
                rest = tail;
                let res = self.run_batch(s, a, batch).await;
                let err = res.as_ref().err().map(|e| e.to_string());
                self.db(|c| db::finish_ops(c, batch, err.as_deref()))?;
                self.changed();
                // Either way the batch is due again shortly (db::finish_ops). After a server "NO" we move on; a dead connection must reconnect.
                if let Err(e) = res {
                    if e.downcast_ref::<async_imap::error::Error>().is_some_and(|e| !matches!(e, async_imap::error::Error::No(_) | async_imap::error::Error::Bad(_))) {
                        return Err(e);
                    }
                }
            }
        }
    }

    async fn run_batch(&self, s: &mut Session, a: &Account, batch: &[Op]) -> Result<()> {
        let (action, folder) = (batch[0].action.as_str(), batch[0].folder.as_str());
        let uids = batch.iter().map(|o| o.uid.to_string()).collect::<Vec<_>>().join(",");
        s.select(folder).await?;
        let flag = match action {
            "seen" => Some("+FLAGS.SILENT (\\Seen)"),
            "unseen" => Some("-FLAGS.SILENT (\\Seen)"),
            "flag" => Some("+FLAGS.SILENT (\\Flagged)"),
            "unflag" => Some("-FLAGS.SILENT (\\Flagged)"),
            _ => None,
        };
        if let Some(q) = flag {
            let _: Vec<_> = s.uid_store(&uids, q).await?.try_collect().await?;
            return Ok(());
        }
        // "done" is read-then-archive, in that order: once moved, the message is no longer here to flag.
        if action == "done" {
            let _: Vec<_> = s.uid_store(&uids, "+FLAGS.SILENT (\\Seen)").await?.try_collect().await?;
        }
        let role = if action == "done" { "archive" } else { action };
        let target = self.db(|c| db::folder_by_role(c, a.id, role))?.ok_or_else(|| anyhow!("this account has no {role} folder"))?;
        if target == folder {
            return Ok(());
        }
        // ponytail: needs the MOVE extension (Gmail, Fastmail, iCloud, Dovecot all have it). Add COPY+EXPUNGE fallback if a server lacks it.
        s.uid_mv(&uids, &target).await?;
        Ok(())
    }
}

fn flags<'a>(it: impl Iterator<Item = Flag<'a>>) -> (bool, bool) {
    it.fold((false, false), |(s, f), x| (s || matches!(x, Flag::Seen), f || matches!(x, Flag::Flagged)))
}

/// Download and store bodies for (message id, uid) pairs in the currently selected folder.
async fn fetch_bodies(hub: &Hub, s: &mut Session, items: &[(i64, u32)]) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let set = items.iter().map(|(_, u)| u.to_string()).collect::<Vec<_>>().join(",");
    let mut pending: HashMap<_, _> = items.iter().map(|&(id, uid)| (uid, id)).collect();
    let mut fetched = s.uid_fetch(set, "(UID BODY.PEEK[])").await?;
    while let Some(f) = fetched.try_next().await? {
        let (Some(uid), Some(raw)) = (f.uid, f.body()) else { continue };
        let Some(id) = pending.remove(&uid) else { continue };
        let body = parse_body(raw);
        hub.db(|c| db::set_body(c, id, &body))?;
    }
    // Anything the server did not return (expunged meanwhile) gets an empty body so we stop asking.
    for id in pending.into_values() {
        hub.db(|c| db::set_body(c, id, &db::Body { html: Some(String::new()), ..Default::default() }))?;
    }
    Ok(())
}

fn addresses(a: Option<&mail_parser::Address>) -> String {
    a.map(|a| a.iter().filter_map(|x| x.address.as_deref()).collect::<Vec<_>>().join(", ")).unwrap_or_default()
}

pub fn parse_body(raw: &[u8]) -> db::Body {
    let Some(m) = MessageParser::default().parse(raw) else { return db::Body::default() };
    let files: Vec<(String, usize)> = m.attachments().enumerate().map(|(i, p)| (attachment_name(p, i), p.contents().len())).collect();
    db::Body {
        text: m.body_text(0).unwrap_or_default().into_owned(),
        html: Some(m.body_html(0).unwrap_or_default().into_owned()),
        cc: addresses(m.cc()),
        reply_to: addresses(m.reply_to()),
        attachments: if files.is_empty() { String::new() } else { serde_json::to_string(&files).unwrap_or_default() },
    }
}

fn attachment_name(p: &mail_parser::MessagePart, index: usize) -> String {
    use mail_parser::MimeHeaders;
    // Only the final path component: a sender must not be able to choose where a file lands.
    let name = p.attachment_name().and_then(|n| std::path::Path::new(n).file_name()).map(|n| n.to_string_lossy().into_owned());
    name.filter(|n| !n.is_empty() && n != "." && n != "..").unwrap_or_else(|| format!("attachment-{}", index + 1))
}

/// Write one attachment (or all) into `dir` without overwriting anything. Returns the files written.
pub fn save_attachments(raw: &[u8], index: Option<u32>, dir: &std::path::Path) -> Result<Vec<std::path::PathBuf>> {
    let m = MessageParser::default().parse(raw).ok_or_else(|| anyhow!("could not read the message"))?;
    let mut out = vec![];
    for (i, p) in m.attachments().enumerate().filter(|(i, _)| index.is_none_or(|want| want as usize == *i)) {
        let name = attachment_name(p, i);
        let (stem, ext) = match name.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
            _ => (name.clone(), String::new()),
        };
        let mut path = dir.join(&name);
        let mut n = 1;
        while path.exists() {
            path = dir.join(format!("{stem} ({n}){ext}"));
            n += 1;
        }
        std::fs::write(&path, p.contents())?;
        out.push(path);
    }
    Ok(out)
}

fn first_id(v: &HeaderValue) -> Option<String> {
    v.as_text_list().and_then(|l| l.first().map(|s| s.to_string())).or_else(|| v.as_text().map(str::to_string))
}

pub fn parse_header(uid: u32, size: u32, seen: bool, flagged: bool, fallback_date: i64, raw: &[u8]) -> Header {
    let mut h = Header { uid, size, seen, flagged, date: fallback_date, ..Default::default() };
    let Some(m) = MessageParser::default().parse(raw) else { return h };
    h.message_id = m.message_id().unwrap_or("").to_string();
    // A thread is everything that descends from the same root message: works on any server, no Gmail-only ids.
    h.thread_key = first_id(m.references())
        .or_else(|| first_id(m.in_reply_to()))
        .or_else(|| (!h.message_id.is_empty()).then(|| h.message_id.clone()))
        .unwrap_or_else(|| format!("uid-{uid}-{size}"));
    h.subject = m.subject().unwrap_or("").to_string();
    if let Some(from) = m.from().and_then(|a| a.first()) {
        h.from_addr = from.address.as_deref().unwrap_or("").to_lowercase();
        h.from_name = from.name.as_deref().unwrap_or("").to_string();
    }
    if let Some(to) = m.to() {
        h.to_addrs = to.iter().filter_map(|x| x.address.as_deref()).collect::<Vec<_>>().join(", ");
    }
    if let Some(d) = m.date() {
        h.date = d.to_timestamp();
    }
    h.list_unsub = m.header_raw("List-Unsubscribe").unwrap_or("").trim().to_string();
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_opening_stretch_of_a_heavy_message_already_holds_its_text() {
        let file = "QUJD".repeat(60_000); // a 240 KB attachment after a short text part
        let raw = format!("From: a@x.com\r\nTo: b@y.com\r\nCc: c@z.io\r\nSubject: s\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n--b1\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHola Fer, te comparto el archivo.\r\n--b1\r\nContent-Type: application/pdf; name=\"f.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\n{file}\r\n--b1--\r\n");
        let b = parse_body(&raw.as_bytes()[..PREVIEW as usize]);
        assert_eq!((b.text.trim(), b.cc.as_str()), ("Hola Fer, te comparto el archivo.", "c@z.io"));
    }

    #[test]
    fn headers_decode_and_thread_by_root() {
        let raw = b"From: =?UTF-8?Q?Jos=C3=A9_P=C3=A9rez?= <JOSE@Example.com>\r\nTo: a@x.com, b@x.com\r\nSubject: =?UTF-8?B?UmU6IMK/Q2Fmw6k/?=\r\nDate: Thu, 03 Dec 2026 10:00:00 +0000\r\nMessage-ID: <c@x>\r\nReferences: <a@x> <b@x>\r\nIn-Reply-To: <b@x>\r\nList-Unsubscribe: <https://x.com/u>\r\n\r\n";
        let h = parse_header(9, 100, true, false, 0, raw);
        assert_eq!((h.from_name.as_str(), h.from_addr.as_str()), ("José Pérez", "jose@example.com"));
        assert_eq!(h.subject, "Re: ¿Café?");
        assert_eq!(h.thread_key, "a@x");
        assert_eq!(h.message_id, "c@x");
        assert_eq!(h.to_addrs, "a@x.com, b@x.com");
        assert_eq!(h.date, 1796292000);
        assert_eq!(h.list_unsub, "<https://x.com/u>");

        let root = parse_header(1, 1, false, false, 42, b"Message-ID: <a@x>\r\nSubject: hi\r\n\r\n");
        assert_eq!((root.thread_key.as_str(), root.date), ("a@x", 42));
        assert_eq!(parse_header(5, 7, false, false, 0, b"garbage").thread_key, "uid-5-7");
    }

    #[test]
    fn body_gives_text_and_html() {
        let b = parse_body(b"Content-Type: text/html\r\n\r\n<p>Hello <b>there</b></p>");
        assert!(b.text.contains("Hello there"), "{}", b.text);
        assert!(b.html.unwrap().contains("<b>there</b>"));
    }

    // Run with scripts/test-imap.sh: it starts a throwaway Dovecot with empty mailboxes, so every run begins clean.
    #[tokio::test]
    #[ignore = "needs the local test server: scripts/test-imap.sh"]
    async fn end_to_end_against_a_real_imap_server() {
        let (host, port, user, pass) = ("localhost", 31143, "test@example.com", "test");
        let hub = Hub { db: Arc::new(Mutex::new(db::open(":memory:").unwrap())), reader: None, last_status: Default::default(), app: None, workers: Default::default() };
        let a = hub.db(|c| db::add_account(c, user, "Test", host, port, user)).unwrap();
        let mut s = connect(host, port, user, pass).await.unwrap();
        let mail = |id: &str, refs: &str, subject: &str, body: &str| {
            format!("From: Cold Caller <sdr@outbound.io>\r\nTo: {user}\r\nSubject: {subject}\r\nMessage-ID: <{id}>\r\n{refs}Date: Thu, 03 Dec 2026 10:00:00 +0000\r\n\r\n{body}\r\n")
        };
        s.append("INBOX", None, None, mail("1@t", "", "Quick question", "synergy pipeline")).await.unwrap();
        s.append("INBOX", None, None, mail("2@t", "References: <1@t>\r\n", "Re: Quick question", "bumping this")).await.unwrap();
        s.append("INBOX", None, None, mail("3@t", "", "Invoice", "please pay zebra")).await.unwrap();

        // Folders and roles come from the server.
        hub.discover(&mut s, &a).await.unwrap();
        for role in ["archive", "trash", "spam"] {
            assert!(hub.db(|c| db::folder_by_role(c, a.id, role)).unwrap().is_some(), "no {role} folder");
        }

        // Headers arrive and thread; bodies arrive and are searchable.
        assert!(!hub.sync_folder(&mut s, &a, "INBOX", "inbox", true).await.unwrap());
        let rows = hub.db(|c| db::inbox(c, None, "all")).unwrap();
        let mut counts: Vec<_> = rows.iter().map(|r| r.count).collect();
        counts.sort();
        assert_eq!(counts, [1, 2]);
        let (inbox_id, ..) = hub.db(|c| db::folder(c, a.id, "INBOX", "inbox")).unwrap();
        let todo = hub.db(|c| db::missing_bodies(c, inbox_id, BODY_MAX, 25)).unwrap();
        assert_eq!(todo.len(), 3);
        // A UID that disappeared during the fetch is marked complete too.
        fetch_bodies(&hub, &mut s, &[(todo[0].0, u32::MAX), todo[1]]).await.unwrap();
        assert_eq!(hub.db(|c| db::full(c, todo[0].0)).unwrap().body_text.as_deref(), Some(""));
        assert!(hub.db(|c| db::full(c, todo[1].0)).unwrap().body_text.is_some_and(|s| !s.is_empty()));
        fetch_bodies(&hub, &mut s, &todo).await.unwrap();
        assert_eq!(hub.db(|c| db::search(c, "zebra", 10)).unwrap().len(), 1);

        // Mark a whole thread done: gone from the server's inbox, present and read in its archive.
        let thread = rows.iter().find(|r| r.count == 2).unwrap().id;
        let ids = hub.db(|c| db::expand_threads(c, &[thread])).unwrap();
        hub.db(|c| db::enqueue(c, "Done", &ids, "done", 0)).unwrap();
        assert_eq!(hub.run_ops(&mut s, &a).await.unwrap(), (true, None));
        assert_eq!(hub.run_ops(&mut s, &a).await.unwrap(), (false, None));
        assert_eq!(s.select("INBOX").await.unwrap().exists, 1);
        let archive = hub.db(|c| db::folder_by_role(c, a.id, "archive")).unwrap().unwrap();
        assert_eq!(s.select(&archive).await.unwrap().exists, 2);
        hub.sync_folder(&mut s, &a, &archive, "archive", false).await.unwrap();
        let archived = hub.db(|c| db::search(c, "quick question", 10)).unwrap();
        assert_eq!((archived.len(), archived.iter().all(|r| r.seen)), (2, true));

        // Read state round-trips through the server.
        let last = hub.db(|c| db::inbox(c, None, "all")).unwrap().remove(0);
        assert!(!last.seen);
        hub.db(|c| db::enqueue(c, "Marked read", &[last.id], "seen", 0)).unwrap();
        hub.run_ops(&mut s, &a).await.unwrap();
        hub.db(|c| Ok(c.execute("UPDATE messages SET seen=0", [])?)).unwrap(); // forget locally; the server must remember
        hub.sync_folder(&mut s, &a, "INBOX", "inbox", true).await.unwrap();
        assert!(hub.db(|c| db::inbox(c, None, "all")).unwrap()[0].seen);

        // Spam empties the inbox; a message deleted elsewhere disappears on the next sync.
        hub.db(|c| db::enqueue(c, "Marked as spam", &[last.id], "spam", 0)).unwrap();
        hub.run_ops(&mut s, &a).await.unwrap();
        assert_eq!(s.select("INBOX").await.unwrap().exists, 0);
        hub.sync_folder(&mut s, &a, "INBOX", "inbox", true).await.unwrap();
        assert!(hub.db(|c| db::inbox(c, None, "all")).unwrap().is_empty());
        assert!(hub.db(|c| db::jobs(c)).unwrap().is_empty());

        // Push: an idle connection hears about new mail without polling.
        s.select("INBOX").await.unwrap();
        let mut idle = s.idle();
        idle.init().await.unwrap();
        let mut other = connect(host, port, user, pass).await.unwrap();
        other.append("INBOX", None, None, mail("4@t", "", "New", "hello")).await.unwrap();
        {
            let (push, _stop) = idle.wait_with_timeout(Duration::from_secs(10));
            assert!(matches!(push.await.unwrap(), async_imap::extensions::idle::IdleResponse::NewData(_)));
        }
        let mut s = idle.done().await.unwrap();
        hub.sync_folder(&mut s, &a, "INBOX", "inbox", true).await.unwrap();
        assert_eq!(hub.db(|c| db::inbox(c, None, "all")).unwrap()[0].subject, "New");

        // Block the sender: the sweep and any later mail from them land in the server's trash, not its spam folder.
        let id = hub.db(|c| db::inbox(c, None, "all")).unwrap()[0].id;
        hub.db(|c| { let k = db::sender_key(c, id, true)?; db::block(c, &k, false) }).unwrap();
        hub.db(|c| Ok(c.execute("UPDATE ops SET not_before=0", [])?)).unwrap(); // skip the undo window
        hub.run_ops(&mut s, &a).await.unwrap();
        other.append("INBOX", None, None, mail("5@t", "", "Following up", "any thoughts?")).await.unwrap();
        hub.sync_folder(&mut s, &a, "INBOX", "inbox", true).await.unwrap();
        assert_eq!(hub.db(|c| db::apply_blocks(c, a.id)).unwrap(), 1);
        hub.run_ops(&mut s, &a).await.unwrap();
        assert_eq!(s.select("INBOX").await.unwrap().exists, 0);
        let (spam, trash) = hub.db(|c| Ok((db::folder_by_role(c, a.id, "spam")?.unwrap(), db::folder_by_role(c, a.id, "trash")?.unwrap()))).unwrap();
        assert_eq!(s.select(&trash).await.unwrap().exists, 2);
        assert_eq!(s.select(&spam).await.unwrap().exists, 1); // only the explicit spam action from earlier
    }
}
