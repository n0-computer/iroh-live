//! Stored secret keys, and `irl key`.
//!
//! A stored key lives in `<config dir>/iroh-live/secret_keys/<name>.key`,
//! readable by this user only. Only `irl key` creates one, so a typo in a
//! name fails instead of making a new key.

use std::path::{Path, PathBuf};

use iroh::SecretKey;
use iroh_live::load_or_create_secret_key;
use n0_error::{Result, anyerr};
use tracing::info;

use crate::args::KeyArgs;

/// Runs `irl key`: prints the public key of a stored key, creating it on first use.
pub(crate) fn run(args: &KeyArgs) -> Result {
    check_key_name(&args.name)?;
    let path = key_dir()?.join(key_file(&args.name));
    let key = load_or_create_secret_key(&path)
        .map_err(|err| anyerr!("failed to load {}: {err}", path.display()))?;
    info!(name = args.name, path = %path.display(), "secret key ready");
    println!("{}", key.public());
    Ok(())
}

/// Returns the file name of the stored key `name`.
fn key_file(name: &str) -> String {
    format!("{name}.key")
}

/// Checks that `name` is a single, non-empty file name.
///
/// `dir.join(name)` escapes `dir` for an absolute name or `..`. This catches
/// typos. It is not a security check.
pub(crate) fn check_key_name(name: &str) -> Result<()> {
    if !name.is_empty() && Path::new(name).file_name() == Some(name.as_ref()) {
        return Ok(());
    }
    Err(anyerr!(
        "the key name {name:?} is not a file name; it names one file in this \
         platform's config directory, so it cannot be a path or empty",
    ))
}

/// Returns the directory the stored keys live in.
fn key_path() -> Result<PathBuf> {
    Ok(dirs::config_dir()
        .ok_or_else(|| anyerr!("cannot find this platform's config directory"))?
        .join("iroh-live")
        .join("secret_keys"))
}

/// Returns the directory the stored keys live in, creating it if needed.
///
/// A directory it creates is accessible by this user only.
fn key_dir() -> Result<PathBuf> {
    let dir = key_path()?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(&dir)
        .map_err(|err| anyerr!("failed to create {}: {err}", dir.display()))?;
    Ok(dir)
}

/// Loads the named secret key, which `irl key` created.
///
/// Fails if there is no key of that name, so a typo makes no new key.
pub(crate) fn stored_secret_key(name: &str) -> Result<SecretKey> {
    check_key_name(name)?;
    let path = key_path()?.join(key_file(name));
    if !path.exists() {
        return Err(anyerr!(
            "there is no stored key {name:?}; create it with `irl key {name}`"
        ));
    }
    let key = load_or_create_secret_key(&path)
        .map_err(|err| anyerr!("failed to load {}: {err}", path.display()))?;
    info!(name, path = %path.display(), "secret key loaded");
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name no `irl key` created loads no key, and creates none.
    #[test]
    fn a_missing_key_is_not_created() {
        let name = format!("missing-{}", SecretKey::generate().public());
        let err = stored_secret_key(&name).expect_err("a key nobody created");
        assert!(err.to_string().contains("irl key"), "{err}");
        assert!(!key_path().expect("a dir").join(key_file(&name)).exists());
    }

    /// A key name that would escape the key directory is refused.
    #[test]
    fn a_key_name_is_one_file_name() {
        check_key_name("laptop").expect("an ordinary name");
        check_key_name("laptop.2").expect("a dot inside a name is still a name");

        for name in ["", "/tmp/evil", "../../evil", "a/b", ".", ".."] {
            assert!(
                check_key_name(name).is_err(),
                "{name:?} is not a file name in the key directory",
            );
        }
    }
}
