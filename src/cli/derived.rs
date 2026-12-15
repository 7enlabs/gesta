//! Read a derived value through the registry.

use super::*;

pub fn cmd_derived(kind: &str, changeset: &str) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let value = crate::repo::derived::derive(&conn, kind, changeset)?;
    println!("{}", value.escape_default());
    Ok(())
}

pub fn cmd_derived_json(kind: &str, changeset: &str) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let value = crate::repo::derived::derive(&conn, kind, changeset)?;
    let meta = crate::repo::derived::kind_by_name(kind)
        .ok_or_else(|| bad(format!("unknown derived kind: {kind}")))?;
    emit_object(vec![
        ("kind", Json::str(kind)),
        ("version", Json::int(meta.version() as i64)),
        ("changeset", Json::str(changeset)),
        ("state", Json::str(meta.state().as_str())),
        ("value", Json::str(&value)),
    ]);
    Ok(())
}
