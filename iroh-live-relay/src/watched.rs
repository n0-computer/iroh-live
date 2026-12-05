//! The file the relay reads again when it changes: the JWT keys.

use std::{
    fmt,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use iroh::EndpointId;
use moq_auth::KeySet;
use moq_ext_access::policy::{Decision, Event, JwtVerifier, PeerRequest, Rejection, TokenVerifier};
use n0_error::e;
use tracing::{info, warn};

use crate::Error;

/// A file whose parsed value the relay keeps, and reads again on [`refresh`](Self::refresh).
///
/// The parser gets the file's text, or `None` once the file is gone. A file
/// that cannot be read for another reason, or does not parse, keeps the
/// value last parsed, and a file that does not parse marks it stale until
/// it parses again. Clones share the value.
pub(crate) struct WatchedFile<T> {
    path: PathBuf,
    parse: fn(Option<&str>) -> Result<T, String>,
    current: Arc<RwLock<Current<T>>>,
}

/// The text last read, and the value last parsed.
struct Current<T> {
    text: Option<String>,
    value: Arc<T>,
    /// Whether the text last read did not parse.
    stale: bool,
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
                stale: false,
            })),
        }
    }

    /// Returns the value last parsed.
    pub(crate) fn get(&self) -> Arc<T> {
        self.current.read().expect("poisoned").value.clone()
    }

    /// Reads the file again, and reports whether its value changed.
    ///
    /// It reads the whole file each time, at most [`MAX_KEY_FILE_BYTES`]
    /// and one, and compares the text: a file rewritten within the same
    /// second may keep its size and modification time. A file past the
    /// limit counts as one that does not parse. It blocks on the file
    /// system, so run it off the async runtime.
    pub(crate) fn refresh(&self) -> bool {
        let path = self.path.display();
        let text = match read_bounded(&self.path) {
            Ok(text) => text,
            Err(err) => {
                warn!(%path, error = %err, "cannot read the file, keeping what it held");
                return false;
            }
        };
        let mut current = self.current.write().expect("poisoned");
        if current.text == text {
            return false;
        }
        let parsed = match &text {
            Some(text) if text.len() > MAX_KEY_FILE_BYTES => Err(too_large()),
            text => (self.parse)(text.as_deref()),
        };
        // Kept even when it does not parse, so the next check does not warn again.
        current.text = text;
        current.stale = parsed.is_err();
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
///
/// The relay's one reader of the file: iroh clients and browsers verify
/// with the same keys, read at the same moment. A file that does not parse,
/// as it may for a moment while an editor rewrites it, refuses new tokens
/// and keeps the live sessions it admitted, which are decided again with
/// the keys last read.
pub(crate) type KeyFile = WatchedFile<Option<JwtVerifier>>;

impl KeyFile {
    /// Reads the JWT keys at `path`: a JWK set, or a single JWK.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Keys`] if the file holds neither a JWK nor a JWK set.
    pub(crate) fn load(path: &Path) -> Result<Self, Error> {
        let keys_error = |source: moq_auth::Error| {
            e!(Error::Keys {
                path: path.to_owned(),
                source: Arc::new(source),
            })
        };
        let text = read_bounded(path)
            .and_then(|text| text.ok_or_else(|| ErrorKind::NotFound.into()))
            .and_then(|text| {
                if text.len() > MAX_KEY_FILE_BYTES {
                    Err(std::io::Error::other(too_large()))
                } else {
                    Ok(text)
                }
            })
            .map_err(|err| keys_error(err.into()))?;
        let keys = parse_keys(&text).map_err(keys_error)?;
        Ok(Self::new(
            path.to_owned(),
            text,
            Some(JwtVerifier::new(keys)),
            |text| match text {
                Some(text) => parse_keys(text)
                    .map(|keys| Some(JwtVerifier::new(keys)))
                    .map_err(|err| err.to_string()),
                None => Ok(None),
            },
        ))
    }

    /// Returns the keys a new token is verified with.
    ///
    /// # Errors
    ///
    /// Fails with the reason when the file is gone, or does not parse.
    pub(crate) fn for_new_tokens(&self) -> Result<JwtVerifier, &'static str> {
        let current = self.current.read().expect("poisoned");
        match (current.value.as_ref(), current.stale) {
            (None, _) => Err(GONE),
            (Some(_), true) => {
                Err("the relay's JWT key file does not parse, so it refuses new JWTs until it does")
            }
            (Some(verifier), false) => Ok(verifier.clone()),
        }
    }

    /// Verifies a JWT with the keys last read.
    ///
    /// A new session is refused while the file is gone or does not parse,
    /// with [`unavailable`]'s code: the relay cannot judge the token then,
    /// so the client should dial again rather than give up on it. A live
    /// session is decided with the keys last read, and closes as
    /// unauthorized once the file is gone.
    pub(crate) fn verify(&self, token: &str, request: &PeerRequest<EndpointId>) -> Decision {
        let verifier = match request.event() {
            Event::Connect => self
                .for_new_tokens()
                .map_err(|reason| Rejection::new(reason).with_code(unavailable()))?,
            Event::Reauthorize => self
                .get()
                .as_ref()
                .clone()
                .ok_or_else(|| Rejection::new(GONE))?,
        };
        verifier.verify(token, request)
    }
}

/// Returns the code a session is refused with while the relay cannot verify tokens.
///
/// It is the code moq-relay closes a session with while its auth server is
/// down, so a browser and an iroh client see the same one. A client takes
/// it as a failed dial, not as a refusal of its token.
pub(crate) fn unavailable() -> moq_net::Error {
    let unavailable = moq_relay::auth::Error::Unavailable(String::new());
    moq_net::Error::Session(moq_net::SessionError::from(&unavailable))
}

/// The most bytes the relay reads of its key file, far more than any key set takes.
const MAX_KEY_FILE_BYTES: usize = 1024 * 1024;

/// Returns why a key file past [`MAX_KEY_FILE_BYTES`] is refused.
fn too_large() -> String {
    format!("the file is larger than {MAX_KEY_FILE_BYTES} bytes, more than any key set takes")
}

/// Reads at most [`MAX_KEY_FILE_BYTES`] and one bytes of the file at `path`, or `None` once it is gone.
///
/// A device or a huge file thus never stalls the reader.
fn read_bounded(path: &Path) -> std::io::Result<Option<String>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut text = String::new();
    file.take(MAX_KEY_FILE_BYTES as u64 + 1)
        .read_to_string(&mut text)?;
    Ok(Some(text))
}

/// Why a JWT is refused once the key file is gone.
const GONE: &str = "the relay's JWT key file is gone, so it refuses every JWT";

/// Parses a JWK set, or a single JWK.
fn parse_keys(text: &str) -> Result<KeySet, moq_auth::Error> {
    if let Ok(keys) = text.parse::<KeySet>() {
        return Ok(keys);
    }
    let key = text.parse::<moq_auth::Key>()?;
    Ok(KeySet {
        keys: vec![Arc::new(key)],
    })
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
        let keys = KeyFile::load(&path).expect("a key");
        assert!(!keys.refresh(), "unchanged");
        assert!(keys.for_new_tokens().is_ok());

        // Truncated mid-rewrite: the keys last read stay for live sessions,
        // and new tokens are refused.
        std::fs::write(&path, "").expect("writes");
        assert!(!keys.refresh());
        assert!(keys.get().is_some());
        assert!(keys.for_new_tokens().is_err());

        std::fs::write(&path, jwk()).expect("writes");
        assert!(keys.refresh(), "another key");
        assert!(keys.for_new_tokens().is_ok());

        // Removed, every token is refused.
        std::fs::remove_file(&path).expect("removes");
        assert!(keys.refresh());
        assert!(keys.get().is_none());
        assert!(keys.for_new_tokens().is_err());
    }

    /// While the file does not parse, a new session's JWT is refused and a live one's still verifies.
    #[test]
    fn a_file_that_does_not_parse_refuses_new_tokens_and_keeps_live_ones() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("keys.jwk");
        let key = moq_auth::Key::generate(moq_auth::Algorithm::HS256, None).expect("a key");
        key.to_file(&path).expect("writes");
        let keys = KeyFile::load(&path).expect("a key");
        let claims = moq_auth::Claims::default()
            .with_subscribe(["".parse::<moq_auth::Prefix>().expect("a prefix")]);
        let token = key.sign(&claims).expect("signed");
        let peer = iroh::SecretKey::generate().public();
        let request =
            |event| PeerRequest::new(peer, moq_ext_access::SessionRequest::default(), event);
        keys.verify(&token, &request(Event::Connect))
            .expect("verifies");
        std::fs::write(&path, "{").expect("writes");
        keys.refresh();
        keys.verify(&token, &request(Event::Connect))
            .expect_err("a new session while the file does not parse");
        keys.verify(&token, &request(Event::Reauthorize))
            .expect("a live session keeps the keys last read");
    }

    /// A file larger than any key set is not read whole: it loads as an error, and later counts as one that does not parse.
    #[test]
    fn a_key_file_past_the_size_limit_is_not_read() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("keys.jwk");
        let huge = " ".repeat(MAX_KEY_FILE_BYTES + 1);
        std::fs::write(&path, &huge).expect("writes");
        let err = KeyFile::load(&path).expect_err("too large");
        assert!(format!("{err:#}").contains("larger"), "{err:#}");

        std::fs::write(&path, jwk()).expect("writes");
        let keys = KeyFile::load(&path).expect("a key");
        std::fs::write(&path, format!("{}{huge}", jwk())).expect("writes");
        assert!(!keys.refresh(), "a file past the limit");
        assert!(keys.get().is_some(), "the keys last read stay");
        assert!(
            keys.for_new_tokens().is_err(),
            "new tokens wait for a usable file"
        );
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
        KeyFile::load(&path).expect("a set");

        std::fs::write(&path, "nowhere near a key").expect("writes");
        let err = KeyFile::load(&path).expect_err("no key");
        assert!(matches!(err, Error::Keys { .. }), "{err:#}");
        let err = KeyFile::load(&dir.path().join("missing")).expect_err("no file");
        assert!(matches!(err, Error::Keys { .. }), "{err:#}");
    }
}
