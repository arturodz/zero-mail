//! Outgoing mail: build the message, hand it to the account's SMTP server.
use crate::db::Account;
use anyhow::{anyhow, bail, Context, Result};
use lettre::message::header::ContentType;
use lettre::message::{Attachment, Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

pub struct Draft {
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    pub body: String,
    /// Message-IDs (no angle brackets) of the mail being answered: (parent, thread root).
    pub reply: Option<(String, String)>,
    pub files: Vec<(String, Vec<u8>)>,
}

/// Where an account sends from, given where it reads from: (host, uses STARTTLS on 587 instead of TLS on 465).
// ponytail: derived from the IMAP host. Add per-account SMTP settings when a provider does not fit the pattern.
pub fn smtp_for(imap_host: &str) -> (String, bool) {
    match imap_host {
        "outlook.office365.com" => ("smtp.office365.com".into(), true),
        "imap.mail.me.com" => ("smtp.mail.me.com".into(), true),
        // imap.x -> smtp.x, and the variants on it (Zoho's paid imappro.zoho.com -> smtppro.zoho.com).
        h => (h.strip_prefix("imap").map_or(h.to_string(), |rest| format!("smtp{rest}")), false),
    }
}

/// "a@x.com, Ana <ana@y.org>" -> mailboxes. Every address must parse: a typo should stop the send, not drop a recipient.
fn mailboxes(list: &str) -> Result<Vec<Mailbox>> {
    // A comma inside quotes belongs to a name ("Díaz, Arturo" <a@x.com>), not between two recipients.
    let mut quoted = false;
    list.split(|ch| {
        quoted ^= ch == '"';
        !quoted && (ch == ',' || ch == ';')
    })
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .map(mailbox)
    .collect()
}

/// Only the address is held to the rules. Whatever stands in front of <address> is the name as written:
/// people's names carry brackets, colons and even addresses, and lettre quotes them on the way out.
fn mailbox(s: &str) -> Result<Mailbox> {
    let (name, addr) = s.strip_suffix('>').and_then(|x| x.rsplit_once('<')).unwrap_or(("", s));
    let name = name.trim().trim_matches('"').trim();
    let addr = addr.trim().parse().map_err(|_| anyhow!("\"{s}\" is not a valid address"))?;
    Ok(Mailbox::new((!name.is_empty()).then(|| name.to_string()), addr))
}

fn content_type(name: &str) -> ContentType {
    let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
    let mime = match ext.as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "svg" => "image/svg+xml",
        "txt" | "log" | "md" => "text/plain; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        "json" => "application/json",
        "zip" => "application/zip",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "ics" => "text/calendar; charset=utf-8",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        _ => "application/octet-stream",
    };
    ContentType::parse(mime).expect("static mime types parse")
}

pub fn build(a: &Account, d: Draft) -> Result<Message> {
    let (to, cc, bcc) = (mailboxes(&d.to)?, mailboxes(&d.cc)?, mailboxes(&d.bcc)?);
    if to.is_empty() && cc.is_empty() && bcc.is_empty() {
        bail!("add at least one recipient");
    }
    let from = Mailbox::new((!a.name.is_empty()).then(|| a.name.clone()), a.email.parse().context("this account's address is not valid")?);
    let mut m = Message::builder().from(from).subject(d.subject);
    for x in to {
        m = m.to(x);
    }
    for x in cc {
        m = m.cc(x);
    }
    for x in bcc {
        m = m.bcc(x);
    }
    if let Some((parent, root)) = d.reply.filter(|(p, _)| !p.is_empty()) {
        m = m.in_reply_to(format!("<{parent}>"));
        // One header holding the whole chain: calling references() twice keeps only the last id.
        m = m.references(if !root.is_empty() && root != parent { format!("<{root}> <{parent}>") } else { format!("<{parent}>") });
    }
    let text = SinglePart::plain(d.body);
    Ok(if d.files.is_empty() {
        m.singlepart(text)?
    } else {
        let mut parts = MultiPart::mixed().singlepart(text);
        for (name, bytes) in d.files {
            let ct = content_type(&name);
            parts = parts.singlepart(Attachment::new(name).body(bytes, ct));
        }
        m.multipart(parts)?
    })
}

/// Send through the account's server. Returns the raw message, for filing in Sent where the server does not do it.
pub async fn send(a: &Account, password: &str, d: Draft) -> Result<Vec<u8>> {
    let message = build(a, d)?;
    let (host, starttls) = smtp_for(&a.host);
    let builder = if starttls { AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&host) } else { AsyncSmtpTransport::<Tokio1Executor>::relay(&host) };
    let transport = builder.with_context(|| format!("cannot reach {host}"))?.credentials(Credentials::new(a.username.clone(), password.to_string())).build();
    transport.send(message.clone()).await.with_context(|| format!("{host} did not accept the message"))?;
    Ok(message.formatted())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mail_parser::{MessageParser, MimeHeaders};

    fn account() -> Account {
        Account { id: 1, email: "me@x.com".into(), name: "Me Díaz".into(), host: "imap.x.com".into(), port: 993, username: "me@x.com".into(), signature: String::new(), icon: String::new() }
    }
    fn draft() -> Draft {
        Draft { to: "Ana <ana@y.org>, b@z.io".into(), cc: "c@z.io".into(), bcc: "hidden@z.io".into(), subject: "Re: ¿Café?".into(), body: "sí, mañana\n> ¿café?".into(), reply: Some(("p@x".into(), "root@x".into())), files: vec![("notas año.pdf".into(), b"%PDF-1.4 data".to_vec())] }
    }

    #[test]
    fn built_message_round_trips() {
        let raw = build(&account(), draft()).unwrap().formatted();
        let m = MessageParser::default().parse(&raw).unwrap();
        assert_eq!(m.subject(), Some("Re: ¿Café?"));
        assert_eq!(m.from().unwrap().first().unwrap().name.as_deref(), Some("Me Díaz"));
        assert_eq!(m.to().unwrap().iter().filter_map(|a| a.address.as_deref()).collect::<Vec<_>>(), ["ana@y.org", "b@z.io"]);
        assert_eq!(m.cc().unwrap().first().unwrap().address.as_deref(), Some("c@z.io"));
        assert!(m.bcc().is_none(), "Bcc must not be written into the message");
        assert_eq!(m.in_reply_to().as_text(), Some("p@x"));
        assert_eq!(m.references().as_text_list().unwrap(), ["root@x", "p@x"]);
        assert_eq!(m.body_text(0).unwrap().replace("\r\n", "\n"), "sí, mañana\n> ¿café?"); // mail lines end in CRLF on the wire
        let file = m.attachments().next().unwrap();
        assert_eq!((file.attachment_name(), file.contents()), (Some("notas año.pdf"), &b"%PDF-1.4 data"[..]));
    }

    // Replying fills in the sender's name as they wrote it; punctuation in it must not stop the send.
    #[test]
    fn any_name_is_accepted_in_front_of_an_address() {
        for (typed, name, addr) in [
            ("Ana (Acme) <a@x.com>", Some("Ana (Acme)"), "a@x.com"),
            ("john@x.com <john@x.com>", Some("john@x.com"), "john@x.com"),
            ("Team: Sales [EU] <a@x.com>", Some("Team: Sales [EU]"), "a@x.com"),
            ("\"Díaz, Arturo\" <a@x.com>", Some("Díaz, Arturo"), "a@x.com"),
            ("<a@x.com>", None, "a@x.com"),
        ] {
            let mut d = draft();
            d.to = format!("{typed}, b@z.io");
            let raw = build(&account(), d).unwrap_or_else(|e| panic!("{typed}: {e}")).formatted();
            let m = MessageParser::default().parse(&raw).unwrap();
            let to: Vec<_> = m.to().unwrap().iter().map(|a| (a.name.as_deref(), a.address.as_deref())).collect();
            assert_eq!(to, [(name, Some(addr)), (None, Some("b@z.io"))], "{typed}");
        }
    }

    #[test]
    fn bad_input_stops_the_send_and_servers_are_derived() {
        let bad = |f: fn(&mut Draft)| { let mut d = draft(); f(&mut d); build(&account(), d).unwrap_err().to_string() };
        assert!(bad(|d| d.to = "ana@y.org, not an address".into()).contains("not an address"));
        assert!(bad(|d| { d.to.clear(); d.cc.clear(); d.bcc.clear(); }).contains("recipient"));
        assert_eq!(smtp_for("imap.gmail.com"), ("smtp.gmail.com".into(), false));
        assert_eq!(smtp_for("imappro.zoho.com"), ("smtppro.zoho.com".into(), false));
        assert_eq!(smtp_for("outlook.office365.com"), ("smtp.office365.com".into(), true));
        assert_eq!(smtp_for("mail.example.com"), ("mail.example.com".into(), false));
    }
}
