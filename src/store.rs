use crate::ews::{Change, Ews, Folder, Meta};
use crate::log;
use crate::proto;
use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Mutex,
};

static SYNC: Mutex<()> = Mutex::new(());

pub struct Store {
    db: Connection,
}

#[derive(Clone)]
pub struct Row {
    pub uid: u32,
    pub item: String,
    pub received: String,
    pub size: u64,
    pub flags: String,
}

#[derive(Clone)]
pub struct Cached {
    pub envelope: String,
    pub headers: String,
}

pub struct Lock(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);
pub fn lock() -> Lock {
    Lock(SYNC.lock().unwrap_or_else(|e| e.into_inner()))
}

fn order(up: &mut [Change], last: &[String]) {
    let pos: HashMap<&str, usize> = last
        .iter()
        .enumerate()
        .map(|(i, s)| (s.as_str(), i + 1))
        .collect();
    up.sort_by_cached_key(|c| match c {
        Change::Upsert { id, received, .. } => match pos.get(id.as_str()) {
            Some(p) => (*p, String::new()),
            None => (0, received.clone()),
        },
        _ => (0, String::new()),
    });
}

pub fn paths(fs: &[Folder]) -> Vec<String> {
    let by: HashMap<_, _> = fs.iter().map(|f| (f.id.as_str(), f)).collect();
    fs.iter()
        .map(|f| {
            let mut parts = vec![];
            let mut cur = Some(f);
            while let Some(c) = cur.filter(|_| parts.len() < 300) {
                parts.push(if c.role == Some("INBOX") {
                    "INBOX".into()
                } else {
                    c.name.replace('/', "_")
                });
                cur = by.get(c.parent.as_str()).copied();
            }
            parts.reverse();
            parts.join("/")
        })
        .collect()
}

impl Store {
    pub fn open(p: &Path) -> Result<Self> {
        static OPEN: Mutex<()> = Mutex::new(());
        let _g = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        let mut db = Connection::open(p)?;
        db.busy_timeout(std::time::Duration::from_secs(30))?;
        db.execute_batch("PRAGMA journal_mode=WAL;
            CREATE TABLE IF NOT EXISTS folder(n INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT UNIQUE, path TEXT, role TEXT,
                state TEXT NOT NULL DEFAULT '', uidnext INTEGER NOT NULL DEFAULT 1, validity INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS msg(folder INTEGER, uid INTEGER, item TEXT, received TEXT, size INTEGER,
                read INTEGER, flagged INTEGER, answered INTEGER, envelope TEXT, headers TEXT, PRIMARY KEY(folder, uid)) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS intent(key TEXT PRIMARY KEY, uidnext INTEGER NOT NULL, time INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS outbox(key TEXT PRIMARY KEY, state TEXT NOT NULL, time INTEGER NOT NULL);
            CREATE UNIQUE INDEX IF NOT EXISTS msg_item ON msg(folder, item);")?;
        if db.prepare("SELECT deleted FROM msg LIMIT 0").is_err() {
            db.execute_batch("ALTER TABLE msg ADD COLUMN deleted INTEGER NOT NULL DEFAULT 0")?
        }
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.prepare("SELECT keywords FROM msg LIMIT 0").is_err() {
            // Forgetting the sync state makes the next sync fill the new columns. UIDs are kept.
            tx.execute_batch(
                "ALTER TABLE msg ADD COLUMN keywords TEXT NOT NULL DEFAULT '';
                ALTER TABLE msg ADD COLUMN forwarded INTEGER NOT NULL DEFAULT 0;
                ALTER TABLE msg ADD COLUMN draft INTEGER NOT NULL DEFAULT 0;
                ALTER TABLE msg ADD COLUMN body TEXT;
                ALTER TABLE msg ADD COLUMN bodystructure TEXT;
                UPDATE folder SET state='';",
            )?
        }
        tx.commit()?;
        Ok(Self { db })
    }

    pub fn intent(&self, key: &str) -> Result<Option<u32>> {
        let old = i64::from(unix_secs()) - 3600;
        self.db.execute("DELETE FROM intent WHERE time < ?", [old])?;
        Ok(self
            .db
            .query_row("SELECT uidnext FROM intent WHERE key=?", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn set_intent(&self, key: &str, uidnext: u32) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO intent(key,uidnext,time) VALUES(?,?,?)",
            params![key, uidnext, unix_secs()],
        )?;
        Ok(())
    }

    pub fn clear_intent(&self, key: &str) {
        if let Err(e) = self.db.execute("DELETE FROM intent WHERE key=?", [key]) {
            log::warn("store", format_args!("intent: {e}"))
        }
    }

    pub fn sent_folder(&self) -> Result<Option<(i64, String)>> {
        Ok(self
            .db
            .query_row(
                "SELECT n,id FROM folder WHERE path IS NOT NULL AND role='\\Sent'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    pub fn outbox(&self, key: &str) -> Result<Option<String>> {
        let old = i64::from(unix_secs()) - 86400;
        self.db.execute("DELETE FROM outbox WHERE time < ?", [old])?;
        Ok(self
            .db
            .query_row("SELECT state FROM outbox WHERE key=?", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn set_outbox(&self, key: &str, state: &str) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO outbox(key,state,time) VALUES(?,?,?)",
            params![key, state, unix_secs()],
        )?;
        Ok(())
    }

    pub fn clear_outbox(&self, key: &str) -> Result<()> {
        self.db.execute("DELETE FROM outbox WHERE key=?", [key])?;
        Ok(())
    }

    pub fn set_folders(&mut self, fs: &[Folder]) -> Result<()> {
        let now = unix_secs();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("UPDATE folder SET path=NULL", [])?;
        for (f, path) in fs.iter().zip(paths(fs)) {
            tx.execute(
                "INSERT INTO folder(id,path,role,validity) VALUES(?1,?2,?3,?4)
                ON CONFLICT(id) DO UPDATE SET path=?2, role=?3",
                params![f.id, path, f.role, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn folders(&self) -> Result<Vec<(String, Option<String>)>> {
        let mut s = self
            .db
            .prepare("SELECT path, role FROM folder WHERE path IS NOT NULL ORDER BY n")?;
        Ok(s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?)
    }

    pub fn find(&self, path: &str) -> Result<Option<(i64, String, u32)>> {
        let p = if path.eq_ignore_ascii_case("inbox") {
            "INBOX"
        } else {
            path
        };
        Ok(self
            .db
            .query_row("SELECT n,id,validity FROM folder WHERE path=?", [p], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?)
    }

    pub fn uidnext(&self, n: i64) -> Result<u32> {
        Ok(self
            .db
            .query_row("SELECT uidnext FROM folder WHERE n=?", [n], |r| r.get(0))?)
    }

    pub fn sync(
        &mut self,
        ews: &mut Ews,
        n: i64,
        id: &str,
        tick: impl FnMut(usize) -> Result<()>,
    ) -> Result<()> {
        self.sync_locked(&lock(), ews, n, id, &[], tick)
    }

    pub fn sync_locked(
        &mut self,
        _l: &Lock,
        ews: &mut Ews,
        n: i64,
        id: &str,
        last_ids: &[String],
        mut tick: impl FnMut(usize) -> Result<()>,
    ) -> Result<()> {
        let mut state: String = self
            .db
            .query_row("SELECT state FROM folder WHERE n=?", [n], |r| r.get(0))?;
        let mut all = Vec::new();
        let mut full = state.is_empty();
        loop {
            let (s, mut c, last) = match ews.sync(id, &state) {
                Err(e) if !full && format!("{e:#}").contains("ErrorInvalidSyncStateData") => {
                    log::warn(
                        "store",
                        format_args!("sync state is no longer valid, listing the folder again"),
                    );
                    (state, full) = (String::new(), true);
                    all.clear();
                    continue;
                }
                r => r?,
            };
            let stuck = s == state && !last;
            state = s;
            all.append(&mut c);
            if last {
                break;
            }
            if stuck {
                bail!("SyncFolderItems makes no progress")
            }
            tick(all.len())?;
        }
        if full {
            let mut live: HashSet<&str> = HashSet::new();
            for c in &all {
                match c {
                    Change::Upsert { id, .. } => live.insert(id),
                    Change::Delete { id } => live.remove(id.as_str()),
                    Change::Read { .. } => false,
                };
            }
            let gone: Vec<String> = self
                .rows(n)?
                .into_iter()
                .map(|r| r.item)
                .filter(|i| !live.contains(i.as_str()))
                .collect();
            all.extend(gone.into_iter().map(|id| Change::Delete { id }));
        }
        self.apply(n, &state, all, last_ids)
    }

    fn apply(&mut self, n: i64, state: &str, all: Vec<Change>, last_ids: &[String]) -> Result<()> {
        let (mut up, other): (Vec<_>, Vec<_>) =
            all.into_iter().partition(|c| matches!(c, Change::Upsert { .. }));
        order(&mut up, last_ids);
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut next: u32 = tx.query_row("SELECT uidnext FROM folder WHERE n=?", [n], |r| r.get(0))?;
        for c in up.into_iter().chain(other) {
            match c {
                Change::Upsert {
                    id,
                    received,
                    read,
                    size,
                    flagged,
                    answered,
                    forwarded,
                    draft,
                    keywords,
                } => {
                    let k = tx.execute(
                        "UPDATE msg SET read=?3, flagged=?4, answered=?5, forwarded=?6, draft=?7, keywords=?8,
                            body=CASE WHEN ?7 THEN NULL ELSE body END,
                            bodystructure=CASE WHEN ?7 THEN NULL ELSE bodystructure END
                            WHERE folder=?1 AND item=?2",
                        params![n, id, read, flagged, answered, forwarded, draft, keywords],
                    )?;
                    if k == 0 {
                        tx.execute("INSERT INTO msg(folder,uid,item,received,size,read,flagged,answered,forwarded,draft,keywords) VALUES(?,?,?,?,?,?,?,?,?,?,?)",
                            params![n, next, id, received, i64::try_from(size)?, read, flagged, answered, forwarded, draft, keywords])?;
                        next += 1;
                    }
                }
                Change::Read { id, read } => {
                    tx.execute(
                        "UPDATE msg SET read=?3 WHERE folder=?1 AND item=?2",
                        params![n, id, read],
                    )?;
                }
                Change::Delete { id } => {
                    tx.execute("DELETE FROM msg WHERE folder=?1 AND item=?2", params![n, id])?;
                }
            }
        }
        tx.execute(
            "UPDATE folder SET state=?2, uidnext=?3 WHERE n=?1",
            params![n, state, next],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn rows(&self, n: i64) -> Result<Vec<Row>> {
        let mut s = self.db.prepare("SELECT uid,item,received,size,read,flagged,answered,deleted,draft,forwarded,keywords FROM msg WHERE folder=? ORDER BY uid")?;
        Ok(s.query_map([n], |r| {
            let mut f = Vec::new();
            if r.get::<_, bool>(4)? {
                f.push("\\Seen")
            }
            if r.get::<_, bool>(5)? {
                f.push("\\Flagged")
            }
            if r.get::<_, bool>(6)? {
                f.push("\\Answered")
            }
            if r.get::<_, bool>(7)? {
                f.push("\\Deleted")
            }
            if r.get::<_, bool>(8)? {
                f.push("\\Draft")
            }
            if r.get::<_, bool>(9)? {
                f.push("$Forwarded")
            }
            let keywords: String = r.get(10)?;
            f.extend(keywords.split_ascii_whitespace());
            Ok(Row {
                uid: r.get(0)?,
                item: r.get(1)?,
                received: r.get(2)?,
                size: r.get::<_, i64>(3)? as u64,
                flags: f.join(" "),
            })
        })?
        .collect::<Result<_, _>>()?)
    }

    pub fn structure(&self, n: i64, uid: u32) -> Result<Option<(String, String)>> {
        Ok(self
            .db
            .query_row(
                "SELECT body, bodystructure FROM msg WHERE folder=? AND uid=? AND body IS NOT NULL AND bodystructure IS NOT NULL",
                params![n, uid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    pub fn set_structure(&self, n: i64, uid: u32, s: &(String, String)) -> Result<()> {
        self.db.execute(
            "UPDATE msg SET body=?3, bodystructure=?4 WHERE folder=?1 AND uid=?2 AND draft=0",
            params![n, uid, s.0, s.1],
        )?;
        Ok(())
    }

    pub fn set_deleted(&self, n: i64, uid: u32, on: bool) -> Result<()> {
        self.db.execute(
            "UPDATE msg SET deleted=?3 WHERE folder=?1 AND uid=?2",
            params![n, uid, on],
        )?;
        Ok(())
    }

    pub fn uid_of(&self, n: i64, item: &str) -> Result<Option<u32>> {
        Ok(self
            .db
            .query_row(
                "SELECT uid FROM msg WHERE folder=? AND item=?",
                params![n, item],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn metas(&mut self, ews: &mut Ews, n: i64, rows: &[Row]) -> Result<HashMap<u32, Cached>> {
        let mut out = HashMap::new();
        let mut miss = Vec::new();
        {
            let mut s = self.db.prepare_cached(
                "SELECT envelope,headers FROM msg WHERE folder=? AND uid=? AND envelope IS NOT NULL",
            )?;
            for r in rows {
                match s
                    .query_row(params![n, r.uid], |q| {
                        Ok(Cached {
                            envelope: q.get(0)?,
                            headers: q.get(1)?,
                        })
                    })
                    .optional()?
                {
                    Some(c) => {
                        out.insert(r.uid, c);
                    }
                    None => miss.push(r),
                }
            }
        }
        for ch in miss.chunks(100) {
            let ids: Vec<String> = ch.iter().map(|r| r.item.clone()).collect();
            let by: HashMap<String, Meta> = ews.meta(&ids)?.into_iter().map(|m| (m.id.clone(), m)).collect();
            let tx = self
                .db
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            for r in ch {
                let Some(m) = by.get(&r.item) else { continue };
                let c = Cached {
                    envelope: proto::envelope(m),
                    headers: proto::headers(m),
                };
                tx.execute(
                    "UPDATE msg SET envelope=?3, headers=?4 WHERE folder=?1 AND uid=?2",
                    params![n, r.uid, c.envelope, c.headers],
                )?;
                out.insert(r.uid, c);
            }
            tx.commit()?;
        }
        Ok(out)
    }
}

fn unix_secs() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn up(id: &str, t: &str) -> Change {
        Change::Upsert {
            id: id.into(),
            received: t.into(),
            read: false,
            size: 0,
            flagged: false,
            answered: false,
            forwarded: false,
            draft: false,
            keywords: String::new(),
        }
    }
    fn ids(v: &[Change]) -> Vec<&str> {
        v.iter()
            .map(|c| match c {
                Change::Upsert { id, .. } => id.as_str(),
                _ => "",
            })
            .collect()
    }
    #[test]
    fn concurrent_first_open() {
        for round in 0..20 {
            let d = std::env::temp_dir().join(format!("ewsbridge-open-{}-{round}", std::process::id()));
            std::fs::create_dir(&d).unwrap();
            let p = d.join("t.db");
            let t: Vec<_> = (0..8)
                .map(|_| {
                    let p = p.clone();
                    std::thread::spawn(move || Store::open(&p).map(|_| ()))
                })
                .collect();
            let r: Vec<_> = t.into_iter().map(|t| t.join().unwrap()).collect();
            std::fs::remove_dir_all(&d).unwrap();
            for x in r {
                x.unwrap()
            }
        }
    }
    #[test]
    fn concurrent_writers() {
        let d = std::env::temp_dir().join(format!("ewsbridge-store-{}", std::process::id()));
        std::fs::create_dir(&d).unwrap();
        let p = d.join("t.db");
        let mut s = Store::open(&p).unwrap();
        let f = |id: &str| Folder {
            id: id.into(),
            parent: String::new(),
            name: id.into(),
            role: None,
        };
        s.set_folders(&[f("A"), f("B"), f("C"), f("D")]).unwrap();
        let t: Vec<_> = (1..=4i64)
            .map(|n| {
                let p = p.clone();
                std::thread::spawn(move || {
                    let mut s = Store::open(&p)?;
                    for i in 0..150 {
                        s.apply(n, &format!("s{i}"), vec![up(&format!("{n}-{i}"), "1")], &[])?
                    }
                    anyhow::Ok(s.rows(n)?.len())
                })
            })
            .collect();
        let r: Vec<_> = t.into_iter().map(|t| t.join().unwrap()).collect();
        std::fs::remove_dir_all(&d).unwrap();
        for x in r {
            assert_eq!(x.unwrap(), 150)
        }
    }
    #[test]
    fn moved_items_keep_request_order() {
        let mut v = vec![up("a", "1"), up("new2", "9"), up("b", "5"), up("new1", "8")];
        order(&mut v, &["b".into(), "a".into()]);
        assert_eq!(ids(&v), ["new1", "new2", "b", "a"]);
        order(&mut v, &[]);
        assert_eq!(ids(&v), ["a", "b", "new1", "new2"]);
    }
}
