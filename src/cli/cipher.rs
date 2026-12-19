//! Store-at-rest commands: turn SQLCipher encryption on or off, and say which state a store is in.

use super::*;
use crate::cli::args::StoreCmd;
use crate::cli::keys::read_hidden;

fn store_root() -> ZResult<std::path::PathBuf> {
    crate::repo_root()
}

fn require_passphrase(encrypt: bool) -> ZResult<String> {
    let from_env = std::env::var(crate::store::STORE_PASSPHRASE_ENV)
        .ok()
        .is_some_and(|v| !v.is_empty());
    let pass = secret_not_in_argv(
        None,
        crate::store::STORE_PASSPHRASE_ENV,
        "store passphrase: ",
        false,
    )?;
    if encrypt && !from_env {
        // A typo here locks the data away, so a terminal confirms it. An env var is already the
        // caller saying the value is deliberate.
        let again = read_hidden("store passphrase again: ")?;
        if again != pass {
            return Err(bad("store passphrases did not match".to_string()));
        }
    }
    Ok(pass)
}

pub fn cmd_store(sub: StoreCmd) -> ZResult<()> {
    let root = store_root()?;
    match sub {
        StoreCmd::Status => {
            if crate::store::db_path(&root).exists() {
                if crate::store::store_is_encrypted(&root) {
                    println!("encrypted");
                } else {
                    println!("plaintext");
                }
                Ok(())
            } else {
                Err(bad(format!(
                    "no store at {}; run `gesta init`",
                    crate::store::db_path(&root).display()
                )))
            }
        }
        StoreCmd::Encrypt => {
            let pass = require_passphrase(true)?;
            let changed = crate::store::set_store_encryption(&root, &pass, true)?;
            println!(
                "{}",
                if changed {
                    "store is encrypted; set GESTA_STORE_PASSPHRASE for every command"
                } else {
                    "store is already encrypted"
                }
            );
            Ok(())
        }
        StoreCmd::Decrypt => {
            let pass = require_passphrase(false)?;
            let changed = crate::store::set_store_encryption(&root, &pass, false)?;
            println!(
                "{}",
                if changed {
                    "store is plaintext again"
                } else {
                    "store is already plaintext"
                }
            );
            Ok(())
        }
        StoreCmd::Profile { name } => store_profile(&root, name.as_deref()),
    }
}

/// Read or write the profile that decides how much maintenance a command may do inline.
///
/// The setting lives in `repo_state` rather than a new table: it is one value, it has to survive a
/// schema change, and `get_state`/`set_state` already do both. An unknown name is refused instead of
/// silently stored, because a typo would otherwise look like the profile had been applied.
fn store_profile(root: &std::path::Path, name: Option<&str>) -> ZResult<()> {
    let conn = crate::open_db(root)?;
    let current = crate::store::get_state(&conn, crate::store::PROFILE_KEY)?
        .unwrap_or_else(|| crate::store::PROFILE_DEFAULT.to_string());
    let Some(name) = name else {
        println!("{current}");
        return Ok(());
    };
    let wanted = name.trim().to_ascii_lowercase();
    if wanted != crate::store::PROFILE_DEFAULT && wanted != crate::store::PROFILE_LARGE {
        return Err(bad(format!(
            "no such profile: {name}. Use `{}` or `{}`",
            crate::store::PROFILE_DEFAULT,
            crate::store::PROFILE_LARGE
        )));
    }
    if current == wanted {
        println!("store is already on the {wanted} profile");
        return Ok(());
    }
    crate::store::set_state(&conn, crate::store::PROFILE_KEY, &wanted)?;
    println!(
        "store is on the {wanted} profile{}",
        if wanted == crate::store::PROFILE_LARGE {
            "; `gc` no longer packs loose objects inline"
        } else {
            ""
        }
    );
    Ok(())
}
