//! A small query language over the history: revsets.
//!
//! `log` answers "the newest N", `history` answers "this path", `grep --history` answers "this text".
//! The question none of them answered is the one every reviewer asks next: *what is in this branch
//! that is not in main*. `jj` calls the answer a revset, and the useful part of that idea fits in one
//! file: a set expression over changesets, evaluated against the graph.
//!
//! Grammar, in precedence order from loosest to tightest:
//!
//! ```text
//! expr    := or
//! or      := and ('or' and)*
//! and     := range ('and' range)*
//! range   := unary ('..' unary)?        a..b  = b's ancestors, minus a's ancestors
//! unary   := 'not' unary | postfix
//! postfix := primary ('^' | '~' N)*      parent, and Nth ancestor
//! primary := '(' expr ')' | branch:<glob> | author:<glob> | <word>
//! ```
//!
//! `<word>` is a branch name, a branch head (`head`, `@`), or a changeset id prefix. Every operator
//! answers with a set, and the set is what `log --revset` prints, newest first.

use std::collections::{HashMap, HashSet};

use rusqlite::Connection;

use crate::ZResult;

/// One changeset, as the evaluator needs it: who, where, when, and its parent.
#[derive(Debug, Clone)]
pub struct Node {
    pub id: String,
    pub parent: Option<String>,
    pub branch: String,
    pub author: String,
    pub created_at: i64,
}

/// Load every changeset. Revisions are single-parent in this store, and a merge is a changeset whose
/// parent is the target head, so one column is the whole graph.
pub fn load(conn: &Connection) -> ZResult<Vec<Node>> {
    let mut stmt = conn.prepare(
        "SELECT id, parent, COALESCE(branch, ''), COALESCE(author, ''), COALESCE(created_at, 0)
         FROM changesets ORDER BY created_at DESC, rowid DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(Node {
            id: r.get(0)?,
            parent: r.get(1)?,
            branch: r.get(2)?,
            author: r.get(3)?,
            created_at: r.get(4)?,
        })
    })?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

/// The expression, after parsing.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Id(String),
    Branch(String),
    Author(String),
    Parent(Box<Expr>),
    Ancestor(Box<Expr>, usize),
    Range(Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    /// Date filter: date:>timestamp, date:<timestamp, date:timestamp1..timestamp2
    DateFilter(DateOp, i64, Option<i64>),
    /// x::  means all ancestors of x (including x itself)
    Descendants(Box<Expr>),
}

/// Date comparison operator
#[derive(Debug, Clone, PartialEq)]
pub enum DateOp {
    Gt, // >
    Lt, // <
    Ge, // >=
    Le, // <=
    Eq, // ==
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Word(String),
    DotDot,
    Caret,
    Tilde(usize),
    LParen,
    RParen,
    DateColon,   // date:
    DoubleColon, // ::
}

fn lex(input: &str) -> Result<Vec<Tok>, String> {
    let mut out = Vec::new();
    let b: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        match c {
            '(' => {
                out.push(Tok::LParen);
                i += 1;
            }
            ')' => {
                out.push(Tok::RParen);
                i += 1;
            }
            '^' => {
                out.push(Tok::Caret);
                i += 1;
            }
            '~' => {
                i += 1;
                let start = i;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
                let n: usize = b[start..i].iter().collect::<String>().parse().unwrap_or(1);
                out.push(Tok::Tilde(n.max(1)));
            }
            '.' if i + 1 < b.len() && b[i + 1] == '.' => {
                // Check for :: (double colon) first
                if i + 2 < b.len() && b[i + 2] == ':' {
                    out.push(Tok::DoubleColon);
                    i += 3;
                } else {
                    out.push(Tok::DotDot);
                    i += 2;
                }
            }
            'd' if i + 4 < b.len() && b[i..i + 5] == ['d', 'a', 't', 'e', ':'] => {
                out.push(Tok::DateColon);
                i += 5;
            }
            'b' if i + 6 < b.len() && b[i..i + 7] == ['b', 'r', 'a', 'n', 'c', 'h', ':'] => {
                // branch: prefix - consume the whole word including the prefix
                let start = i;
                i += 7; // skip "branch:"
                while i < b.len()
                    && !b[i].is_whitespace()
                    && !matches!(b[i], '(' | ')' | '^' | '~')
                    && !(b[i] == '.' && i + 1 < b.len() && b[i + 1] == '.')
                {
                    i += 1;
                }
                out.push(Tok::Word(b[start..i].iter().collect()));
            }
            'a' if i + 6 < b.len() && b[i..i + 7] == ['a', 'u', 't', 'h', 'o', 'r', ':'] => {
                // author: prefix - consume the whole word including the prefix
                let start = i;
                i += 7; // skip "author:"
                while i < b.len()
                    && !b[i].is_whitespace()
                    && !matches!(b[i], '(' | ')' | '^' | '~')
                    && !(b[i] == '.' && i + 1 < b.len() && b[i + 1] == '.')
                {
                    i += 1;
                }
                out.push(Tok::Word(b[start..i].iter().collect()));
            }
            ':' if i + 1 < b.len() && b[i + 1] == ':' => {
                out.push(Tok::DoubleColon);
                i += 2;
            }
            _ => {
                let start = i;
                while i < b.len()
                    && !b[i].is_whitespace()
                    && !matches!(b[i], '(' | ')' | '^' | '~' | ':')
                    && !(b[i] == '.' && i + 1 < b.len() && b[i + 1] == '.')
                {
                    i += 1;
                }
                if start == i {
                    return Err(format!("unexpected character {:?}", c));
                }
                out.push(Tok::Word(b[start..i].iter().collect()));
            }
        }
    }
    Ok(out)
}

struct Parser {
    toks: Vec<Tok>,
    at: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.at)
    }

    fn word_is(&self, w: &str) -> bool {
        matches!(self.peek(), Some(Tok::Word(s)) if s.eq_ignore_ascii_case(w))
    }

    fn parse_or(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_and()?;
        while self.word_is("or") {
            self.at += 1;
            let right = self.parse_and()?;
            left = Expr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_unary()?;
        while self.word_is("and") {
            self.at += 1;
            let right = self.parse_unary()?;
            left = Expr::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    /// `not` sits outside a range, so `not main..feature` is the complement of the range rather than
    /// the range from `not main`. The first version of this parser had it the other way round and
    /// answered an empty set for the question a reviewer actually types.
    fn parse_unary(&mut self) -> Result<Expr, String> {
        if self.word_is("not") {
            self.at += 1;
            return Ok(Expr::Not(Box::new(self.parse_unary()?)));
        }
        self.parse_range()
    }

    fn parse_range(&mut self) -> Result<Expr, String> {
        let left = self.parse_postfix()?;
        if matches!(self.peek(), Some(Tok::DotDot)) {
            self.at += 1;
            let right = self.parse_postfix()?;
            return Ok(Expr::Range(Box::new(left), Box::new(right)));
        }
        Ok(left)
    }

    fn parse_postfix(&mut self) -> Result<Expr, String> {
        let mut e = self.parse_primary()?;
        loop {
            match self.peek() {
                Some(Tok::Caret) => {
                    self.at += 1;
                    e = Expr::Parent(Box::new(e));
                }
                Some(Tok::Tilde(n)) => {
                    let n = *n;
                    self.at += 1;
                    e = Expr::Ancestor(Box::new(e), n);
                }
                Some(Tok::DoubleColon) => {
                    self.at += 1;
                    e = Expr::Descendants(Box::new(e));
                }
                _ => return Ok(e),
            }
        }
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        match self.peek().cloned() {
            Some(Tok::LParen) => {
                self.at += 1;
                let e = self.parse_or()?;
                if !matches!(self.peek(), Some(Tok::RParen)) {
                    return Err("a ( was not closed".to_string());
                }
                self.at += 1;
                Ok(e)
            }
            Some(Tok::DateColon) => {
                self.at += 1;
                // Parse date filter: date:>timestamp, date:<timestamp, date:timestamp1..timestamp2
                self.parse_date_filter()
            }
            Some(Tok::Word(w)) => {
                self.at += 1;
                if let Some(rest) = w.strip_prefix("branch:") {
                    return Ok(Expr::Branch(rest.to_string()));
                }
                if let Some(rest) = w.strip_prefix("author:") {
                    return Ok(Expr::Author(rest.to_string()));
                }
                if w.eq_ignore_ascii_case("or") || w.eq_ignore_ascii_case("and") {
                    return Err(format!("{} needs something on both sides", w));
                }
                Ok(Expr::Id(w))
            }
            None => Err("the revset ended where a revision was expected".to_string()),
            Some(t) => Err(format!("{:?} is not a revision", t)),
        }
    }

    /// Parse date filter: date:>timestamp, date:<timestamp, date:timestamp1..timestamp2
    fn parse_date_filter(&mut self) -> Result<Expr, String> {
        // Expect a word with the date expression
        match self.peek().cloned() {
            Some(Tok::Word(w)) => {
                self.at += 1;
                // Parse date expression: >timestamp, <timestamp, >=timestamp, <=timestamp, ==timestamp, or timestamp1..timestamp2
                if let Some(rest) = w.strip_prefix(">=") {
                    let ts = rest
                        .parse::<i64>()
                        .map_err(|_| format!("invalid timestamp: {}", rest))?;
                    Ok(Expr::DateFilter(DateOp::Ge, ts, None))
                } else if let Some(rest) = w.strip_prefix("<=") {
                    let ts = rest
                        .parse::<i64>()
                        .map_err(|_| format!("invalid timestamp: {}", rest))?;
                    Ok(Expr::DateFilter(DateOp::Le, ts, None))
                } else if let Some(rest) = w.strip_prefix("==") {
                    let ts = rest
                        .parse::<i64>()
                        .map_err(|_| format!("invalid timestamp: {}", rest))?;
                    Ok(Expr::DateFilter(DateOp::Eq, ts, None))
                } else if let Some(rest) = w.strip_prefix(">") {
                    let ts = rest
                        .parse::<i64>()
                        .map_err(|_| format!("invalid timestamp: {}", rest))?;
                    Ok(Expr::DateFilter(DateOp::Gt, ts, None))
                } else if let Some(rest) = w.strip_prefix("<") {
                    let ts = rest
                        .parse::<i64>()
                        .map_err(|_| format!("invalid timestamp: {}", rest))?;
                    Ok(Expr::DateFilter(DateOp::Lt, ts, None))
                } else if w.contains("..") {
                    // Range: timestamp1..timestamp2
                    let parts: Vec<&str> = w.split("..").collect();
                    if parts.len() != 2 {
                        return Err("date range must be timestamp1..timestamp2".to_string());
                    }
                    let ts1 = parts[0]
                        .parse::<i64>()
                        .map_err(|_| format!("invalid timestamp: {}", parts[0]))?;
                    let ts2 = parts[1]
                        .parse::<i64>()
                        .map_err(|_| format!("invalid timestamp: {}", parts[1]))?;
                    Ok(Expr::DateFilter(DateOp::Ge, ts1, Some(ts2)))
                } else {
                    let ts = w
                        .parse::<i64>()
                        .map_err(|_| format!("invalid timestamp: {}", w))?;
                    Ok(Expr::DateFilter(DateOp::Eq, ts, None))
                }
            }
            _ => Err("expected date expression after date:".to_string()),
        }
    }
}

/// Parse a revset. The message names what was expected, because the caller is usually a model that
/// will try again with what it is told.
pub fn parse(input: &str) -> Result<Expr, String> {
    let toks = lex(input)?;
    if toks.is_empty() {
        return Err(
            "an empty revset matches nothing; name a branch, a changeset or a range".to_string(),
        );
    }
    let mut p = Parser { toks, at: 0 };
    let e = p.parse_or()?;
    if p.at != p.toks.len() {
        return Err(format!(
            "unexpected {:?} after the expression",
            p.toks[p.at]
        ));
    }
    Ok(e)
}

/// What a word resolves to: a branch head, or every changeset whose id starts with it.
fn resolve_word(word: &str, nodes: &[Node], heads: &HashMap<String, String>) -> HashSet<String> {
    let mut out = HashSet::new();
    if word == "@" || word == "head" {
        for h in heads.values() {
            out.insert(h.clone());
        }
        return out;
    }
    if let Some(h) = heads.get(word) {
        out.insert(h.clone());
    }
    for n in nodes {
        if n.id.starts_with(word) {
            out.insert(n.id.clone());
        }
    }
    out
}

fn ancestors_of(id: &str, nodes: &[Node]) -> HashSet<String> {
    let by_id: HashMap<&str, &Node> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut out = HashSet::new();
    let mut cur = Some(id.to_string());
    while let Some(c) = cur {
        if !out.insert(c.clone()) {
            break;
        }
        cur = by_id.get(c.as_str()).and_then(|n| n.parent.clone());
    }
    out
}

/// Evaluate against the loaded history. `heads` maps a branch name to its head changeset, which is
/// what makes `main..feature` mean what a reader expects.
pub fn eval(expr: &Expr, nodes: &[Node], heads: &HashMap<String, String>) -> HashSet<String> {
    let by_id: HashMap<&str, &Node> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    match expr {
        Expr::Id(w) => resolve_word(w, nodes, heads),
        Expr::Branch(pat) => nodes
            .iter()
            .filter(|n| crate::transport::auth::glob_match(pat, &n.branch))
            .map(|n| n.id.clone())
            .collect(),
        Expr::Author(pat) => nodes
            .iter()
            .filter(|n| crate::transport::auth::glob_match(pat, &n.author))
            .map(|n| n.id.clone())
            .collect(),
        Expr::Parent(ref inner) => {
            let mut out = HashSet::new();
            for id in eval(inner, nodes, heads) {
                if let Some(p) = by_id.get(id.as_str()).and_then(|n| n.parent.clone()) {
                    out.insert(p);
                }
            }
            out
        }
        Expr::Ancestor(ref inner, n) => {
            let mut cur = eval(inner, nodes, heads);
            for _ in 0..*n {
                let mut next = HashSet::new();
                for id in cur {
                    if let Some(p) = by_id.get(id.as_str()).and_then(|n| n.parent.clone()) {
                        next.insert(p);
                    }
                }
                cur = next;
            }
            cur
        }
        Expr::Range(ref a, ref b) => {
            let left = eval(a, nodes, heads);
            let right = eval(b, nodes, heads);
            // `a..b` is every ancestor of b that is not an ancestor of a: exactly "what b has that a
            // does not", which is the question a reviewer asks before a merge.
            let mut excluded = HashSet::new();
            for id in &left {
                excluded.extend(ancestors_of(id, nodes));
            }
            let mut out = HashSet::new();
            for id in &right {
                out.extend(
                    ancestors_of(id, nodes)
                        .into_iter()
                        .filter(|x| !excluded.contains(x)),
                );
            }
            out
        }
        Expr::And(ref a, ref b) => {
            let l = eval(a, nodes, heads);
            let r = eval(b, nodes, heads);
            l.intersection(&r).cloned().collect()
        }
        Expr::Or(ref a, ref b) => {
            let mut l = eval(a, nodes, heads);
            l.extend(eval(b, nodes, heads));
            l
        }
        Expr::Not(ref a) => {
            let l = eval(a, nodes, heads);
            nodes
                .iter()
                .filter(|n| !l.contains(&n.id))
                .map(|n| n.id.clone())
                .collect()
        }
        Expr::DateFilter(op, ts1, ts2_opt) => {
            let mut out = HashSet::new();
            let ts1_val = *ts1;
            let ts2_val = ts2_opt.as_ref().copied();
            for node in nodes {
                let created = node.created_at;
                let matches = match op {
                    DateOp::Gt => created > ts1_val,
                    DateOp::Lt => created < ts1_val,
                    DateOp::Ge => created >= ts1_val,
                    DateOp::Le => created <= ts1_val,
                    DateOp::Eq => created == ts1_val,
                };
                if !matches {
                    continue;
                }
                if let Some(ts2) = ts2_val {
                    if created > ts2 {
                        continue;
                    }
                }
                out.insert(node.id.clone());
            }
            out
        }
        Expr::Descendants(ref inner) => {
            let mut out = HashSet::new();
            for id in eval(inner, nodes, heads) {
                // Include the node itself and all its ancestors
                out.extend(ancestors_of(&id, nodes));
            }
            out
        }
    }
}

/// The ids a revset names, newest first, in the order the caller would print them.
pub fn select(conn: &Connection, input: &str) -> Result<Vec<Node>, String> {
    let expr = parse(input)?;
    let nodes = load(conn).map_err(|e| e.to_string())?;
    let mut heads = HashMap::new();
    let mut stmt = conn
        .prepare("SELECT name, head FROM branches WHERE head IS NOT NULL")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| e.to_string())?;
    for row in rows.flatten() {
        heads.insert(row.0, row.1);
    }
    let chosen = eval(&expr, &nodes, &heads);
    let mut out: Vec<Node> = nodes
        .into_iter()
        .filter(|n| chosen.contains(&n.id))
        .collect();
    // Newest first, whatever order the query happened to return: a revset is a set, and a set that
    // prints in a different order on two runs is a set a reader cannot diff.
    out.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, parent: Option<&str>, branch: &str, author: &str) -> Node {
        Node {
            id: id.to_string(),
            parent: parent.map(|p| p.to_string()),
            branch: branch.to_string(),
            author: author.to_string(),
            created_at: 0,
        }
    }

    /// main: a1 <- a2 <- a3, feature: a2 <- b1 <- b2
    fn graph() -> Vec<Node> {
        vec![
            node("b2", Some("b1"), "feature", "agent"),
            node("b1", Some("a2"), "feature", "agent"),
            node("a3", Some("a2"), "main", "human"),
            node("a2", Some("a1"), "main", "human"),
            node("a1", None, "main", "human"),
        ]
    }

    fn heads() -> HashMap<String, String> {
        let mut h = HashMap::new();
        h.insert("main".to_string(), "a3".to_string());
        h.insert("feature".to_string(), "b2".to_string());
        h
    }

    fn ids(expr: &str) -> Vec<String> {
        let e = parse(expr).expect("parses");
        let mut v: Vec<String> = eval(&e, &graph(), &heads()).into_iter().collect();
        v.sort();
        v
    }

    #[test]
    fn a_range_is_what_the_second_side_has_that_the_first_does_not() {
        assert_eq!(ids("main..feature"), vec!["b1", "b2"]);
        assert_eq!(ids("feature..main"), vec!["a3"]);
        // The merge base is excluded from both sides: a2 is an ancestor of main.
        assert!(!ids("main..feature").contains(&"a2".to_string()));
    }

    #[test]
    fn not_binds_outside_a_range() {
        // `not main..feature` is the complement of the range. Parsing it as `(not main)..feature`
        // answered an empty set, because a range needs ancestors on the left.
        assert_eq!(ids("not main..feature"), vec!["a1", "a2", "a3"]);
        assert_eq!(ids("not branch:feature"), vec!["a1", "a2", "a3"]);
    }

    #[test]
    fn parent_and_ancestor_walk_the_chain() {
        assert_eq!(ids("b2^"), vec!["b1"]);
        assert_eq!(ids("b2~2"), vec!["a2"]);
        assert_eq!(ids("a1^"), Vec::<String>::new());
    }

    #[test]
    fn a_word_is_a_prefix_and_a_head_name() {
        // An id prefix, which is what a caller copies out of a log line.
        assert_eq!(ids("b"), vec!["b1", "b2"]);
        assert_eq!(ids("@"), vec!["a3", "b2"]);
    }

    #[test]
    fn and_or_and_parens_compose() {
        assert_eq!(ids("branch:feature and author:agent"), vec!["b1", "b2"]);
        assert_eq!(ids("branch:main or b1"), vec!["a1", "a2", "a3", "b1"]);
        assert_eq!(
            ids("(branch:main and author:human) or b2"),
            vec!["a1", "a2", "a3", "b2"]
        );
    }

    #[test]
    fn a_bad_expression_names_what_was_expected() {
        let e = parse("main..").unwrap_err();
        assert!(e.contains("ended where a revision was expected"), "{e}");
        let e = parse("(main").unwrap_err();
        assert!(e.contains("not closed"), "{e}");
        let e = parse("main feature").unwrap_err();
        assert!(e.contains("after the expression"), "{e}");
    }

    /// A prefix that is the whole input must still lex as that prefix.
    ///
    /// `lex("date:")` answers `[DateColon]`, and nothing in this file asserted it: the three prefix
    /// guards are the only place the lexer looks ahead, and a mutant that turns any of them into
    /// `false` sends the characters to the word rule instead. `date:` then still fails - as
    /// "unexpected character ':'" rather than "expected date expression" - which is why the wrong
    /// branch was invisible. `branch:` and `author:` have no error at all on the wrong branch: they
    /// quietly become the words `branch` and `author`.
    ///
    /// Found by `cargo-mutants` on `src/repo/revset.rs`.
    #[test]
    fn a_prefix_that_ends_the_input_is_still_a_prefix() {
        let toks = lex("date:").expect("a bare prefix lexes");
        assert!(
            toks == vec![Tok::DateColon],
            "`date:` must lex as exactly [DateColon], got {toks:?}"
        );

        // A lone letter is still a word, not the start of a prefix.
        let toks = lex("d").expect("a word lexes");
        assert!(
            !toks.iter().any(|t| matches!(t, Tok::DateColon)),
            "a lone `d` must not become date:, got {toks:?}"
        );

        // The forms with an operand keep working.
        for text in ["date:2026", "date:1", "branch:main", "author:me"] {
            assert!(lex(text).is_ok(), "{text} must lex");
        }
    }
}
