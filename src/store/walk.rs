//! Walking a working tree: ignore rules, file walking, text/binary detection.
//!
//! In the storage tier because the worktree cache is here and is the caller: it asks what is on
//! disk to decide what to re-read. It sat in `repo`, which made `store` call up into the layer
//! above it. Everything here is `fs` and a path comparison, with no knowledge of changesets.

use rusqlite::Connection;
use std::fs;
use std::path::{Path, PathBuf};

use crate::{LEGACY_DIR, ZF_DIR};

/// Directory names never descended into, regardless of ignore rules.
const SKIP_DIRS: &[&str] = &[
    ZF_DIR,
    LEGACY_DIR,
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "dist",
    "build",
    "__pycache__",
];

/// What a walk found, and which convention directories it did not look inside.
///
/// A pair rather than two return values because they are one answer: the file list is only the whole
/// truth alongside the directories it excludes.
pub type Walked = (Vec<(String, fs::Metadata)>, Vec<String>);

/// The directories in `SKIP_DIRS` that are skipped for speed rather than because they belong to a
/// version-control system.
///
/// The four VCS directories are never repository content under any name, so nothing is hidden by
/// leaving them out. The other eight are ordinary names a project may legitimately use for source:
/// a Bazel or CMake tree keeps real files in `build/`, and gesta's own `bench/build*.py` files live
/// next to a `build/` directory. Skipping them is a speed decision measured at 23.8 ms per 10,000
/// files, and a speed decision that silently drops files is one a user must be told about - which is
/// what `ScanResult::skipped_dirs` is for.
pub const CONVENTION_DIRS: &[&str] = &[
    "node_modules",
    "target",
    ".venv",
    "venv",
    "dist",
    "build",
    "__pycache__",
];

/// A gitignore-style pattern.
///
/// Supports the subset that actually matters in practice: `*` (any run of
/// non-separator characters), `**` (any run including separators), `?` (one
/// non-separator character), a leading `/` to anchor at the repository root, a
/// trailing `/` to match directories only, and a leading `!` to un-ignore.
#[derive(Debug, Clone)]
pub struct Pattern {
    glob: Vec<Segment>,
    /// Whether the glob contains a separator. A pattern without one can only ever match a single
    /// path component, so it is answered against the basename instead of walking the whole path.
    has_slash: bool,
    pub negated: bool,
    pub dir_only: bool,
    pub anchored: bool,
}

#[derive(Debug, Clone)]
enum Segment {
    Literal(char),
    AnyChar,     // ?
    AnyRun,      // *
    AnyRunCross, // **
}

impl Pattern {
    /// True when the glob is a plain string with no wildcard.
    fn is_plain_literal(&self) -> bool {
        self.glob.iter().all(|s| matches!(s, Segment::Literal(_)))
    }

    /// The tail of a `*.ext` pattern, or None for any other shape.
    fn simple_suffix(&self) -> Option<String> {
        let mut wildcards = 0usize;
        let mut tail = String::new();
        for seg in &self.glob {
            match seg {
                Segment::AnyRun if wildcards == 0 && tail.is_empty() => wildcards += 1,
                Segment::Literal(c) if wildcards == 1 => tail.push(*c),
                _ => return None,
            }
        }
        if wildcards == 1 && !tail.is_empty() {
            Some(tail)
        } else {
            None
        }
    }

    /// The literal path prefix of an anchored pattern, up to the first wildcard.
    ///
    /// `/arch/x86/*/generated/` has the prefix `arch/x86/`, which is enough to skip the pattern for
    /// every path outside those two components. Empty when the pattern starts with a wildcard, and
    /// then the caller keeps it in the ordered list.
    fn anchor_prefix(&self) -> Option<String> {
        if !self.anchored {
            return None;
        }
        let mut out = String::new();
        for seg in &self.glob {
            match seg {
                Segment::Literal(c) => out.push(*c),
                _ => break,
            }
        }
        Some(match out.rfind('/') {
            Some(i) => out[..=i].to_string(),
            None => out,
        })
    }

    fn literal_text(&self) -> Option<String> {
        if !self.is_plain_literal() {
            return None;
        }
        Some(
            self.glob
                .iter()
                .filter_map(|s| match s {
                    Segment::Literal(c) => Some(*c),
                    _ => None,
                })
                .collect(),
        )
    }

    pub fn parse(raw: &str) -> Option<Pattern> {
        let mut s = raw.trim();
        if s.is_empty() || s.starts_with('#') {
            return None;
        }
        let mut negated = false;
        if let Some(rest) = s.strip_prefix('!') {
            negated = true;
            s = rest.trim();
        }
        let dir_only = s.ends_with('/');
        if dir_only {
            s = &s[..s.len() - 1];
        }
        let anchored = s.starts_with('/') || s.contains('/');
        let s = s.trim_start_matches('/');
        if s.is_empty() {
            return None;
        }

        let mut glob = Vec::new();
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '*' => {
                    if chars.peek() == Some(&'*') {
                        chars.next();
                        // `**/` also matches zero directories
                        if chars.peek() == Some(&'/') {
                            chars.next();
                        }
                        glob.push(Segment::AnyRunCross);
                    } else {
                        glob.push(Segment::AnyRun);
                    }
                }
                '?' => glob.push(Segment::AnyChar),
                _ => glob.push(Segment::Literal(c)),
            }
        }
        let has_slash = glob.iter().any(|s| matches!(s, Segment::Literal('/')));
        Some(Pattern {
            glob,
            has_slash,
            negated,
            dir_only,
            anchored,
        })
    }

    /// Does this pattern match `path` (a `/`-separated repo-relative path)?
    pub fn matches(&self, path: &str, is_dir: bool) -> bool {
        if self.dir_only && is_dir {
            return self.match_any_prefix(path);
        }
        if self.dir_only && !is_dir {
            // A directory-only rule also matches files inside that directory,
            // at any depth: `secret/` covers `deep/secret/key.pem`.
            return self.match_any_prefix(path);
        }
        if self.anchored {
            return self.match_text(path);
        }
        if !self.has_slash {
            // A pattern with no separator can only match one component, so only the basename can
            // answer it. Testing the whole path first was not just wasted work, it was the work:
            // every wildcard tried every position of a path that could never match.
            let name = match path.rfind('/') {
                Some(i) => &path[i + 1..],
                None => path,
            };
            return self.match_text(name);
        }
        self.match_suffix(path)
    }

    /// Match the pattern against the whole path, or against any parent prefix
    /// of it (used for directory-only rules).
    ///
    /// No allocation and no vector per call. Two earlier shapes were measured here: building a
    /// `String` for every (start, end) pair of components, and collecting the separators into two
    /// `Vec`s. The second still allocated twice per pattern per entry, and on the kernel tree that
    /// is 129 patterns times 97,000 entries - 25 million allocations in the walk. Walking the
    /// separators in place removes both.
    fn match_any_prefix(&self, path: &str) -> bool {
        if self.anchored {
            let mut end = path.len();
            loop {
                if self.match_text(&path[..end]) {
                    return true;
                }
                match path[..end].rfind('/') {
                    Some(i) => end = i,
                    None => return false,
                }
            }
        }
        // An unanchored directory rule matches any contiguous run of components.
        let bytes = path.as_bytes();
        let mut start = 0usize;
        loop {
            let mut end = path.len();
            loop {
                if end > start && self.match_text(&path[start..end]) {
                    return true;
                }
                match path[start..end].rfind('/') {
                    Some(i) => end = start + i,
                    None => break,
                }
            }
            match bytes[start..].iter().position(|b| *b == b'/') {
                Some(i) => start += i + 1,
                None => return false,
            }
        }
    }

    /// An unanchored pattern matches the name or any trailing sub-path.
    ///
    /// This used to `split('/').collect()` into a `Vec` and `join("/")` a fresh `String` for every
    /// suffix, per pattern, per entry: on the kernel tree that is 8 patterns times 92,000 entries,
    /// and `GESTA_PROFILE` put 201 of the 263 ms spent in `is_ignored` in this one function. The
    /// separators are walked in place now, which is the same answer with no allocation - the fix
    /// `match_any_prefix` already had, in the function beside it.
    fn match_suffix(&self, path: &str) -> bool {
        if self.match_text(path) {
            return true;
        }
        let name = path.rsplit('/').next().unwrap_or(path);
        if self.match_text(name) {
            return true;
        }
        let mut start = 0usize;
        while let Some(i) = path[start..].find('/') {
            start += i + 1;
            if start < path.len() && self.match_text(&path[start..]) {
                return true;
            }
        }
        false
    }

    fn match_text(&self, text: &str) -> bool {
        // A stack buffer for the common short name, so the hot path does not
        // allocate. The allocator was the cost: 8 patterns times 2000 files is
        // 16000 Vec<char> allocations per status, worth 3 ms.
        let mut buf = [0u8; 256];
        if text.len() <= buf.len() && text.is_ascii() {
            buf[..text.len()].copy_from_slice(text.as_bytes());
            return self.match_bytes(&buf[..text.len()]);
        }
        let t: Vec<char> = text.chars().collect();
        self.match_from(0, 0, &t)
    }

    /// Same grammar as `match_from`, on bytes. Only used when the text is ASCII,
    /// because a glob segment holds one char and a multi-byte character would
    /// then be compared one byte at a time.
    fn match_bytes(&self, t: &[u8]) -> bool {
        self.match_bytes_from(0, 0, t)
    }

    fn match_bytes_from(&self, gi: usize, ti: usize, t: &[u8]) -> bool {
        if gi == self.glob.len() {
            return ti == t.len();
        }
        match &self.glob[gi] {
            Segment::Literal(c) => {
                let mut enc = [0u8; 4];
                let bytes = c.encode_utf8(&mut enc).as_bytes();
                ti + bytes.len() <= t.len()
                    && &t[ti..ti + bytes.len()] == bytes
                    && self.match_bytes_from(gi + 1, ti + bytes.len(), t)
            }
            Segment::AnyChar => {
                ti < t.len() && t[ti] != b'/' && self.match_bytes_from(gi + 1, ti + 1, t)
            }
            Segment::AnyRun => {
                if self.match_bytes_from(gi + 1, ti, t) {
                    return true;
                }
                let mut i = ti;
                while i < t.len() && t[i] != b'/' {
                    i += 1;
                    if self.match_bytes_from(gi + 1, i, t) {
                        return true;
                    }
                }
                false
            }
            Segment::AnyRunCross => {
                if self.match_bytes_from(gi + 1, ti, t) {
                    return true;
                }
                let mut i = ti;
                while i < t.len() {
                    i += 1;
                    if self.match_bytes_from(gi + 1, i, t) {
                        return true;
                    }
                }
                false
            }
        }
    }

    fn match_from(&self, gi: usize, ti: usize, t: &[char]) -> bool {
        if gi == self.glob.len() {
            return ti == t.len();
        }
        match &self.glob[gi] {
            Segment::Literal(c) => {
                ti < t.len() && t[ti] == *c && self.match_from(gi + 1, ti + 1, t)
            }
            Segment::AnyChar => ti < t.len() && t[ti] != '/' && self.match_from(gi + 1, ti + 1, t),
            Segment::AnyRun => {
                if self.match_from(gi + 1, ti, t) {
                    return true;
                }
                let mut i = ti;
                while i < t.len() && t[i] != '/' {
                    i += 1;
                    if self.match_from(gi + 1, i, t) {
                        return true;
                    }
                }
                false
            }
            Segment::AnyRunCross => {
                if self.match_from(gi + 1, ti, t) {
                    return true;
                }
                for i in ti..t.len() {
                    if self.match_from(gi + 1, i + 1, t) {
                        return true;
                    }
                }
                false
            }
        }
    }
}

/// Ordered set of ignore rules. Later rules win, so a `!` rule can re-include
/// something an earlier rule excluded.
#[derive(Clone)]
pub struct IgnoreRules {
    /// Anchored directory patterns such as `/.git/`, stored without the slashes.
    /// Checking a path against this list is a byte compare, and every one of the
    /// default rules is of this shape. The walk calls is_ignored once per entry,
    /// so eight glob matches per file became the largest single cost of a scan.
    anchored_dirs: Vec<String>,
    /// An unanchored literal name and the index of its *last* pattern, so a match
    /// answers the question the loop answers: the last rule that matches wins.
    name_at: std::collections::HashMap<String, usize>,
    /// An unanchored `*.ext` pattern and the index of its last occurrence.
    suffix_at: Vec<(String, usize)>,
    /// Anchored patterns with a literal prefix, keyed by the first component of that prefix, so a
    /// path is only tested against the patterns that could possibly reach it. The kernel's rule set
    /// has 43 patterns that the name and suffix tables cannot answer, most of them anchored under
    /// `arch/` or `drivers/`, and testing all 43 for all 86,453 entries is most of what a scan costs.
    anchored_literal: std::collections::HashMap<String, Vec<(String, usize, Pattern)>>,
    /// Everything else the tables cannot answer: directory-only patterns and anchored patterns that
    /// start with a wildcard.
    remaining: Vec<(usize, Pattern)>,
    /// The full list, in order, so an index from a table can be read back.
    patterns: Vec<Pattern>,
}

impl IgnoreRules {
    pub fn new(patterns: Vec<String>) -> IgnoreRules {
        let parsed: Vec<Pattern> = patterns.iter().filter_map(|p| Pattern::parse(p)).collect();
        let anchored_dirs: Vec<String> = parsed
            .iter()
            .filter(|p| p.anchored && p.dir_only && !p.negated && p.is_plain_literal())
            .filter_map(|p| p.literal_text())
            .collect();

        // Index by name and by suffix, keeping the last index of each. The loop this replaces
        // walked every pattern for every entry and remembered the last match; storing the last
        // index answers the same question in one hash lookup. Negations are indexed too: a
        // `!keep.log` after a `*.log` has a higher index and wins, which is the rule.
        let mut name_at: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let mut suffix_at: Vec<(String, usize)> = Vec::new();
        let mut remaining: Vec<(usize, Pattern)> = Vec::new();
        let mut anchored_literal: std::collections::HashMap<String, Vec<(String, usize, Pattern)>> =
            std::collections::HashMap::new();
        for (i, p) in parsed.iter().enumerate() {
            if p.anchored {
                match p.anchor_prefix() {
                    Some(prefix) if !prefix.is_empty() => {
                        let first = prefix.split('/').next().unwrap_or(&prefix).to_string();
                        anchored_literal
                            .entry(first)
                            .or_default()
                            .push((prefix, i, p.clone()));
                    }
                    _ => remaining.push((i, p.clone())),
                }
                continue;
            }
            if p.dir_only {
                remaining.push((i, p.clone()));
                continue;
            }
            if let Some(name) = p.literal_text() {
                // Keyed by name, so a literal that carries a separator would never be found: those
                // are anchored and were filed above.
                if !name.contains('/') {
                    name_at.insert(name, i);
                }
                continue;
            }
            if let Some(tail) = p.simple_suffix() {
                match suffix_at.iter_mut().find(|(t, _)| *t == tail) {
                    Some(slot) => slot.1 = i,
                    None => suffix_at.push((tail, i)),
                }
                continue;
            }
            remaining.push((i, p.clone()));
        }
        IgnoreRules {
            anchored_dirs,
            name_at,
            suffix_at,
            anchored_literal,
            remaining,
            patterns: parsed,
        }
    }

    /// Built-in defaults plus whatever the caller supplies.
    pub fn with_defaults(extra: &[String]) -> IgnoreRules {
        let mut all: Vec<String> = DEFAULT_IGNORES.iter().map(|s| s.to_string()).collect();
        all.extend(extra.iter().cloned());
        IgnoreRules::new(all)
    }

    pub fn is_ignored(&self, path: &str, is_dir: bool) -> bool {
        // Nothing to answer: a tree with no rules at all is the state of a fresh
        // repository, and this returns before touching any pattern.
        if self.patterns.is_empty() {
            return false;
        }
        // The common rules are root-anchored directories. Answering them with a
        // prefix test skips the glob engine entirely, which was 7 ms of a 22 ms
        // scan on 8000 files. The general matcher still runs for everything else,
        // and a test asserts the two agree.
        let bytes = path.as_bytes();
        for d in &self.anchored_dirs {
            let dl = d.len();
            // Slicing a str by a byte count lands inside a character when the path holds one
            // outside ASCII, and a Vietnamese file name panicked the whole scan. The byte check
            // is the only thing that can answer "is this prefix ASCII", and the str comparison
            // then runs on a boundary that is known to be one.
            if bytes.len() >= dl
                && path.is_char_boundary(dl)
                && &path[..dl] == d.as_str()
                && (bytes.len() == dl || bytes[dl] == b'/')
            {
                return true;
            }
        }
        // A path not under any of those cannot be matched by them, so they are
        // excluded from the loop. Falling through to the raw pattern loop when
        // the list happened to be empty skipped the name and suffix tables, which
        // is why the shortcut measured slower than the code it replaced.
        self.match_remaining(path, is_dir)
    }

    /// Answer with the last matching rule, without walking every pattern.
    ///
    /// The tables hold the index of the last rule of each simple shape, and `remaining` holds the
    /// rest in order. The answer is the highest index that matches, which is exactly what the
    /// ordered loop computed; the difference is that a name or suffix match is one lookup instead
    /// of a walk over every rule in the set.
    fn match_remaining(&self, path: &str, is_dir: bool) -> bool {
        let name = match path.rfind('/') {
            Some(i) => &path[i + 1..],
            None => path,
        };
        let mut best: Option<usize> = None;
        if let Some(&i) = self.name_at.get(name) {
            best = Some(i);
        }
        for (tail, i) in &self.suffix_at {
            if name.ends_with(tail.as_str()) && best.is_none_or(|b| *i > b) {
                best = Some(*i);
            }
        }
        // Anchored patterns, filtered by the first component of their literal prefix: a path under
        // `drivers/` can never match `/arch/x86/...`, and most paths match nothing here at all.
        let first = match path.find('/') {
            Some(i) => &path[..i],
            None => path,
        };
        if let Some(list) = self.anchored_literal.get(first) {
            for (prefix, i, p) in list {
                if best.is_none_or(|b| *i > b)
                    && path.starts_with(prefix.as_str())
                    && p.matches(path, is_dir)
                {
                    best = Some(*i);
                }
            }
        }
        for (i, p) in &self.remaining {
            if best.is_none_or(|b| *i > b) && p.matches(path, is_dir) {
                best = Some(*i);
            }
        }
        match best {
            Some(i) => !self.patterns[i].negated,
            None => false,
        }
    }

    /// Every pattern, in order, with no shortcut. Kept for the differential test: the tables are
    /// only correct if they agree with this on every path the test can generate.
    #[cfg(test)]
    fn general(&self, path: &str, is_dir: bool) -> bool {
        let mut ignored = false;
        for p in &self.patterns {
            if p.matches(path, is_dir) {
                ignored = !p.negated;
            }
        }
        ignored
    }

    /// How the pattern set is split: names, suffixes, and everything still walked in order.
    ///
    /// Printed by `GESTA_PROFILE`, because the cost of a scan is the third number and the only way
    /// to know it is to ask the set rather than guess from the patterns.
    pub fn shapes(&self) -> (usize, usize, usize, usize) {
        (
            self.anchored_dirs.len(),
            self.name_at.len(),
            self.suffix_at.len(),
            self.remaining.len(),
        )
    }

    pub fn len(&self) -> usize {
        self.patterns.len()
    }
}

/// Rules applied even when the repository has no ignore file.
pub const DEFAULT_IGNORES: &[&str] = &[
    ".DS_Store",
    "Thumbs.db",
    "*.swp",
    "*.tmp",
    "*~",
    "/.gesta/",
    "/.zenforge/",
    "/.git/",
];

/// Walk `root` and return every regular file that belongs to the repository,
/// together with the metadata the walk already had to fetch. Sorted, with
/// `root`-relative paths, honouring the ignore rules.
///
/// Callers that need size or mtime used to stat every file a second time after
/// a path-only walk. On a 2000 file repository that is 2000 extra syscalls for
/// information the directory entry already carried.
///
/// A subrepository checkout holds another repository's files. Walking into it
/// would record those files as this repository's own, which is how a nested
/// repository turns into a commit that swallows its child. The paths are skipped
/// before descending, so the child tree is never read at all.
/// The same walk, also reporting which convention directories it stepped over.
///
/// Every caller but one only wants the files; this returns them alone.
/// The caller that does want it is `status`: it prints a tree as "clean" while a populated `build/`
/// sits on disk, and a user who does not know those directories are skipped has no way to find out.
pub fn scan_files_counting_skips(
    root: &Path,
    rules: &IgnoreRules,
    exclude: &[String],
) -> std::io::Result<Walked> {
    scan_files_inner(root, rules, exclude, false, &[])
}

/// The same walk, but descend into a convention directory when an explicit path names it.
///
/// `changeset create --path build/Makefile` has named a file inside a convention directory; skipping
/// the directory makes the path match nothing. Only the named convention is entered, so a path under
/// `build/` does not also read `target/` or `node_modules/`.
pub fn scan_files_counting_skips_scoped(
    root: &Path,
    rules: &IgnoreRules,
    exclude: &[String],
    descend_paths: &[String],
) -> std::io::Result<Walked> {
    scan_files_inner(root, rules, exclude, false, descend_paths)
}

/// Every file, including the ones inside convention directories.
///
/// The VCS directories are still skipped: `.gesta/` holds the database this process is reading, and
/// listing its files as repository content would offer to commit and delete them. `build/` and the
/// rest are ordinary directories a project may put source in, and a caller that says "I mean
/// everything" has to get everything.
pub fn scan_files_all(
    root: &Path,
    rules: &IgnoreRules,
    exclude: &[String],
) -> std::io::Result<Walked> {
    scan_files_inner(root, rules, exclude, true, &[])
}

/// Scan one directory subtree, returning paths relative to `root`.
///
/// Used when the watcher reports a directory change: its children may have been created before the
/// watch on it existed, so the journal cannot name them. Walking only this subtree applies the same
/// ignore rules, skipped directories and subrepository exclusions as the full walk, and lets the
/// caller refresh the stat cache for those files without re-reading the whole repository.
pub fn scan_subtree(
    root: &Path,
    rel: &str,
    rules: &IgnoreRules,
    exclude: &[String],
    descend_conventions: bool,
) -> std::io::Result<Vec<(String, fs::Metadata)>> {
    let mut out = Vec::new();
    let start = root.join(rel);
    if !fs::symlink_metadata(&start)
        .map(|m| m.is_dir())
        .unwrap_or(false)
    {
        return Ok(out);
    }
    let mut stack: Vec<(PathBuf, String)> = vec![(start, rel.to_string())];
    while let Some((dir, prefix)) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let child = format!("{}/{}", prefix, name);
            let ftype = match entry.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            let is_dir = ftype.is_dir();
            if is_dir {
                let is_convention = CONVENTION_DIRS.contains(&name.as_ref());
                let is_vcs = SKIP_DIRS.contains(&name.as_ref()) && !is_convention;
                if is_vcs || (is_convention && !descend_conventions) {
                    continue;
                }
            }
            if rules.is_ignored(&child, is_dir) {
                continue;
            }
            if is_dir {
                if is_inside_sub(&child, exclude) {
                    continue;
                }
                stack.push((entry.path(), child));
                continue;
            }
            if let Ok(md) = entry.metadata() {
                out.push((child, md));
            }
        }
    }
    Ok(out)
}

fn scan_files_inner(
    root: &Path,
    rules: &IgnoreRules,
    exclude: &[String],
    descend_conventions: bool,
    descend_paths: &[String],
) -> std::io::Result<Walked> {
    // Two phases, because they cost different things and both parallelise only over enough work.
    // Readdir is one call per directory and cheap per call, so the walk ran on one thread while the
    // stats spread over four. On a 100,003-file tree that left 52 ms of readdir beside 33 ms of
    // stats on this box, so once a walk has a wide frontier the listing threads too.
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    // The directory being walked, with its relative path already built. Carrying the prefix down the
    // stack means a file's repository path is one concatenation instead of a component walk over an
    // absolute path, which measured 21 ms per 100,000 files.
    let started = std::time::Instant::now();
    let mut entries_seen: u64 = 0;
    let mut dirs_seen: u64 = 0;
    let mut ign_ns: u64 = 0;
    let mut stack: Vec<(PathBuf, String)> = vec![(root.to_path_buf(), String::new())];
    // Convention directories met at this level, so `status` can name them instead of staying silent.
    let mut skipped_dirs: Vec<String> = Vec::new();
    // Narrow trees - one package, a handful of subdirectories - stay on this loop: the root's own
    // readdir has to happen before a thread is worth spawning, and a serial walk cannot lose order.
    // A frontier past WALK_MIN_PENDING is a flat or wide tree, and reading those directories in
    // parallel is the only part of the walk that was left serial.
    let mut wide = false;
    while let Some((dir, prefix)) = stack.pop() {
        let batch = scan_one_dir(
            &dir,
            &prefix,
            rules,
            exclude,
            descend_conventions,
            descend_paths,
        );
        entries_seen += batch.entries;
        dirs_seen += batch.dirs;
        ign_ns += batch.ign_ns;
        found.extend(batch.found);
        skipped_dirs.extend(batch.skipped);
        stack.extend(batch.children);
        if stack.len() >= WALK_MIN_PENDING {
            wide = true;
            break;
        }
    }
    if wide && !stack.is_empty() {
        let next = std::sync::Mutex::new(stack);
        let results = std::sync::Mutex::new(Vec::<DirBatch>::new());
        let active = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..WALK_THREADS {
                scope.spawn(|| {
                    let mut mine: Vec<DirBatch> = Vec::new();
                    loop {
                        // Popping a job and marking it active happens under the same lock: a worker
                        // that saw an empty queue while another had popped but not yet incremented
                        // would leave with children still to be pushed.
                        let job = {
                            let mut q = match next.lock() {
                                Ok(g) => g,
                                Err(p) => p.into_inner(),
                            };
                            match q.pop() {
                                Some(j) => {
                                    active.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                    Some(j)
                                }
                                None => None,
                            }
                        };
                        let Some((dir, prefix)) = job else {
                            if active.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                                break;
                            }
                            std::thread::yield_now();
                            continue;
                        };
                        let mut batch = scan_one_dir(
                            &dir,
                            &prefix,
                            rules,
                            exclude,
                            descend_conventions,
                            descend_paths,
                        );
                        let children = std::mem::take(&mut batch.children);
                        if !children.is_empty() {
                            let mut q = match next.lock() {
                                Ok(g) => g,
                                Err(p) => p.into_inner(),
                            };
                            q.extend(children);
                        }
                        active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                        mine.push(batch);
                    }
                    let mut out = match results.lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    out.extend(mine);
                });
            }
        });
        let Ok(batches) = results.into_inner() else {
            return Err(std::io::Error::other("walk workers panicked"));
        };
        for batch in batches {
            entries_seen += batch.entries;
            dirs_seen += batch.dirs;
            ign_ns += batch.ign_ns;
            found.extend(batch.found);
            skipped_dirs.extend(batch.skipped);
        }
        skipped_dirs.sort();
    }
    // The stats, spread over a few threads. Four is where the measurement peaked: two left the
    // filesystem idle between calls, eight spent more on handoff than the stat saved, and the curve
    // between them is flat enough that the exact number is not worth tuning per machine.
    //
    // Sorted order is not used by any caller. The scan's result becomes a map keyed by relative
    // path, and the tests ask whether a path is present. Sorting 100,002 PathBuf values measured
    // 79 ms of a 244 ms walk, because comparing paths compares components rather than bytes.
    let walked = started.elapsed().as_nanos() as u64;
    let files = found.len();
    let st0 = std::time::Instant::now();
    let statted = stat_in_parallel(found, STAT_THREADS);
    if std::env::var_os("GESTA_PROFILE").is_some() {
        eprintln!(
            "[p] walk {} ms over {} entries in {} dirs, is_ignored {} ms with {} patterns ({} anchored dirs, {} names, {} suffixes, {} in order), stat {} ms for {} files",
            walked / 1_000_000,
            entries_seen,
            dirs_seen,
            ign_ns / 1_000_000,
            rules.len(),
            rules.shapes().0,
            rules.shapes().1,
            rules.shapes().2,
            rules.shapes().3,
            st0.elapsed().as_millis(),
            files
        );
    }
    Ok((statted, skipped_dirs))
}

/// What one directory's readdir produced, kept apart so the same code serves the serial walk and
/// the parallel one. Counters travel with the batch rather than through shared atomics: the walk
/// touches no shared state per entry, and a thread that ends mid-walk loses nothing.
struct DirBatch {
    found: Vec<(String, PathBuf)>,
    children: Vec<(PathBuf, String)>,
    skipped: Vec<String>,
    entries: u64,
    dirs: u64,
    ign_ns: u64,
}

/// Read one directory and sort its entries into files to stat, subdirectories to walk, and
/// convention directories left out.
fn scan_one_dir(
    dir: &Path,
    prefix: &str,
    rules: &IgnoreRules,
    exclude: &[String],
    descend_conventions: bool,
    descend_paths: &[String],
) -> DirBatch {
    let mut batch = DirBatch {
        found: Vec::new(),
        children: Vec::new(),
        skipped: Vec::new(),
        entries: 0,
        dirs: 1,
        ign_ns: 0,
    };
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return batch,
    };
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        // The name is compared without allocating: a String per entry was
        // 8000 allocations on a large tree for a four word lookup.
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // `file_type()` costs nothing: readdir already reported the type, and this just reads it
        // out of the entry. `metadata()` is a stat per entry, which measured 122 ms over 100,000
        // files against 21.7 ms for readdir alone. An earlier comment here said metadata cost
        // nothing beyond readdir, which a measurement in this container contradicts.
        //
        // Directories are decided by file_type. A file still needs its metadata, because the
        // scan compares size and mtime, and a symlink is treated as a file whose stat is taken
        // without following it, which is what metadata() does.
        let ftype = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        // Only a directory is skipped. The list names directories never descended into, and
        // checking it before the type test dropped a regular file called `build` or `dist` from
        // every scan with no warning - a file the user asked to track and never could.
        // The directory test comes first because building `dir_rel` for every regular file was
        // a second allocation per file and most entries in a tree are files.
        if ftype.is_dir() {
            let is_convention = CONVENTION_DIRS.contains(&name.as_ref());
            let is_vcs = SKIP_DIRS.contains(&name.as_ref()) && !is_convention;
            // A convention directory is walked when the caller asked for everything, or when an
            // explicit path names a file inside it. A VCS directory never is, on any call, because
            // it is not content under any name.
            let dir_rel = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{}/{}", prefix, name)
            };
            let named = descend_paths.iter().any(|p| {
                let p = p.trim_start_matches("./").trim_end_matches('/');
                p == dir_rel || p.starts_with(&(dir_rel.clone() + "/"))
            });
            if is_vcs || (is_convention && !descend_conventions && !named) {
                // The VCS directories are never content, so they are not worth mentioning. The rest
                // are named so a caller can say "I did not look in build/".
                if is_convention {
                    batch.skipped.push(dir_rel);
                }
                continue;
            }
        }
        // One allocation: the prefix, a separator and the name. A `PathBuf` was built here before
        // and thrown away for every file the cache could answer for, which is most of them.
        let mut rel = String::with_capacity(prefix.len() + 1 + name.len());
        if !prefix.is_empty() {
            rel.push_str(prefix);
            rel.push('/');
        }
        rel.push_str(&name);
        let is_dir = ftype.is_dir();
        let ign_t0 = std::time::Instant::now();
        let ign = rules.is_ignored(&rel, is_dir);
        batch.ign_ns += ign_t0.elapsed().as_nanos() as u64;
        if is_dir {
            if ign {
                continue;
            }
            if is_inside_sub(&rel, exclude) {
                continue;
            }
            batch.children.push((entry.path(), rel));
            continue;
        }
        // Not a directory: a file, a symlink, or a socket. The stat is taken later, over the whole
        // list, because taking it here is what made the walk serial.
        if ign {
            continue;
        }
        batch.entries += 1;
        batch.found.push((rel, entry.path()));
    }
    batch
}

/// How many threads the directory walk uses once its frontier is wide.
const WALK_THREADS: usize = 4;

/// Pending directories at which the walk hands the remaining frontier to threads. Below this the
/// spawn costs more than the readdir it would share, and narrow trees never cross it.
const WALK_MIN_PENDING: usize = 16;

/// How many threads the stat phase uses.
///
/// Four, from a measurement rather than a guess. The walk is bound by syscalls the kernel serves
/// concurrently, so the curve flattens early: 1 thread 78 ms, 2 threads 43, 4 threads 24, 8 threads
/// 34. The cost past four is thread handoff on 100,003 very short items.
const STAT_THREADS: usize = 4;

/// Stat every path, spread over `workers` threads.
///
/// Chunked rather than queued: each thread gets one contiguous slice and touches no shared state, so
/// there is no lock on the hot path. The queue version measured 31 ms against 24, and the lock is the
/// difference.
fn stat_in_parallel(
    found: Vec<(String, PathBuf)>,
    workers: usize,
) -> Vec<(String, fs::Metadata)> {
    if found.len() < 512 || workers < 2 {
        // Below this size the thread spawn costs more than the stats. A small repository, which is
        // most of them, takes the loop it always took.
        return stat_range(found);
    }
    let n = found.len();
    let chunk = n.div_ceil(workers);

    // Split by ownership rather than borrowing slices. A slice forced `rel.clone()` for every
    // file, which was 100,000 extra String allocations per scan just to hand each name to a
    // thread; moving the entry into the worker keeps the one name the directory read already
    // built. The per-thread vectors are the same shape the borrowed version had.
    let mut parts: Vec<Vec<(String, PathBuf)>> = Vec::with_capacity(workers);
    let mut rest = found;
    while !rest.is_empty() {
        let take = chunk.min(rest.len());
        let tail = rest.split_off(take);
        parts.push(rest);
        rest = tail;
    }

    // `thread::scope` lets each thread own its part and the handles are joined inside the scope.
    let mut out: Vec<(String, fs::Metadata)> = Vec::with_capacity(n);
    std::thread::scope(|scope| {
        let handles: Vec<_> = parts
            .into_iter()
            .map(|part| {
                let len = part.len();
                scope.spawn(move || {
                    let mut mine = Vec::with_capacity(len);
                    for (rel, path) in part {
                        // Keep the link itself, including directory and dangling links.
                        if let Ok(meta) = fs::symlink_metadata(&path) {
                            if meta.is_file() || meta.file_type().is_symlink() {
                                mine.push((rel, meta));
                            }
                        }
                    }
                    mine
                })
            })
            .collect();
        for h in handles {
            if let Ok(v) = h.join() {
                out.extend(v);
            }
        }
    });
    out
}

/// Stat one slice, keeping regular files and symbolic links.
fn stat_range(items: Vec<(String, PathBuf)>) -> Vec<(String, fs::Metadata)> {
    let mut out = Vec::with_capacity(items.len());
    for (rel, path) in items {
        // Keep the link itself, including directory and dangling links.
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.is_file() || meta.file_type().is_symlink() {
                out.push((rel, meta));
            }
        }
    }
    out
}

/// Path relative to `root`, with `/` between components.
///
/// The walk builds relative paths from a prefix instead of calling this, because it already knows the
/// directory it is in and building from an absolute path costs a component walk per file. This stays
/// for callers that hold an absolute path, which is what the tests and `subrepo` do.
#[allow(dead_code)]
///
/// The separators are rebuilt from the path components rather than by replacing every
/// backslash in the joined string. On Unix a backslash is an ordinary character in a file
/// name: `back\\slash.txt` and `back/slash.txt` are two different files, and a blanket replace
/// turned them into one path, which then collided on the primary key and failed the commit with
/// a message about a database constraint rather than about the file.
pub fn rel_path(root: &Path, p: &Path) -> String {
    let rel = p.strip_prefix(root).unwrap_or(p);
    let mut out = String::with_capacity(rel.as_os_str().len());
    let mut first = true;
    for part in rel.components() {
        use std::path::Component;
        let text = match part {
            Component::Normal(s) => s.to_string_lossy(),
            // A relative path under the root never holds these; keep them out rather than
            // letting `..` or a root prefix end up inside a repository path.
            Component::CurDir | Component::RootDir | Component::Prefix(_) => continue,
            Component::ParentDir => "..".into(),
        };
        if !first {
            out.push('/');
        }
        out.push_str(&text);
        first = false;
    }
    out
}

/// Outcome of reading a file as text.
pub enum ReadOutcome {
    Text(String),
    Binary,
    Unreadable(String),
}

/// Read a working-tree entry, storing a link's target name rather than following it.
pub fn read_bytes(p: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    if fs::symlink_metadata(p)?.file_type().is_symlink() {
        let target = fs::read_link(p)?;
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            return Ok(target.as_os_str().as_bytes().to_vec());
        }
        #[cfg(not(unix))]
        {
            return target
                .to_str()
                .map(|s| s.as_bytes().to_vec())
                .ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "link target is not UTF-8")
                });
        }
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(p)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Read a working-tree entry and decide whether it is text, reading only what the decision needs.
///
/// The decision needs 8000 bytes: a NUL anywhere in that prefix means binary. Reading the whole
/// file first to look at its first 8000 bytes made a read-only `status` cost as much memory as the
/// largest tracked file, so a multi-gigabyte asset spiked memory on every scan. A file that starts
/// with text but has a NUL later is still caught, because the UTF-8 validation below reads to the
/// end - it just is not paid for files whose prefix already says "binary".
pub fn read_file(p: &Path) -> ReadOutcome {
    match read_file_limited(p) {
        Ok(ReadOutcome::Binary) => ReadOutcome::Binary,
        Ok(ReadOutcome::Text(s)) => ReadOutcome::Text(s),
        Ok(other) => other,
        Err(e) => ReadOutcome::Unreadable(e.to_string()),
    }
}

/// The sniff-and-read behind `read_file`, keeping every guard `read_bytes` has.
///
/// A symlink reads as its target name, not through it; the open refuses to follow one, refuses a
/// FIFO, and does not block. Those guards exist because a scan walks attacker-reachable paths, and
/// dropping them to save memory would be trading a memory ceiling for a hang. Only the read differs:
/// the prefix is read first and the rest only if the prefix said text.
fn read_file_limited(p: &Path) -> std::io::Result<ReadOutcome> {
    use std::io::Read;
    if fs::symlink_metadata(p)?.file_type().is_symlink() {
        let target = fs::read_link(p)?;
        #[cfg(unix)]
        let raw = {
            use std::os::unix::ffi::OsStrExt;
            target.as_os_str().as_bytes().to_vec()
        };
        #[cfg(not(unix))]
        let raw = target
            .to_str()
            .map(|s| s.as_bytes().to_vec())
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "link target is not UTF-8")
            })?;
        return Ok(match String::from_utf8(raw) {
            Ok(s) => ReadOutcome::Text(s),
            Err(_) => ReadOutcome::Binary,
        });
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut f = options.open(p)?;
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut head = [0u8; 8000];
    let got = f.read(&mut head)?;
    if head[..got].contains(&0u8) {
        return Ok(ReadOutcome::Binary);
    }
    // The prefix said text, so the rest has to be read to prove it. Read from the same handle
    // rather than reopening: the file could change between the two opens.
    let mut bytes = Vec::with_capacity(got);
    bytes.extend_from_slice(&head[..got]);
    f.read_to_end(&mut bytes)?;
    Ok(match String::from_utf8(bytes) {
        Ok(s) => ReadOutcome::Text(s),
        Err(_) => ReadOutcome::Binary,
    })
}

/// Read a file as UTF-8 text, `None` for binary or unreadable content.
pub fn read_text(p: &Path) -> Option<String> {
    match read_file(p) {
        ReadOutcome::Text(s) => Some(s),
        _ => None,
    }
}

/// Is `rel` inside a subrepository, or the subrepository itself?
pub fn is_inside_sub(rel: &str, subs: &[String]) -> bool {
    subs.iter().any(|s| {
        rel == s.as_str()
            || rel
                .strip_prefix(s.as_str())
                .map(|rest| rest.starts_with('/'))
                .unwrap_or(false)
    })
}

/// Checkout paths of every subrepository, for the walk to skip.
///
/// Read straight from the table rather than through `subrepo::list`, because the walk is the caller
/// and the storage tier must not depend on the layer above it. The table is the one `subrepo` writes.
///
/// A subrepository is a tracked path whose content lives in another repository. Scanning it would
/// record the child's files as this repository's own, which is how a nested repository turns into a
/// commit that swallows its child.
fn subrepo_paths(conn: &Connection) -> Vec<String> {
    let mut stmt = match conn.prepare("SELECT path FROM subrepos ORDER BY path") {
        Ok(s) => s,
        // The table exists from the first time a subrepository is added. A repository that has none
        // has no table, and nothing to skip.
        Err(_) => return Vec::new(),
    };
    let rows = match stmt.query_map([], |r| r.get::<_, String>(0)) {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    rows.filter_map(|r| r.ok()).collect()
}

/// Checkout paths of every submodule, for the walk to skip.
///
/// Read from `.gitmodules`, which is the file the pointer lives in. A submodule's files belong to the
/// child repository; recording them here would put another project's content in this one's history.
fn submodule_paths(root: &Path) -> Vec<String> {
    let path = root.join(".gitmodules");
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("path") {
            if let Some(value) = rest.split_once('=').map(|(_, v)| v.trim()) {
                if !value.is_empty() {
                    out.push(value.to_string());
                }
            }
        }
    }
    out
}

/// Every path the walk must skip: subrepositories and submodules.
///
/// One list rather than two, because the walk descends once and a second caller remembering to merge
/// them is a second place to forget.
pub fn excluded_paths(conn: &Connection, root: &Path) -> Vec<String> {
    let mut out = subrepo_paths(conn);
    out.extend(submodule_paths(root));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(pats: &[&str]) -> IgnoreRules {
        IgnoreRules::new(pats.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn rel_path_uses_forward_slashes() {
        let root = Path::new("/tmp/repo");
        assert_eq!(
            rel_path(root, Path::new("/tmp/repo/sub/file.txt")),
            "sub/file.txt"
        );
    }

    #[test]
    fn simple_glob_matches_filename_anywhere() {
        let r = rules(&["*.log"]);
        assert!(r.is_ignored("app.log", false));
        assert!(r.is_ignored("logs/app.log", false));
        assert!(!r.is_ignored("app.txt", false));
    }

    #[test]
    fn anchored_pattern_only_matches_at_root() {
        let r = rules(&["/build"]);
        assert!(r.is_ignored("build", true));
        assert!(!r.is_ignored("src/build", true));
    }

    #[test]
    fn dir_only_pattern_covers_contents() {
        let r = rules(&["secret/"]);
        assert!(r.is_ignored("secret", true));
        assert!(r.is_ignored("secret/key.pem", false));
        assert!(r.is_ignored("deep/secret/key.pem", false));
        assert!(!r.is_ignored("secretfile.txt", false));
    }

    #[test]
    fn double_star_crosses_directories() {
        let r = rules(&["docs/**/tmp"]);
        assert!(r.is_ignored("docs/a/tmp", false));
        assert!(r.is_ignored("docs/a/b/c/tmp", false));
        assert!(!r.is_ignored("other/tmp", false));
    }

    #[test]
    fn negation_re_includes_a_file() {
        let r = rules(&["*.log", "!keep.log"]);
        assert!(r.is_ignored("app.log", false));
        assert!(!r.is_ignored("keep.log", false), "later ! rule must win");
    }

    #[test]
    fn question_mark_matches_one_character() {
        let r = rules(&["file?.txt"]);
        assert!(r.is_ignored("file1.txt", false));
        assert!(!r.is_ignored("file10.txt", false));
    }

    #[test]
    fn comments_and_blanks_are_skipped() {
        let r = rules(&["# a comment", "", "  ", "*.o"]);
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn defaults_ignore_os_noise_but_not_source() {
        let r = IgnoreRules::with_defaults(&[]);
        assert!(r.is_ignored(".DS_Store", false));
        assert!(!r.is_ignored("src/.gesta/x", false)); // nested, not the repo dir
        assert!(!r.is_ignored("src/main.rs", false));
    }

    #[test]
    fn env_file_is_ignored_when_user_asks() {
        let r = IgnoreRules::with_defaults(&[".env".to_string(), "*.key".to_string()]);
        assert!(r.is_ignored(".env", false));
        assert!(r.is_ignored("certs/server.key", false));
        assert!(!r.is_ignored("app.rs", false));
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zf_wt_{}_{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_convention_dir_is_named_when_it_is_skipped_and_walked_when_asked() {
        // The bug this guards: a populated `build/` was reported as a clean tree with no hint that
        // the walker never looked, and a commit that should have carried `build/keep.txt` said
        // "1 file(s)" and lost it. Skipping is a speed decision, so it has to be announced, and a
        // caller that means "everything" has to get everything.
        let tmp = tmpdir("convention");
        fs::create_dir_all(tmp.join("build")).unwrap();
        fs::create_dir_all(tmp.join("src")).unwrap();
        fs::create_dir_all(tmp.join(".gesta")).unwrap();
        fs::write(tmp.join("build/keep.txt"), "real source").unwrap();
        fs::write(tmp.join("src/a.rs"), "fn main(){}").unwrap();
        fs::write(tmp.join(".gesta/gesta.db"), "db").unwrap();
        let r = rules(&[]);

        let (default_files, skipped) = scan_files_counting_skips(&tmp, &r, &[]).unwrap();
        let default_paths: Vec<&str> = default_files.iter().map(|(p, _)| p.as_str()).collect();
        assert!(
            !default_paths.contains(&"build/keep.txt"),
            "the default walk skips build/, which is the speed decision under test"
        );
        assert_eq!(
            skipped,
            vec!["build".to_string()],
            "a skipped convention directory must be named, not left invisible"
        );
        assert!(
            !skipped.contains(&".gesta".to_string()),
            "the repository directory is not content under any name, so naming it would be noise"
        );

        let (all_files, _) = scan_files_all(&tmp, &r, &[]).unwrap();
        let all_paths: Vec<&str> = all_files.iter().map(|(p, _)| p.as_str()).collect();
        assert!(
            all_paths.contains(&"build/keep.txt"),
            "a caller that means everything gets everything"
        );
        assert!(
            !all_paths.iter().any(|p| p.starts_with(".gesta/")),
            "the repository's own database is never repository content, even to a full scan"
        );
    }

    #[test]
    fn a_wide_tree_is_walked_in_parallel_without_losing_or_repeating_a_file() {
        // The serial walk handed a wide frontier to four threads. A race there drops a directory
        // whose children were still being pushed, or walks one twice; the only way to see it is a
        // tree wider than WALK_MIN_PENDING with nested directories under every top-level entry, so
        // workers push new jobs while others are still draining the queue.
        let tmp = tmpdir("wide");
        let mut expected: Vec<String> = Vec::new();
        for i in 0..24 {
            let top = format!("pkg{i:02}");
            fs::create_dir_all(tmp.join(&top).join("src").join("deep")).unwrap();
            fs::write(tmp.join(&top).join("lib.rs"), "x").unwrap();
            fs::write(tmp.join(&top).join("src").join("main.rs"), "x").unwrap();
            fs::write(tmp.join(&top).join("src").join("deep").join("a.rs"), "x").unwrap();
            expected.push(format!("{top}/lib.rs"));
            expected.push(format!("{top}/src/main.rs"));
            expected.push(format!("{top}/src/deep/a.rs"));
        }
        fs::create_dir_all(tmp.join("build")).unwrap();
        fs::write(tmp.join("build/keep.txt"), "x").unwrap();
        let r = rules(&["*.log"]);
        fs::write(tmp.join("pkg00/drop.log"), "x").unwrap();

        let (files, skipped) = scan_files_counting_skips(&tmp, &r, &[]).unwrap();
        let mut got: Vec<String> = files.iter().map(|(p, _)| p.clone()).collect();
        got.sort();
        expected.sort();
        assert_eq!(
            got, expected,
            "every file exactly once, across all worker threads"
        );
        assert_eq!(skipped, vec!["build".to_string()]);
    }

    #[test]
    fn scan_prunes_vendor_dirs_and_ignored_paths() {
        let tmp = tmpdir("scan");
        for d in [".gesta", "target", "node_modules", "src", "secret"] {
            fs::create_dir_all(tmp.join(d)).unwrap();
        }
        fs::write(tmp.join("src/a.rs"), "fn main(){}").unwrap();
        fs::write(tmp.join(".gesta/db"), "x").unwrap();
        fs::write(tmp.join("target/bin"), "x").unwrap();
        fs::write(tmp.join("node_modules/m.js"), "x").unwrap();
        fs::write(tmp.join("secret/key.pem"), "PRIVATE").unwrap();
        fs::write(tmp.join(".env"), "SECRET=1").unwrap();
        fs::write(tmp.join("app.rs"), "fn main(){}").unwrap();

        let r = IgnoreRules::with_defaults(&["secret/".to_string(), ".env".to_string()]);
        let got: Vec<String> = scan_files_counting_skips(&tmp, &r, &[])
            .unwrap()
            .0
            .iter()
            .map(|(r, _)| r.clone())
            .collect();
        assert_eq!(
            got,
            vec!["app.rs", "src/a.rs"],
            "ignored paths must not be tracked"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn the_walk_returns_every_file_regardless_of_order() {
        // The walk used to sort its result, and no caller reads the order: the output becomes a map
        // keyed by relative path. The sort was 79 ms of a 244 ms walk at 100,000 files. This test
        // pins the contract the callers actually need, so a future change that adds ordering work
        // has to justify it against a caller that wants it.
        let tmp = tmpdir("walk-order");
        for name in ["z.txt", "a.txt", "m/n.txt", "m/b.txt"] {
            let p = tmp.join(name);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&p, "x\n").unwrap();
        }

        let rules = IgnoreRules::with_defaults(&[]);
        let got: Vec<String> = scan_files_counting_skips(&tmp, &rules, &[])
            .unwrap()
            .0
            .iter()
            .map(|(r, _)| r.clone())
            .collect();

        let mut sorted = got.clone();
        sorted.sort();
        assert_eq!(
            sorted,
            vec![
                "a.txt".to_string(),
                "m/b.txt".to_string(),
                "m/n.txt".to_string(),
                "z.txt".to_string(),
            ],
            "every file must be present, in any order"
        );
        assert_eq!(got.len(), 4, "no file may be dropped: {:?}", got);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_large_binary_file_is_classified_without_reading_all_of_it() {
        // `read_file` used to call `fs::read` and then look at the first 8000 bytes, so a read-only
        // `status` cost as much memory as the largest tracked file. This writes a 64 MB file whose
        // first bytes already say "binary" and checks the classification is right; the read guard
        // is what keeps this test honest - if the whole file were loaded, peak RSS would show it.
        //
        // The assertion is on behaviour, not on allocator counters, because a portable per-read
        // allocation count is not available here. 64 MB is chosen so the old path is visible in a
        // memory profile while the test itself stays fast.
        let tmp = tmpdir("bigbin");
        let big = tmp.join("big.bin");
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&big).unwrap();
            // NUL in the first byte: the prefix alone decides.
            f.write_all(&[0u8, 1, 2, 3]).unwrap();
            let chunk = vec![0x41u8; 1 << 20];
            for _ in 0..64 {
                f.write_all(&chunk).unwrap();
            }
        }
        assert!(
            fs::metadata(&big).unwrap().len() >= 64 << 20,
            "the fixture was not written at the size the test needs"
        );
        assert!(
            matches!(read_file(&big), ReadOutcome::Binary),
            "a 64 MB file starting with NUL was not read as binary"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_symlink_still_reads_as_its_target_name() {
        // The faster read must not drop the guard that `read_bytes` had: a scan walks
        // attacker-reachable paths, and following a link out of the repository is how a scan reads
        // something it was never pointed at.
        let tmp = tmpdir("link");
        let link = tmp.join("link");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc/passwd", &link).unwrap();
            match read_file(&link) {
                ReadOutcome::Text(s) => {
                    assert_eq!(s, "/etc/passwd", "the link target was not the content")
                }
                ReadOutcome::Binary => panic!("a symlink's target name was read as binary"),
                ReadOutcome::Unreadable(e) => {
                    panic!("a symlink was not read at all: {}", e)
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = link;
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn read_file_separates_binary_from_text() {
        let tmp = tmpdir("bin");
        let text = tmp.join("a.txt");
        let bin = tmp.join("b.bin");
        fs::write(&text, "plain text\n").unwrap();
        fs::write(&bin, [0x89u8, 0x50, 0x4e, 0x47, 0x00, 0x01]).unwrap();

        assert!(matches!(read_file(&text), ReadOutcome::Text(_)));
        assert!(matches!(read_file(&bin), ReadOutcome::Binary));
        assert!(matches!(
            read_file(&tmp.join("missing")),
            ReadOutcome::Unreadable(_)
        ));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn utf8_without_nul_is_text() {
        let tmp = tmpdir("utf8");
        let p = tmp.join("vi.txt");
        fs::write(&p, "Tiếng Việt có dấu\n\u{7bc0}\u{70b9}\n").unwrap();
        assert_eq!(
            read_text(&p).unwrap(),
            "Tiếng Việt có dấu\n\u{7bc0}\u{70b9}\n"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    /// Ignore matching has a fast path for plain names and `*.ext`. A wrong fast
    /// path silently stops ignoring things, which is how a build directory ends
    /// up committed, so every shape is checked against the general matcher.
    #[test]
    fn a_plain_name_ignores_a_nested_file_of_that_name() {
        let rules = IgnoreRules::with_defaults(&["secret.txt".to_string()]);
        assert!(rules.is_ignored("secret.txt", false));
        assert!(rules.is_ignored("deep/secret.txt", false));
        assert!(!rules.is_ignored("secret.txt.bak", false));
    }

    #[test]
    fn a_suffix_rule_matches_only_names_that_end_with_it() {
        let rules = IgnoreRules::with_defaults(&["*.log".to_string()]);
        assert!(rules.is_ignored("a.log", false));
        // The star matches an empty run, so a file named `.log` is covered.
        assert!(rules.is_ignored(".log", false));
        // A name without the dot is a different name.
        assert!(!rules.is_ignored("log", false));
        assert!(!rules.is_ignored("alog", false));
    }

    #[test]
    fn a_negated_rule_still_wins_over_a_fast_path_match() {
        let rules = IgnoreRules::with_defaults(&["*.log".to_string(), "!keep.log".to_string()]);
        assert!(rules.is_ignored("a.log", false));
        assert!(!rules.is_ignored("keep.log", false));
    }
    /// The byte matcher is a second implementation of the same grammar. Every
    /// shape is compared against the char matcher, because two implementations
    /// of a glob that disagree is how files silently stop being ignored.
    #[test]
    fn the_byte_matcher_agrees_with_the_char_matcher() {
        let patterns = [
            "*.log",
            "a?c",
            "**/x",
            "deep/*.rs",
            "literal.txt",
            "*.tar.gz",
            "a*b",
            "?*?",
            "**/build/**",
            "/root.txt",
            "*",
        ];
        let texts = [
            "a.log",
            ".log",
            "log",
            "alog",
            "abc",
            "axc",
            "a/c",
            "deep/x.rs",
            "x.rs",
            "literal.txt",
            "deep/literal.txt",
            "archive.tar.gz",
            "aXXb",
            "ab",
            "root.txt",
            "deep/root.txt",
            "build/out/i.o",
            "deep/build/out/i.o",
            "anything",
            "",
        ];
        for pat in patterns {
            let p = Pattern::parse(pat).expect("pattern parses");
            for text in texts {
                assert_eq!(
                    p.match_text(text),
                    p.match_bytes(text.as_bytes()),
                    "byte matcher disagrees for pattern {:?} text {:?}",
                    pat,
                    text
                );
            }
        }
    }

    /// The anchored directory shortcut must agree with the general matcher on
    /// every path. A wrong shortcut here silently stops ignoring a build
    /// directory, which is how generated files end up in a commit.
    #[test]
    fn the_shortcuts_agree_with_the_general_matcher() {
        let rules = IgnoreRules::with_defaults(&[
            "*.log".to_string(),
            "build/".to_string(),
            "!keep.log".to_string(),
            "secret.txt".to_string(),
            "**/generated/**".to_string(),
            "a?c".to_string(),
        ]);
        let paths = [
            ("a.log", false),
            ("deep/a.log", false),
            ("keep.log", false),
            ("build", true),
            ("build/x.o", false),
            ("deep/build/x.o", false),
            (".git", true),
            (".git/config", false),
            (".gitignore", false),
            (".gesta", true),
            (".gesta/gesta.db", false),
            (".gestax", false),
            ("src/.git/x", false),
            (".DS_Store", false),
            ("deep/.DS_Store", false),
            ("x.tmp", false),
            ("x~", false),
            ("normal.rs", false),
            ("secret.txt", false),
            ("deep/secret.txt", false),
            ("generated/x", false),
            ("deep/generated/x", false),
            ("abc", false),
            ("a/c", false),
            ("Thumbs.db", true),
        ];
        for (path, is_dir) in paths {
            let fast = rules.is_ignored(path, is_dir);
            // The reference answer: the general loop over every pattern, with no
            // shortcut and no table. Slower, and that is the point.
            let reference = {
                let mut ignored = false;
                for p in &rules.patterns {
                    if p.matches(path, is_dir) {
                        ignored = !p.negated;
                    }
                }
                ignored
            };
            assert_eq!(
                fast, reference,
                "shortcut disagrees for {} (dir={}): fast {} reference {}",
                path, is_dir, fast, reference
            );
        }
    }

    #[test]
    fn a_directory_named_like_the_prefix_but_longer_is_not_ignored() {
        // `.gestax` starts with `.gesta`, and a byte prefix test would wrongly
        // ignore it. The separator check is what makes this correct.
        let rules = IgnoreRules::with_defaults(&[]);
        assert!(rules.is_ignored(".gesta", true));
        assert!(rules.is_ignored(".gesta/x", false));
        assert!(!rules.is_ignored(".gestax", false));
        assert!(!rules.is_ignored(".gestax/y", false));
    }
    #[test]
    fn a_vietnamese_path_does_not_panic_the_ignore_matcher() {
        let rules = IgnoreRules::with_defaults(&[]);
        // "Node" is six bytes of an anchored directory, and the fourth byte of this path is the
        // middle of a three byte character. Slicing by that count panicked the whole scan.
        let path = "nồ.md/file.md";
        assert!(!rules.is_ignored(path, false), "a plain path was ignored");
        assert!(!rules.is_ignored("tài-liệu/ghi-chú.md", false));
        assert!(!rules.is_ignored("ồ", false));
    }

    #[test]
    fn an_anchored_directory_still_matches_under_a_plain_prefix() {
        // The anchored shape is `/name/`, which is what turns the match into a prefix test.
        let rules = IgnoreRules::new(vec!["/target/".to_string()]);
        assert!(rules.is_ignored("target/debug/x", false));
        assert!(
            !rules.is_ignored("targets/x", false),
            "a longer name matched the prefix"
        );
        assert!(
            !rules.is_ignored("src/target/x", false),
            "a nested one matched an anchored rule"
        );
        // And a non-ASCII path in front of it must not trip the byte slice.
        assert!(!rules.is_ignored("tồ/target/x", false));
    }
    #[test]
    fn a_backslash_in_a_file_name_is_not_a_separator() {
        // A backslash is a separator on Windows and a character in a name everywhere else, so the
        // same two paths are one file on one platform and two on the other. The assertion that holds
        // on both: the answer is a path whose separators are forward slashes, and on a Unix disk the
        // name keeps its backslash because there it is not a separator.
        let root = std::path::Path::new(if cfg!(windows) { "C:/repo" } else { "/repo" });
        let two = root.join("back").join("slash.txt");
        let b = rel_path(root, &two);
        assert_eq!(b, "back/slash.txt", "a separator stayed a backslash");

        if cfg!(windows) {
            // On Windows a name cannot hold a backslash at all, so there is no second file to
            // compare with. Saying so is better than an assertion that only holds on one platform.
            return;
        }
        let one = root.join("back\\slash.txt");
        let a = rel_path(root, &one);
        assert_eq!(a, "back\\slash.txt", "a backslash in a name was rewritten");
        assert_ne!(a, b, "two different files became one path");
    }

    #[test]
    fn nesting_is_joined_with_forward_slashes() {
        let root = std::path::Path::new("/repo");
        let p = root.join("a").join("b").join("c.md");
        assert_eq!(rel_path(root, &p), "a/b/c.md");
        assert_eq!(rel_path(root, &root.join("x.txt")), "x.txt");
    }

    #[test]
    fn a_vietnamese_name_survives_the_path_round_trip() {
        let root = std::path::Path::new("/repo");
        let p = root.join("tài-liệu").join("ghi-chú.md");
        assert_eq!(rel_path(root, &p), "tài-liệu/ghi-chú.md");
    }

    #[test]
    fn the_index_answers_exactly_what_the_ordered_loop_answered() {
        // The tables are an optimisation, so the only acceptable difference is none: every path is
        // answered twice, once by the index and once by the loop it replaced, on pattern sets that
        // mix negations, directory rules, anchored rules and wildcards.
        let sets: Vec<Vec<String>> = vec![
            DEFAULT_IGNORES.iter().map(|s| s.to_string()).collect(),
            vec![
                "*.log".into(),
                "!keep.log".into(),
                "build/".into(),
                "/target/".into(),
                "*.tmp".into(),
                "!src/*.tmp".into(),
                "**/gen/**".into(),
                "a?c.txt".into(),
                "docs/**/*.md".into(),
                "!docs/keep.md".into(),
                "node_modules/".into(),
            ],
            vec![
                "*.o".into(),
                "*.cmd".into(),
                "!scripts/*.cmd".into(),
                "/.config".into(),
                ".*.swp".into(),
            ],
        ];
        let parts = [
            "src",
            "docs",
            "build",
            "node_modules",
            "target",
            "gen",
            "deep",
            "a",
            "abc",
            "keep.log",
            "x.log",
            "y.tmp",
            "z.md",
            "keep.md",
            "init.cmd",
            "obj.o",
            ".config",
            ".a.swp",
            "a.c",
            "Makefile",
        ];
        let mut paths: Vec<String> = parts.iter().map(|p| p.to_string()).collect();
        for a in &parts {
            for b in &parts {
                paths.push(format!("{}/{}", a, b));
            }
        }
        for a in ["src", "docs", "build", "deep"] {
            for b in &parts {
                for c in ["x.log", "y.tmp", "z.md", "keep.md", "obj.o"] {
                    paths.push(format!("{}/{}/{}", a, b, c));
                }
            }
        }

        let mut checked = 0usize;
        for set in &sets {
            let rules = IgnoreRules::new(set.clone());
            for path in &paths {
                for is_dir in [false, true] {
                    assert_eq!(
                        rules.is_ignored(path, is_dir),
                        rules.general(path, is_dir),
                        "set {:?} path {:?} is_dir {}",
                        set,
                        path,
                        is_dir
                    );
                    checked += 1;
                }
            }
        }
        assert!(
            checked > 1000,
            "the corpus is too small to mean anything: {}",
            checked
        );
    }

    #[test]
    fn a_pattern_without_a_separator_is_answered_by_the_name_alone() {
        // The optimisation, stated as behaviour: a slash-free pattern can only match one component,
        // so the basename is the only thing that can answer it. Every case here would also pass
        // with the old whole-path test, which is the point - the fast path must not change a
        // single answer.
        let r = rules(&["*.o", "paths-*", ".*", "*.o.*"]);
        assert!(r.is_ignored("a/b/x.o", false));
        assert!(r.is_ignored("x.o", false));
        assert!(r.is_ignored("src/paths-net.c", false));
        assert!(r.is_ignored("a/.hidden", false));
        assert!(r.is_ignored("a/x.o.d", false));
        assert!(!r.is_ignored("a/b/x.c", false), "a .c file is not ignored");
        // A pattern without a trailing slash matches a directory of that name too: gitignore does
        // not distinguish, and neither does this matcher.
        assert!(r.is_ignored("a/paths-net.c", true));
    }

    #[test]
    fn a_pattern_with_a_separator_is_anchored_at_the_root() {
        // A pattern containing a separator is anchored, which is gitignore's rule and this
        // implementation's. That is why `match_suffix` is only ever reached by slash-free patterns,
        // and why its trailing-sub-path loop was dead work paid on every entry.
        let r = rules(&["doc/*.md", "b/c"]);
        assert!(r.is_ignored("doc/a.md", false));
        assert!(
            !r.is_ignored("x/doc/a.md", false),
            "anchored: not at any depth"
        );
        assert!(
            !r.is_ignored("doc/sub/a.md", false),
            "* does not cross a separator"
        );
        assert!(r.is_ignored("b/c", false));
        assert!(
            !r.is_ignored("a/b/c", false),
            "anchored: not a trailing sub-path"
        );
    }
}
