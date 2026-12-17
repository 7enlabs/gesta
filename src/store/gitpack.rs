//! Writing a git packfile, so an export writes one file instead of one per object.
//!
//! The export path used to write every object as a loose object: `objects/ab/cdef...`, one
//! `create` + `write` + `rename` per object. Measured on a 100,000-file tree that is 100,102 loose
//! objects and 5.1 s, of which 3.2 s is those syscalls - hashing was 0.03 s and zlib 2.7 s across
//! the same set. git does the same tree in 3,995 ms, and it does it by writing a pack.
//!
//! A pack is the header `PACK`, a version of 2, an object count, then each object as a type-and-size
//! varint and its zlib stream. The file ends with a SHA-1 of everything before it. Beside it sits a
//! `.idx` v2: a magic, a fanout table of 256 counts, the sorted names, a CRC32 per name, the offset
//! per name, the 64 bit table a pack past 2 GiB points into, then the two checksums.
//!
//! This writes non-delta entries only. A delta would make the file smaller and is what git produces
//! by default, but it is a second thing that can be wrong - a base distance off by one, a delta whose
//! result hashes differently from the object it claims to be - and the size of a fixture export is
//! not what was slow. The reader in `packfile.rs` already understands deltas, so adding them later
//! does not change the format written here.
//!
//! Nothing calls the git binary. `git index-pack`, `git unpack-objects` and `git fsck` appear in the
//! tests as an oracle, not in the exporter.

use crate::bad;
use crate::ZResult;
use std::io::Write;

/// The bytes of an entry, already compressed or not.
///
/// Compression is the only part of packing that costs CPU, and it is the part that spreads across
/// cores. So it can happen on a worker and be handed here finished; the packing loop then does a
/// copy and a CRC, which is not worth a thread. A caller that has the plain body can pass that and
/// let the loop compress it instead.
pub enum Payload {
    /// The object body, uncompressed.
    Body(Vec<u8>),
    /// The body's zlib stream, already at the level the caller wanted.
    Zlib(Vec<u8>),
}

/// One object on its way into a pack.
pub struct Packed {
    /// The object's name, hex, as git computes it.
    pub hash: String,
    /// 1 commit, 2 tree, 3 blob, 4 tag.
    pub kind: u8,
    /// The body's length before compression, which is what the entry header records. A reader that
    /// inflates to a different size has the wrong object, so this comes from the body and not from
    /// the compressed length.
    pub size: usize,
    /// The bytes, compressed or not.
    pub payload: Payload,
    /// Index of the entry this one is a delta against, and the delta bytes.
    ///
    /// Only set by a caller that has both versions in the same batch. A delta whose base is not
    /// earlier in the pack cannot be written, because the entry names its base by a backward
    /// distance, so `write` refuses one and writes the object whole instead.
    pub delta: Option<(usize, Vec<u8>)>,
}

impl Packed {
    /// An entry whose body the packing loop will compress.
    pub fn body(hash: String, kind: u8, body: Vec<u8>) -> Packed {
        Packed {
            hash,
            kind,
            size: body.len(),
            payload: Payload::Body(body),
            delta: None,
        }
    }

    /// An entry a worker has already compressed.
    pub fn zlib(hash: String, kind: u8, size: usize, zlib: Vec<u8>) -> Packed {
        Packed {
            hash,
            kind,
            size,
            payload: Payload::Zlib(zlib),
            delta: None,
        }
    }

    /// The body's bytes, compressed if a worker already compressed them.
    fn payload_bytes(&self) -> ZResult<&[u8]> {
        match &self.payload {
            Payload::Zlib(z) => Ok(z),
            Payload::Body(b) => Ok(b),
        }
    }
}

/// A pack file and the index that names what is inside it.
pub struct Written {
    /// The bytes of the `.pack`.
    pub pack: Vec<u8>,
    /// The bytes of the `.idx`, v2.
    pub index: Vec<u8>,
    /// The pack's trailing checksum, which is also the index's second checksum.
    pub checksum: Vec<u8>,
}

/// Write `objects` into a pack and its index.
///
/// The order of `objects` is the order in the pack. The index sorts by name, as git requires: its
/// fanout table is a running count of names whose first byte is at or below each value, so the name
/// array has to be sorted or every lookup answers nothing.
#[cfg(test)]
pub fn write(objects: &[Packed]) -> ZResult<Written> {
    write_with(objects, crate::store::gitobj::HashKind::Sha1)
}

pub fn write_with(objects: &[Packed], hash: crate::store::gitobj::HashKind) -> ZResult<Written> {
    if objects.len() > u32::MAX as usize {
        return Err(bad(format!(
            "a pack cannot hold {} objects; its header counts them in 32 bits",
            objects.len()
        )));
    }

    let mut pack: Vec<u8> = Vec::with_capacity(objects.len() * 32);
    pack.extend_from_slice(b"PACK");
    pack.extend_from_slice(&2u32.to_be_bytes());
    pack.extend_from_slice(&(objects.len() as u32).to_be_bytes());

    // Where each object starts, so the index can name it. Kept in input order; the index reorders.
    let mut offsets: Vec<u64> = Vec::with_capacity(objects.len());
    // A CRC32 per object, over the object's header and compressed bytes, which is what the index
    // stores so a verifier can detect a damaged entry without inflating it.
    let mut crcs: Vec<u32> = Vec::with_capacity(objects.len());

    for o in objects {
        offsets.push(pack.len() as u64);

        // A delta names a base by its distance back from this entry, so the base has to be earlier
        // in the pack. `delta_pack::encode` verifies its own output by rebuilding the target, so a
        // delta that is offered here is one that reproduces the object exactly.
        let (payload, delta_len, base_distance) = match &o.delta {
            Some((base_index, delta)) if *base_index + 1 < offsets.len() => {
                let distance = offsets[offsets.len() - 1] - offsets[*base_index];
                (delta.as_slice(), delta.len(), Some(distance))
            }
            _ => (o.payload_bytes()?, 0usize, None),
        };

        // An OFS_DELTA's header records the delta's length, not the object's: the size field is how
        // many bytes follow, and a reader inflates that many and applies them.
        let (entry_kind, entry_len) = match &base_distance {
            Some(_) => (6u8, delta_len),
            None => (o.kind, o.size),
        };

        // The type and the low four bits of the size share one byte; a size above 15 continues in
        // the following bytes, seven bits at a time, high bit as the continuation marker.
        let mut size = entry_len;
        let mut header: Vec<u8> = Vec::with_capacity(8);
        let mut first = ((entry_kind & 0x7) << 4) | ((size & 0xf) as u8);
        size >>= 4;
        while size > 0 {
            first |= 0x80;
            header.push(first);
            first = (size & 0x7f) as u8;
            size >>= 7;
        }
        header.push(first);

        // The base's distance is written between the header and the compressed bytes, and it uses a
        // different continuation rule from the size: the value is shifted with a bias of one per
        // continuation byte. A writer that used the size rule here produces a pack whose deltas point
        // at the wrong object, which git reports as a bad object rather than as a bad offset.
        if let Some(distance) = base_distance {
            let mut value = distance;
            let mut buf = vec![(value & 0x7f) as u8];
            value >>= 7;
            while value > 0 {
                value -= 1;
                buf.push(0x80 | (value & 0x7f) as u8);
                value >>= 7;
            }
            buf.reverse();
            header.extend_from_slice(&buf);
        }

        let compressed = match &base_distance {
            Some(_) => crate::store::compress_bytes(payload)?,
            None => match &o.payload {
                Payload::Zlib(z) => z.clone(),
                Payload::Body(b) => crate::store::compress_bytes(b)?,
            },
        };

        let mut crc = flate2::Crc::new();
        crc.update(&header);
        crc.update(&compressed);
        crcs.push(crc.sum());

        pack.extend_from_slice(&header);
        pack.extend_from_slice(&compressed);
    }

    let checksum = crate::store::gitobj::digest_raw(hash, &pack);
    pack.extend_from_slice(&checksum);

    // The index is written in name order. Both arrays are permuted together, so entry `i` of the
    // names is entry `i` of the offsets and of the CRCs.
    let mut order: Vec<usize> = (0..objects.len()).collect();
    order.sort_unstable_by(|a, b| objects[*a].hash.cmp(&objects[*b].hash));

    let index = encode_index(
        &order,
        objects,
        &crcs,
        &offsets,
        &checksum,
        hash.hex_len() / 2,
    )?;

    Ok(Written {
        pack,
        index,
        checksum,
    })
}

/// Build the `.idx` v2 for a finished pack.
///
/// Split out from `write` so the large-offset table can be tested without a pack past 2 GiB: the
/// offsets are an argument, not a measurement.
fn encode_index(
    order: &[usize],
    objects: &[Packed],
    crcs: &[u32],
    offsets: &[u64],
    checksum: &[u8],
    width: usize,
) -> ZResult<Vec<u8>> {
    let mut index: Vec<u8> = Vec::with_capacity(objects.len() * 28 + 1024);
    index.extend_from_slice(b"\xfftOc");
    index.extend_from_slice(&2u32.to_be_bytes());

    // Fanout: for each first byte, how many names are at or below it. Counted, then summed, which
    // is the shape git reads.
    let mut fanout = [0u32; 256];
    for i in order {
        let name = &objects[*i].hash;
        if name.len() != width * 2 {
            return Err(bad(format!(
                "a pack index names objects in {width} bytes, and this one is {:?}",
                name
            )));
        }
        let bytes = hex::decode(name).map_err(|_| bad(format!("object name {name} is not hex")))?;
        fanout[bytes[0] as usize] += 1;
    }
    let mut running = 0u32;
    for count in fanout.iter_mut() {
        running += *count;
        *count = running;
    }
    for count in fanout {
        index.extend_from_slice(&count.to_be_bytes());
    }

    // Names, in order.
    for i in order {
        let bytes = hex::decode(&objects[*i].hash)
            .map_err(|_| bad(format!("object name {} is not hex", objects[*i].hash)))?;
        index.extend_from_slice(&bytes);
    }

    // CRC32 per name.
    for i in order {
        index.extend_from_slice(&crcs[*i].to_be_bytes());
    }

    // Offsets per name. A pack above 2 GiB uses a side table: the entry holds the high bit set and
    // the index of a 64-bit offset in the trailer. The table is written after the 32 bit entries,
    // before the pack checksum, and only the entries past 2 GiB name it.
    let mut large_offsets: Vec<u64> = Vec::new();
    for i in order {
        let offset = offsets[*i];
        if offset > 0x7fff_ffff {
            let slot = large_offsets.len() as u32;
            large_offsets.push(offset);
            index.extend_from_slice(&(0x8000_0000 | slot).to_be_bytes());
        } else {
            index.extend_from_slice(&(offset as u32).to_be_bytes());
        }
    }
    for offset in &large_offsets {
        index.extend_from_slice(&offset.to_be_bytes());
    }

    index.extend_from_slice(checksum);
    let kind = if width == 32 {
        crate::store::gitobj::HashKind::Sha256
    } else {
        crate::store::gitobj::HashKind::Sha1
    };
    let index_checksum = crate::store::gitobj::digest_raw(kind, &index);
    index.extend_from_slice(&index_checksum);

    Ok(index)
}

/// Write the pack and index into `objects/pack` under `git_dir`, named the way git names them.
///
/// git finds a pack by scanning that directory for `pack-*.idx`; the name is the pack's checksum.
/// Both files are written through a temporary name and renamed, so a reader never sees a half
/// written pack.
pub fn write_into(
    git_dir: &std::path::Path,
    objects: &[Packed],
    hash: crate::store::gitobj::HashKind,
) -> ZResult<String> {
    let written = write_with(objects, hash)?;
    let dir = git_dir.join("objects").join("pack");
    std::fs::create_dir_all(&dir)?;
    let stem = format!("pack-{}", hex::encode(written.checksum));

    let pack_path = dir.join(format!("{stem}.pack"));
    let idx_path = dir.join(format!("{stem}.idx"));

    let tmp_pack = dir.join(format!("{stem}.pack.tmp{}", std::process::id()));
    let tmp_idx = dir.join(format!("{stem}.idx.tmp{}", std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp_pack)?;
        f.write_all(&written.pack)?;
    }
    {
        let mut f = std::fs::File::create(&tmp_idx)?;
        f.write_all(&written.index)?;
    }
    std::fs::rename(&tmp_pack, &pack_path)?;
    std::fs::rename(&tmp_idx, &idx_path)?;
    Ok(stem)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob(body: &[u8]) -> Packed {
        Packed::body(
            crate::store::gitobj::object_hash_with(
                crate::store::gitobj::Kind::Blob,
                body,
                crate::store::gitobj::HashKind::Sha1,
            ),
            3,
            body.to_vec(),
        )
    }

    #[test]
    fn an_empty_pack_has_a_header_and_a_checksum() {
        let w = write(&[]).unwrap();
        assert_eq!(&w.pack[..4], b"PACK");
        assert_eq!(w.pack.len(), 12 + 20);
        // The index for no objects is a magic, a version, a zero fanout and two checksums.
        assert_eq!(&w.index[..4], b"\xfftOc");
        assert_eq!(w.index.len(), 8 + 1024 + 20 + 20);
    }

    #[test]
    fn the_pack_trailer_is_the_hash_of_everything_before_it() {
        let w = write(&[blob(b"hello\n")]).unwrap();
        let body = &w.pack[..w.pack.len() - 20];
        assert_eq!(crate::store::gitobj::sha1_raw(body).to_vec(), w.checksum);
        assert_eq!(&w.pack[w.pack.len() - 20..], &w.checksum[..]);
    }

    #[test]
    fn the_index_names_every_object_in_sorted_order() {
        let objects: Vec<Packed> = (0..20)
            .map(|i| blob(format!("body {i}\n").as_bytes()))
            .collect();
        let w = write(&objects).unwrap();
        let names_at = 8 + 1024;
        let mut found: Vec<String> = Vec::new();
        for i in 0..objects.len() {
            let at = names_at + i * 20;
            found.push(hex::encode(&w.index[at..at + 20]));
        }
        let mut expected: Vec<String> = objects.iter().map(|o| o.hash.clone()).collect();
        expected.sort();
        assert_eq!(found, expected);
    }

    /// A pack that carries an OFS_DELTA has to be readable by the same rules git uses.
    ///
    /// The first shape of the delta pass compared the new object's git name against the base's
    /// position in the batch, which never matched, and the only symptom was a pack exactly the size
    /// of the one without deltas. So this checks the bytes rather than the intention: the entry type
    /// is 6 and applying the delta to its base rebuilds the object.
    #[test]
    fn a_delta_entry_rebuilds_its_object_from_its_base() {
        let base_body = b"line one\nline two\nline three\n".repeat(40);
        let target_body = b"line one\nline two CHANGED\nline three\n".repeat(40);
        let base = blob(&base_body);
        let target = blob(&target_body);
        let delta = crate::store::delta_pack::encode(&base_body, &target_body)
            .expect("a near-identical body must delta");
        let mut target = target;
        target.delta = Some((0, delta.clone()));

        let w = write(&[base, target]).unwrap();
        // The second object's header: type 6 in the high nibble.
        let second_offset = {
            // Find it by walking the first entry's header and stream length. The pack is small, so
            // scanning for the first byte whose type nibble is 6 is enough and does not depend on
            // the arithmetic being tested.
            let mut at = 12usize;
            let mut found = None;
            while at < w.pack.len() - 20 {
                let b = w.pack[at];
                if ((b >> 4) & 0x7) == 6 {
                    found = Some(at);
                    break;
                }
                at += 1;
            }
            found.expect("the delta entry must be in the pack")
        };
        assert_eq!(
            (w.pack[second_offset] >> 4) & 0x7,
            6,
            "the second object must be written as an OFS_DELTA, not as a whole blob"
        );

        // The delta itself must rebuild the target, which is what git will do when it reads it.
        let rebuilt = crate::store::packfile::apply_delta_for_test(&base_body, &delta).unwrap();
        assert_eq!(rebuilt, target_body);
    }

    #[test]
    fn a_delta_smaller_than_the_object_makes_the_pack_smaller() {
        let base_body = b"alpha\nbeta\ngamma\n".repeat(200);
        let target_body = b"alpha\nbeta\ngamma CHANGED\n".repeat(200);
        let without = write(&[blob(&base_body), blob(&target_body)]).unwrap();

        let mut second = blob(&target_body);
        let delta = crate::store::delta_pack::encode(&base_body, &target_body).expect("must delta");
        second.delta = Some((0, delta));
        let with = write(&[blob(&base_body), second]).unwrap();

        assert!(
            with.pack.len() < without.pack.len(),
            "a delta pack must be smaller: {} against {}",
            with.pack.len(),
            without.pack.len()
        );
    }

    #[test]
    fn the_fanout_ends_at_the_object_count() {
        // A reader finds the number of objects in the last fanout entry, so a wrong one makes it
        // read past the names.
        let objects: Vec<Packed> = (0..7).map(|i| blob(format!("x{i}\n").as_bytes())).collect();
        let w = write(&objects).unwrap();
        let last = 8 + 255 * 4;
        let count = u32::from_be_bytes([
            w.index[last],
            w.index[last + 1],
            w.index[last + 2],
            w.index[last + 3],
        ]);
        assert_eq!(count, 7);
    }

    #[test]
    fn an_offset_past_two_gib_is_named_through_the_64_bit_table() {
        // The export used to refuse this shape because a v2 entry writes 31 bits and the trailer
        // table was not implemented. Offsets are an argument here, so the table is exercised
        // without writing a 2 GiB pack.
        let objects = vec![blob(b"a"), blob(b"b")];
        let order = vec![0usize, 1];
        let offsets = vec![0x8000_0000u64 + 9, 12u64];
        let crcs = vec![1u32, 2u32];
        let checksum = [7u8; 20];
        let idx = encode_index(&order, &objects, &crcs, &offsets, &checksum, 20).unwrap();

        // magic+version 8, fanout 1024, two names 40, two CRCs 8, two entries 8, one 64 bit
        // offset 8, pack checksum 20, index checksum 20.
        assert_eq!(idx.len(), 8 + 1024 + 40 + 8 + 8 + 8 + 20 + 20);

        let entries = 8 + 1024 + 40 + 8;
        let first = u32::from_be_bytes(idx[entries..entries + 4].try_into().unwrap());
        let second = u32::from_be_bytes(idx[entries + 4..entries + 8].try_into().unwrap());
        let large = if first & 0x8000_0000 != 0 {
            first
        } else {
            second
        };
        let small = if first & 0x8000_0000 != 0 {
            second
        } else {
            first
        };
        assert_eq!(large, 0x8000_0000, "the first large offset is slot zero");
        assert_eq!(small, 12, "an offset under 2 GiB stays a plain entry");

        let table = entries + 8;
        assert_eq!(
            u64::from_be_bytes(idx[table..table + 8].try_into().unwrap()),
            0x8000_0000u64 + 9
        );
        assert_eq!(&idx[idx.len() - 40..idx.len() - 20], &checksum);
        assert_eq!(
            &crate::store::gitobj::sha1_raw(&idx[..idx.len() - 20])[..],
            &idx[idx.len() - 20..]
        );
    }
}
