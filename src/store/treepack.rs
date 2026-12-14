//! A whole tree in one blob: every path and hash, sorted, read with one copy.
//!
//! `gesta status` reads the committed tree once per run and merge-joins it against the scan. That
//! read was **137 to 147 ms** on a 100,000-file tree, and the SQL under it is not the reason: the
//! same query run by the `sqlite3` shell answers in **30 ms**. The difference is 200,000 column
//! conversions, each one a UTF-8 check and an allocation, plus a hash map's worth of pointers for a
//! list that is read in order once and dropped.
//!
//! So the tree is written here as the thing the reader actually wants: one buffer, entries in path
//! order, no per-entry allocation on either side. Reading it is a blob copy and a walk over offsets;
//! comparing it to the scan is string comparison against a borrowed slice.
//!
//! The format is deliberately boring. A header, a count, then per entry a two-byte path length, a
//! one-byte hash length, the path, the hash. Two-byte lengths because a path component is capped at
//! 255 by every filesystem that matters and 65,535 is far above any real path; a one-byte hash
//! length because 64 hexadecimal characters is the normal case and a short or odd hash still fits.
//! Every entry is checked against the buffer bounds and UTF-8 before it is used, and the whole blob
//! is rejected as a unit, so a truncated or hand-edited blob falls back to the rows instead of
//! answering half a tree.
//!
//! Paths must be strictly increasing. The reader merge-joins, so an out-of-order blob would answer
//! "added" and "deleted" for files that never moved, which is the one wrong answer worth paying a
//! comparison per entry to rule out.

/// What every blob starts with. The last byte is the format version, so a future format is refused
/// by the magic check rather than misread.
const MAGIC: &[u8; 10] = b"gestaTREE1";

/// Header: magic plus a little-endian `u32` count.
const HEADER: usize = MAGIC.len() + 4;

/// The smallest tree worth a blob. Below this the row read is already fast and a second copy of the
/// same data in the store is a file to explain; above it the decode cost is the whole point.
pub const MIN_ROWS: usize = 512;

/// A tree held in one buffer, with the byte offset of each entry.
///
/// The offsets are `u32` because a blob is bounded by what one buffer can hold and 4 GiB is far past
/// any tree this program will meet: 100,000 paths of 12 bytes are 1.7 MB, and a path only reaches
/// four digits of length on a filesystem that cannot store it.
pub struct PackedTree {
    buf: Vec<u8>,
    offs: Vec<u32>,
}

impl PackedTree {
    /// Encode rows that are already sorted by path.
    ///
    /// The caller passes `committed_tree_sorted` output or the rows of one tree, both sorted; a
    /// debug assertion catches a caller that is not, because the reader relies on the order.
    pub fn encode(rows: &[(String, String)]) -> Vec<u8> {
        debug_assert!(
            rows.windows(2).all(|w| w[0].0 < w[1].0),
            "treepack input must be sorted and unique by path"
        );
        let mut out = Vec::with_capacity(
            HEADER
                + rows
                    .iter()
                    .map(|(p, h)| 3 + p.len() + h.len())
                    .sum::<usize>(),
        );
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
        for (path, hash) in rows {
            // A path longer than 65,535 bytes cannot be stored, and neither can a hash longer than
            // 255. Both are refused at encode time so decode never has to guess: the caller skips
            // the blob and reads the rows.
            let pl = u16::try_from(path.len()).ok();
            let hl = u8::try_from(hash.len()).ok();
            let (Some(pl), Some(hl)) = (pl, hl) else {
                return Vec::new();
            };
            out.extend_from_slice(&pl.to_le_bytes());
            out.push(hl);
            out.extend_from_slice(path.as_bytes());
            out.extend_from_slice(hash.as_bytes());
        }
        out
    }

    /// Take ownership of a blob and index it. `None` for anything this reader will not vouch for:
    /// a short buffer, the wrong magic, a count that cannot fit the length, a truncated entry,
    /// invalid UTF-8, or paths out of order.
    pub fn decode(buf: Vec<u8>) -> Option<PackedTree> {
        if buf.len() < HEADER || &buf[..MAGIC.len()] != MAGIC {
            return None;
        }
        let count = u32::from_le_bytes(buf[MAGIC.len()..HEADER].try_into().ok()?) as usize;
        // Three bytes per entry is the floor, so a count larger than that is a lie before any
        // allocation is made for it.
        if count > buf.len().saturating_sub(HEADER) / 3 {
            return None;
        }
        let mut offs = Vec::with_capacity(count);
        let mut p = HEADER;
        for i in 0..count {
            if p + 3 > buf.len() {
                return None;
            }
            let pl = u16::from_le_bytes([buf[p], buf[p + 1]]) as usize;
            let hl = buf[p + 2] as usize;
            let body = p + 3;
            let end = body.checked_add(pl)?.checked_add(hl)?;
            if end > buf.len() {
                return None;
            }
            let path = std::str::from_utf8(&buf[body..body + pl]).ok()?;
            std::str::from_utf8(&buf[body + pl..end]).ok()?;
            if i > 0 {
                let prev = &offs[offs.len() - 1];
                let pp = *prev as usize;
                let ppl = u16::from_le_bytes([buf[pp], buf[pp + 1]]) as usize;
                let prev_path = std::str::from_utf8(&buf[pp + 3..pp + 3 + ppl]).ok()?;
                if prev_path >= path {
                    return None;
                }
            }
            offs.push(p as u32);
            p = end;
        }
        if p != buf.len() {
            return None;
        }
        Some(PackedTree { buf, offs })
    }

    pub fn len(&self) -> usize {
        self.offs.len()
    }

    pub fn path(&self, i: usize) -> &str {
        let p = self.offs[i] as usize;
        let pl = u16::from_le_bytes([self.buf[p], self.buf[p + 1]]) as usize;
        // Decode checked this slice; the unchecked conversion is avoided anyway, a handful of bytes
        // costs less than an argument about safety.
        std::str::from_utf8(&self.buf[p + 3..p + 3 + pl]).unwrap_or("")
    }

    pub fn hash(&self, i: usize) -> &str {
        let p = self.offs[i] as usize;
        let pl = u16::from_le_bytes([self.buf[p], self.buf[p + 1]]) as usize;
        let hl = self.buf[p + 2] as usize;
        std::str::from_utf8(&self.buf[p + 3 + pl..p + 3 + pl + hl]).unwrap_or("")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(p, h)| (p.to_string(), h.to_string()))
            .collect()
    }

    #[test]
    fn round_trips_paths_and_hashes_in_order() {
        let source = rows(&[
            ("a.txt", "aa11"),
            ("dir/b b.txt", "bb22"),
            ("dir/c\ttab.txt", "cc33"),
            ("z", ""),
            ("ứng/đường dẫn", "dd44"),
        ]);
        let blob = PackedTree::encode(&source);
        assert!(!blob.is_empty());
        let tree = PackedTree::decode(blob).expect("decodes");
        assert_eq!(tree.len(), source.len());
        for (i, (path, hash)) in source.iter().enumerate() {
            assert_eq!(tree.path(i), path);
            assert_eq!(tree.hash(i), hash);
        }
    }

    #[test]
    fn an_empty_tree_is_a_valid_blob() {
        let blob = PackedTree::encode(&[]);
        let tree = PackedTree::decode(blob).expect("decodes");
        assert_eq!(tree.len(), 0);
    }

    #[test]
    fn a_wrong_magic_or_short_buffer_is_refused() {
        let blob = PackedTree::encode(&rows(&[("a", "b")]));
        assert!(PackedTree::decode(b"not a tree at all".to_vec()).is_none());
        assert!(PackedTree::decode(Vec::new()).is_none());
        assert!(PackedTree::decode(blob[..blob.len() - 1].to_vec()).is_none());
    }

    #[test]
    fn a_count_that_cannot_fit_the_buffer_is_refused_before_allocating() {
        let mut blob = PackedTree::encode(&rows(&[("a", "b")]));
        blob[MAGIC.len()..HEADER].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(PackedTree::decode(blob).is_none());
    }

    #[test]
    fn out_of_order_paths_are_refused() {
        // Hand-built: the encoder refuses to sort, so a blob with b before a can only exist by
        // corruption or by another writer, and the merge-join must not trust it.
        let mut blob = Vec::new();
        blob.extend_from_slice(MAGIC);
        blob.extend_from_slice(&2u32.to_le_bytes());
        for (path, hash) in [("b", "bb"), ("a", "aa")] {
            blob.extend_from_slice(&(path.len() as u16).to_le_bytes());
            blob.push(hash.len() as u8);
            blob.extend_from_slice(path.as_bytes());
            blob.extend_from_slice(hash.as_bytes());
        }
        assert!(PackedTree::decode(blob).is_none());
    }

    #[test]
    fn a_path_too_long_for_the_format_yields_no_blob() {
        let long = "x".repeat(70_000);
        let blob = PackedTree::encode(&[(long, "hash".to_string())]);
        assert!(blob.is_empty());
    }

    #[test]
    fn no_mutated_blob_can_panic_the_reader() {
        // Same reason as the stat cache: this blob is read back from disk, and a tree that panics
        // the reader takes `status` down instead of falling back to the rows. A cut anywhere is
        // never a whole tree, and every accepted mutant must still read end to end.
        let source: Vec<_> = (0..64u8)
            .map(|i| (format!("f{i:03}"), format!("h{i:03}")))
            .collect();
        let blob = PackedTree::encode(&source);
        for cut in 0..blob.len() {
            assert!(
                PackedTree::decode(blob[..cut].to_vec()).is_none(),
                "a blob cut to {cut} bytes was accepted"
            );
        }
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let (mut accepted, mut refused) = (0, 0);
        for _ in 0..4_000 {
            let mut m = blob.clone();
            let hits = 1 + (next(&mut seed) % 3) as usize;
            for _ in 0..hits {
                let at = (next(&mut seed) as usize) % m.len();
                m[at] ^= 1 << (next(&mut seed) % 8);
            }
            match PackedTree::decode(m) {
                Some(tree) => {
                    accepted += 1;
                    for i in 0..tree.len() {
                        let _ = tree.path(i);
                        let _ = tree.hash(i);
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
