use clap::Parser;
use iroh_live_node::{
    SessionRequest,
    policy::{Event, PeerRequest},
};

use super::*;
use crate::RcanPrincipal;

#[derive(Parser)]
struct Cli {
    #[command(flatten)]
    relay: Config,
}

fn parse(args: &[&str]) -> Config {
    Cli::try_parse_from(std::iter::once("relay").chain(args.iter().copied()))
        .map(|cli| cli.relay)
        .unwrap_or_else(|err| panic!("{args:?} parse: {err}"))
}

/// A JWT key file in a temp dir that lives as long as this.
struct KeysFile {
    _dir: tempfile::TempDir,
    path: String,
}

impl KeysFile {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("keys.jwk");
        moq_auth::Key::generate(moq_auth::Algorithm::HS256, None)
            .expect("a key")
            .to_file(&path)
            .expect("writes the key");
        let path = path.to_str().expect("a UTF-8 temp path").to_owned();
        Self { _dir: dir, path }
    }

    fn arg(&self) -> &str {
        &self.path
    }
}

/// Loads the access state of `args`, for a relay with a fresh endpoint id.
fn load(args: &[&str]) -> Result<Access, Error> {
    Access::load(&parse(args), iroh::SecretKey::generate().public())
}

fn principal() -> String {
    iroh::SecretKey::generate().public().to_string()
}

/// Returns the message of the access error `args` fail with.
fn refused(args: &[&str]) -> String {
    match load(args) {
        Err(Error::AccessConfig { message, .. }) => message,
        Err(other) => panic!("not an access error: {other:#}"),
        Ok(access) => panic!("accepted as {:?}", access.mode),
    }
}

#[test]
fn any_auth_setting_makes_the_relay_private() {
    assert_eq!(parse(&["--auth-open"]).mode(), AccessMode::Open);
    let keys = KeysFile::new();
    let key = principal();
    for args in [
        vec!["--auth-key", keys.arg()],
        vec!["--rcan-principal", key.as_str()],
        vec!["--auth-url", "https://auth.example"],
        vec!["--auth-public-publish", "demo"],
        vec!["--auth-public-subscribe", "demo"],
        vec!["--auth-own-paths", "everyone"],
    ] {
        assert_eq!(parse(&args).mode(), AccessMode::Private, "{args:?}");
    }
    // Neither the session bound nor the pull flag is an auth setting.
    let open = load(&[
        "--auth-open",
        "--max-session",
        "1h",
        "--open-pulls",
        "--auth-own-paths",
        "none",
    ])
    .expect("open");
    assert_eq!(open.mode(), AccessMode::Open);
}

#[test]
fn a_relay_without_an_access_setting_is_refused() {
    for args in [
        &[][..],
        &["--open-pulls", "--max-session", "1h"],
        &["--auth-own-paths", "none"],
    ] {
        let message = refused(args);
        assert!(message.contains("no access setting"), "{message}");
        assert!(message.contains("--auth-open"), "{message}");
    }
}

#[test]
fn auth_open_contradicts_the_private_settings() {
    let keys = KeysFile::new();
    let key = principal();
    for args in [
        vec!["--auth-key", keys.arg()],
        vec!["--rcan-principal", key.as_str()],
        vec!["--auth-url", "https://auth.example"],
        vec!["--auth-public-subscribe", ""],
        vec!["--auth-own-paths", "everyone"],
    ] {
        let message = refused(&[&["--auth-open"][..], &args].concat());
        assert!(message.contains("contradicts"), "{args:?}: {message}");
    }
}

#[test]
fn a_relay_that_admits_no_reader_is_refused() {
    for args in [
        &["--auth-own-paths", "everyone"][..],
        &["--auth-public-publish", "demo"],
    ] {
        let message = refused(args);
        assert!(message.contains("every reader"), "{message}");
    }
    let message = refused(&[
        "--auth-own-paths",
        "tokens",
        "--auth-public-subscribe",
        "demo",
    ]);
    assert!(message.contains("--auth-own-paths tokens"), "{message}");
}

#[test]
fn a_custom_iroh_policy_needs_a_private_relay() {
    let err = load(&["--auth-open"])
        .expect("open")
        .set_iroh_policy(relay_policy())
        .expect_err("browsers would read everything");
    assert!(err.to_string().contains("private relay"), "{err}");
    load(&["--auth-public-subscribe", "demo"])
        .expect("private")
        .set_iroh_policy(relay_policy())
        .expect("a private relay");
}

#[test]
fn a_public_publish_prefix_cannot_reach_iroh_paths() {
    for prefix in ["live", "", "rooms", "live/someone", "rooms/someone/topic"] {
        let message = refused(&["--auth-public-publish", prefix]);
        assert!(message.contains("--auth-public-publish"), "{message}");
    }
    for prefix in ["demo", "livestream"] {
        load(&[
            "--auth-public-publish",
            prefix,
            "--auth-public-subscribe",
            prefix,
        ])
        .expect("outside live/ and rooms/");
    }
    load(&["--auth-public-subscribe", ""]).expect("reading is fine");
}

#[test]
fn a_public_wildcard_is_refused() {
    for flag in ["--auth-public-publish", "--auth-public-subscribe"] {
        for wildcard in ["demo/**", "**", "*/cam"] {
            assert!(
                Cli::try_parse_from(["relay", flag, wildcard]).is_err(),
                "{flag} {wildcard}"
            );
        }
    }
}

#[test]
fn a_principal_with_a_wildcard_root_is_refused() {
    let arg = format!("{}@spaces/*", principal());
    assert!(Cli::try_parse_from(["relay", "--rcan-principal", &arg]).is_err());
    let err = arg.parse::<RcanPrincipal>().expect_err("a wildcard root");
    assert!(err.to_string().contains("literal path"), "{err}");
}

#[test]
fn the_token_bounds_and_the_revocation_file_are_checked() {
    let keys = KeysFile::new();
    let key = principal();
    let message = refused(&["--auth-key", keys.arg(), "--max-session", "0s"]);
    assert!(message.contains("--max-session"), "{message}");
    let message = refused(&["--rcan-principal", &key, "--max-token-lifetime", "0s"]);
    assert!(message.contains("--max-token-lifetime"), "{message}");
    let message = refused(&[
        "--rcan-revoked",
        "revoked.txt",
        "--auth-public-subscribe",
        "demo",
    ]);
    assert!(message.contains("--rcan-revoked"), "{message}");
    let message = refused(&[
        "--rcan-principal",
        &key,
        "--rcan-revoked",
        "/nonexistent/revoked.txt",
    ]);
    assert!(message.contains("--rcan-revoked"), "{message}");
}

/// Decides an iroh client with no token under `access`.
fn anonymous_iroh(access: &Access) -> Option<iroh_live_node::Grant> {
    let peer = iroh::SecretKey::generate().public();
    let request = PeerRequest::new(peer, SessionRequest::default(), Event::Connect);
    n0_future::future::block_on(DynPolicy::decide(&*access.default_iroh_policy(), &request))
        .ok()
        .map(|authorization| authorization.grant)
}

#[test]
fn the_modes_compose_the_iroh_policy() {
    let open = load(&["--auth-open"]).expect("open");
    let grant = anonymous_iroh(&open).expect("an open relay admits anyone");
    assert!(grant.allows_subscribe("live/someone/cam"));
    assert!(open.pull_tokens.is_none());

    let key = principal();
    let private = load(&["--rcan-principal", &key]).expect("private");
    assert!(anonymous_iroh(&private).is_none());
    assert!(private.pull_tokens.is_some());

    let area = load(&[
        "--rcan-principal",
        &key,
        "--auth-public-publish",
        "demo",
        "--auth-public-subscribe",
        "demo",
    ])
    .expect("a public area");
    let grant = anonymous_iroh(&area).expect("the public area admits anyone");
    assert!(grant.allows_subscribe("demo/stage") && grant.allows_publish("demo/stage"));
    assert!(!grant.allows_subscribe("live/someone/cam"));

    // JWTs never pull, so a key file alone has no pull policy.
    let keys = KeysFile::new();
    let jwts = load(&["--auth-key", keys.arg()]).expect("private");
    assert!(jwts.pull_tokens.is_none());
}

#[test]
fn the_startup_lines_describe_the_access() {
    let open = load(&["--auth-open"]).expect("open");
    assert!(open.summary[0].starts_with("access: open"));
    assert!(
        open.warnings
            .iter()
            .any(|warning| warning.contains("access is open"))
    );

    let keys = KeysFile::new();
    let key = principal();
    let private = load(&[
        "--auth-key",
        keys.arg(),
        "--rcan-principal",
        &format!("{key}@spaces/team"),
        "--auth-public-subscribe",
        "demo",
        "--bind",
        "127.0.0.1:0",
    ])
    .expect("private");
    let text = private.summary.join("\n");
    assert!(text.contains("access: private"), "{text}");
    assert!(
        text.contains("without a token: subscribe demo, publish nothing"),
        "{text}"
    );
    assert!(text.contains("rcan chains from"), "{text}");
    assert!(text.contains("sessions of at most 24h"), "{text}");
    assert!(text.contains("pulls: rcan chains"), "{text}");
    assert!(private.warnings.is_empty(), "{:?}", private.warnings);

    let jwts = load(&["--auth-key", keys.arg(), "--max-token-lifetime", "never"]).expect("private");
    let text = jwts.summary.join("\n");
    assert!(text.contains("any lifetime"), "{text}");
    assert!(text.contains("pulls: none"), "{text}");
    assert!(
        jwts.warnings
            .iter()
            .any(|warning| warning.contains("plain HTTP")),
        "{:?}",
        jwts.warnings
    );
}

#[test]
fn open_pulls_warn_when_anonymous_sessions_read_pullable_paths() {
    let key = principal();
    let warns = |subscribe: &str| {
        load(&[
            "--rcan-principal",
            &key,
            "--auth-public-subscribe",
            subscribe,
            "--open-pulls",
        ])
        .expect("private")
        .warnings
        .iter()
        .any(|warning| warning.contains("--open-pulls"))
    };
    assert!(warns(""));
    // A ticket's name may span segments, so a prefix below `live/<id>/<name>` still reaches pulls.
    assert!(warns("live/someone/cams/hd"));
    assert!(!warns("demo"));
}

#[test]
fn an_auth_url_without_an_iroh_verifier_warns() {
    let access = load(&["--auth-url", "https://auth.example"]).expect("private");
    assert!(matches!(access.browsers, Browsers::AuthServer));
    assert!(
        access
            .warnings
            .iter()
            .any(|warning| warning.contains("--auth-url decides browsers only"))
    );
}

#[test]
fn the_startup_lines_hide_the_auth_servers_secret() {
    let access = load(&["--auth-url", "https://relay:hunter2@auth.example/"]).expect("private");
    let text = access.summary.join("\n");
    assert!(text.contains("https://auth.example/"), "{text}");
    assert!(!text.contains("hunter2"), "{text}");
}
