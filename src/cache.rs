use std::{
    fs::File,
    io,
    path::Path,
    sync::Mutex,
    time::{Duration, SystemTime},
};

static PRUNE: Mutex<()> = Mutex::new(());

pub fn open(p: &Path) -> io::Result<File> {
    let f = File::open(p)?;
    let _ = f.set_modified(SystemTime::now());
    Ok(f)
}

pub fn prune(dir: &Path, limit: u64) -> io::Result<()> {
    let _g = PRUNE.lock().unwrap_or_else(|e| e.into_inner());
    let (mut v, mut total) = (Vec::new(), 0);
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let Ok(m) = e.metadata() else { continue };
        if !m.is_file() {
            continue;
        }
        let p = e.path();
        let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("").to_string();
        let t = m.modified()?;
        if ext == "eml" {
            total += m.len();
            v.push((t, m.len(), p));
        } else if ext.starts_with("tmp") && t.elapsed().unwrap_or_default() > Duration::from_secs(3600) {
            let _ = std::fs::remove_file(p);
        }
    }
    if total <= limit {
        return Ok(());
    }
    v.sort();
    for (_, n, p) in v {
        if total <= limit / 10 * 9 {
            break;
        }
        if std::fs::remove_file(p).is_ok() {
            total -= n
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    #[test]
    fn lru() {
        let d = std::env::temp_dir().join(format!("ewsbridge-test-{}", std::process::id()));
        std::fs::create_dir(&d).unwrap();
        let mk = |n: &str, age: u64| {
            std::fs::write(d.join(n), [7u8; 100]).unwrap();
            File::options()
                .write(true)
                .open(d.join(n))
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(age))
                .unwrap();
        };
        for (n, a) in [
            ("a.eml", 400),
            ("b.eml", 300),
            ("c.eml", 200),
            ("not.txt", 9000),
            ("x.tmp1", 9000),
            ("y.tmp1", 10),
        ] {
            mk(n, a)
        }
        prune(&d, 300).unwrap();
        assert!(d.join("a.eml").exists() && !d.join("x.tmp1").exists() && d.join("y.tmp1").exists());
        let mut held = open(&d.join("b.eml")).unwrap();
        prune(&d, 250).unwrap();
        let left: Vec<bool> = ["a.eml", "b.eml", "c.eml", "not.txt"]
            .iter()
            .map(|n| d.join(n).exists())
            .collect();
        assert_eq!(left, [false, true, true, true]);
        prune(&d, 0).unwrap();
        let mut b = Vec::new();
        held.read_to_end(&mut b).unwrap();
        assert_eq!(b.len(), 100);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
