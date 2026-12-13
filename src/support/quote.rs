//! Quoting for names that would otherwise break line-oriented output.
//!
//! `changeset create` and `status` print one path per line and prefix it with a status letter, and
//! every other command's output is read by people and by agents that split on lines. Linux allows
//! a path to contain a newline, a tab or an escape sequence, so a file called `line1\nline2.txt`
//! printed raw turns one entry into two - the second without a status letter, which reads as a
//! different file - and a name carrying `\x1b[31m` reaches the terminal as colour. `--json` is
//! already safe (the encoder escapes control characters); only the human output needs this.
//!
//! The format is git's `core.quotePath`: plain names are printed unchanged, anything with a
//! control character, `"` or `\` is wrapped in double quotes with C escapes.

use std::borrow::Cow;

/// Quote `name` only when printing it raw would change how the line is read.
pub fn path(name: &str) -> Cow<'_, str> {
    let needs_quotes = name
        .chars()
        .any(|c| c.is_control() || c == '"' || c == '\\');
    if !needs_quotes {
        return Cow::Borrowed(name);
    }
    let mut out = String::with_capacity(name.len() + 2);
    out.push('"');
    for c in name.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\{:03o}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::path;

    #[test]
    fn a_plain_path_is_printed_unchanged() {
        assert_eq!(path("src/main.rs"), "src/main.rs");
        assert_eq!(
            path("naïve/café.md"),
            "naïve/café.md",
            "UTF-8 needs no quoting"
        );
        assert_eq!(path("dir with spaces/a.txt"), "dir with spaces/a.txt");
    }

    #[test]
    fn a_newline_in_a_name_cannot_split_the_line() {
        assert_eq!(path("line1\nline2.txt"), "\"line1\\nline2.txt\"");
    }

    #[test]
    fn a_tab_or_escape_cannot_move_the_column_or_the_cursor() {
        assert_eq!(path("tab\there.txt"), "\"tab\\there.txt\"");
        assert_eq!(path("evil\u{1b}[31m.txt"), "\"evil\\033[31m.txt\"");
    }

    #[test]
    fn quotes_and_backslashes_stay_readable() {
        assert_eq!(path("say \"hi\".txt"), "\"say \\\"hi\\\".txt\"");
        assert_eq!(path("back\\slash"), "\"back\\\\slash\"");
    }

    #[test]
    fn every_control_character_is_escaped() {
        assert_eq!(path("nul\u{0}byte"), "\"nul\\000byte\"");
        assert_eq!(path("del\u{7f}"), "\"del\\177\"");
    }
}
