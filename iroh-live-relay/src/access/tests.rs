use std::path::PathBuf;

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

/// A key file in the temp dir, removed on drop.
struct KeysFile(PathBuf);

impl KeysFile {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "iroh-live-relay-access-keys-{}.jwk",
            iroh::SecretKey::generate().public()
        ));
        moq_auth::Key::generate(moq_auth::Algorithm::HS256, None)
            .expect("a key")
            .to_file(&path)
            .expect("writes the key");
        Self(path)
    }

    fn arg(&self) -> &str {
        self.0.to_str().expect("a UTF-8 temp path")
    }
}

impl Drop for KeysFile {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
    }
}

/// Loads the access state of `config`, for a relay with a fresh endpoint id.
trait LoadAccess {
    fn load_access(&self) -> Result<Access, Error>;
}

impl LoadAccess for Config {
    fn load_access(&self) -> Result<Access, Error> {
        Access::load(self, iroh::SecretKey::generate().public())
    }
}

fn principal() -> String {
    iroh::SecretKey::generate().public().to_string()
}

/// Returns the message of the access error `config` fails with.
fn refused(config: &Config) -> String {
    match config.load_access() {
        Err(Error::AccessConfig { message, .. }) => message,
        Err(other) => panic!("not an access error: {other:#}"),
        Ok(access) => panic!("accepted as {:?}", access.mode),
    }
}

#[test]
fn the_access_mode_is_inferred() {
    assert_eq!(parse(&[]).access_mode().unwrap(), AccessMode::Open);
    let keys = KeysFile::new();
    let key = principal();
    for args in [
        vec!["--auth-key", keys.arg()],
        vec!["--rcan-principal", key.as_str()],
        vec!["--auth-url", "https://auth.example"],
        vec!["--auth-public", "demo"],
        vec!["--auth-public-publish", "demo"],
        vec!["--auth-public-subscribe", "demo"],
        vec!["--auth-public-own-paths"],
        vec!["--auth-own-paths"],
    ] {
        assert_eq!(
            parse(&args).access_mode().unwrap(),
            AccessMode::Private,
            "{args:?}"
        );
    }
    // Neither the session bound nor the pull flag is an auth flag.
    assert_eq!(
        parse(&["--max-session", "1h", "--open-pulls"])
            .access_mode()
            .unwrap(),
        AccessMode::Open
    );
    let mut explicit = parse(&[]);
    explicit.access = Some(AccessMode::Private);
    assert_eq!(explicit.access_mode().unwrap(), AccessMode::Private);
}

#[test]
fn a_contradictory_access_config_is_refused() {
    let keys = KeysFile::new();
    let mut open_with_key = parse(&["--auth-key", keys.arg()]);
    open_with_key.access = Some(AccessMode::Open);
    assert!(refused(&open_with_key).contains("--auth-key"));
    let mut open_with_url = parse(&["--auth-url", "https://auth.example"]);
    open_with_url.access = Some(AccessMode::Open);
    assert!(refused(&open_with_url).contains("AccessMode::Open"));

    let message = refused(&parse(&["--auth-public-own-paths"]));
    assert!(message.contains("publishers only"), "{message}");
    let message = refused(&parse(&["--auth-public-publish", "demo"]));
    assert!(message.contains("every reader"), "{message}");

    for flag in ["--auth-own-paths", "--allow-unexpiring-tokens"] {
        let mut args = vec![flag];
        args.extend(["--auth-public-subscribe", "demo"]);
        let message = refused(&parse(&args));
        assert!(message.contains(flag), "{message}");
    }
}

#[test]
fn a_custom_iroh_policy_needs_auth_settings_or_an_explicit_mode() {
    let mut custom = parse(&[]);
    let err = custom
        .load_access()
        .expect("open, inferred")
        .set_iroh_policy(relay_policy())
        .expect_err("browsers would read everything");
    assert!(err.to_string().contains("Config::access"), "{err}");
    custom.access = Some(AccessMode::Open);
    let access = custom.load_access().expect("open, stated");
    assert_eq!(access.mode(), AccessMode::Open);
    access
        .set_iroh_policy(relay_policy())
        .expect("open, stated");
    // A private mode set in code admits nobody until a custom policy does.
    custom.access = Some(AccessMode::Private);
    let access = custom.load_access().expect("private, stated");
    access.set_iroh_policy(relay_policy()).expect("private");
    assert!(
        access.summary().iter().any(|line| line.contains("refused")),
        "{:?}",
        access.summary()
    );
}

#[test]
fn a_public_publish_prefix_cannot_reach_iroh_paths() {
    for prefix in ["live", "", "rooms", "live/someone", "rooms/someone/topic"] {
        for flag in ["--auth-public", "--auth-public-publish"] {
            let message = refused(&parse(&[flag, prefix]));
            assert!(message.contains("--auth-public-subscribe"), "{message}");
        }
    }
    parse(&["--auth-public", "demo"])
        .load_access()
        .expect("outside live/ and rooms/");
    parse(&["--auth-public", "livestream"])
        .load_access()
        .expect("a prefix ends at a segment");
    parse(&["--auth-public-subscribe", ""])
        .load_access()
        .expect("reading is fine");
}

#[test]
fn a_public_wildcard_is_refused() {
    for flag in [
        "--auth-public",
        "--auth-public-publish",
        "--auth-public-subscribe",
    ] {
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
    let key = principal();
    let arg = format!("{key}@spaces/*");
    assert!(
        Cli::try_parse_from(["relay", "--rcan-principal", &arg]).is_err(),
        "clap parses the flag"
    );
    let mut config = parse(&[]);
    config.rcan_principals = vec![RcanPrincipal::new(key.parse().unwrap()).with_root("spaces/*")];
    assert!(refused(&config).contains("literal path"));
}

#[test]
fn a_zero_max_session_is_refused() {
    let keys = KeysFile::new();
    let config = parse(&["--auth-key", keys.arg(), "--max-session", "0s"]);
    assert!(refused(&config).contains("--max-session"));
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
    let open = parse(&[]).load_access().expect("open");
    let grant = anonymous_iroh(&open).expect("an open relay admits anyone");
    assert!(grant.allows_subscribe("live/someone/cam"));
    assert!(open.pull_tokens.is_none());

    let key = principal();
    let private = parse(&["--rcan-principal", &key])
        .load_access()
        .expect("private");
    assert!(anonymous_iroh(&private).is_none());
    assert!(private.pull_tokens.is_some());

    let area = parse(&["--rcan-principal", &key, "--auth-public", "demo"])
        .load_access()
        .expect("a public area");
    let grant = anonymous_iroh(&area).expect("the public area admits anyone");
    assert!(grant.allows_subscribe("demo/stage") && grant.allows_publish("demo/stage"));
    assert!(!grant.allows_subscribe("live/someone/cam"));
}

#[test]
fn the_startup_line_names_the_mode_and_its_cause() {
    let open = parse(&[]).load_access().expect("open");
    assert!(open.summary[0].starts_with("access: open"));
    assert!(
        open.warnings
            .iter()
            .any(|warning| warning.contains("access is open"))
    );

    let keys = KeysFile::new();
    let key = principal();
    let private = parse(&[
        "--auth-key",
        keys.arg(),
        "--rcan-principal",
        &format!("{key}@spaces/team"),
        "--auth-public-subscribe",
        "demo",
        "--bind",
        "127.0.0.1:0",
    ])
    .load_access()
    .expect("private");
    let text = private.summary.join("\n");
    assert!(
        text.contains(
            "access: private (from --auth-key, --auth-public-subscribe, --rcan-principal)"
        ),
        "{text}"
    );
    assert!(
        text.contains("without a token: browsers and iroh clients subscribe demo, publish nothing"),
        "{text}"
    );
    assert!(text.contains("at spaces/team"), "{text}");
    assert!(text.contains("for at most 24h"), "{text}");
    assert!(private.warnings.is_empty(), "{:?}", private.warnings);

    let anywhere = parse(&["--auth-key", keys.arg()])
        .load_access()
        .expect("private");
    assert!(
        anywhere
            .warnings
            .iter()
            .any(|warning| warning.contains("plain HTTP")),
        "{:?}",
        anywhere.warnings
    );
}

#[test]
fn open_pulls_warn_when_anonymous_sessions_read_pullable_paths() {
    let key = principal();
    let reads_live = parse(&[
        "--rcan-principal",
        &key,
        "--auth-public-subscribe",
        "",
        "--open-pulls",
    ])
    .load_access()
    .expect("private");
    assert!(
        reads_live
            .warnings
            .iter()
            .any(|warning| warning.contains("--open-pulls")),
        "{:?}",
        reads_live.warnings
    );
    // A ticket's name may span segments, so a prefix below `live/<id>/<name>` still reaches pulls.
    let deep = parse(&[
        "--rcan-principal",
        &key,
        "--auth-public-subscribe",
        "live/someone/cams/hd",
        "--open-pulls",
    ])
    .load_access()
    .expect("private");
    assert!(
        deep.warnings
            .iter()
            .any(|warning| warning.contains("--open-pulls")),
        "{:?}",
        deep.warnings
    );
    let demo_only = parse(&[
        "--rcan-principal",
        &key,
        "--auth-public-subscribe",
        "demo",
        "--open-pulls",
    ])
    .load_access()
    .expect("private");
    assert!(
        !demo_only
            .warnings
            .iter()
            .any(|warning| warning.contains("--open-pulls")),
        "{:?}",
        demo_only.warnings
    );
}

#[test]
fn an_auth_url_without_an_iroh_verifier_warns() {
    let access = parse(&["--auth-url", "https://auth.example"])
        .load_access()
        .expect("private");
    assert!(access.browsers.is_none());
    assert!(
        access
            .warnings
            .iter()
            .any(|warning| warning.contains("--auth-url decides browsers only"))
    );
}

#[test]
fn the_startup_line_hides_the_auth_servers_secret() {
    let access = parse(&["--auth-url", "https://relay:hunter2@auth.example/"])
        .load_access()
        .expect("private");
    let text = access.summary.join("\n");
    assert!(text.contains("https://auth.example/"), "{text}");
    assert!(!text.contains("hunter2"), "{text}");
}

#[test]
fn the_chain_and_lifetime_settings_are_checked() {
    let key = principal();
    let message = refused(&parse(&[
        "--rcan-revoked",
        "revoked.txt",
        "--auth-public-subscribe",
        "demo",
    ]));
    assert!(message.contains("--rcan-revoked"), "{message}");
    let message = refused(&parse(&[
        "--rcan-mount",
        "moq-eu",
        "--auth-public-subscribe",
        "demo",
    ]));
    assert!(message.contains("--rcan-mount"), "{message}");
    for mount in ["", "a//b", "moq/*"] {
        let message = refused(&parse(&["--rcan-principal", &key, "--rcan-mount", mount]));
        assert!(message.contains("--rcan-mount"), "{mount:?}: {message}");
    }
    let message = refused(&parse(&[
        "--rcan-principal",
        &key,
        "--rcan-revoked",
        "/nonexistent/revoked.txt",
    ]));
    assert!(message.contains("--rcan-revoked"), "{message}");
    let message = refused(&parse(&[
        "--rcan-principal",
        &key,
        "--max-token-lifetime",
        "0s",
    ]));
    assert!(message.contains("--max-token-lifetime"), "{message}");

    // `--auth-key-pulls` needs a key file, on the command line and in code.
    assert!(Cli::try_parse_from(["relay", "--auth-key-pulls"]).is_err());
    let mut config = parse(&["--rcan-principal", &key]);
    config.auth_key_pulls = true;
    assert!(refused(&config).contains("--auth-key-pulls"));
}

#[test]
fn the_startup_line_says_who_may_pull() {
    let keys = KeysFile::new();
    let key = principal();
    let text = |args: &[&str]| {
        parse(args)
            .load_access()
            .expect("private")
            .summary
            .join("\n")
    };
    let chains = text(&["--rcan-principal", &key, "--auth-key", keys.arg()]);
    assert!(
        chains.contains("pulls: sessions with a chain that grants read and use"),
        "{chains}"
    );
    assert!(!chains.contains("JWT that reads"), "{chains}");
    assert!(chains.contains("tokens valid for at most"), "{chains}");
    assert!(chains.contains("resources under moq/"), "{chains}");
    let jwts = text(&["--auth-key", keys.arg(), "--auth-key-pulls"]);
    assert!(jwts.contains("pulls: sessions with a JWT"), "{jwts}");
    let neither = text(&["--auth-key", keys.arg()]);
    assert!(
        neither.contains("JWTs pull only with --auth-key-pulls"),
        "{neither}"
    );

    // A browser's JWT pulls only with the flag.
    let browsers = |args: &[&str]| parse(args).load_access().expect("private").browsers;
    let without = browsers(&["--auth-key", keys.arg()]).expect("browsers");
    assert!(without.tokens.is_none());
    let with = browsers(&["--auth-key", keys.arg(), "--auth-key-pulls"]).expect("browsers");
    assert!(with.tokens.is_some());
}
