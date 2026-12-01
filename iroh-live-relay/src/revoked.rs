//! The revoked links of capability chains, read again when their file changes.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use moq_ext_access::policy::Revocations;
use n0_error::e;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::Error;

/// The links an operator revoked, as `--rcan-revoked` names them.
///
/// The file holds one link per line, as the lowercase base32 of its encoding,
/// which `irl rcan revoke` prints. Blank lines and lines that start with `#`
/// are skipped, and a line that is no base32 is skipped with a warning. A
/// verifier asks [`is_revoked`](Revocations::is_revoked) on each decision and
/// gets the set as last read, without touching the file. The relay reads the
/// file again once a second through [`refresh`](Self::refresh), and decides
/// its live iroh sessions again when the set changed. A file that cannot be
/// read later keeps the set last read, so removing it revokes nothing new and
/// restores nothing.
#[derive(Debug, Clone)]
pub(crate) struct RevocationFile {
    path: PathBuf,
    links: Arc<RwLock<HashSet<Vec<u8>>>>,
    /// Counts the changes to the set that a refresh noticed.
    changes: Arc<watch::Sender<u64>>,
}

impl RevocationFile {
    /// Reads the revoked links in `path`.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::AccessConfig`] if the file cannot be read.
    pub(crate) fn load(path: impl Into<PathBuf>) -> Result<Self, Error> {
        let path = path.into();
        let links = read(&path).map_err(|err| {
            e!(Error::AccessConfig {
                message: format!("--rcan-revoked {}: {err}", path.display()),
            })
        })?;
        Ok(Self {
            path,
            links: Arc::new(RwLock::new(links)),
            changes: Arc::new(watch::Sender::new(0)),
        })
    }

    /// Returns a receiver that sees a new value whenever a refresh changed the set.
    pub(crate) fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// Reads the file again, and tells the receivers of [`changes`](Self::changes) if the set changed.
    ///
    /// The file is small, so it is read in full each time rather than
    /// compared by its modification time, which misses a rewrite within one
    /// tick of the file system's clock.
    pub(crate) fn refresh(&self) {
        let links = match read(&self.path) {
            Ok(links) => links,
            Err(err) => {
                warn!(
                    path = %self.path.display(),
                    error = %err,
                    "cannot read the revocation file, keeping the links last read"
                );
                return;
            }
        };
        let mut current = self.links.write().expect("poisoned");
        if *current != links {
            info!(path = %self.path.display(), revoked = links.len(), "read the changed revocation file");
            *current = links;
            self.changes.send_modify(|count| *count += 1);
        }
    }
}

impl Revocations for RevocationFile {
    fn is_revoked(&self, link: &[u8]) -> bool {
        self.links.read().expect("poisoned").contains(link)
    }
}

/// Reads the revoked links in `path`.
fn read(path: &Path) -> std::io::Result<HashSet<Vec<u8>>> {
    Ok(parse(&std::fs::read_to_string(path)?, path))
}

/// Parses the lines of a revocation file, skipping blank lines, comments and lines that are no base32.
fn parse(text: &str, path: &Path) -> HashSet<Vec<u8>> {
    text.lines()
        .map(str::trim)
        .enumerate()
        .filter(|(_, line)| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|(nth, line)| {
            match data_encoding::BASE32_NOPAD_NOCASE.decode(line.as_bytes()) {
                Ok(link) => Some(link),
                Err(err) => {
                    warn!(
                        path = %path.display(),
                        line = nth + 1,
                        error = %err,
                        "skipping a revocation line that is no base32 link"
                    );
                    None
                }
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_revocation_file_is_read_again_when_it_changes() {
        let dir = std::env::temp_dir().join(format!(
            "iroh-live-relay-revoked-{}",
            iroh::SecretKey::generate().public()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("revoked");
        std::fs::write(&path, "# revoked links\n\nmfrgg\nnot base32!\n").unwrap();
        let file = RevocationFile::load(&path).expect("readable");
        let mut changes = file.changes();
        assert!(file.is_revoked(b"abc"));
        assert!(!file.is_revoked(b"abd"));

        // Read again unchanged, the set is the same and nothing is signalled.
        file.refresh();
        assert!(!changes.has_changed().unwrap());

        // A new line takes effect at the next refresh.
        std::fs::write(&path, "mfrgg\nmfrgi\n").unwrap();
        assert!(!file.is_revoked(b"abd"));
        file.refresh();
        assert!(file.is_revoked(b"abd"));
        assert!(changes.has_changed().unwrap());
        changes.mark_unchanged();

        // A file that is gone keeps the links last read.
        std::fs::remove_file(&path).unwrap();
        file.refresh();
        assert!(file.is_revoked(b"abd"));
        assert!(!changes.has_changed().unwrap());
        std::fs::remove_dir_all(&dir).ok();

        let missing = RevocationFile::load(dir.join("missing")).expect_err("no file");
        assert!(matches!(missing, Error::AccessConfig { .. }), "{missing}");
    }
}
