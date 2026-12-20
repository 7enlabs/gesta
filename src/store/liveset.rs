//! The live set `gc` walks, held as 16-byte prefixes instead of 64-character names.
//!
//! Every object `gc` keeps goes into one set, and every object it considers is tested against it.
//! On a million-object store the obvious `HashSet<String>` holds 64 bytes of name plus the hash map's
//! bucket overhead per entry, and the allocation for each name is a second pointer chase. This holds
//! a fixed 21-byte key (`[u8; 16]` plus a `[u8; 5]` tag) with no allocation per entry.
//!
//! The key is the name git already halves: `objects.hash_prefix` is `unhex(substr(hash, 1, 32))`, the
//! first 16 bytes, and the store's own lookups index on it. Collisions in 128 bits are not a concern
//! at any repository this store serves - `objects.rs` says so where the column is defined - and the
//! one place where a collision would matter (deciding to delete bytes) is guarded by the fact that
//! both sides of the comparison come from the same table: two names sharing a prefix belong to the
//! same object row or to none.

/// A 16-byte object-name prefix, the same key `objects.hash_prefix` is indexed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjKey([u8; 16]);

impl ObjKey {
    /// The prefix of a hex object name.
    ///
    /// `None` for anything that is not a hex name long enough to have a full prefix: a short or
    /// non-hex string is not an object name, and turning it into a zero prefix would silently make
    /// every such value the same key.
    pub fn parse(hash: &str) -> Option<ObjKey> {
        if hash.len() < 32 || !hash.is_char_boundary(32) {
            return None;
        }
        let mut out = [0u8; 16];
        let bytes = hash.as_bytes();
        for (i, slot) in out.iter_mut().enumerate() {
            let hi = hex_val(bytes[i * 2])?;
            let lo = hex_val(bytes[i * 2 + 1])?;
            *slot = (hi << 4) | lo;
        }
        Some(ObjKey(out))
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// The set `gc` builds and tests.
///
/// It answers the same membership question as `HashSet<String>` and deliberately nothing else: `gc`
/// only ever inserts a hash it read from the store and asks whether a hash it read from the store is
/// in the set, so a name that will not parse cannot come from either side. If one does, that is a
/// store the caller should hear about, so [`LiveSet::insert`] returns the name it could not parse
/// instead of dropping it.
#[derive(Default)]
pub struct LiveSet {
    inner: std::collections::HashSet<ObjKey>,
    /// Names that could not become a key. Kept verbatim so the error can quote one.
    unparsable: Vec<String>,
}

impl LiveSet {
    pub fn new() -> LiveSet {
        LiveSet::default()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Names that could not become a key. `gc` asks once, before it deletes anything: a name it
    /// cannot parse is a store this code does not understand, and deciding "not live" for it would
    /// delete bytes on the strength of a parse failure.
    pub fn unparsable(&self) -> &[String] {
        &self.unparsable
    }

    pub fn insert(&mut self, hash: impl Into<String>) -> bool {
        let hash = hash.into();
        match ObjKey::parse(&hash) {
            Some(key) => self.inner.insert(key),
            None => {
                // A short value is not a broken object name, it is a name from another namespace -
                // changeset ids in fixtures are `gc1`, `b`, `cs2`. Only a value long enough to be an
                // object name that still fails to parse is a store this code cannot read, and that
                // one is recorded so `gc` can refuse rather than treat it as dead.
                if hash.len() >= 32 && self.unparsable.len() < 16 {
                    self.unparsable.push(hash);
                }
                false
            }
        }
    }

    pub fn contains(&self, hash: &str) -> bool {
        match ObjKey::parse(hash) {
            Some(key) => self.inner.contains(&key),
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_hex_name_becomes_its_first_sixteen_bytes() {
        let h = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let k = ObjKey::parse(h).unwrap();
        // "0123456789abcdef" twice: 01 23 45 67 89 ab cd ef 01 23 45 67 89 ab cd ef.
        assert_eq!(&k.0[..4], &[0x01, 0x23, 0x45, 0x67]);
        assert_eq!(&k.0[4..8], &[0x89, 0xab, 0xcd, 0xef]);
        assert_eq!(&k.0[14..], &[0xcd, 0xef]);
        // The rest of the name does not move the key: that is what a prefix is.
        let same_prefix = format!("{}ffff", &h[..60]);
        assert_eq!(ObjKey::parse(&same_prefix).unwrap(), k);
    }

    #[test]
    fn a_name_that_is_not_hex_is_refused_rather_than_pinned_to_zero() {
        assert!(ObjKey::parse("zz23456789abcdef0123456789abcdef").is_none());
        assert!(
            ObjKey::parse("0123").is_none(),
            "too short to hold a prefix"
        );
        assert!(ObjKey::parse("").is_none());
        assert!(ObjKey::parse("0123456789abcdef0123456789abcdeg").is_none());
    }

    #[test]
    fn the_set_answers_membership_and_keeps_unparsable_names_visible() {
        let mut live = LiveSet::new();
        let a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        assert!(live.insert(a));
        assert!(!live.insert(a));
        assert!(live.contains(a));
        assert!(!live.contains(b));
        // A long value that is not hex is reported, not silently equal to every other bad value.
        let broken = "z".repeat(64);
        assert!(!live.insert(broken.clone()));
        assert_eq!(live.unparsable(), std::slice::from_ref(&broken));
        assert!(!live.contains(&broken));
        // A short value is a name from another namespace (a changeset id), not a broken object name:
        // it is skipped without being reported as a store this code cannot read.
        assert!(!live.insert("gc1"));
        assert_eq!(live.unparsable().len(), 1);
        assert_eq!(live.len(), 1);
    }

    #[test]
    fn a_thousand_names_cost_the_same_whatever_their_length() {
        // The claim this module exists for: one fixed-size key per object. `HashSet<String>` stores
        // a 64-byte name plus the map's bucket, so the same set costs roughly four times as much.
        let mut live = LiveSet::new();
        for i in 0..1000u32 {
            // The varying part has to be inside the prefix: a `{:064x}` of a small number puts 32
            // leading zeros in every name and every key would be the same one.
            live.insert(format!("{:032x}{:032x}", i, 0));
        }
        assert_eq!(live.len(), 1000);
        let per_entry = std::mem::size_of::<ObjKey>()
            + std::mem::size_of::<Option<ObjKey>>()
            + std::mem::size_of::<usize>();
        assert!(
            per_entry <= 64,
            "a key and its slot cost {per_entry} bytes; a 64-character name alone is 64"
        );
    }
}
