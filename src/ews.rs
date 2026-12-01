use anyhow::{Context, Result, anyhow, bail};
use curl::easy::{Auth, Easy, List};
use roxmltree::{Document, Node};
use std::{
    io::Write,
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};

pub static BYTES: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug)]
enum Op {
    FindFolder,
    GetFolder,
    SyncFolderItems,
    GetItem,
    FindItem,
    UpdateItem,
    MoveItem,
    CopyItem,
    DeleteItem,
    CreateItem,
    CreateFolder,
    UpdateFolder,
    MoveFolder,
    Subscribe,
}

impl Op {
    fn writes(self) -> bool {
        !matches!(
            self,
            Op::FindFolder | Op::GetFolder | Op::SyncFolderItems | Op::GetItem | Op::FindItem | Op::Subscribe
        )
    }
}

/// A 401 that arrived before the server's challenge, so the password was never sent.
#[derive(Debug)]
pub struct Unchallenged;
impl std::fmt::Display for Unchallenged {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("401 before the password was sent")
    }
}
impl std::error::Error for Unchallenged {}

#[derive(Default)]
struct Handshake {
    rejected: u32,
    challenged: bool,
}
impl Handshake {
    fn header(&mut self, h: &[u8]) {
        let h = String::from_utf8_lossy(h).to_ascii_lowercase();
        if let Some(v) = h.strip_prefix("www-authenticate:") {
            self.challenged |= v
                .trim()
                .strip_prefix("ntlm")
                .is_some_and(|c| !c.trim().is_empty());
        } else if h.starts_with("http/") && h.split(' ').nth(1) == Some("401") {
            self.rejected += 1;
        }
    }
}

pub fn is_net(e: &anyhow::Error) -> bool {
    e.downcast_ref::<curl::Error>().is_some() || e.downcast_ref::<Unchallenged>().is_some()
}

/// The server cannot have seen the password or the request.
pub fn is_early(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Unchallenged>().is_some()
        || e.downcast_ref::<curl::Error>().is_some_and(|c| {
            c.is_couldnt_resolve_host() || c.is_couldnt_connect() || c.is_ssl_connect_error()
        })
}

pub struct SendGrant(());
impl SendGrant {
    pub fn check(enabled: bool) -> Result<SendGrant> {
        if !enabled {
            bail!("sending is disabled")
        }
        Ok(SendGrant(()))
    }
}

pub enum SendError {
    NotSent(anyhow::Error),
    Rejected(anyhow::Error),
    Unknown(anyhow::Error),
}

pub struct Grant(());
impl Grant {
    pub fn check(list: &[String], path: &str) -> Result<Grant> {
        if !path.is_empty() && list.iter().any(|x| x == "*" || x == path) {
            return Ok(Grant(()));
        }
        bail!("[NOPERM] read-only")
    }
}

#[derive(Clone, Copy)]
pub enum Flag {
    Seen,
    Flagged,
    Answered,
}

pub static PROVEN: AtomicBool = AtomicBool::new(false);

pub struct Config {
    pub url: String,
    pub user: String,
    pub password: String,
    pub lock_file: PathBuf,
}

pub struct Ews {
    cfg: Config,
    easy: Easy,
    last: std::time::Instant,
    recovering: bool,
}

#[derive(Clone, Debug)]
pub struct Folder {
    pub id: String,
    pub parent: String,
    pub name: String,
    pub role: Option<&'static str>,
}

#[derive(Debug)]
pub enum Change {
    Upsert {
        id: String,
        received: String,
        read: bool,
        size: u64,
        flagged: bool,
        answered: bool,
        forwarded: bool,
        draft: bool,
        keywords: String,
    },
    Read {
        id: String,
        read: bool,
    },
    Delete {
        id: String,
    },
}

#[derive(Clone, Debug, Default)]
pub struct Addr {
    pub name: String,
    pub email: String,
}

pub const MAX_VIEW_DAYS: i64 = 366 * 6;
const VIEW_DAYS: i64 = 60;

pub struct Calendar {
    pub id: String,
    pub name: String,
    pub version: String,
}

#[derive(Clone, Debug, Default)]
pub struct Attendee {
    pub name: String,
    pub email: String,
    pub response: String,
    pub required: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Appointment {
    pub id: String,
    pub change_key: String,
    pub uid: String,
    pub subject: String,
    pub location: String,
    pub body: String,
    pub start: i64,
    pub end: i64,
    pub original: i64,
    pub modified: i64,
    pub all_day: bool,
    pub cancelled: bool,
    pub recurring: bool,
    pub response: String,
    pub show_as: String,
    pub sensitivity: String,
    pub reminder: Option<u32>,
    pub organizer: Attendee,
    pub attendees: Vec<Attendee>,
}

#[derive(Clone, Debug, Default)]
pub struct Meta {
    pub id: String,
    pub subject: String,
    pub sent: String,
    pub from: Vec<Addr>,
    pub sender: Vec<Addr>,
    pub reply_to: Vec<Addr>,
    pub to: Vec<Addr>,
    pub cc: Vec<Addr>,
    pub message_id: String,
    pub in_reply_to: String,
    pub references: String,
    pub headers: String,
}

pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn local<'a>(n: Node<'a, 'a>, name: &str) -> Option<Node<'a, 'a>> {
    n.children().find(|c| c.tag_name().name() == name)
}
fn text(n: Node, name: &str) -> String {
    n.children()
        .find(|c| c.tag_name().name() == name)
        .and_then(|c| c.text())
        .unwrap_or("")
        .to_string()
}
fn attr_id(n: Node, name: &str) -> String {
    n.children()
        .find(|c| c.tag_name().name() == name)
        .and_then(|c| c.attribute("Id"))
        .unwrap_or("")
        .to_string()
}

fn categories(item: Node) -> Vec<String> {
    local_names(item, "Categories")
        .filter_map(|c| c.text().map(String::from))
        .collect()
}
fn local_names<'a>(n: Node<'a, 'a>, name: &'static str) -> impl Iterator<Item = Node<'a, 'a>> {
    n.children()
        .filter(move |c| c.tag_name().name() == name)
        .flat_map(|c| c.children())
        .filter(|c| c.tag_name().name() == "String")
}

fn sanitize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("&#") {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        match rest.find(';').filter(|e| *e <= 10) {
            Some(end) => {
                let body = &rest[2..end];
                let n = match body.strip_prefix(['x', 'X']) {
                    Some(h) => u32::from_str_radix(h, 16).ok(),
                    None => body.parse().ok(),
                };
                let valid = n.is_some_and(|n| {
                    matches!(n, 9 | 10 | 13)
                        || (0x20..=0xD7FF).contains(&n)
                        || (0xE000..=0xFFFD).contains(&n)
                        || (0x10000..=0x10FFFF).contains(&n)
                });
                if valid {
                    out.push_str(&rest[..=end])
                }
                rest = &rest[end + 1..];
            }
            None => {
                out.push_str("&amp;#");
                rest = &rest[2..];
            }
        }
    }
    out.push_str(rest);
    out.retain(|c| c >= ' ' || matches!(c, '\t' | '\n' | '\r'));
    out
}

fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w == n)
}

fn mime_range(x: &[u8]) -> Option<std::ops::Range<usize>> {
    let tag = find(x, b"MimeContent")?;
    find(&x[..tag], b"ResponseClass=\"Success\"")?;
    let gt = tag + x[tag..].iter().position(|b| *b == b'>')?;
    if x[gt - 1] == b'/' {
        return None;
    }
    let end = gt + 1 + x[gt + 1..].iter().position(|b| *b == b'<')?;
    let close = &x[end..(end + 32).min(x.len())];
    if !close.starts_with(b"</") || find(close, b"MimeContent>").is_none() {
        return None;
    }
    Some(gt + 1..end)
}

fn decode_base64(x: &[u8], out: &mut impl Write) -> Result<()> {
    use base64::Engine;
    let e = &base64::engine::general_purpose::STANDARD;
    let (mut b, mut o) = (Vec::with_capacity(65536), vec![0u8; 49152]);
    for c in x.iter().filter(|c| !c.is_ascii_whitespace()) {
        b.push(*c);
        if b.len() == 65536 {
            let n = e.decode_slice(&b, &mut o)?;
            out.write_all(&o[..n])?;
            b.clear();
        }
    }
    let n = e.decode_slice(&b, &mut o)?;
    out.write_all(&o[..n])?;
    Ok(())
}

fn check(doc: &Document) -> Result<()> {
    if let Some(f) = doc.descendants().find(|n| n.tag_name().name() == "faultstring") {
        bail!("SOAP fault: {}", f.text().unwrap_or("?"));
    }
    Ok(())
}

fn code<'a>(n: Node<'a, 'a>) -> String {
    text(n, "ResponseCode")
}

fn envelope(name: &str, attrs: &str, body: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><s:Header><t:RequestServerVersion Version="Exchange2013_SP1"/></s:Header><s:Body><m:{name}{attrs}>{body}</m:{name}></s:Body></s:Envelope>"#
    )
}

impl Ews {
    pub fn new(cfg: Config) -> Result<Self> {
        Ok(Self {
            cfg,
            easy: Easy::new(),
            last: std::time::Instant::now(),
            recovering: false,
        })
    }

    fn blocked(&self) -> Result<()> {
        if !self.recovering && self.cfg.lock_file.exists() {
            bail!(
                "login is blocked ({}) because Exchange rejected it; run `ewsbridge doctor`",
                self.cfg.lock_file.display()
            );
        }
        Ok(())
    }

    fn rejected(&mut self, seen: &Handshake) -> Result<()> {
        let fresh = self.easy.num_connects().unwrap_or(0);
        crate::log::warn(
            "login",
            format_args!(
                "401: challenge={} responses={} new_connections={fresh}",
                seen.challenged, seen.rejected
            ),
        );
        if !seen.challenged {
            self.easy = Easy::new();
            return Err(Unchallenged.into());
        }
        std::fs::write(&self.cfg.lock_file, "401\n")?;
        bail!("Exchange rejected the login (401). Further attempts are blocked to avoid locking the account.")
    }

    fn setup(&mut self) -> Result<()> {
        let e = &mut self.easy;
        e.reset();
        e.url(&self.cfg.url)?;
        e.http_version(curl::easy::HttpVersion::V11)?; // NTLM authenticates the TCP connection
        e.http_auth(Auth::new().ntlm(true))?;
        e.username(&self.cfg.user)?;
        e.password(&self.cfg.password)?;
        e.follow_location(false)?;
        // Tests only: redirects the TCP connection. TLS is still verified against the original name.
        if let Ok(v) = std::env::var("EWSBRIDGE_CONNECT_TO") {
            let mut l = List::new();
            l.append(&v)?;
            e.connect_to(l)?;
        }
        e.connect_timeout(Duration::from_secs(20))?;
        Ok(())
    }

    pub fn subscribe(&mut self, folder: &str) -> Result<String> {
        let events: String = [
            "NewMailEvent",
            "CreatedEvent",
            "DeletedEvent",
            "ModifiedEvent",
            "MovedEvent",
            "CopiedEvent",
        ]
        .iter()
        .map(|e| format!("<t:EventType>{e}</t:EventType>"))
        .collect();
        let x = self.call(Op::Subscribe, "", &format!(r#"<m:StreamingSubscriptionRequest><t:FolderIds><t:FolderId Id="{}"/></t:FolderIds><t:EventTypes>{events}</t:EventTypes></m:StreamingSubscriptionRequest>"#, esc(folder)))?;
        let doc = Document::parse(&x)?;
        check(&doc)?;
        Self::succeeded(&doc, Op::Subscribe)?;
        doc.descendants()
            .find(|n| n.tag_name().name() == "SubscriptionId")
            .and_then(|n| n.text())
            .map(String::from)
            .context("no SubscriptionId")
    }

    /// Waits for events until the server ends the connection, `stop` returns true, or an error.
    pub fn stream(&mut self, id: &str, stop: impl Fn() -> bool, mut event: impl FnMut()) -> Result<()> {
        self.blocked()?;
        let soap = envelope(
            "GetStreamingEvents",
            "",
            &format!(
                "<m:SubscriptionIds><t:SubscriptionId>{}</t:SubscriptionId></m:SubscriptionIds><m:ConnectionTimeout>29</m:ConnectionTimeout>",
                esc(id)
            ),
        );
        self.setup()?;
        let e = &mut self.easy;
        e.progress(true)?;
        e.low_speed_limit(1)?;
        e.low_speed_time(Duration::from_secs(180))?;
        e.post(true)?;
        e.post_fields_copy(soap.as_bytes())?;
        let mut h = List::new();
        h.append("Content-Type: text/xml; charset=utf-8")?;
        h.append("Expect:")?;
        e.http_headers(h)?;
        let (mut tail, mut bad) = (Vec::new(), false);
        let mut seen = Handshake::default();
        {
            let mut t = e.transfer();
            t.header_function(|h| {
                seen.header(h);
                true
            })?;
            t.progress_function(|_, _, _, _| !stop())?;
            t.write_function(|d| {
                tail.extend_from_slice(d);
                bad |= find(&tail, b"ResponseClass=\"Error\"").is_some() || find(&tail, b"Fault>").is_some();
                let hit = find(&tail, b"TimeStamp>").is_some();
                if hit && !bad {
                    event()
                }
                let keep = if hit { 0 } else { tail.len().min(40) };
                tail.drain(..tail.len() - keep);
                Ok(d.len())
            })?;
            match t.perform() {
                Err(e) if e.is_aborted_by_callback() => return Ok(()),
                r => r?,
            }
        }
        match e.response_code()? {
            200 if !bad => Ok(()),
            401 => self.rejected(&seen),
            c => bail!("GetStreamingEvents failed (HTTP {c})"),
        }
    }

    fn call(&mut self, op: Op, attrs: &str, body: &str) -> Result<String> {
        Ok(sanitize(&String::from_utf8_lossy(
            &self.call_raw(op, attrs, body)?,
        )))
    }

    fn call_raw(&mut self, op: Op, attrs: &str, body: &str) -> Result<Vec<u8>> {
        self.blocked()?;
        let name = format!("{op:?}");
        let soap = envelope(&name, attrs, body);
        let mut out = Vec::new();
        let mut seen = Handshake::default();
        let write = op.writes();
        let stale = self.last.elapsed() > Duration::from_secs(20);
        self.setup()?;
        let e = &mut self.easy;
        e.low_speed_limit(1)?;
        e.low_speed_time(Duration::from_secs(60))?;
        e.accept_encoding("gzip")?;
        e.post(true)?;
        let mut body = std::io::Cursor::new(soap.as_bytes());
        if write {
            // libcurl silently retries requests on dropped connections, which would duplicate messages. A body
            // that cannot be rewound (no seek callback) makes it fail instead once the body was sent.
            e.post_field_size(soap.len() as u64)?;
            e.fresh_connect(stale)?;
        } else {
            e.post_fields_copy(soap.as_bytes())?;
        }
        let mut h = List::new();
        h.append("Content-Type: text/xml; charset=utf-8")?;
        h.append("Expect:")?;
        e.http_headers(h)?;
        {
            let mut t = e.transfer();
            t.header_function(|h| {
                seen.header(h);
                true
            })?;
            t.write_function(|d| {
                out.extend_from_slice(d);
                Ok(d.len())
            })?;
            if write {
                t.read_function(|b| Ok(std::io::Read::read(&mut body, b).unwrap_or(0)))?
            }
            t.perform().with_context(|| format!("{name} request"))?;
        }
        self.last = std::time::Instant::now();
        let e = &mut self.easy;
        BYTES.fetch_add(e.download_size()? as u64, Ordering::Relaxed);
        match e.response_code()? {
            200 | 500 => PROVEN.store(true, Ordering::SeqCst),
            401 => self.rejected(&seen)?,
            c => bail!("{name}: HTTP {c}"),
        }
        Ok(out)
    }

    /// The only request that is sent while the login is blocked.
    pub fn try_login(&mut self) -> Result<()> {
        self.recovering = true;
        let r = self.call(
            Op::GetFolder,
            "",
            r#"<m:FolderShape><t:BaseShape>IdOnly</t:BaseShape></m:FolderShape><m:FolderIds><t:DistinguishedFolderId Id="inbox"/></m:FolderIds>"#,
        );
        self.recovering = false;
        r.map(|_| ())
    }

    pub fn probe(&mut self) -> Result<(u32, bool)> {
        let e = &mut self.easy;
        e.reset();
        e.url(&self.cfg.url)?;
        if let Ok(v) = std::env::var("EWSBRIDGE_CONNECT_TO") {
            let mut l = List::new();
            l.append(&v)?;
            e.connect_to(l)?;
        }
        e.connect_timeout(Duration::from_secs(20))?;
        e.timeout(Duration::from_secs(40))?;
        e.post(true)?;
        e.post_fields_copy(b"")?;
        let mut ntlm = false;
        {
            let mut t = e.transfer();
            t.write_function(|d| Ok(d.len()))?;
            t.header_function(|h| {
                let h = String::from_utf8_lossy(h).to_ascii_lowercase();
                ntlm |= h
                    .strip_prefix("www-authenticate:")
                    .is_some_and(|v| v.trim().starts_with("ntlm"));
                true
            })?;
            t.perform()?;
        }
        Ok((self.easy.response_code()?, ntlm))
    }

    pub fn folders(&mut self) -> Result<Vec<Folder>> {
        const ROLES: [(&str, &str); 5] = [
            ("inbox", "INBOX"),
            ("sentitems", "\\Sent"),
            ("drafts", "\\Drafts"),
            ("deleteditems", "\\Trash"),
            ("junkemail", "\\Junk"),
        ];
        let ids: String = ROLES
            .iter()
            .map(|(d, _)| format!(r#"<t:DistinguishedFolderId Id="{d}"/>"#))
            .collect();
        let x = self.call(Op::GetFolder, "", &format!(
            "<m:FolderShape><t:BaseShape>IdOnly</t:BaseShape></m:FolderShape><m:FolderIds>{ids}</m:FolderIds>"))?;
        let doc = Document::parse(&x)?;
        check(&doc)?;
        let msgs: Vec<_> = doc
            .descendants()
            .filter(|n| n.tag_name().name() == "GetFolderResponseMessage")
            .collect();
        let mut roles = Vec::new();
        for (m, (_, r)) in msgs.iter().zip(ROLES) {
            if let Some(f) = m.descendants().find(|n| n.tag_name().name() == "FolderId") {
                roles.push((f.attribute("Id").unwrap_or("").to_string(), r));
            }
        }
        let x = self.call(Op::FindFolder, r#" Traversal="Deep""#,
            r#"<m:FolderShape><t:BaseShape>Default</t:BaseShape><t:AdditionalProperties><t:FieldURI FieldURI="folder:FolderClass"/><t:FieldURI FieldURI="folder:ParentFolderId"/></t:AdditionalProperties></m:FolderShape><m:ParentFolderIds><t:DistinguishedFolderId Id="msgfolderroot"/></m:ParentFolderIds>"#)?;
        let doc = Document::parse(&x)?;
        check(&doc)?;
        let mut v = Vec::new();
        for n in doc.descendants().filter(|n| n.tag_name().name() == "Folder") {
            let class = text(n, "FolderClass");
            let id = attr_id(n, "FolderId");
            let role = roles.iter().find(|r| r.0 == id).map(|r| r.1);
            if role.is_none() && class != "IPF.Note" {
                continue;
            }
            v.push(Folder {
                id,
                parent: attr_id(n, "ParentFolderId"),
                name: text(n, "DisplayName"),
                role,
            });
        }
        Ok(v)
    }

    pub fn sync(&mut self, folder: &str, state: &str) -> Result<(String, Vec<Change>, bool)> {
        let st = if state.is_empty() {
            String::new()
        } else {
            format!("<m:SyncState>{}</m:SyncState>", esc(state))
        };
        let x = self.call(Op::SyncFolderItems, "", &format!(
            r#"<m:ItemShape><t:BaseShape>IdOnly</t:BaseShape><t:AdditionalProperties><t:FieldURI FieldURI="item:DateTimeReceived"/><t:FieldURI FieldURI="item:Size"/><t:FieldURI FieldURI="message:IsRead"/><t:FieldURI FieldURI="item:IsDraft"/><t:FieldURI FieldURI="item:Categories"/><t:ExtendedFieldURI PropertyTag="0x1090" PropertyType="Integer"/><t:ExtendedFieldURI PropertyTag="0x1081" PropertyType="Integer"/></t:AdditionalProperties></m:ItemShape><m:SyncFolderId><t:FolderId Id="{}"/></m:SyncFolderId>{st}<m:MaxChangesReturned>512</m:MaxChangesReturned>"#, esc(folder)))?;
        let doc = Document::parse(&x)?;
        check(&doc)?;
        let m = doc
            .descendants()
            .find(|n| n.tag_name().name() == "SyncFolderItemsResponseMessage")
            .ok_or_else(|| anyhow!("empty SyncFolderItems response"))?;
        if code(m) != "NoError" {
            bail!("SyncFolderItems: {}", code(m))
        }
        let mut ch = Vec::new();
        if let Some(c) = local(m, "Changes") {
            for n in c.children().filter(|n| n.is_element()) {
                match n.tag_name().name() {
                    "Create" | "Update" => {
                        let Some(i) = n.children().find(|c| c.is_element()) else {
                            continue;
                        };
                        let ext = |tag: &str| {
                            i.children()
                                .filter(|c| c.tag_name().name() == "ExtendedProperty")
                                .find(|c| {
                                    local(*c, "ExtendedFieldURI").and_then(|u| u.attribute("PropertyTag"))
                                        == Some(tag)
                                })
                                .map(|c| text(c, "Value"))
                                .unwrap_or_default()
                        };
                        ch.push(Change::Upsert {
                            id: attr_id(i, "ItemId"),
                            received: text(i, "DateTimeReceived"),
                            read: text(i, "IsRead") != "false",
                            size: text(i, "Size").parse().unwrap_or(0),
                            flagged: ext("0x1090") == "2",
                            answered: matches!(ext("0x1081").as_str(), "102" | "103"),
                            forwarded: ext("0x1081") == "104",
                            draft: text(i, "IsDraft") == "true",
                            keywords: categories(i)
                                .into_iter()
                                .filter(|c| crate::proto::is_keyword(c))
                                .collect::<Vec<_>>()
                                .join(" "),
                        });
                    }
                    "ReadFlagChange" => ch.push(Change::Read {
                        id: attr_id(n, "ItemId"),
                        read: text(n, "IsRead") == "true",
                    }),
                    "Delete" => ch.push(Change::Delete {
                        id: attr_id(n, "ItemId"),
                    }),
                    _ => {}
                }
            }
        }
        Ok((
            text(m, "SyncState"),
            ch,
            text(m, "IncludesLastItemInRange") == "true",
        ))
    }

    fn items(&mut self, ids: &[String], shape: &str) -> Result<String> {
        let l: String = ids
            .iter()
            .map(|i| format!(r#"<t:ItemId Id="{}"/>"#, esc(i)))
            .collect();
        self.call(
            Op::GetItem,
            "",
            &format!("<m:ItemShape>{shape}</m:ItemShape><m:ItemIds>{l}</m:ItemIds>"),
        )
    }

    pub fn calendars(&mut self) -> Result<Vec<Calendar>> {
        let x = self.call(Op::GetFolder, "", r#"<m:FolderShape><t:BaseShape>IdOnly</t:BaseShape></m:FolderShape><m:FolderIds><t:DistinguishedFolderId Id="msgfolderroot"/><t:DistinguishedFolderId Id="deleteditems"/></m:FolderIds>"#)?;
        let ids = Self::all(&x, Op::GetFolder, 2)?;
        // 0x670A changes with the contents, 0x670B counts deletions.
        let x = self.call(Op::FindFolder, r#" Traversal="Deep""#,
            r#"<m:FolderShape><t:BaseShape>IdOnly</t:BaseShape><t:AdditionalProperties><t:FieldURI FieldURI="folder:DisplayName"/><t:FieldURI FieldURI="folder:TotalCount"/><t:FieldURI FieldURI="folder:ParentFolderId"/><t:ExtendedFieldURI PropertyTag="0x670A" PropertyType="SystemTime"/><t:ExtendedFieldURI PropertyTag="0x670B" PropertyType="Integer"/></t:AdditionalProperties></m:FolderShape><m:ParentFolderIds><t:DistinguishedFolderId Id="msgfolderroot"/></m:ParentFolderIds>"#)?;
        let doc = Document::parse(&x)?;
        check(&doc)?;
        Self::succeeded(&doc, Op::FindFolder)?;
        let all: Vec<_> = doc
            .descendants()
            .filter(|n| local(*n, "ParentFolderId").is_some())
            .map(|n| (attr_id(n, "FolderId"), attr_id(n, "ParentFolderId"), n))
            .collect();
        let deleted = |p: &str| {
            let mut parent = p;
            for _ in 0..all.len() {
                if parent == ids[1] {
                    return true;
                }
                match all.iter().find(|f| f.0 == parent) {
                    Some(f) => parent = &f.1,
                    None => return false,
                }
            }
            false
        };
        Ok(all
            .iter()
            .filter(|(_, p, n)| n.tag_name().name() == "CalendarFolder" && !deleted(p))
            .map(|(id, _, n)| {
                let ext: Vec<_> = n
                    .children()
                    .filter(|c| c.tag_name().name() == "ExtendedProperty")
                    .map(|c| text(c, "Value"))
                    .collect();
                // Without the change time there is no safe way to tell that nothing changed.
                let fallback = if ext.iter().any(|v| v.contains('T')) {
                    String::new()
                } else {
                    format!("{:?}", std::time::SystemTime::now())
                };
                Calendar {
                    id: id.clone(),
                    name: text(*n, "DisplayName"),
                    version: format!("{} {} {fallback}", text(*n, "TotalCount"), ext.join(" ")),
                }
            })
            .collect())
    }

    fn succeeded(doc: &Document, op: Op) -> Result<()> {
        let tag = format!("{op:?}ResponseMessage");
        let m = doc
            .descendants()
            .find(|n| n.tag_name().name() == tag)
            .ok_or_else(|| anyhow!("empty {op:?} response"))?;
        if code(m) != "NoError" {
            bail!("{op:?}: {}", code(m))
        }
        Ok(())
    }

    /// Id and change key of every event and occurrence in the range, or an error: never part of them.
    pub fn calendar_view(&mut self, folder: &str, from: i64, to: i64) -> Result<Vec<(String, String)>> {
        let (mut v, mut seen) = (Vec::new(), std::collections::HashSet::new());
        let mut stack = vec![(from, to)];
        while let Some((a, b)) = stack.pop() {
            if b - a > VIEW_DAYS * 86400 {
                stack.push((a + VIEW_DAYS * 86400, b));
                stack.push((a, a + VIEW_DAYS * 86400));
                continue;
            }
            let x = self.call(Op::FindItem, r#" Traversal="Shallow""#, &format!(
                r#"<m:ItemShape><t:BaseShape>IdOnly</t:BaseShape></m:ItemShape><m:CalendarView MaxEntriesReturned="1000" StartDate="{}" EndDate="{}"/><m:ParentFolderIds><t:FolderId Id="{}"/></m:ParentFolderIds>"#,
                crate::ics::iso(a), crate::ics::iso(b), esc(folder)))?;
            let doc = Document::parse(&x)?;
            check(&doc)?;
            Self::succeeded(&doc, Op::FindItem)?;
            let last = doc
                .descendants()
                .find_map(|n| n.attribute("IncludesLastItemInRange"));
            if last != Some("true") {
                if b - a < 60 {
                    bail!("too many events at one time")
                }
                let m = a + (b - a) / 2;
                stack.push((m, b));
                stack.push((a, m));
                continue;
            }
            for i in doc
                .descendants()
                .filter(|n| n.tag_name().name() == "CalendarItem")
            {
                let Some(n) = local(i, "ItemId") else { continue };
                let id = n.attribute("Id").unwrap_or("").to_string();
                if seen.insert(id.clone()) {
                    v.push((id, n.attribute("ChangeKey").unwrap_or("").to_string()));
                }
            }
        }
        Ok(v)
    }

    pub fn appointments(&mut self, ids: &[String]) -> Result<Vec<Appointment>> {
        let fields: String = [
            "item:Subject",
            "item:Sensitivity",
            "item:LastModifiedTime",
            "item:ReminderIsSet",
            "item:ReminderMinutesBeforeStart",
            "item:Body",
            "calendar:UID",
            "calendar:Start",
            "calendar:End",
            "calendar:OriginalStart",
            "calendar:RecurrenceId",
            "calendar:IsAllDayEvent",
            "calendar:LegacyFreeBusyStatus",
            "calendar:Location",
            "calendar:IsCancelled",
            "calendar:CalendarItemType",
            "calendar:MyResponseType",
            "calendar:Organizer",
            "calendar:RequiredAttendees",
            "calendar:OptionalAttendees",
        ]
        .iter()
        .map(|f| format!(r#"<t:FieldURI FieldURI="{f}"/>"#))
        .collect();
        let x = self.items(ids, &format!("<t:BaseShape>IdOnly</t:BaseShape><t:BodyType>Text</t:BodyType><t:AdditionalProperties>{fields}</t:AdditionalProperties>"))?;
        let doc = Document::parse(&x)?;
        check(&doc)?;
        let mut v = Vec::new();
        let responses: Vec<_> = doc
            .descendants()
            .filter(|n| n.tag_name().name() == "GetItemResponseMessage")
            .collect();
        if responses.len() != ids.len() {
            bail!(
                "GetItem: expected {} responses, got {}",
                ids.len(),
                responses.len()
            )
        }
        for m in responses {
            match code(m).as_str() {
                "NoError" => {}
                "ErrorItemNotFound"
                | "ErrorInvalidIdMalformed"
                | "ErrorInvalidId"
                | "ErrorCalendarOccurrenceIsDeletedFromRecurrence"
                | "ErrorCalendarOccurrenceIndexIsOutOfRecurrenceRange" => continue,
                c => bail!("GetItem: {c}"),
            }
            let Some(i) = local(m, "Items").and_then(|n| local(n, "CalendarItem")) else {
                continue;
            };
            let time = |k: &str| crate::ics::parse_utc(&text(i, k));
            let person = |n: Node| Attendee {
                name: local(n, "Mailbox").map(|b| text(b, "Name")).unwrap_or_default(),
                email: local(n, "Mailbox")
                    .map(|b| text(b, "EmailAddress"))
                    .unwrap_or_default(),
                response: text(n, "ResponseType"),
                required: n
                    .parent()
                    .is_some_and(|p| p.tag_name().name() == "RequiredAttendees"),
            };
            let start = time("Start").context("event without a start")?;
            v.push(Appointment {
                id: attr_id(i, "ItemId"),
                change_key: local(i, "ItemId")
                    .and_then(|n| n.attribute("ChangeKey"))
                    .unwrap_or("")
                    .to_string(),
                uid: text(i, "UID"),
                subject: text(i, "Subject"),
                location: text(i, "Location"),
                body: text(i, "Body"),
                start,
                end: time("End").context("event without an end")?,
                original: time("OriginalStart").or(time("RecurrenceId")).unwrap_or(start),
                modified: time("LastModifiedTime").unwrap_or(0),
                all_day: text(i, "IsAllDayEvent") == "true",
                cancelled: text(i, "IsCancelled") == "true",
                // An attendee of a single occurrence gets a lone item that shares the UID of the series.
                recurring: time("RecurrenceId").is_some()
                    || matches!(text(i, "CalendarItemType").as_str(), "Occurrence" | "Exception"),
                response: text(i, "MyResponseType"),
                show_as: text(i, "LegacyFreeBusyStatus"),
                sensitivity: text(i, "Sensitivity"),
                reminder: (text(i, "ReminderIsSet") == "true")
                    .then(|| text(i, "ReminderMinutesBeforeStart").parse().ok())
                    .flatten(),
                organizer: local(i, "Organizer").map(person).unwrap_or_default(),
                attendees: i
                    .descendants()
                    .filter(|n| n.tag_name().name() == "Attendee")
                    .map(person)
                    .collect(),
            });
        }
        Ok(v)
    }

    pub fn meta(&mut self, ids: &[String]) -> Result<Vec<Meta>> {
        let fields: String = [
            "item:Subject",
            "item:DateTimeSent",
            "message:From",
            "message:Sender",
            "message:ReplyTo",
            "message:ToRecipients",
            "message:CcRecipients",
            "message:InternetMessageId",
            "item:InReplyTo",
            "message:References",
        ]
        .iter()
        .map(|f| format!(r#"<t:FieldURI FieldURI="{f}"/>"#))
        .collect();
        let x = self.items(ids, &format!(r#"<t:BaseShape>IdOnly</t:BaseShape><t:AdditionalProperties>{fields}<t:ExtendedFieldURI PropertyTag="0x007D" PropertyType="String"/></t:AdditionalProperties>"#))?;
        let doc = Document::parse(&x)?;
        check(&doc)?;
        let mut v = Vec::new();
        for m in doc
            .descendants()
            .filter(|n| n.tag_name().name() == "GetItemResponseMessage")
        {
            if code(m) != "NoError" {
                if code(m) == "ErrorItemNotFound" {
                    continue;
                }
                bail!("GetItem: {}", code(m));
            }
            let Some(i) = local(m, "Items").and_then(|n| n.children().find(|c| c.is_element())) else {
                continue;
            };
            let addrs = |name: &str| -> Vec<Addr> {
                local(i, name)
                    .map(|n| {
                        n.children()
                            .filter(|c| c.tag_name().name() == "Mailbox")
                            .map(|b| {
                                let e = text(b, "EmailAddress");
                                Addr {
                                    name: text(b, "Name"),
                                    email: if e.contains('@') { e } else { String::new() },
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            };
            v.push(Meta {
                id: attr_id(i, "ItemId"),
                subject: text(i, "Subject"),
                sent: text(i, "DateTimeSent"),
                from: addrs("From"),
                sender: addrs("Sender"),
                reply_to: addrs("ReplyTo"),
                to: addrs("ToRecipients"),
                cc: addrs("CcRecipients"),
                message_id: text(i, "InternetMessageId"),
                in_reply_to: text(i, "InReplyTo"),
                references: text(i, "References"),
                headers: local(i, "ExtendedProperty")
                    .map(|e| text(e, "Value"))
                    .unwrap_or_default(),
            });
        }
        Ok(v)
    }

    fn results(x: &str, op: Op) -> Result<Vec<std::result::Result<String, String>>> {
        let doc = Document::parse(x)?;
        check(&doc)?;
        let tag = format!("{op:?}ResponseMessage");
        Ok(doc
            .descendants()
            .filter(|n| n.tag_name().name() == tag)
            .map(|m| match code(m).as_str() {
                "NoError" => Ok(m
                    .descendants()
                    .find(|n| matches!(n.tag_name().name(), "ItemId" | "FolderId"))
                    .and_then(|n| n.attribute("Id"))
                    .unwrap_or("")
                    .to_string()),
                c => Err(c.to_string()),
            })
            .collect())
    }

    fn all(x: &str, op: Op, want: usize) -> Result<Vec<String>> {
        let r = Self::results(x, op)?;
        if r.len() != want {
            bail!("{op:?}: expected {want} responses, got {}", r.len())
        }
        r.into_iter()
            .collect::<std::result::Result<_, _>>()
            .map_err(|c| anyhow!("{op:?}: {c}"))
    }

    pub fn set_flag(&mut self, _g: &Grant, ids: &[String], flag: Flag, on: bool) -> Result<()> {
        let up = match flag {
            Flag::Seen => format!(
                r#"<t:SetItemField><t:FieldURI FieldURI="message:IsRead"/><t:Message><t:IsRead>{on}</t:IsRead></t:Message></t:SetItemField>"#
            ),
            Flag::Flagged => format!(
                r#"<t:SetItemField><t:FieldURI FieldURI="item:Flag"/><t:Message><t:Flag><t:FlagStatus>{}</t:FlagStatus></t:Flag></t:Message></t:SetItemField>"#,
                if on { "Flagged" } else { "NotFlagged" }
            ),
            Flag::Answered => {
                let u = r#"<t:ExtendedFieldURI PropertyTag="0x1081" PropertyType="Integer"/>"#;
                if on {
                    format!(
                        "<t:SetItemField>{u}<t:Message><t:ExtendedProperty>{u}<t:Value>102</t:Value></t:ExtendedProperty></t:Message></t:SetItemField>"
                    )
                } else {
                    format!("<t:DeleteItemField>{u}</t:DeleteItemField>")
                }
            }
        };
        for ch in ids.chunks(100) {
            let l: String = ch
                .iter()
                .map(|i| {
                    format!(
                        r#"<t:ItemChange><t:ItemId Id="{}"/><t:Updates>{up}</t:Updates></t:ItemChange>"#,
                        esc(i)
                    )
                })
                .collect();
            let x = self.call(Op::UpdateItem, r#" MessageDisposition="SaveOnly" ConflictResolution="AlwaysOverwrite" SuppressReadReceipts="true""#, &format!("<m:ItemChanges>{l}</m:ItemChanges>"))?;
            Self::all(&x, Op::UpdateItem, ch.len())?;
        }
        Ok(())
    }

    pub fn edit_keywords(
        &mut self,
        _g: &Grant,
        ids: &[String],
        edit: impl Fn(Vec<String>) -> Vec<String>,
    ) -> Result<()> {
        for ch in ids.chunks(50) {
            let x = self.items(ch, r#"<t:BaseShape>IdOnly</t:BaseShape><t:AdditionalProperties><t:FieldURI FieldURI="item:Categories"/></t:AdditionalProperties>"#)?;
            let doc = Document::parse(&x)?;
            check(&doc)?;
            let mut changes = String::new();
            let mut n = 0;
            for m in doc
                .descendants()
                .filter(|n| n.tag_name().name() == "GetItemResponseMessage")
            {
                if code(m) != "NoError" {
                    bail!("GetItem: {}", code(m))
                }
                let i = local(m, "Items")
                    .and_then(|n| n.children().find(|c| c.is_element()))
                    .context("GetItem: no item")?;
                let old = categories(i);
                let new = edit(old.clone());
                if new == old {
                    continue;
                }
                let field = r#"<t:FieldURI FieldURI="item:Categories"/>"#;
                let update = if new.is_empty() {
                    format!("<t:DeleteItemField>{field}</t:DeleteItemField>")
                } else {
                    let l: String = new
                        .iter()
                        .map(|c| format!("<t:String>{}</t:String>", esc(c)))
                        .collect();
                    format!(
                        "<t:SetItemField>{field}<t:Message><t:Categories>{l}</t:Categories></t:Message></t:SetItemField>"
                    )
                };
                changes += &format!(
                    r#"<t:ItemChange><t:ItemId Id="{}"/><t:Updates>{update}</t:Updates></t:ItemChange>"#,
                    esc(&attr_id(i, "ItemId"))
                );
                n += 1;
            }
            if n > 0 {
                let x = self.call(Op::UpdateItem, r#" MessageDisposition="SaveOnly" ConflictResolution="AlwaysOverwrite" SuppressReadReceipts="true""#, &format!("<m:ItemChanges>{changes}</m:ItemChanges>"))?;
                Self::all(&x, Op::UpdateItem, n)?;
            }
        }
        Ok(())
    }

    pub fn rename_folder(&mut self, _old: &Grant, _new: &Grant, id: &str, name: &str) -> Result<()> {
        let x = self.call(Op::UpdateFolder, "", &format!(r#"<m:FolderChanges><t:FolderChange><t:FolderId Id="{}"/><t:Updates><t:SetFolderField><t:FieldURI FieldURI="folder:DisplayName"/><t:Folder><t:DisplayName>{}</t:DisplayName></t:Folder></t:SetFolderField></t:Updates></t:FolderChange></m:FolderChanges>"#, esc(id), esc(name)))?;
        Self::all(&x, Op::UpdateFolder, 1).map(|_| ())
    }

    pub fn move_folder(&mut self, _old: &Grant, _new: &Grant, id: &str, to: &str) -> Result<()> {
        let x = self.call(Op::MoveFolder, "", &format!(r#"<m:ToFolderId><t:FolderId Id="{}"/></m:ToFolderId><m:FolderIds><t:FolderId Id="{}"/></m:FolderIds>"#, esc(to), esc(id)))?;
        Self::all(&x, Op::MoveFolder, 1).map(|_| ())
    }

    pub fn transfer(
        &mut self,
        _src: &Grant,
        _dst: &Grant,
        ids: &[String],
        to: &str,
        mv: bool,
    ) -> Result<Vec<String>> {
        let op = if mv { Op::MoveItem } else { Op::CopyItem };
        let mut v = Vec::new();
        for ch in ids.chunks(100) {
            let l: String = ch
                .iter()
                .map(|i| format!(r#"<t:ItemId Id="{}"/>"#, esc(i)))
                .collect();
            let x = self.call(
                op,
                "",
                &format!(
                    r#"<m:ToFolderId><t:FolderId Id="{}"/></m:ToFolderId><m:ItemIds>{l}</m:ItemIds>"#,
                    esc(to)
                ),
            )?;
            v.extend(Self::all(&x, op, ch.len())?);
        }
        Ok(v)
    }

    pub fn delete(&mut self, _g: &Grant, ids: &[String]) -> Result<()> {
        for ch in ids.chunks(100) {
            let l: String = ch
                .iter()
                .map(|i| format!(r#"<t:ItemId Id="{}"/>"#, esc(i)))
                .collect();
            let x = self.call(Op::DeleteItem, r#" DeleteType="SoftDelete" SendMeetingCancellations="SendToNone" AffectedTaskOccurrences="SpecifiedOccurrenceOnly" SuppressReadReceipts="true""#, &format!("<m:ItemIds>{l}</m:ItemIds>"))?;
            Self::all(&x, Op::DeleteItem, ch.len())?;
        }
        Ok(())
    }

    pub fn save(&mut self, _g: &Grant, folder: &str, mime: &[u8], seen: bool) -> Result<String> {
        use base64::Engine;
        let b = base64::engine::general_purpose::STANDARD.encode(mime);
        let x = self.call(Op::CreateItem, r#" MessageDisposition="SaveOnly""#, &format!(r#"<m:SavedItemFolderId><t:FolderId Id="{}"/></m:SavedItemFolderId><m:Items><t:Message><t:MimeContent CharacterSet="UTF-8">{b}</t:MimeContent><t:ExtendedProperty><t:ExtendedFieldURI PropertyTag="0x0E07" PropertyType="Integer"/><t:Value>{}</t:Value></t:ExtendedProperty></t:Message></m:Items>"#, esc(folder), seen as u8))?;
        Ok(Self::all(&x, Op::CreateItem, 1)?.remove(0))
    }

    pub fn send(&mut self, _g: &SendGrant, mime: &[u8]) -> std::result::Result<(), SendError> {
        use base64::Engine;
        if self.cfg.lock_file.exists() {
            return Err(SendError::Rejected(anyhow!("login is blocked")));
        }
        let b = base64::engine::general_purpose::STANDARD.encode(mime);
        let body = format!(
            r#"<m:SavedItemFolderId><t:DistinguishedFolderId Id="sentitems"/></m:SavedItemFolderId><m:Items><t:Message><t:MimeContent CharacterSet="UTF-8">{b}</t:MimeContent></t:Message></m:Items>"#
        );
        let x = match self.call(Op::CreateItem, r#" MessageDisposition="SendAndSaveCopy""#, &body) {
            Ok(x) => x,
            Err(e) => {
                return Err(if is_early(&e) {
                    SendError::NotSent(e)
                } else if self.cfg.lock_file.exists() {
                    SendError::Rejected(e)
                } else {
                    SendError::Unknown(e)
                });
            }
        };
        let doc = Document::parse(&x).map_err(|e| SendError::Unknown(e.into()))?;
        if let Err(e) = check(&doc) {
            return Err(SendError::Rejected(e));
        }
        match Self::results(&x, Op::CreateItem)
            .map_err(SendError::Unknown)?
            .as_slice()
        {
            [Ok(_)] => Ok(()),
            [Err(c)] if c.contains("Timeout") || c.contains("Internal") => {
                Err(SendError::Unknown(anyhow!("{c}")))
            }
            [Err(c)] => Err(SendError::Rejected(anyhow!("{c}"))),
            _ => Err(SendError::Unknown(anyhow!("unexpected response"))),
        }
    }

    pub fn find_body(&mut self, folder: &str, text: &str) -> Result<Vec<String>> {
        let (mut out, mut offset) = (Vec::new(), 0);
        loop {
            let x = self.call(
                Op::FindItem,
                r#" Traversal="Shallow""#,
                &format!(
                    r#"<m:ItemShape><t:BaseShape>IdOnly</t:BaseShape></m:ItemShape><m:IndexedPageItemView MaxEntriesReturned="1000" Offset="{offset}" BasePoint="Beginning"/><m:Restriction><t:Contains ContainmentMode="Substring" ContainmentComparison="IgnoreCase"><t:FieldURI FieldURI="item:Body"/><t:Constant Value="{}"/></t:Contains></m:Restriction><m:ParentFolderIds><t:FolderId Id="{}"/></m:ParentFolderIds>"#,
                    esc(text),
                    esc(folder)
                ),
            )?;
            let doc = Document::parse(&x)?;
            check(&doc)?;
            let m = doc
                .descendants()
                .find(|n| n.tag_name().name() == "FindItemResponseMessage")
                .ok_or_else(|| anyhow!("empty FindItem response"))?;
            if code(m) != "NoError" {
                bail!("FindItem: {}", code(m))
            }
            let before = out.len();
            out.extend(
                m.descendants()
                    .filter(|n| n.tag_name().name() == "ItemId")
                    .filter_map(|n| n.attribute("Id").map(String::from)),
            );
            let root = local(m, "RootFolder").ok_or_else(|| anyhow!("no RootFolder"))?;
            if root.attribute("IncludesLastItemInRange") != Some("false") {
                return Ok(out);
            }
            if out.len() == before {
                bail!("FindItem makes no progress")
            }
            offset = out.len();
        }
    }

    pub fn create_folder(&mut self, _g: &Grant, parent: Option<&str>, name: &str) -> Result<()> {
        let p = parent.map_or(
            r#"<t:DistinguishedFolderId Id="msgfolderroot"/>"#.to_string(),
            |i| format!(r#"<t:FolderId Id="{}"/>"#, esc(i)),
        );
        let x = self.call(Op::CreateFolder, "", &format!("<m:ParentFolderId>{p}</m:ParentFolderId><m:Folders><t:Folder><t:FolderClass>IPF.Note</t:FolderClass><t:DisplayName>{}</t:DisplayName></t:Folder></m:Folders>", esc(name)))?;
        Self::all(&x, Op::CreateFolder, 1).map(|_| ())
    }

    pub fn mime(&mut self, id: &str, out: &mut impl Write) -> Result<()> {
        let raw = self.call_raw(Op::GetItem, "", &format!(r#"<m:ItemShape><t:BaseShape>IdOnly</t:BaseShape><t:IncludeMimeContent>true</t:IncludeMimeContent></m:ItemShape><m:ItemIds><t:ItemId Id="{}"/></m:ItemIds>"#, esc(id)))?;
        match mime_range(&raw) {
            Some(r) => decode_base64(&raw[r], out),
            None => {
                let x = sanitize(&String::from_utf8_lossy(&raw));
                let doc = Document::parse(&x)?;
                check(&doc)?;
                let c = doc
                    .descendants()
                    .find(|n| n.tag_name().name() == "ResponseCode")
                    .and_then(|n| n.text())
                    .unwrap_or("no MimeContent");
                bail!("GetItem: {c}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sanitize_drops_invalid_refs() {
        assert_eq!(sanitize("a&#x1F;b&#xA;c&amp;&#65;"), "ab&#xA;c&amp;&#65;");
        assert_eq!(sanitize("ğ&#ğüşiöç"), "ğ&amp;#ğüşiöç");
    }
    #[test]
    fn mime_stream() {
        use base64::Engine;
        for len in [0usize, 1, 2, 3, 49151, 49152, 49153, 200_000] {
            let d: Vec<u8> = (0..len).map(|i| (i * 7 % 251) as u8).collect();
            let mut b = base64::engine::general_purpose::STANDARD.encode(&d);
            if len > 10 {
                b.insert_str(5, "\r\n")
            }
            let x = format!(
                r#"<m:R ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><t:MimeContent CharacterSet="UTF-8">{b}</t:MimeContent></m:R>"#
            );
            let mut o = Vec::new();
            decode_base64(&x.as_bytes()[mime_range(x.as_bytes()).unwrap()], &mut o).unwrap();
            assert_eq!(o, d);
        }
        assert!(mime_range(br#"<m:R ResponseClass="Error"><t:MimeContent>QQ==</t:MimeContent>"#).is_none());
        assert!(mime_range(br#"<m:R ResponseClass="Success"><t:MimeContent>QUFB"#).is_none());
        assert!(mime_range(br#"<m:R ResponseClass="Success"><t:MimeContent/>"#).is_none());
        assert!(decode_base64(b"QUF", &mut Vec::new()).is_err());
    }
    #[test]
    fn ntlm_is_compiled_in() {
        assert!(curl::Version::get().feature_ntlm());
    }
    #[test]
    fn grant() {
        let l = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(Grant::check(&[], "INBOX").is_err());
        assert!(Grant::check(&l(&["", " "]), "").is_err());
        assert!(Grant::check(&l(&["a", "b"]), "a/b").is_err());
        assert!(Grant::check(&l(&["a", "b, c"]), "b, c").is_ok());
        assert!(Grant::check(&l(&["*"]), "INBOX").is_ok());
    }
    #[test]
    fn one_send_path_and_no_hard_delete() {
        let src = include_str!("ews.rs").split("#[cfg(test)]").next().unwrap();
        assert_eq!(src.matches("SendAndSaveCopy").count(), 1);
        for w in [
            "SendItem",
            "SendOnly",
            "HardDelete",
            "MarkAllItemsAsRead",
            "EmptyFolder",
            "DeleteFolder",
        ] {
            assert!(!src.contains(w), "{w}");
        }
    }
}

#[cfg(test)]
mod send_tests {
    use super::*;
    #[test]
    fn sending_is_opt_in() {
        assert!(SendGrant::check(false).is_err());
        assert!(SendGrant::check(true).is_ok());
    }
}
