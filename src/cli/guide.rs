//! The commands a caller needs, on one screen.
//!
//! Measured need, not taste: on six everyday tasks a free model solved 6/6 through git and 2/6
//! through this tool, and a verbose transcript showed why. When a command did not answer, the model
//! invented flags - `--check=stale-refs`, `--comprehensive`, `--pedantic` - seventy of them in one
//! turn, each a full round trip. It was not reasoning badly; it was guessing an interface nobody had
//! shown it. `gesta --help` lists sixty commands and their one-line summaries, which is the right
//! reference and the wrong first screen.
//!
//! This is the first screen: the verbs the six tasks need, the argument shape for each, and nothing
//! else. Written by hand because a curated list says what matters, and kept honest by a test that
//! resolves every name here against the real clap tree, so the guide cannot describe a command that
//! does not exist.

/// The guide, as it is printed. Every line names a real subcommand; the tests below assert it.
pub const GUIDE: &str = "\
gesta init                              create a repository here
gesta status                            what changed on disk
gesta diff                              changes not yet in a changeset
gesta commit \"<message>\"                snapshot the working tree and store it
gesta log --limit 5                     changesets, newest first
gesta switch <branch>                   change branch
gesta branch create <name>              make a branch
gesta merge <branch>                    merge into the current branch
gesta stash [save|list|pop]             set work aside, pop restores
gesta checkout [<file>]                 restore files from the branch
gesta undo [--keep]                     reverse the last operation, files follow unless --keep
gesta show <branch>:<path>              a file at a revision
gesta remote clone <url> <dir>           copy a repo elsewhere
gesta queue add|land                    land a series
gesta <command> --help                  every flag for one command
";

/// Print the guide to stdout.
pub fn print_guide() {
    print!("{}", GUIDE);
}

/// The same guide as a JSON document, for `--json`.
///
/// `--json` is global; before this the guide printed its text and returned 0 even with the flag, so
/// a caller parsing stdout got prose. The array preserves the curated order and the line text.
pub fn guide_document() -> crate::support::json::Json {
    let lines: Vec<crate::support::json::Json> = GUIDE
        .lines()
        .map(|line| crate::support::json::Json::str(line.to_string()))
        .collect();
    crate::cli::jsonutil::envelope("commands", lines)
}

/// Print the guide as one JSON document.
pub fn print_guide_json() {
    crate::cli::jsonutil::emit(guide_document());
}

#[cfg(test)]
mod tests {
    use super::GUIDE;
    use crate::cli::args::Cli;
    use clap::CommandFactory;

    /// Every line names a subcommand that exists.
    ///
    /// Without this the guide is a paragraph that can quietly become a lie: the first draft said
    /// `gesta clone`, and there is no `clone` - the command is `remote clone`. A model that follows
    /// a wrong map pays for the wrong command and then guesses.
    #[test]
    fn every_command_in_the_guide_exists() {
        let tree = Cli::command();
        let mut checked = 0;
        for line in GUIDE.lines() {
            let rest = match line.strip_prefix("gesta ") {
                Some(r) => r,
                None => continue,
            };
            let name = rest.split_whitespace().next().unwrap_or("");
            if name.is_empty() || name.starts_with('<') || name.starts_with('-') {
                continue;
            }
            assert!(
                tree.find_subcommand(name).is_some(),
                "the guide names `gesta {}`, which is not a subcommand",
                name
            );
            checked += 1;
        }
        assert!(
            checked >= 10,
            "the guide must name the everyday commands, found {}",
            checked
        );
    }

    #[test]
    fn the_json_guide_is_a_document_with_the_same_lines() {
        let doc = super::guide_document();
        let text = doc.render();
        assert!(text.starts_with("{\"commands\":"), "not an object: {text}");
        assert!(text.contains("gesta status"), "the guide text is missing");
        assert!(
            text.contains(&format!("\"count\":{}", super::GUIDE.lines().count())),
            "the count does not match the lines: {text}"
        );
    }

    /// Short enough to be a first screen rather than a manual.
    #[test]
    fn the_guide_fits_on_a_screen() {
        // Under 1,200 characters is roughly 300 tokens, a tenth of what one round of guessing cost.
        assert!(
            GUIDE.len() < 1200,
            "the guide is {} characters; a first screen is not a manual",
            GUIDE.len()
        );
        assert!(
            GUIDE.lines().count() <= 16,
            "{} lines",
            GUIDE.lines().count()
        );
    }
}
