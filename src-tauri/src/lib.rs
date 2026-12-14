mod db;
mod send;
mod sync;

use std::sync::Arc;
use sync::Hub;
use tauri::{Manager, State};

type Cmd<T> = Result<T, String>;
fn e(err: anyhow::Error) -> String {
    format!("{err:#}")
}

#[tauri::command]
fn accounts(hub: State<'_, Arc<Hub>>) -> Cmd<Vec<db::Account>> {
    hub.read(db::accounts).map_err(e)
}

/// Verify the credentials against the server first; only a working account is saved.
#[tauri::command]
async fn add_account(hub: State<'_, Arc<Hub>>, email: String, name: String, host: String, port: u16, username: String, password: String) -> Cmd<()> {
    let mut s = sync::connect(&host, port, &username, &password).await.map_err(e)?;
    let _ = s.logout().await;
    sync::set_password(&email, &password).map_err(e)?;
    let existed = hub.db(|c| Ok(db::accounts(c)?.iter().any(|a| a.email == email))).map_err(e)?;
    let account = hub.db(|c| db::add_account(c, &email, &name, &host, port, &username)).map_err(e)?;
    if existed {
        hub.wake(account.id); // running worker picks up the new password on its next reconnect
    } else {
        hub.start(account);
    }
    Ok(())
}

#[tauri::command]
fn inbox(hub: State<'_, Arc<Hub>>, account: Option<i64>, view: String) -> Cmd<Vec<db::Row>> {
    hub.read(|c| db::inbox(c, account, &view)).map_err(e)
}

#[tauri::command]
fn search(hub: State<'_, Arc<Hub>>, query: String) -> Cmd<Vec<db::Row>> {
    hub.read(|c| db::search(c, &query, 200)).map_err(e)
}

/// The message as stored. If its body is not here yet, it is requested and a `changed` event follows.
#[tauri::command]
fn message(hub: State<'_, Arc<Hub>>, id: i64) -> Cmd<db::Full> {
    let m = hub.read(|c| db::full(c, id)).map_err(e)?;
    if m.body_text.is_none() {
        hub.want(m.account_id, id);
    }
    Ok(m)
}

/// Running on battery? Asked at most once a minute.
// ponytail: asks pmset (macOS) or /sys (Linux) rather than linking a power API; unknown counts as plugged in.
fn on_battery() -> bool {
    static LAST: std::sync::Mutex<Option<(std::time::Instant, bool)>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap();
    if let Some((at, v)) = *last {
        if at.elapsed().as_secs() < 60 {
            return v;
        }
    }
    let v = if cfg!(target_os = "macos") {
        std::process::Command::new("pmset").args(["-g", "ps"]).output().is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("Battery Power"))
    } else {
        std::fs::read_to_string("/sys/class/power_supply/AC/online").is_ok_and(|s| s.trim() == "0")
    };
    *last = Some((std::time::Instant::now(), v));
    v
}

/// Fetch bodies ahead of time for messages you are about to open (the one under the cursor in a search).
/// Only when plugged in: each fetch wakes the radio for mail you may never open.
#[tauri::command]
fn prefetch(hub: State<'_, Arc<Hub>>, ids: Vec<i64>) -> Cmd<()> {
    if on_battery() {
        return Ok(());
    }
    for id in ids {
        if let Some(account) = hub.read(|c| db::needs_body(c, id, 1_000_000)).map_err(e)? {
            hub.want(account, id);
        }
    }
    Ok(())
}

/// Apply an action to whole threads (given one message id per thread). Instant locally, queued for the server.
#[tauri::command]
fn act(hub: State<'_, Arc<Hub>>, ids: Vec<i64>, action: String) -> Cmd<()> {
    let verb = match action.as_str() {
        "archive" => "Archived",
        "done" => "Done:",
        "trash" => "Trashed",
        "spam" => "Marked as spam",
        "inbox" => "Moved to inbox",
        "seen" => "Marked read",
        "unseen" => "Marked unread",
        "flag" => "Starred",
        "unflag" => "Unstarred",
        _ => return Err(format!("unknown action {action}")),
    };
    let label = if ids.len() == 1 { verb.to_string() } else { format!("{verb} {} conversations", ids.len()) };
    let accounts = hub
        .db(|c| {
            let all = db::expand_threads(c, &ids)?;
            Ok(db::enqueue(c, &label, &all, &action, db::UNDO_WINDOW)?.1)
        })
        .map_err(e)?;
    for a in accounts {
        hub.wake(a);
    }
    hub.changed();
    Ok(())
}

#[derive(serde::Deserialize)]
struct Upload {
    name: String,
    /// base64
    data: String,
}

/// Send a message from an account. `reply_to` is the id of the message being answered, for threading.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn send_mail(hub: State<'_, Arc<Hub>>, account: i64, to: String, cc: String, bcc: String, subject: String, body: String, reply_to: Option<i64>, files: Vec<Upload>) -> Cmd<()> {
    use base64::Engine;
    let a = hub.read(db::accounts).map_err(e)?.into_iter().find(|a| a.id == account).ok_or("no such account")?;
    let reply = match reply_to {
        Some(id) => hub.read(|c| db::full(c, id)).ok().map(|m| (m.message_id, m.thread_key)),
        None => None,
    };
    let mut decoded = vec![];
    for f in files {
        decoded.push((f.name, base64::engine::general_purpose::STANDARD.decode(f.data).map_err(|_| "an attachment could not be read")?));
    }
    let password = sync::password(&a.email).map_err(e)?;
    let raw = send::send(&a, &password, send::Draft { to, cc, bcc, subject, body, reply, files: decoded }).await.map_err(e)?;
    // Gmail and Zoho file sent mail themselves; other servers need the copy put in Sent. The mail is already out, so a failure here is not an error to the sender.
    if !a.host.ends_with("gmail.com") && !a.host.contains(".zoho.") {
        if let Ok(Some(sent)) = hub.read(|c| db::folder_by_role(c, a.id, "sent")) {
            // Bounded like the send itself: a stall here must not leave "sending…" up for mail that has already left.
            let file = async {
                if let Ok(mut s) = sync::connect(&a.host, a.port, &a.username, &password).await {
                    let _ = s.append(&sent, Some("(\\Seen)"), None, &raw).await;
                    let _ = s.logout().await;
                }
            };
            let _ = tokio::time::timeout(std::time::Duration::from_secs(60 + raw.len() as u64 / send::SLOWEST_UPLOAD), file).await;
        }
    }
    hub.wake(a.id);
    Ok(())
}

/// Set the text appended to new drafts from an account (empty removes it).
#[tauri::command]
fn set_signature(hub: State<'_, Arc<Hub>>, account: i64, text: String) -> Cmd<()> {
    hub.db(|c| db::set_signature(c, account, &text)).map_err(e)
}

/// Set the character that marks an account's mail in the list.
#[tauri::command]
fn set_icon(hub: State<'_, Arc<Hub>>, account: i64, icon: String) -> Cmd<()> {
    hub.db(|c| db::set_icon(c, account, &icon)).map_err(e)
}

/// Recipient suggestions: (name, address).
#[tauri::command]
fn contacts(hub: State<'_, Arc<Hub>>, query: String) -> Cmd<Vec<(String, String)>> {
    hub.read(|c| db::contacts(c, &query, 8)).map_err(e)
}

/// Save a message's attachments (one by position, or all) to Downloads. A `notice` event reports the result.
#[tauri::command]
fn save_attachments(hub: State<'_, Arc<Hub>>, id: i64, index: Option<u32>) -> Cmd<()> {
    let (account, ..) = hub.read(|c| db::locate(c, id)).map_err(e)?;
    hub.save(account, id, index);
    Ok(())
}

/// Conversations waiting in each view, keyed by view name.
#[tauri::command]
fn counts(hub: State<'_, Arc<Hub>>, account: Option<i64>) -> Cmd<std::collections::HashMap<String, i64>> {
    hub.read(|c| {
        let mut m = db::view_counts(c, account)?;
        // Rides along so the window can sleep until the next reminder is due.
        if let Some(t) = db::next_wake(c)? {
            m.insert("wake".into(), t);
        }
        Ok(m)
    })
    .map_err(e)
}

/// "Remind me": take whole threads out of every view until `until` (unix seconds); 0 brings them back now.
#[tauri::command]
fn snooze(hub: State<'_, Arc<Hub>>, ids: Vec<i64>, until: i64) -> Cmd<()> {
    hub.db(|c| db::snooze(c, &ids, until)).map_err(e)?;
    hub.changed();
    Ok(())
}

/// Domains where blocking everyone would be a disaster.
const SHARED_DOMAINS: [&str; 12] =
    ["gmail.com", "googlemail.com", "outlook.com", "hotmail.com", "live.com", "yahoo.com", "icloud.com", "me.com", "aol.com", "proton.me", "protonmail.com", "msn.com"];

/// Screen the sender of a message: verdict is allow | notify | news | important | block | block_domain | block_spam. Returns what was screened.
#[tauri::command]
fn screen(hub: State<'_, Arc<Hub>>, id: i64, verdict: String) -> Cmd<String> {
    let domain = verdict == "block_domain";
    let key = hub.db(|c| db::sender_key(c, id, domain)).map_err(e)?;
    if matches!(verdict.as_str(), "allow" | "notify" | "news" | "important") {
        hub.db(|c| db::set_verdict(c, &key, &verdict)).map_err(e)?;
        hub.changed();
        return Ok(key);
    }
    if !matches!(verdict.as_str(), "block" | "block_domain" | "block_spam") {
        return Err(format!("unknown verdict {verdict}"));
    }
    let mine = hub.db(|c| db::accounts(c)).map_err(e)?;
    let host = &key[key.find('@').map_or(0, |i| i + 1)..];
    if mine.iter().any(|a| a.email.eq_ignore_ascii_case(&key)) {
        return Err("That is your own address.".into());
    }
    if domain && (SHARED_DOMAINS.contains(&host) || mine.iter().any(|a| a.email.to_lowercase().ends_with(&key))) {
        return Err(format!("Blocking {key} would block everyone there. Block just this sender instead (B)."));
    }
    for a in hub.db(|c| db::block(c, &key, verdict == "block_spam")).map_err(e)? {
        hub.wake(a);
    }
    hub.changed();
    Ok(key)
}

/// The newest release's version if it is newer than this copy (releases come from scripts/release.sh). With
/// `install`, also download it, swap it in and restart; without, only look, so the app can ask first.
#[tauri::command]
async fn update(app: tauri::AppHandle, install: bool) -> Cmd<Option<String>> {
    use tauri_plugin_updater::UpdaterExt;
    if cfg!(debug_assertions) {
        return Ok(None); // a development build must not replace itself with a release
    }
    let Some(u) = app.updater().map_err(|x| x.to_string())?.check().await.map_err(|x| x.to_string())? else { return Ok(None) };
    if install {
        u.download_and_install(|_, _| {}, || {}).await.map_err(|x| x.to_string())?;
        app.restart();
    }
    Ok(Some(u.version.clone()))
}

#[tauri::command]
fn undo(hub: State<'_, Arc<Hub>>) -> Cmd<Option<String>> {
    let r = hub.db(db::undo).map_err(e)?;
    hub.changed();
    Ok(r)
}

#[tauri::command]
fn jobs(hub: State<'_, Arc<Hub>>) -> Cmd<Vec<db::Job>> {
    hub.read(db::jobs).map_err(e)
}

#[tauri::command]
fn clear_job(hub: State<'_, Arc<Hub>>, id: i64) -> Cmd<()> {
    hub.db(|c| db::clear_job(c, id)).map_err(e)?;
    hub.changed();
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&dir)?;
            let path = dir.join("mail.db");
            let path = path.to_str().expect("utf-8 data path");
            let hub = Hub::new(db::open(path)?, db::open_reader(path)?, app.handle().clone());
            for a in hub.db(|c| db::accounts(c))? {
                hub.start(a);
            }
            app.manage(hub);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![accounts, add_account, inbox, search, message, act, screen, counts, snooze, send_mail, set_signature, set_icon, contacts, save_attachments, undo, jobs, clear_job, update, prefetch])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
