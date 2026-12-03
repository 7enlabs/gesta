//! What shape should the scan cache have on disk?
//!
//! `status` reads 100,000 rows twice per run: `worktree_cache` through `load_cache`, and
//! `branch_tree` through `committed_tree`. Both land in a `HashMap` of owned `String`s, and on this
//! machine that is 24 ms and 25 ms of a 180 ms command. The question here is whether a flat file beats
//! SQLite for that read, and by how much, before any of it is rewritten.
//!
//! Three readers over the same 100,000 records:
//!
//! 1. SQLite: `SELECT path, mtime, size, hash`, one `String` per text column.
//! 2. Flat, owned: one `fs::read`, then a `String` per field, as the current code does.
//! 3. Flat, borrowed: one `fs::read` into a `String`, map keyed and valued by slices of it, which
//!    allocates nothing per record.
//!
//! Run: cargo run --release --example cache_shape

use std::collections::HashMap;
use std::time::Instant;

const N: usize = 100_000;

fn record(i: usize) -> (String, i64, i64, String) {
    (
        format!("src/module{:03}/sub{:02}/file{:05}.rs", i % 100, i % 20, i),
        1_700_000_000_000_000_000 + i as i64,
        (i * 37 % 4096) as i64,
        format!("{:064x}", i as u128 * 0x9e37_79b9_7f4a_7c15),
    )
}

fn sqlite_read(db: &std::path::Path) -> HashMap<String, (i64, i64, String)> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut out = HashMap::with_capacity(N);
    let mut stmt = conn
        .prepare("SELECT path, mtime, size, hash FROM c")
        .unwrap();
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .unwrap();
    for row in rows {
        let (p, m, s, h) = row.unwrap();
        out.insert(p, (m, s, h));
    }
    out
}

fn write_flat(records: &[(String, i64, i64, String)]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(N * 100);
    for (p, m, s, h) in records {
        buf.extend_from_slice(&(p.len() as u32).to_le_bytes());
        buf.extend_from_slice(p.as_bytes());
        // Hex, not raw bytes: the flat file then stays valid UTF-8, which is what lets the borrowed
        // reader slice it as `&str` and allocate nothing per record.
        buf.extend_from_slice(format!("{:016x}", *m as u64).as_bytes());
        buf.extend_from_slice(format!("{:016x}", *s as u64).as_bytes());
        buf.extend_from_slice(&(h.len() as u32).to_le_bytes());
        buf.extend_from_slice(h.as_bytes());
    }
    buf
}

fn flat_owned(bytes: &[u8]) -> HashMap<String, (i64, i64, String)> {
    let mut out = HashMap::with_capacity(N);
    let mut at = 0usize;
    for _ in 0..N {
        let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        at += 4;
        let p = String::from_utf8(bytes[at..at + len].to_vec()).unwrap();
        at += len;
        let m = u64::from_str_radix(std::str::from_utf8(&bytes[at..at + 16]).unwrap(), 16).unwrap()
            as i64;
        at += 16;
        let s = u64::from_str_radix(std::str::from_utf8(&bytes[at..at + 16]).unwrap(), 16).unwrap()
            as i64;
        at += 16;
        let hlen = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        at += 4;
        let h = String::from_utf8(bytes[at..at + hlen].to_vec()).unwrap();
        at += hlen;
        out.insert(p, (m, s, h));
    }
    out
}

fn flat_borrowed(text: &str) -> HashMap<&str, (i64, i64, &str)> {
    let bytes = text.as_bytes();
    let mut out = HashMap::with_capacity(N);
    let mut at = 0usize;
    for _ in 0..N {
        let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        at += 4;
        let p = &text[at..at + len];
        at += len;
        let m = i64::from_str_radix(&text[at..at + 16], 16).unwrap();
        at += 16;
        let s = i64::from_str_radix(&text[at..at + 16], 16).unwrap();
        at += 16;
        let hlen = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        at += 4;
        let h = &text[at..at + hlen];
        at += hlen;
        out.insert(p, (m, s, h));
    }
    out
}

fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    xs[xs.len() / 2]
}

fn main() {
    let dir = std::env::temp_dir().join(format!("gesta-cache-shape-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("c.db");
    let flat = dir.join("c.bin");

    let records: Vec<_> = (0..N).map(record).collect();
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE c (path TEXT PRIMARY KEY, mtime INTEGER, size INTEGER, hash TEXT)",
        )
        .unwrap();
        conn.execute_batch("BEGIN").unwrap();
        {
            let mut stmt = conn.prepare("INSERT INTO c VALUES (?1,?2,?3,?4)").unwrap();
            for (p, m, s, h) in &records {
                stmt.execute(rusqlite::params![p, m, s, h]).unwrap();
            }
        }
        conn.execute_batch("COMMIT").unwrap();
    }
    let blob = write_flat(&records);
    std::fs::write(&flat, &blob).unwrap();
    let text = String::from_utf8(blob).unwrap();

    let mut t_sqlite = Vec::new();
    let mut t_owned = Vec::new();
    let mut t_borrow = Vec::new();
    for _ in 0..7 {
        let t = Instant::now();
        let a = sqlite_read(&db);
        t_sqlite.push(t.elapsed().as_secs_f64() * 1000.0);

        let t = Instant::now();
        let b = flat_owned(text.as_bytes());
        t_owned.push(t.elapsed().as_secs_f64() * 1000.0);

        let t = Instant::now();
        let c = flat_borrowed(&text);
        t_borrow.push(t.elapsed().as_secs_f64() * 1000.0);

        assert_eq!(a.len(), b.len());
        assert_eq!(b.len(), c.len());
        assert_eq!(
            a["src/module000/sub00/file00000.rs"].2,
            c["src/module000/sub00/file00000.rs"].2
        );
    }
    println!("{N} records, median of 7 runs");
    println!("  sqlite rows into owned map   {:.1} ms", median(t_sqlite));
    println!("  flat file, owned map         {:.1} ms", median(t_owned));
    println!("  flat file, borrowed map      {:.1} ms", median(t_borrow));
    let _ = std::fs::remove_dir_all(&dir);
}
