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
    }
}
