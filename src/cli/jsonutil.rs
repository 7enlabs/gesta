//! The jsonutil commands.

use super::*;

/// Emit an object built outside this module, for a caller that needs the same schema stamp.
pub fn emit_object(fields: Vec<(&str, Json)>) {
    emit(Json::obj(fields));
}

pub(crate) fn emit(v: Json) {
    JSON_PRINTED.store(true, std::sync::atomic::Ordering::Relaxed);
    println!("{}", with_schema(v).render_pretty());
}

/// Wrap a list in an object that names the schema.
///
/// A bare array cannot carry a version, and an agent reading field names needs one. The bare
/// form stays the default because a pipe through `jq '.[0]'` is what people already write, so
/// the envelope is opt in rather than a silent change of shape.
pub fn envelope(key: &str, items: Vec<Json>) -> Json {
    let n = items.len() as i64;
    Json::obj(vec![
        ("schema", Json::str(SCHEMA_VERSION)),
        ("count", Json::int(n)),
        (key, Json::arr(items)),
    ])
}

/// Put `schema` at the top level of an object. Arrays and scalars carry nothing to version.
pub(crate) fn with_schema(v: Json) -> Json {
    match v {
        Json::Obj(mut m) => {
            // A document that already names its schema keeps it: a nested object printing its
            // own version must not be overwritten by the outer one.
            m.entry("schema".to_string())
                .or_insert_with(|| Json::str(SCHEMA_VERSION));
            Json::Obj(m)
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emitting_a_document_marks_that_a_document_was_emitted() {
        // #327: four emitters printed a document with `println!` and returned, so they never set
        // `JSON_PRINTED`. Nothing doubled today because no error path follows them, but the invariant
        // is what keeps a second object off one stream, and it was broken at each of those sites.
        //
        // Every JSON emitter has to go through `emit`, and the property that makes that work is this
        // one: emit sets the flag.
        JSON_PRINTED.store(false, std::sync::atomic::Ordering::Relaxed);
        emit(Json::obj(vec![("k", Json::str("v"))]));
        assert!(
            JSON_PRINTED.load(std::sync::atomic::Ordering::Relaxed),
            "an emitted document must set JSON_PRINTED, or an error path after it prints a second              document and the stream stops being parseable"
        );
        JSON_PRINTED.store(false, std::sync::atomic::Ordering::Relaxed);
    }

    #[test]
    fn no_command_prints_a_json_document_with_plain_println() {
        // #442 and #445. Two `backup-remote` subcommands rendered their JSON with
        // `println!("{}", Json::obj(...).render())` instead of going through `emit`. The document was
        // valid, so nothing looked broken - but `JSON_PRINTED` stayed false, and with the global `--json`
        // that made `json_asked_and_unanswered()` true at the end of the run: the caller got a SECOND
        // JSON error document on the same stream and exit code 2 on a push that had succeeded.
        //
        // Measured through the CLI with a fake S3 endpoint: `--json backup-remote push --json-remote`
        // gave one document and exit 0 after this change; before it the same command produced two
        // documents and exit 2.
        //
        // A source check, because the property is "no call site bypasses the door" and the compiler
        // cannot express it. Every `println!` that renders a `Json` is the defect, wherever it is.
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src/cli");
        let mut loose: Vec<String> = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            let src = std::fs::read_to_string(&path).unwrap();
            let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
            // Per LINE is not enough, and the first draft of this test proved it: the defect spreads
            // `println!("{}", Json::obj(vec![ ... ]).render())` over a dozen lines, so no single line
            // holds both `println!` and `.render()` and the check passed with the bug spliced back in.
            //
            // Each `println!` body is scanned as a block instead: from the macro to the matching close,
            // tracked by parenthesis depth.
            let bytes = body.as_bytes();
            let mut at = 0usize;
            while let Some(rel) = body[at..].find("println!") {
                let start = at + rel;
                let mut depth = 0i32;
                let mut end = start;
                for (off, ch) in body[start..].char_indices() {
                    match ch {
                        '(' => depth += 1,
                        ')' => {
                            depth -= 1;
                            if depth == 0 {
                                end = start + off;
                                break;
                            }
                        }
                        _ => {}
                    }
                    end = start + off;
                }
                let call = &body[start..=end.min(bytes.len() - 1)];
                if call.contains(".render()") {
                    let line = body[..start].matches('\n').count() + 1;
                    loose.push(format!(
                        "{name}:{line}: {}",
                        call.lines().next().unwrap_or("").trim()
                    ));
                }
                at = end.max(start + 1);
            }
        }
        assert!(
            loose.is_empty(),
            "these lines print a JSON document without going through emit(): {loose:?}"
        );
    }
}
