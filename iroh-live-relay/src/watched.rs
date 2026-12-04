//! The files the relay reads again when they change: the JWT keys and the revoked chain links.

use std::{
    collections::HashSet,
    fmt,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use iroh::EndpointId;
use moq_auth::KeySet;
use moq_ext_access::policy::{
    Authorization, Chain, Event, JwtVerifier, PeerRequest, Rejection, Revocations,
};
use n0_error::e;
use tracing::{info, warn};

use crate::Error;

/// A file whose parsed value the relay keeps, and reads again on [`refresh`](Self::refresh).
///
/// The parser gets the file's text, or `None` once the file is gone. A file
/// that cannot be read for another reason, or does not parse, keeps the
/// value last parsed, and a file that does not parse marks it stale until
/// it parses again. A value that `waits` for applies only once the next
/// check reads the same text, so a file caught mid-rewrite does not apply.
/// Clones share the value.
pub(crate) struct WatchedFile<T> {
    path: PathBuf,
    parse: fn(Option<&str>) -> Result<T, String>,
    /// Reports whether a change from the first value to the second waits for the next check.
    waits: fn(&T, &T) -> bool,
    current: Arc<RwLock<Current<T>>>,
}

/// The text last read, and the value last parsed.
struct Current<T> {
    text: Option<String>,
    value: Arc<T>,
    /// Whether the text last read did not parse.
    stale: bool,
    /// The value of the text last read, which applies if the next check reads the same text.
    pending: Option<T>,
}

impl<T> Clone for WatchedFile<T> {
    fn clone(&self) -> Self {
        Self {
            path: self.path.clone(),
            parse: self.parse,
            waits: self.waits,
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
        waits: fn(&T, &T) -> bool,
    ) -> Self {
        Self {
            path,
            parse,
            waits,
            current: Arc::new(RwLock::new(Current {
                text: Some(text),
                value: Arc::new(value),
                stale: false,
                pending: None,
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
        // Parsed before taking the write lock, which would hold back every
        // reader while the parser verifies signatures.
        let changed = self.current.read().expect("poisoned").text != text;
        let parsed = changed.then(|| (self.parse)(text.as_deref()));
        let mut current = self.current.write().expect("poisoned");
        if current.text == text {
            let Some(value) = current.pending.take() else {
                return false;
            };
            info!(%path, "read the changed file, unchanged since the last check");
            current.value = Arc::new(value);
            return true;
        }
        // Another check changed the text in between, so parse what this one read.
        let parsed = parsed.unwrap_or_else(|| (self.parse)(text.as_deref()));
        // Kept even when it does not parse, so the next check does not warn again.
        current.text = text;
        current.stale = parsed.is_err();
        current.pending = None;
        match parsed {
            Ok(value) if (self.waits)(&current.value, &value) => {
                info!(%path, "read the changed file, applying it if the next check reads the same");
                current.pending = Some(value);
                false
            }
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
        let text = std::fs::read_to_string(path).map_err(|err| keys_error(err.into()))?;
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
            |_, _| false,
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

    /// Verifies a JWT with the keys last read, and reports whether it is unbounded.
    ///
    /// See [`JwtVerifier::verify_unbounded`] for what an unbounded token is.
    ///
    /// A new session is refused while the file does not parse, and a live
    /// one is decided with the keys last read.
    pub(crate) fn verify_unbounded(
        &self,
        token: &str,
        request: &PeerRequest<EndpointId>,
    ) -> Result<(Authorization, bool), Rejection> {
        let verifier = match request.event() {
            Event::Connect => self.for_new_tokens().map_err(Rejection::new)?,
            Event::Reauthorize => self
                .get()
                .as_ref()
                .clone()
                .ok_or_else(|| Rejection::new(GONE))?,
        };
        verifier.verify_unbounded(token, request)
    }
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

/// The revoked links of `--rcan-revoked`, in their binary form.
///
/// The file holds one link per line, as `irl rcan revoke` prints it, and
/// `#` comments. Every other line must be a whole link whose signature
/// verifies: the relay refuses to start on a file with any other line, and
/// a changed file with one keeps every link last read. A new link applies
/// at once. A list that drops a link applies only once the next check, a
/// second later, reads the same file, and a file that is gone keeps the
/// links last read, so a file caught mid-rewrite lifts no revocation.
/// Writing a new file and renaming it over the old one means the relay
/// never reads it half-written: its new links apply at once, and the links
/// it drops a check later.
pub(crate) type RevocationFile = WatchedFile<HashSet<Vec<u8>>>;

impl RevocationFile {
    /// Reads the revoked links at `path`.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidConfig`] if the file cannot be read, or a
    /// line is no link.
    pub(crate) fn load(path: &Path) -> Result<Self, Error> {
        let config_error = |reason: String| {
            e!(Error::InvalidConfig {
                message: format!("--rcan-revoked {}: {reason}", path.display()),
            })
        };
        let text = std::fs::read_to_string(path).map_err(|err| config_error(err.to_string()))?;
        let links = parse_links(&text).map_err(config_error)?;
        Ok(Self::new(
            path.to_owned(),
            text,
            links,
            |text| match text {
                Some(text) => parse_links(text),
                None => Err("the file is gone".to_owned()),
            },
            // A list that drops a link may be a file caught mid-rewrite.
            |old, new| !old.is_subset(new),
        ))
    }
}

impl Revocations for RevocationFile {
    fn is_revoked(&self, link: &[u8]) -> bool {
        self.get().contains(link)
    }
}

/// Parses the lines of a revocation file, skipping blank lines and comments.
///
/// # Errors
///
/// Fails with the number of the first line that is no link, and why.
fn parse_links(text: &str) -> Result<HashSet<Vec<u8>>, String> {
    // Some editors start a file with a byte order mark; elsewhere it refuses the line.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    text.lines()
        .map(str::trim)
        .enumerate()
        .filter(|(_, line)| !line.is_empty() && !line.starts_with('#'))
        .map(|(nth, line)| {
            // The reason names no part of the line, which may be anything.
            Chain::parse_link(line)
                .map_err(|err| format!("line {} is no chain link: {err}", nth + 1))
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
        keys.verify_unbounded(&token, &request(Event::Connect))
            .expect("verifies");
        std::fs::write(&path, "{").expect("writes");
        keys.refresh();
        keys.verify_unbounded(&token, &request(Event::Connect))
            .expect_err("a new session while the file does not parse");
        keys.verify_unbounded(&token, &request(Event::Reauthorize))
            .expect("a live session keeps the keys last read");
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

    /// Returns the revocation lines of a chain's two links, and the links' encodings.
    fn two_links() -> ([String; 2], [Vec<u8>; 2]) {
        use moq_ext_access::policy::{Chain, MoqCapability};
        let (team, alice, phone) = (
            iroh::SecretKey::generate(),
            iroh::SecretKey::generate(),
            iroh::SecretKey::generate(),
        );
        let until = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        let reader = MoqCapability::new().with_subscribe(moq_net::Prefix::all());
        let chain = Chain::issue(
            team.as_signing_key(),
            alice.public().as_verifying_key(),
            &reader,
            until,
        )
        .delegate(
            alice.as_signing_key(),
            phone.public().as_verifying_key(),
            None,
            until,
        )
        .expect("delegated");
        let lines = [0, 1].map(|index| chain.link_string(index).expect("a link"));
        let links = lines.clone().map(|line| {
            data_encoding::BASE32_NOPAD_NOCASE
                .decode(line.as_bytes())
                .expect("base32")
        });
        (lines, links)
    }

    /// A line that is no signed link, such as a pasted token or a link with a comment, refuses the file.
    #[test]
    fn a_revocation_file_refuses_a_line_that_is_no_link() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("revoked");
        let ([first, second], [link, _]) = two_links();
        std::fs::write(&path, format!("# revoked links\n\n{first}\n  {second}  \n"))
            .expect("writes");
        let file = RevocationFile::load(&path).expect("two links");
        assert!(file.is_revoked(&link));
        let token = format!("rcan2:{first}");
        for bad in [
            format!("{first}\n{second} # the phone\n"),
            format!("{first}\n{token}\n"),
            format!("{first}\n\u{feff}{second}\n"),
            format!("{first}\nmfrgg\n"),
        ] {
            std::fs::write(&path, &bad).expect("writes");
            let err = RevocationFile::load(&path).expect_err("a bad line");
            assert!(matches!(err, Error::InvalidConfig { .. }), "{err}");
            assert!(err.to_string().contains("line 2"), "{err}");
        }
        let missing = RevocationFile::load(&dir.path().join("missing")).expect_err("no file");
        assert!(matches!(missing, Error::InvalidConfig { .. }), "{missing}");
    }

    /// A reload adds links at once, keeps every link on a bad line, and drops links only once the file is stable.
    #[test]
    fn a_revocation_file_keeps_its_links_until_a_smaller_list_is_stable() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("revoked");
        let ([first, second], [one, two]) = two_links();
        std::fs::write(&path, format!("{first}\n")).expect("writes");
        let file = RevocationFile::load(&path).expect("a link");
        assert!(!file.refresh(), "unchanged");
        assert!(file.is_revoked(&one) && !file.is_revoked(&two));

        std::fs::write(&path, format!("{first}\n{second}\n")).expect("writes");
        assert!(file.refresh(), "a new link applies at once");
        assert!(file.is_revoked(&one) && file.is_revoked(&two));

        // An existing entry damaged: every link stays revoked.
        std::fs::write(&path, format!("{first}\n{second}!\n")).expect("writes");
        assert!(!file.refresh());
        assert!(!file.refresh());
        assert!(file.is_revoked(&one) && file.is_revoked(&two));

        // Truncated, as a shell redirect does first: nothing is lifted yet.
        std::fs::write(&path, "").expect("writes");
        assert!(!file.refresh(), "a smaller list waits a check");
        assert!(file.is_revoked(&one) && file.is_revoked(&two));
        std::fs::write(&path, format!("{second}\n")).expect("writes");
        assert!(!file.refresh(), "still changing");
        assert!(file.is_revoked(&one) && file.is_revoked(&two));
        assert!(file.refresh(), "the same smaller list a check later");
        assert!(!file.is_revoked(&one) && file.is_revoked(&two));

        // A file that is gone keeps the links last read.
        std::fs::remove_file(&path).expect("removes");
        assert!(!file.refresh());
        assert!(!file.refresh());
        assert!(file.is_revoked(&two));
    }

    /// A list that drops a link lifts its revocation on the second check that reads it.
    #[test]
    fn a_dropped_link_is_lifted_on_the_second_check() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("revoked");
        let ([first, second], [one, two]) = two_links();
        std::fs::write(&path, format!("{first}\n{second}\n")).expect("writes");
        let file = RevocationFile::load(&path).expect("two links");

        std::fs::write(&path, format!("{second}\n")).expect("writes");
        assert!(!file.refresh(), "the first check waits");
        assert!(file.is_revoked(&one));
        assert!(file.refresh(), "the second check applies it");
        assert!(!file.is_revoked(&one) && file.is_revoked(&two));
        assert!(!file.refresh(), "unchanged since");
    }

    /// A path that is there but cannot be read as a file keeps the links last read.
    #[test]
    fn an_unreadable_revocation_file_keeps_its_links() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("revoked");
        let ([first, _], [one, _]) = two_links();
        std::fs::write(&path, format!("{first}\n")).expect("writes");
        let file = RevocationFile::load(&path).expect("a link");

        // A directory in its place fails to read with an error other than not found.
        std::fs::remove_file(&path).expect("removes");
        std::fs::create_dir(&path).expect("a directory");
        assert!(!file.refresh());
        assert!(!file.refresh());
        assert!(file.is_revoked(&one));
    }

    /// A file saved with a byte order mark or Windows line endings reads as the same links.
    #[test]
    fn a_revocation_file_takes_a_byte_order_mark_and_crlf() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("revoked");
        let ([first, second], [one, two]) = two_links();
        for text in [
            format!("\u{feff}{first}\r\n{second}\r\n"),
            format!("\u{feff}# revoked links\r\n{first}\r\n{second}"),
            format!("{first}\r\n{second}\r\n"),
        ] {
            std::fs::write(&path, &text).expect("writes");
            let file = RevocationFile::load(&path).expect("two links");
            assert!(file.is_revoked(&one) && file.is_revoked(&two), "{text:?}");
        }
    }
}
