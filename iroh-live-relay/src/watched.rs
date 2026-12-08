//! The files the relay reads again when they change: the JWT keys and the revoked chain links.

use std::{
    collections::HashSet,
    io::{ErrorKind, Read},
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

    /// Verifies a JWT with the keys last read, and reports whether it is unbounded.
    ///
    /// See [`JwtVerifier::verify_unbounded`] for what an unbounded token is.
    ///
    /// A new session is refused while the file is gone or unusable,
    /// with [`unavailable`]'s code: the relay cannot judge the token then,
    /// so the client should dial again rather than give up on it. A live
    /// session is decided with the keys last read, and closes as
    /// unauthorized once the file is gone.
    pub(crate) fn verify_unbounded(
        &self,
        token: &str,
        request: &PeerRequest<EndpointId>,
    ) -> Result<(Authorization, bool), Rejection> {
        self.verifier(request.event())?
            .verify_unbounded(token, request)
    }

    /// Returns the keys a token is verified with for `event`, as [`verify_unbounded`](Self::verify_unbounded) picks them.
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

/// The most bytes the relay reads of its key file or its revocation file, far more than any key set takes.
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
#[derive(Clone, derive_more::Debug)]
pub(crate) struct RevocationFile {
    path: PathBuf,
    #[debug(skip)]
    current: Arc<RwLock<Revoked>>,
}

/// The text last read, the links that apply, and the links that wait for the next check.
struct Revoked {
    text: Option<String>,
    links: Arc<HashSet<Vec<u8>>>,
    /// The links of the text last read, which apply if the next check reads the same text.
    pending: Option<HashSet<Vec<u8>>>,
}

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
        let text = read_bounded(path)
            .and_then(|text| text.ok_or_else(|| ErrorKind::NotFound.into()))
            .map_err(|err| config_error(err.to_string()))?;
        let links = parse_revocations(Some(&text)).map_err(config_error)?;
        Ok(Self {
            path: path.to_owned(),
            current: Arc::new(RwLock::new(Revoked {
                text: Some(text),
                links: Arc::new(links),
                pending: None,
            })),
        })
    }

    /// Reads the file again, and reports whether the revoked links changed.
    ///
    /// Reads as [`KeyFile::refresh`] does, and blocks on the file system the
    /// same way. A list that drops a link waits for the next check.
    pub(crate) fn refresh(&self) -> bool {
        let path = self.path.display();
        let text = match read_bounded(&self.path) {
            Ok(text) => text,
            Err(err) => {
                warn!(%path, error = %err, "cannot read the revocation file, keeping the links it held");
                return false;
            }
        };
        // Parsed before taking the write lock, which would hold back every
        // decision while the parser verifies signatures.
        let changed = self.current.read().expect("poisoned").text != text;
        let parsed = changed.then(|| parse_revocations(text.as_deref()));
        let mut current = self.current.write().expect("poisoned");
        if current.text == text {
            let Some(links) = current.pending.take() else {
                return false;
            };
            info!(%path, "read the changed revocation file, unchanged since the last check");
            current.links = Arc::new(links);
            return true;
        }
        // Another check changed the text in between, so parse what this one read.
        let parsed = parsed.unwrap_or_else(|| parse_revocations(text.as_deref()));
        // Kept even when it does not parse, so the next check does not warn again.
        current.text = text;
        current.pending = None;
        match parsed {
            // A list that drops a link may be a file caught mid-rewrite.
            Ok(links) if !current.links.is_subset(&links) => {
                info!(%path, "read the changed revocation file, applying it if the next check reads the same");
                current.pending = Some(links);
                false
            }
            Ok(links) => {
                info!(%path, "read the changed revocation file");
                current.links = Arc::new(links);
                true
            }
            Err(reason) => {
                warn!(%path, %reason, "the changed revocation file does not parse, keeping the links it held");
                false
            }
        }
    }
}

impl Revocations for RevocationFile {
    fn is_revoked(&self, link: &[u8]) -> bool {
        self.current.read().expect("poisoned").links.contains(link)
    }
}

/// Parses a revocation file's text, `None` once the file is gone.
///
/// # Errors
///
/// Fails for a file that is gone or past [`MAX_KEY_FILE_BYTES`], and with
/// the number of the first line that is no link, and why.
fn parse_revocations(text: Option<&str>) -> Result<HashSet<Vec<u8>>, String> {
    match text {
        None => Err("the file is gone".to_owned()),
        Some(text) if text.len() > MAX_KEY_FILE_BYTES => Err(format!(
            "the file is larger than {MAX_KEY_FILE_BYTES} bytes"
        )),
        Some(text) => parse_links(text),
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
            keys.verify_unbounded(&token, &request(Event::Connect))
                .expect_err(case);
            keys.verify_unbounded(&token, &request(Event::Reauthorize))
                .expect(case);
            if contents.is_none() {
                std::fs::remove_dir(&path).expect("removes");
            }
            key.to_file(&path).expect("writes");
            assert!(keys.refresh(), "{case}: usable again");
            keys.verify_unbounded(&token, &request(Event::Connect))
                .expect(case);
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
