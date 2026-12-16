//! The stat cache in one blob: every path, its stat and its hash, sorted, read with one copy.
//!
//! `load_cache` was **84 to 89 ms** of a 126 ms scan over 100,000 files, and almost none of that is
//! the query: it is 100,000 rows of column conversion (a `String` per path, a hex `String` per hash)
//! and 100,000 hash-map insertions for a map that is then read once per file in path order. The walk
//! is sorted by path before the join, so the map is the wrong shape: a cursor over a sorted buffer
//! answers the same question with one comparison per line and no allocation until a hit is used.
//!
//! The format is the tree pack's shape with the stat added: a header, a count, then per entry a
//! two-byte path length, the path, the modification time and size as little-endian `i64`, and the
//! hash as its sixty-four hexadecimal characters. Hex rather than thirty-two raw bytes because the
//! scan needs a `String` per cache hit either way, and copying sixty-four bytes beats decoding
//! thirty-two bytes and encoding them again.
//!
//! Entries must be strictly increasing by path. The reader seeks with a cursor that only moves
//! forward, so an out-of-order blob would silently stop matching half the tree instead of failing,
//! and the scan would answer "unchanged" for files it never compared. The whole blob is rejected as
//! a unit, and the caller falls back to the rows.

/// Header magic. The trailing digit is the format version.
const MAGIC: &[u8; 10] = b"gestaSTAT1";

/// Magic plus a little-endian `u32` count.
const HEADER: usize = MAGIC.len() + 4;

/// A hash is stored as its hexadecimal text, which is what every reader of this store already holds.
const HASH_LEN: usize = 64;

/// Fixed part of an entry after the path: two `i64` and the hash.
const TRAILER: usize = 16 + HASH_LEN;

/// The fewest rows worth a blob. Below this the row read is cheap and a second copy is not worth
/// explaining.
pub const MIN_ROWS: usize = 512;

/// One cache row, borrowed from the blob.
pub struct StatEntry<'a> {
    pub mtime: i64,
    pub size: i64,
    pub hash: &'a str,
}

/// A cache held in one buffer, with the byte offset of each entry and a forward cursor.
pub struct PackedStats {
    buf: Vec<u8>,
    offs: Vec<u32>,
    cursor: usize,
}

impl PackedStats {
    /// Encode rows that are already sorted by path and unique.
    pub fn encode(rows: &[(String, i64, i64, String)]) -> Vec<u8> {
        debug_assert!(
            rows.windows(2).all(|w| w[0].0 < w[1].0),
            "statpack input must be sorted and unique by path"
        );
        let mut out = Vec::with_capacity(HEADER + rows.len() * (2 + HASH_LEN + 16) + 16);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
        for (path, mtime, size, hash) in rows {
            let (Ok(pl), true) = (u16::try_from(path.len()), hash.len() == HASH_LEN) else {
                // A path or hash this format cannot hold: no blob, the rows answer.
                return Vec::new();
            };
            out.extend_from_slice(&pl.to_le_bytes());
            out.extend_from_slice(path.as_bytes());
            out.extend_from_slice(&mtime.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(hash.as_bytes());
        }
        out
    }

    /// Take ownership of a blob and index it, or `None` for anything this reader will not vouch
    /// for: a short buffer, the wrong magic, a count that cannot fit, a truncated entry, invalid
    /// UTF-8, or paths out of order.
    pub fn decode(buf: Vec<u8>) -> Option<PackedStats> {
        if buf.len() < HEADER || &buf[..MAGIC.len()] != MAGIC {
            return None;
        }
        let count = u32::from_le_bytes(buf[MAGIC.len()..HEADER].try_into().ok()?) as usize;
        // Every entry is at least two path bytes plus the trailer.
        if count > buf.len().saturating_sub(HEADER) / (2 + TRAILER) {
            return None;
        }
        let mut offs = Vec::with_capacity(count);
        let mut p = HEADER;
        let mut prev: Option<&str> = None;
        for _ in 0..count {
            if p + 2 > buf.len() {
                return None;
            }
            let pl = u16::from_le_bytes([buf[p], buf[p + 1]]) as usize;
            let body = p + 2;
            let end = body.checked_add(pl)?.checked_add(TRAILER)?;
            if end > buf.len() {
                return None;
            }
            let path = std::str::from_utf8(&buf[body..body + pl]).ok()?;
            std::str::from_utf8(&buf[body + pl + 16..end]).ok()?;
            if let Some(prev) = prev {
                if prev >= path {
                    return None;
                }
            }
            prev = Some(path);
            offs.push(p as u32);
            p = end;
        }
        if p != buf.len() {
            return None;
        }
        Some(PackedStats {
            buf,
            offs,
            cursor: 0,
        })
    }

    pub fn len(&self) -> usize {
        self.offs.len()
    }

    /// First index whose path is >= `path`. The blob is sorted, so an overlay lookup or a
    /// prefix range costs log(n) comparisons instead of a linear pass.
    pub fn lower_bound(&self, path: &str) -> usize {
        let mut lo = 0;
        let mut hi = self.offs.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.path_at(mid) < path {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// The entry for `path` by binary search. Unlike `seek`, this works in any order and
    /// leaves the cursor alone, which is what a small dirty-path lookup needs.
    pub fn get(&self, path: &str) -> Option<StatEntry<'_>> {
        let i = self.lower_bound(path);
        if i < self.offs.len() && self.path_at(i) == path {
            Some(self.entry(i))
        } else {
            None
        }
    }

    pub fn path_at(&self, i: usize) -> &str {
        let p = self.offs[i] as usize;
        let pl = u16::from_le_bytes([self.buf[p], self.buf[p + 1]]) as usize;
        std::str::from_utf8(&self.buf[p + 2..p + 2 + pl]).unwrap_or("")
    }

    pub fn entry(&self, i: usize) -> StatEntry<'_> {
        let p = self.offs[i] as usize;
        let pl = u16::from_le_bytes([self.buf[p], self.buf[p + 1]]) as usize;
        let b = p + 2 + pl;
        let mut m = [0u8; 8];
        let mut s = [0u8; 8];
        m.copy_from_slice(&self.buf[b..b + 8]);
        s.copy_from_slice(&self.buf[b + 8..b + 16]);
        StatEntry {
            mtime: i64::from_le_bytes(m),
            size: i64::from_le_bytes(s),
            hash: std::str::from_utf8(&self.buf[b + 16..b + 16 + HASH_LEN]).unwrap_or(""),
        }
    }

    /// The entry for `path`, moving the cursor forward as needed.
    ///
    /// Callers ask in increasing path order, which is what the walk hands back after it is sorted
    /// and what the blob is already in, so the cursor never has to go back: one pass over both
    /// lists, one comparison per line, no hashing, no allocation until the caller wants the hash.
    /// `None` for a path the cache does not hold, which is the answer for every file added since
    /// the last scan.
    ///
    /// A path smaller than the cursor's entry cannot be found this way, and returns `None` rather
    /// than restarting a search that would make the whole scan quadratic. The caller is responsible
    /// for asking in order; the scan sorts before it joins.
    pub fn seek(&mut self, path: &str) -> Option<StatEntry<'_>> {
        while self.cursor < self.offs.len() {
            let at = self.cursor;
            match self.path_at(at).cmp(path) {
                std::cmp::Ordering::Less => self.cursor += 1,
                std::cmp::Ordering::Equal => return Some(self.entry(at)),
                std::cmp::Ordering::Greater => return None,
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(byte: u8) -> String {
        format!("{byte:02x}").repeat(HASH_LEN / 2)
    }

    fn row(path: &str, mtime: i64, size: i64, hash: String) -> (String, i64, i64, String) {
        (path.to_string(), mtime, size, hash)
    }

    #[test]
    fn round_trips_paths_stats_and_hashes() {
        let rows = vec![
            row("a.txt", 1_700_000_000_000_000_000, 12, hex(7)),
            row("dir/b.txt", -5, 0, hex(0)),
            row("ứng/đường", 42, 1 << 40, hex(255)),
        ];
        let mut stats = PackedStats::decode(PackedStats::encode(&rows)).expect("decodes");
        assert_eq!(stats.len(), 3);
        for (i, (path, mtime, size, hash)) in rows.iter().enumerate() {
            assert_eq!(stats.path_at(i), path);
            let e = stats.entry(i);
            assert_eq!(e.mtime, *mtime);
            assert_eq!(e.size, *size);
            assert_eq!(e.hash, hash);
        }
        // The cursor answers in order and refuses paths it has already passed.
        assert_eq!(stats.seek("a.txt").expect("first").size, 12);
        // Asking for the same path again answers again: the cursor sits on it rather than passing it.
        assert_eq!(stats.seek("a.txt").expect("again").size, 12);
        assert_eq!(stats.seek("dir/b.txt").expect("second").mtime, -5);
        // Going back does not: the cursor only moves forward.
        assert!(stats.seek("a.txt").is_none(), "the cursor does not go back");
        assert!(stats.seek("dir/bb.txt").is_none());
        assert_eq!(stats.seek("ứng/đường").expect("third").size, 1 << 40);
        assert!(stats.seek("z").is_none());
    }

    #[test]
    fn a_miss_between_two_hits_keeps_the_cursor_in_step() {
        let rows = vec![
            row("a", 1, 1, hex(1)),
            row("c", 3, 3, hex(3)),
            row("e", 5, 5, hex(5)),
        ];
        let mut stats = PackedStats::decode(PackedStats::encode(&rows)).expect("decodes");
        assert!(stats.seek("a").is_some());
        assert!(stats.seek("b").is_none());
        assert!(stats.seek("c").is_some());
        assert!(stats.seek("d").is_none());
        assert!(stats.seek("e").is_some());
    }

    #[test]
    fn an_empty_cache_is_a_valid_blob() {
        let stats = PackedStats::decode(PackedStats::encode(&[])).expect("decodes");
        assert_eq!(stats.len(), 0);
    }

    #[test]
    fn a_wrong_magic_a_short_buffer_or_a_truncated_entry_is_refused() {
        let blob = PackedStats::encode(&[row("a", 1, 1, hex(0))]);
        assert!(PackedStats::decode(b"gestaTREE1".to_vec()).is_none());
        assert!(PackedStats::decode(Vec::new()).is_none());
        assert!(PackedStats::decode(blob[..blob.len() - 1].to_vec()).is_none());
    }

    #[test]
    fn a_count_that_cannot_fit_the_buffer_is_refused_before_allocating() {
        let mut blob = PackedStats::encode(&[row("a", 1, 1, hex(0))]);
        blob[MAGIC.len()..HEADER].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(PackedStats::decode(blob).is_none());
    }

    #[test]
    fn out_of_order_paths_are_refused() {
        let mut blob = Vec::new();
        blob.extend_from_slice(MAGIC);
        blob.extend_from_slice(&2u32.to_le_bytes());
        for path in ["b", "a"] {
            blob.extend_from_slice(&(path.len() as u16).to_le_bytes());
            blob.extend_from_slice(path.as_bytes());
            blob.extend_from_slice(&0i64.to_le_bytes());
            blob.extend_from_slice(&0i64.to_le_bytes());
            blob.extend_from_slice(hex(0).as_bytes());
        }
        assert!(PackedStats::decode(blob).is_none());
    }

    #[test]
    fn a_hash_of_the_wrong_length_yields_no_blob() {
        let blob = PackedStats::encode(&[row("a", 1, 1, "abc".to_string())]);
        assert!(blob.is_empty());
    }

    #[test]
    fn no_mutated_blob_can_panic_the_reader() {
        // The blob sits on disk where a crash, a bad sector or an older build can reach it, so a
        // reader that trusts its own bytes is a `status` that panics instead of falling back to the
        // rows. Every accepted mutant must also stay readable end to end: an offset that is in
        // bounds for the header but not for the body is exactly what an unchecked index would miss.
        let rows: Vec<_> = (0..64u8)
            .map(|i| row(&format!("f{i:03}"), i as i64, i as i64, hex(i)))
            .collect();
        let blob = PackedStats::encode(&rows);
        for cut in 0..blob.len() {
            assert!(
                PackedStats::decode(blob[..cut].to_vec()).is_none(),
                "a blob cut to {cut} bytes was accepted"
            );
        }
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let (mut accepted, mut refused) = (0, 0);
        for _ in 0..4_000 {
            let mut m = blob.clone();
            let hits = 1 + (next(&mut seed) % 3) as usize;
            for _ in 0..hits {
                let at = (next(&mut seed) as usize) % m.len();
                m[at] ^= 1 << (next(&mut seed) % 8);
            }
            match PackedStats::decode(m) {
                Some(stats) => {
                    accepted += 1;
                    for i in 0..stats.len() {
                        let _ = stats.path_at(i);
                        let e = stats.entry(i);
                        assert!(e.hash.len() <= HASH_LEN);
                    }
                }
                None => refused += 1,
            }
        }
        assert!(refused > 0, "not one mutation was caught");
        assert!(accepted > 0, "the fixtures never reached the reader");
    }

    fn next(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }
}
