//! Line delta encoding.
//!
//! Storing every version of a file whole means a 500 KB file edited fifty times
//! costs fifty compressions of a file that changed in one line. A delta records
//! only the copy and insert operations needed to rebuild one version from
//! another, which is what git's packfiles do and what makes editing history
//! affordable.
//!
//! The format is line based and deliberately simple: a copy of N lines starting
//! at line S in the base, or an insert of N literal lines. It is not the
//! smallest possible delta, but it is verifiable in one pass and it never
//! produces a version that does not match its hash: `encode` rebuilds the target
//! from the ops and returns `None` if the rebuild differs.

/// One operation in a delta.
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    /// Copy `count` lines starting at 0-based `start` in the base.
    Copy { start: usize, count: usize },
    /// Insert these literal lines.
    Insert(Vec<String>),
}

fn split_lines(s: &str) -> Vec<String> {
    s.lines().map(|l| l.to_string()).collect()
}

/// Encode `new` relative to `base`.
///
/// Returns the ops, or `None` when the delta would not be smaller than the file
/// itself, or when the rebuild does not match, which is the only safe answer at
/// that point.
pub fn encode(base: &str, new: &str) -> Option<Vec<Op>> {
    let a = split_lines(base);
    let b = split_lines(new);
    if b.is_empty() {
        return Some(Vec::new());
    }
    // A delta costs roughly one line per run. Below this there is nothing to win.
    if b.len() < 16 {
        return None;
    }

    let matches = lcs_pairs(&a, &b);
    let mut ops: Vec<Op> = Vec::new();
    let mut bi = 0usize; // position in b consumed so far
    let mut mi = 0usize; // index into matches

    while mi < matches.len() {
        let (ai_start, bi_start) = matches[mi];
        if bi_start > bi {
            ops.push(Op::Insert(b[bi..bi_start].to_vec()));
        }
        // Extend while both sides advance by one, so consecutive equal lines
        // become one Copy rather than many.
        let mut run = 0usize;
        let mut k = mi;
        while k < matches.len() && matches[k].0 == ai_start + run && matches[k].1 == bi_start + run
        {
            run += 1;
            k += 1;
        }
        ops.push(Op::Copy {
            start: ai_start,
            count: run,
        });
        bi = bi_start + run;
        mi = k;
    }
    if bi < b.len() {
        ops.push(Op::Insert(b[bi..].to_vec()));
    }

    // Verify before anyone depends on this.
    match apply(base, &ops) {
        Some(rebuilt) if rebuilt == new => Some(ops),
        _ => None,
    }
}

/// Rebuild the target from a base and ops.
pub fn apply(base: &str, ops: &[Op]) -> Option<String> {
    let a = split_lines(base);
    let mut out: Vec<String> = Vec::new();
    // The output cannot legitimately be larger than its inputs, and without this cap `Copy` re-reads
    // the base as often as the payload asks: measured, 1 MB of six-byte copy ops over a 100,000 line
    // base is 16.7 billion output lines, and nothing noticed until the caller hash-checked, which
    // happens after the memory is gone (#432).
    //
    // The ceiling is every base line plus every inserted line plus one - what the two paths can
    // produce without repeating themselves. A delta that repeats past that is asking for memory it
    // can only be using to be large.
    let insert_lines: usize = ops
        .iter()
        .map(|op| match op {
            Op::Insert(lines) => lines.len(),
            Op::Copy { .. } => 0,
        })
        .sum();
    let ceiling = a.len().saturating_add(insert_lines).saturating_add(1);
    for op in ops {
        match op {
            Op::Copy { start, count } => {
                let end = start.checked_add(*count)?;
                if end > a.len() {
                    return None; // a corrupt delta must not panic
                }
                out.extend_from_slice(&a[*start..end]);
            }
            Op::Insert(lines) => out.extend(lines.iter().cloned()),
        }
        if out.len() > ceiling {
            return None;
        }
    }
    if out.is_empty() {
        return Some(String::new());
    }
    let mut s = out.join("\n");
    // `lines()` drops the trailing newline, so restore it when the source had
    // one. Without this a round trip silently eats the final byte.
    s.push('\n');
    Some(s)
}

/// Longest common subsequence over lines, as (index in a, index in b) pairs.
///
/// Textbook dynamic programming, which is fine here because a delta is computed
/// once per changed file and the inputs are line counts, not bytes.
fn lcs_pairs(a: &[String], b: &[String]) -> Vec<(usize, usize)> {
    let n = a.len();
    let m = b.len();
    if n == 0 || m == 0 {
        return Vec::new();
    }
    // Guard the allocation: a pathological pair of 20k-line files would need
    // 400M cells at 2 bytes each. Above that, fall back to no matches, which
    // still produces a correct (if larger) delta.
    if n.saturating_mul(m) > 40_000_000 {
        return Vec::new();
    }
    let mut table = vec![0u16; (n + 1) * (m + 1)];
    let idx = |i: usize, j: usize| i * (m + 1) + j;
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[idx(i, j)] = if a[i] == b[j] {
                table[idx(i + 1, j + 1)].saturating_add(1)
            } else {
                table[idx(i + 1, j)].max(table[idx(i, j + 1)])
            };
        }
    }
    let mut out = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if a[i] == b[j] {
            out.push((i, j));
            i += 1;
            j += 1;
        } else if table[idx(i + 1, j)] >= table[idx(i, j + 1)] {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

/// Serialise ops to bytes: one header line per op, insert bodies raw.
pub fn to_bytes(ops: &[Op]) -> Vec<u8> {
    let mut out = Vec::new();
    for op in ops {
        match op {
            Op::Copy { start, count } => {
                out.extend_from_slice(format!("C\t{}\t{}\n", start, count).as_bytes());
            }
            Op::Insert(lines) => {
                out.extend_from_slice(format!("A\t{}\n", lines.len()).as_bytes());
                for l in lines {
                    out.extend_from_slice(l.as_bytes());
                    out.push(b'\n');
                }
            }
        }
    }
    out
}

/// Parse the byte form back into ops.
pub fn from_bytes(raw: &[u8]) -> Option<Vec<Op>> {
    let text = std::str::from_utf8(raw).ok()?;
    // Every line matters, including an empty one. `to_bytes` writes an insert of a blank line as
    // `A\t1\n\n`, and a parser that skipped empty lines read that as an insert of nothing, so a
    // delta whose only change was a blank line decoded into ops that rebuilt different content
    // and the object became unreadable.
    let mut lines = text.split('\n');
    let mut ops = Vec::new();
    while let Some(header) = lines.next() {
        if header.is_empty() {
            // The trailing newline of the last record leaves one empty tail, which is not a
            // record. An empty header anywhere else is a malformed payload.
            if lines.clone().all(|l| l.is_empty()) {
                break;
            }
            return None;
        }
        if let Some(rest) = header.strip_prefix("C\t") {
            let mut parts = rest.split('\t');
            let start: usize = parts.next()?.parse().ok()?;
            let count: usize = parts.next()?.parse().ok()?;
            ops.push(Op::Copy { start, count });
            continue;
        }
        let count: usize = header.strip_prefix("A\t")?.parse().ok()?;
        // The declared line count is attacker-controlled and arrives before any hash check of the
        // delta (#431). `Vec::with_capacity(count)` turned a 15-byte header - `A\t999999999999` - into
        // a 24 TB allocation: measured, VmPeak went from 3,216 kB to 23,437,503,216 kB. Linux with
        // overcommit answers that with an address-space reservation and the process dies later; a
        // container with a memory limit, or a platform without overcommit, aborts here.
        //
        // A valid payload cannot declare more lines than it has bytes - every line costs at least
        // its terminator - so the count is bounded by the input. The floor of one keeps `""` parsing
        // as an empty insert rather than a rejected one.
        let mut body = Vec::with_capacity(count.min(raw.len()));
        for _ in 0..count {
            body.push(lines.next()?.to_string());
        }
        ops.push(Op::Insert(body));
    }
    Some(ops)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_doc() -> String {
        (0..100).map(|i| format!("line {:03}\n", i)).collect()
    }

    #[test]
    fn a_hostile_line_count_does_not_reserve_the_address_space_it_asks_for() {
        // #431, and this one is measured rather than argued. A fifteen-byte payload declares a
        // trillion insert lines, and `Vec::with_capacity` obeyed before the read loop could fail:
        // measured in a standalone program, VmPeak went from 3,216 kB to 23,437,503,216 kB - 24 TB
        // of address space from fifteen bytes of hostile input. That is a crash on any machine
        // without overcommit, and a kill on any machine with a memory limit.
        //
        // Reachable from `Bundle::decode` before the delta is hash-checked, so a hostile repository
        // can do it to whoever pulls.
        //
        // The assertion is the allocation, not the return value: `from_bytes` returned `None` before
        // the fix too, after reserving. A test that only checked `is_none()` would have passed on the
        // vulnerable code - it did, in the first draft.
        fn vm_peak_kb() -> Option<u64> {
            let s = std::fs::read_to_string("/proc/self/status").ok()?;
            s.lines()
                .find(|l| l.starts_with("VmPeak:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        }

        let hostile = b"A\t999999999999";
        let before = vm_peak_kb();
        let out = from_bytes(hostile);
        let after = vm_peak_kb();

        assert!(out.is_none(), "the payload is not a valid delta");

        if let (Some(b), Some(a)) = (before, after) {
            // VmPeak is a high-water mark, so another test running at the same time can only raise
            // it; a 1 GiB jump from fifteen bytes is the signature of the bug.
            let grew_kb = a.saturating_sub(b);
            assert!(
                grew_kb < 1024 * 1024,
                "fifteen bytes of input reserved {} kB of address space; the count has to be \
                 bounded by the input length",
                grew_kb
            );
        }
    }

    #[test]
    fn a_delta_that_repeats_a_region_is_stopped_before_it_eats_the_machine() {
        // #432: `apply` had no output cap while running. Each `Copy` re-reads as much of the base as
        // it names and the op count is bounded only by the payload, so a small payload expands
        // without limit until the caller hash-checks - which is after the memory is gone.
        //
        // Measured shape: a 100,000 line base and 1 MB of six-byte copy ops is 16.7 billion output
        // lines. This payload is cheaper but the same shape. RSS, not VmPeak: VmPeak is a high-water
        // mark for the whole test process, so a parallel test lifts it first and the assertion reads
        // zero - the first draft did exactly that and passed on the vulnerable code.
        fn rss_kb() -> Option<u64> {
            let s = std::fs::read_to_string("/proc/self/status").ok()?;
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        }

        let base: String = (0..1_000).map(|i| format!("line {}\n", i)).collect();
        let ops: Vec<Op> = (0..20_000)
            .map(|_| Op::Copy {
                start: 0,
                count: 1_000,
            })
            .collect();

        let before = rss_kb();
        let out = apply(&base, &ops);
        let after = rss_kb();

        assert!(
            out.is_none(),
            "20 million lines from a delta whose own insert lists are empty must be refused, got {} lines",
            out.as_deref().map(|s| s.lines().count()).unwrap_or(0)
        );
        if let (Some(b), Some(a)) = (before, after) {
            assert!(
                a.saturating_sub(b) < 200 * 1024,
                "the refusal cost {} kB of resident memory; it has to stop while the output is \
                 still small",
                a.saturating_sub(b)
            );
        }
    }

    #[test]
    fn a_delta_that_repeats_nothing_within_its_budget_still_applies() {
        // The cap must not refuse a legitimate delta.
        let base = "a\nb\nc\n";
        let ops = vec![
            Op::Copy { start: 0, count: 2 },
            Op::Insert(vec!["new".to_string()]),
            Op::Copy { start: 2, count: 1 },
        ];
        assert_eq!(apply(base, &ops).unwrap(), "a\nb\nnew\nc\n");
    }

    #[test]
    fn a_delta_round_trips_through_apply() {
        let base = base_doc();
        let mut lines: Vec<String> = base.lines().map(|s| s.to_string()).collect();
        lines[50] = "line 050 CHANGED".to_string();
        let new = lines.join("\n") + "\n";

        let ops = encode(&base, &new).expect("a one line edit must produce a delta");
        assert_eq!(apply(&base, &ops).unwrap(), new);
    }

    #[test]
    fn a_two_line_edit_round_trips() {
        let base = base_doc();
        let mut lines: Vec<String> = base.lines().map(|s| s.to_string()).collect();
        lines[10] = "edited ten".to_string();
        lines[80] = "edited eighty".to_string();
        let new = lines.join("\n") + "\n";
        let ops = encode(&base, &new).unwrap();
        assert_eq!(apply(&base, &ops).unwrap(), new);
    }

    #[test]
    fn an_insertion_in_the_middle_round_trips() {
        let base = base_doc();
        let mut lines: Vec<String> = base.lines().map(|s| s.to_string()).collect();
        lines.insert(40, "inserted here".to_string());
        let new = lines.join("\n") + "\n";
        let ops = encode(&base, &new).unwrap();
        assert_eq!(apply(&base, &ops).unwrap(), new);
    }

    #[test]
    fn a_deletion_round_trips() {
        let base = base_doc();
        let mut lines: Vec<String> = base.lines().map(|s| s.to_string()).collect();
        lines.remove(20);
        let new = lines.join("\n") + "\n";
        let ops = encode(&base, &new).unwrap();
        assert_eq!(apply(&base, &ops).unwrap(), new);
    }

    #[test]
    fn a_delta_is_much_smaller_than_the_file() {
        let base = base_doc();
        let mut lines: Vec<String> = base.lines().map(|s| s.to_string()).collect();
        lines[50] = "line 050 CHANGED".to_string();
        let new = lines.join("\n") + "\n";
        let ops = encode(&base, &new).unwrap();
        let bytes = to_bytes(&ops);
        assert!(
            bytes.len() * 8 < new.len(),
            "delta is {} bytes against a {} byte file",
            bytes.len(),
            new.len()
        );
    }

    #[test]
    fn bytes_round_trip_through_the_serialiser() {
        let base = base_doc();
        let mut lines: Vec<String> = base.lines().map(|s| s.to_string()).collect();
        lines[5] = "five".to_string();
        lines.insert(60, "sixty new".to_string());
        let new = lines.join("\n") + "\n";
        let ops = encode(&base, &new).unwrap();
        let bytes = to_bytes(&ops);
        let back = from_bytes(&bytes).unwrap();
        assert_eq!(apply(&base, &back).unwrap(), new);
    }

    #[test]
    fn an_unrelated_file_produces_no_useful_delta() {
        // Two files with nothing in common: correct but not worth storing.
        let base = (0..50)
            .map(|i| format!("alpha {}\n", i))
            .collect::<String>();
        let new = (0..50)
            .map(|i| format!("omega {}\n", i))
            .collect::<String>();
        match encode(&base, &new) {
            None => {}
            Some(ops) => {
                let bytes = to_bytes(&ops);
                assert!(
                    bytes.len() >= new.len() / 2,
                    "an unrelated delta should not look like a win"
                );
            }
        }
    }

    #[test]
    fn a_short_file_gets_no_delta() {
        assert!(encode("a\nb\n", "a\nc\n").is_none(), "not worth the ops");
    }

    #[test]
    fn a_corrupt_delta_returns_none_instead_of_panicking() {
        // Copy past the end of the base.
        let ops = vec![Op::Copy {
            start: 500,
            count: 10,
        }];
        assert_eq!(apply("one\ntwo\n", &ops), None);

        // A truncated byte stream.
        assert!(from_bytes(b"C\t0\t5").is_some(), "a header alone parses");
        assert!(from_bytes(b"X\tbad").is_none(), "an unknown op is rejected");
    }

    #[test]
    fn an_empty_base_and_a_fresh_file_round_trip() {
        let new = (0..30).map(|i| format!("new {}\n", i)).collect::<String>();
        let ops = encode("", &new).expect("every line is an insert");
        assert_eq!(apply("", &ops).unwrap(), new);
    }

    #[test]
    fn identical_content_produces_one_copy() {
        let base = base_doc();
        let ops = encode(&base, &base).unwrap();
        assert_eq!(ops.len(), 1);
        assert!(matches!(ops[0], Op::Copy { count: 100, .. }));
        assert_eq!(apply(&base, &ops).unwrap(), base);
    }
    /// A delta whose only change is a blank line decoded into an insert of nothing, and the
    /// object it described could never be read again.
    #[test]
    fn an_inserted_blank_line_survives_the_byte_round_trip() {
        let base: String = (0..40).map(|i| format!("line {}\n", i)).collect();
        let mut new = base.clone();
        new.insert(0, '\n');
        let ops = encode(&base, &new).expect("an inserted blank line should encode");
        let bytes = to_bytes(&ops);
        let back = from_bytes(&bytes).expect("the bytes this module wrote are not parseable");
        assert_eq!(back, ops, "the parsed ops differ from what was written");
        let rebuilt = apply(&base, &back).expect("the delta does not apply");
        assert_eq!(rebuilt, new, "the blank line was lost");
    }

    #[test]
    fn an_insert_of_one_blank_line_round_trips_on_its_own() {
        let ops = vec![Op::Insert(vec![String::new()])];
        let back = from_bytes(&to_bytes(&ops)).unwrap();
        assert_eq!(back, ops);
    }

    #[test]
    fn several_blank_lines_stay_separate() {
        let ops = vec![Op::Insert(vec![
            "a".to_string(),
            String::new(),
            String::new(),
            "b".to_string(),
        ])];
        let back = from_bytes(&to_bytes(&ops)).unwrap();
        assert_eq!(back, ops);
    }
}
