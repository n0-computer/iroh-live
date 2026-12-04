//! The files the relay reads again when they change: the JWT keys and the revoked chain links.

use std::{
    collections::HashSet,
    fmt,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use iroh::EndpointId;
use moq_auth::{KeySet, serve};
use moq_ext_access::policy::{Authorization, JwtVerifier, PeerRequest, Rejection, Revocations};
use n0_error::e;
use tracing::{info, warn};

use crate::Error;

/// A file whose parsed value the relay keeps, and reads again on [`refresh`](Self::refresh).
///
/// The parser gets the file's text, or `None` once the file is gone. A file
/// that cannot be read for another reason, or does not parse, keeps the
/// value last parsed. Clones share the value.
pub(crate) struct WatchedFile<T> {
    path: PathBuf,
    parse: fn(Option<&str>) -> Result<T, String>,
    current: Arc<RwLock<Current<T>>>,
}

/// The text last read, and the value last parsed.
struct Current<T> {
    text: Option<String>,
    value: Arc<T>,
}

impl<T> Clone for WatchedFile<T> {
    fn clone(&self) -> Self {
        Self {
            path: self.path.clone(),
            parse: self.parse,
            current: self.current.clone(),
        }
    }
}

impl<T> fmt::Debug for WatchedFile<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WatchedFile")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl<T> WatchedFile<T> {
    /// Watches the file at `path`, whose `text` parsed as `value`.
    fn new(
        path: PathBuf,
        text: String,
        value: T,
        parse: fn(Option<&str>) -> Result<T, String>,
    ) -> Self {
        Self {
            path,
            parse,
            current: Arc::new(RwLock::new(Current {
                text: Some(text),
                value: Arc::new(value),
            })),
        }
    }

    /// Returns the value last parsed.
    pub(crate) fn get(&self) -> Arc<T> {
        self.current.read().expect("poisoned").value.clone()
    }

    /// Reads the file again, and reports whether its value changed.
    pub(crate) fn refresh(&self) -> bool {
        let path = self.path.display();
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => Some(text),
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => {
                warn!(%path, error = %err, "cannot read the file, keeping what it held");
                return false;
            }
        };
        let mut current = self.current.write().expect("poisoned");
        if current.text == text {
            return false;
        }
        let parsed = (self.parse)(text.as_deref());
        // Kept even when it does not parse, so the next check does not warn again.
        current.text = text;
        match parsed {
            Ok(value) => {
                info!(%path, "read the changed file");
                current.value = Arc::new(value);
                true
            }
            Err(reason) => {
                warn!(%path, %reason, "the changed file does not parse, keeping what it held");
                false
            }
        }
    }
}

/// The JWT keys of `--auth-key`, or `None` once the file is gone, which refuses every JWT.
pub(crate) type KeyFile = WatchedFile<Option<JwtVerifier>>;

impl KeyFile {
    /// Reads the JWT keys at `path`, and returns them with the file as moq-auth's reference policy reads it.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Keys`] if the file holds neither a JWK nor a JWK set.
    pub(crate) fn load(path: &Path) -> Result<(Self, serve::Keys), Error> {
        let keys_error = |source: moq_auth::Error| {
            e!(Error::Keys {
                path: path.to_owned(),
                source: Arc::new(source),
            })
        };
        let text = std::fs::read_to_string(path).map_err(|err| keys_error(err.into()))?;
        let (keys, is_set) = parse_keys(&text).map_err(keys_error)?;
        let source = if is_set {
            serve::Keys::Set(path.to_owned())
        } else {
            serve::Keys::File(path.to_owned())
        };
        let verifier = Some(JwtVerifier::new(keys));
        let file = Self::new(path.to_owned(), text, verifier, |text| match text {
            Some(text) => parse_keys(text)
                .map(|(keys, _)| Some(JwtVerifier::new(keys)))
                .map_err(|err| err.to_string()),
            None => Ok(None),
        });
        Ok((file, source))
    }
}

/// Parses a JWK set, or a single JWK, and reports whether it was a set.
fn parse_keys(text: &str) -> Result<(KeySet, bool), moq_auth::Error> {
    if let Ok(keys) = text.parse::<KeySet>() {
        return Ok((keys, true));
    }
    let key = text.parse::<moq_auth::Key>()?;
    Ok((
        KeySet {
            keys: vec![Arc::new(key)],
        },
        false,
    ))
}

impl KeyFile {
    /// Verifies a JWT with the keys last read, and reports whether it is rooted at `/`.
    pub(crate) fn verify_rooted(
        &self,
        token: &str,
        request: &PeerRequest<EndpointId>,
    ) -> Result<(Authorization, bool), Rejection> {
        match self.get().as_ref() {
            Some(verifier) => verifier.verify_rooted(token, request),
            None => Err(Rejection::new("the relay cannot read its JWT keys")),
        }
    }
}

/// The revoked links of `--rcan-revoked`, in their binary form.
///
/// The file holds one link per line in base32, as `irl rcan revoke` prints
/// it, and `#` comments. A file that is gone keeps the links last read, so
/// removing it restores nothing.
pub(crate) type RevocationFile = WatchedFile<HashSet<Vec<u8>>>;

impl RevocationFile {
    /// Reads the revoked links at `path`.
    pub(crate) fn load(path: &Path) -> Result<Self, Error> {
        let text = std::fs::read_to_string(path).map_err(|err| {
            e!(Error::AccessConfig {
                message: format!("--rcan-revoked {}: {err}", path.display()),
            })
        })?;
        let links = parse_links(&text);
        Ok(Self::new(path.to_owned(), text, links, |text| match text {
            Some(text) => Ok(parse_links(text)),
            None => Err("the file is gone".to_owned()),
        }))
    }
}

impl Revocations for RevocationFile {
    fn is_revoked(&self, link: &[u8]) -> bool {
        self.get().contains(link)
    }
}

/// Parses the lines of a revocation file, skipping blank lines, comments and invalid lines.
fn parse_links(text: &str) -> HashSet<Vec<u8>> {
    text.lines()
        .map(str::trim)
        .enumerate()
        .filter(|(_, line)| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|(nth, line)| {
            match data_encoding::BASE32_NOPAD_NOCASE.decode(line.as_bytes()) {
                Ok(link) => Some(link),
                Err(err) => {
                    warn!(line = nth + 1, error = %err, "skipping a revocation line that is no base32 link");
                    None
                }
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Generates a JWK as `--auth-key` takes it.
    fn jwk() -> String {
        let key = moq_auth::Key::generate(moq_auth::Algorithm::HS256, None).expect("a key");
        key.to_base64().expect("encodes")
    }

    #[test]
    fn a_key_file_keeps_its_keys_until_it_parses_or_is_gone() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("keys.jwk");
        std::fs::write(&path, jwk()).expect("writes");
        let (keys, source) = KeyFile::load(&path).expect("a key");
        assert!(matches!(source, serve::Keys::File(_)));
        assert!(!keys.refresh(), "unchanged");

        // Truncated mid-rewrite: the keys last read stay.
        std::fs::write(&path, "").expect("writes");
        assert!(!keys.refresh());
        assert!(keys.get().is_some());

        std::fs::write(&path, jwk()).expect("writes");
        assert!(keys.refresh(), "another key");

        // Removed, every token is refused.
        std::fs::remove_file(&path).expect("removes");
        assert!(keys.refresh());
        assert!(keys.get().is_none());
    }

    #[test]
    fn a_key_set_and_a_file_without_a_key_load_as_they_should() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("keys.json");
        let set = KeySet {
            keys: vec![
                Arc::new(moq_auth::Key::generate(moq_auth::Algorithm::HS256, None).unwrap()),
                Arc::new(moq_auth::Key::generate(moq_auth::Algorithm::HS256, None).unwrap()),
            ],
        };
        set.to_file(&path).expect("writes the set");
        let (_, source) = KeyFile::load(&path).expect("a set");
        assert!(matches!(source, serve::Keys::Set(_)));

        std::fs::write(&path, "nowhere near a key").expect("writes");
        let err = KeyFile::load(&path).expect_err("no key");
        assert!(matches!(err, Error::Keys { .. }), "{err:#}");
        let err = KeyFile::load(&dir.path().join("missing")).expect_err("no file");
        assert!(matches!(err, Error::Keys { .. }), "{err:#}");
    }

    #[test]
    fn a_revocation_file_is_read_again_when_it_changes() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("revoked");
        std::fs::write(&path, "# revoked links\n\nmfrgg\nnot base32!\n").expect("writes");
        let file = RevocationFile::load(&path).expect("readable");
        assert!(file.is_revoked(b"abc"));
        assert!(!file.is_revoked(b"abd"));
        assert!(!file.refresh(), "unchanged");

        std::fs::write(&path, "mfrgg\nmfrgi\n").expect("writes");
        assert!(file.refresh());
        assert!(file.is_revoked(b"abd"));

        // A file that is gone keeps the links last read.
        std::fs::remove_file(&path).expect("removes");
        assert!(!file.refresh());
        assert!(file.is_revoked(b"abd"));

        let missing = RevocationFile::load(&dir.path().join("missing")).expect_err("no file");
        assert!(matches!(missing, Error::AccessConfig { .. }), "{missing}");
    }
}
