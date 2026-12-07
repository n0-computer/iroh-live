//! The JWT key file, which the relay reads again when it changes.

use std::{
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

/// The JWT keys of `--auth-key`, read again when the file changes.
///
/// The relay's one reader of the file: identified and unidentified clients verify
/// with the same keys, read at the same moment. A file that is missing,
/// cannot be read, or does not parse, as it may for a moment while an
/// editor rewrites it, keeps the keys last read: it refuses new tokens and
/// keeps the live sessions it admitted, which are decided again with those
/// keys. A file missing at two checks in a row is gone, and every JWT is
/// refused. Clones share the keys.
#[derive(Clone, derive_more::Debug)]
pub(crate) struct KeyFile {
    path: PathBuf,
    #[debug(skip)]
    current: Arc<RwLock<Current>>,
}

/// What the last check saw, and the keys last parsed, `None` once the file is gone.
struct Current {
    seen: Seen,
    keys: Arc<Option<JwtVerifier>>,
    /// Whether the last check found the file unusable: missing, unreadable, or not parsing.
    stale: bool,
}

/// What one check of the key file saw.
#[derive(PartialEq, Eq)]
enum Seen {
    /// The file's text, at most [`MAX_KEY_FILE_BYTES`] of it.
    Text(String),
    /// No file.
    Missing,
    /// A file that cannot be read, with the reason.
    Unreadable(String),
}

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
            .map_err(|err| keys_error(err.into()))?;
        let keys = parse_keys(&text).map_err(keys_error)?;
        Ok(Self {
            path: path.to_owned(),
            current: Arc::new(RwLock::new(Current {
                seen: Seen::Text(text),
                keys: Arc::new(Some(JwtVerifier::new(keys))),
                stale: false,
            })),
        })
    }

    /// Reads the file again, and reports whether its keys changed.
    ///
    /// It reads the whole file each time, at most [`MAX_KEY_FILE_BYTES`],
    /// and compares the text: a file rewritten within the same second may
    /// keep its size and modification time. A file past the limit counts as
    /// one that cannot be read. A file missing for the
    /// first time only refuses new tokens, since an editor or a copy may
    /// replace it by deleting it first, and is gone at the next check. Each
    /// change of state is logged once. It blocks on the file system, so run
    /// it off the async runtime.
    pub(crate) fn refresh(&self) -> bool {
        let path = self.path.display();
        let seen = match read_bounded(&self.path) {
            Ok(Some(text)) => Seen::Text(text),
            Ok(None) => Seen::Missing,
            Err(err) => Seen::Unreadable(err.to_string()),
        };
        // Parsed before the lock, which verifiers wait on.
        let parsed = match &seen {
            Seen::Text(text) => Some(
                parse_keys(text)
                    .map(JwtVerifier::new)
                    .map_err(|err| err.to_string()),
            ),
            Seen::Missing | Seen::Unreadable(_) => None,
        };
        let mut current = self.current.write().expect("poisoned");
        if current.seen == seen {
            // Missing at a second check in a row: gone.
            if seen == Seen::Missing && current.keys.is_some() {
                warn!(%path, "the key file is still missing, refusing every JWT");
                current.keys = Arc::new(None);
                return true;
            }
            return false;
        }
        // The state is kept even when it is not usable, so the next check does not warn again.
        current.stale = true;
        match (&seen, parsed) {
            (Seen::Missing, _) => {
                warn!(%path, "the key file is missing, refusing new JWTs; live sessions end if it is still missing at the next check");
            }
            (Seen::Unreadable(reason), _) => {
                warn!(%path, %reason, "cannot read the key file, refusing new JWTs and keeping the keys it held");
            }
            (Seen::Text(_), Some(Ok(keys))) => {
                info!(%path, "read the changed key file");
                current.keys = Arc::new(Some(keys));
                current.stale = false;
                current.seen = seen;
                return true;
            }
            (Seen::Text(_), parsed) => {
                let reason = parsed.and_then(Result::err).unwrap_or_default();
                warn!(%path, %reason, "the changed key file does not parse, keeping the keys it held");
            }
        }
        current.seen = seen;
        false
    }

    /// Verifies a JWT with the keys last read.
    ///
    /// A new session is refused while the file is gone or unusable,
    /// with [`unavailable`]'s code: the relay cannot judge the token then,
    /// so the client should dial again rather than give up on it. A live
    /// session is decided with the keys last read, and closes as
    /// unauthorized once the file is gone.
    pub(crate) fn verify(&self, token: &str, request: &PeerRequest<EndpointId>) -> Decision {
        self.verifier(request.event())?.verify(token, request)
    }

    /// Returns the keys a token is verified with for `event`, as [`verify`](Self::verify) picks them.
    ///
    /// # Errors
    ///
    /// Returns the rejection of a new session while the file is gone or does
    /// not parse, and of a live one once the file is gone.
    pub(crate) fn verifier(&self, event: Event) -> Result<JwtVerifier, Rejection> {
        let current = self.current.read().expect("poisoned");
        let new = event == Event::Connect;
        let reason = match current.keys.as_ref() {
            Some(keys) if !(new && current.stale) => return Ok(keys.clone()),
            Some(_) => {
                "the relay's JWT key file is missing, unreadable or does not parse, so it refuses \
                 new JWTs until it is usable"
            }
            None => "the relay's JWT key file is gone, so it refuses every JWT",
        };
        let rejection = Rejection::new(reason);
        Err(if new {
            rejection.with_code(unavailable())
        } else {
            rejection
        })
    }
}

/// Returns the code a session is refused with while the relay cannot verify tokens.
///
/// It is the code moq-relay closes a session with while its auth server is
/// down, so both kinds of client see the same one. A client takes
/// it as a failed dial, not as a refusal of its token.
pub(crate) fn unavailable() -> moq_net::Error {
    let unavailable = moq_relay::auth::Error::Unavailable(String::new());
    moq_net::Error::Session(moq_net::SessionError::from(&unavailable))
}

/// The most bytes the relay reads of its key file, far more than any key set takes.
const MAX_KEY_FILE_BYTES: usize = 1024 * 1024;

/// Reads the file at `path`, or `None` once it is gone.
///
/// It reads at most [`MAX_KEY_FILE_BYTES`] and one bytes, so a huge file
/// never stalls the reader, and fails on a file past the limit. It fails on
/// anything but a regular file too: opening a pipe blocks until it has a
/// writer, and one that a shell's process substitution made reads empty at
/// the second check.
fn read_bounded(path: &Path) -> std::io::Result<Option<String>> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err(std::io::Error::other("not a regular file")),
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    }
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut text = String::new();
    file.take(MAX_KEY_FILE_BYTES as u64 + 1)
        .read_to_string(&mut text)?;
    if text.len() > MAX_KEY_FILE_BYTES {
        return Err(std::io::Error::other(format!(
            "the file is larger than {MAX_KEY_FILE_BYTES} bytes, more than any key set takes"
        )));
    }
    Ok(Some(text))
}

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

    /// A file that turns unusable refuses new tokens, and live sessions keep its last keys until it is usable again.
    #[test]
    fn an_unusable_key_file_keeps_its_keys_for_live_sessions() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("keys.jwk");
        let key = moq_auth::Key::generate(moq_auth::Algorithm::HS256, None).expect("a key");
        key.to_file(&path).expect("writes");
        let keys = KeyFile::load(&path).expect("a key");
        assert!(!keys.refresh(), "unchanged");
        let claims = moq_auth::Claims::default()
            .with_subscribe(["".parse::<moq_auth::Prefix>().expect("a prefix")]);
        let token = key.sign(&claims).expect("signed");
        let peer = iroh::SecretKey::generate().public();
        let request =
            |event| PeerRequest::new(peer, moq_ext_access::SessionRequest::default(), event);
        let huge = format!("{}{}", jwk(), " ".repeat(MAX_KEY_FILE_BYTES));
        // `None` puts a directory where the file was.
        let unusable: [(&str, Option<Vec<u8>>); 5] = [
            ("truncated mid-rewrite", Some(Vec::new())),
            ("not parsing", Some(b"{".to_vec())),
            ("not UTF-8", Some(vec![0xff, 0xfe, 0xfd])),
            ("past the size limit", Some(huge.into_bytes())),
            ("a directory", None),
        ];
        for (case, contents) in unusable {
            match &contents {
                Some(bytes) => std::fs::write(&path, bytes).expect("writes"),
                None => {
                    std::fs::remove_file(&path).expect("removes");
                    std::fs::create_dir(&path).expect("a directory");
                }
            }
            assert!(!keys.refresh(), "{case}");
            assert!(!keys.refresh(), "{case}: unchanged");
            keys.verify(&token, &request(Event::Connect))
                .expect_err(case);
            keys.verify(&token, &request(Event::Reauthorize))
                .expect(case);
            if contents.is_none() {
                std::fs::remove_dir(&path).expect("removes");
            }
            key.to_file(&path).expect("writes");
            assert!(keys.refresh(), "{case}: usable again");
            keys.verify(&token, &request(Event::Connect)).expect(case);
        }
    }

    /// A file missing at one check refuses new tokens and keeps live sessions; missing at two, it is gone.
    #[test]
    fn a_key_file_is_gone_only_when_missing_at_two_checks() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("keys.jwk");
        std::fs::write(&path, jwk()).expect("writes");
        let keys = KeyFile::load(&path).expect("a key");
        std::fs::remove_file(&path).expect("removes");
        assert!(!keys.refresh(), "a file missing for a moment");
        assert!(
            keys.verifier(Event::Reauthorize).is_ok(),
            "live sessions keep the keys"
        );
        assert!(keys.verifier(Event::Connect).is_err(), "new tokens wait");
        // Back before the next check: nothing ended.
        std::fs::write(&path, jwk()).expect("writes");
        assert!(keys.refresh(), "another key");
        assert!(keys.verifier(Event::Connect).is_ok());
        std::fs::remove_file(&path).expect("removes");
        assert!(!keys.refresh());
        assert!(keys.refresh(), "still missing: gone");
        assert!(keys.verifier(Event::Reauthorize).is_err());
        assert!(keys.verifier(Event::Connect).is_err());
        assert!(!keys.refresh(), "gone stays gone");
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
        std::fs::write(&path, " ".repeat(MAX_KEY_FILE_BYTES + 1)).expect("writes");
        let err = KeyFile::load(&path).expect_err("too large");
        assert!(format!("{err:#}").contains("larger"), "{err:#}");
    }

    /// A pipe is no key file: opening one would block the reader, and it reads empty the second time.
    #[cfg(unix)]
    #[test]
    fn a_pipe_is_refused_rather_than_read() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let fifo = dir.path().join("keys.fifo");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("runs mkfifo");
        assert!(made.success());
        // On a thread, since a reader that opens the pipe never returns.
        let within = |check: Box<dyn FnOnce() -> bool + Send>| {
            let (done, result) = std::sync::mpsc::channel();
            std::thread::spawn(move || done.send(check()).ok());
            result.recv_timeout(std::time::Duration::from_secs(5))
        };
        let path = fifo.clone();
        let refused = within(Box::new(move || KeyFile::load(&path).is_err()));
        assert_eq!(refused, Ok(true), "loading a pipe");

        let path = dir.path().join("keys.jwk");
        std::fs::write(&path, jwk()).expect("writes");
        let keys = KeyFile::load(&path).expect("a key");
        std::fs::rename(&fifo, &path).expect("replaces the file");
        let live = keys.clone();
        let unchanged = within(Box::new(move || !live.refresh()));
        assert_eq!(unchanged, Ok(true), "checking a pipe");
        assert!(keys.verifier(Event::Connect).is_err(), "new tokens wait");
        assert!(keys.verifier(Event::Reauthorize).is_ok());
    }
}
