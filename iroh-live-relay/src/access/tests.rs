use clap::Parser;
use iroh_live_node::{
    SessionRequest,
    policy::{Event, PeerRequest},
};
use moq_net::SessionError;

use super::*;
use crate::{RcanPrincipal, relay_policy};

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
        Err(Error::InvalidConfig { message, .. }) => message,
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
    for short in ["0s", "1ns", "999ms"] {
        let message = refused(&["--auth-key", keys.arg(), "--max-session", short]);
        assert!(message.contains("--max-session"), "{short}: {message}");
    }
    load(&["--auth-key", keys.arg(), "--max-session", "1s"]).expect("a second");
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
    iroh_client(access, SessionRequest::default())
        .ok()
        .map(|authorization| authorization.grant)
}

/// Decides an iroh client that asked for `session` under `access`.
fn iroh_client(access: &Access, session: SessionRequest) -> moq_ext_access::policy::Decision {
    let peer = iroh::SecretKey::generate().public();
    let request = PeerRequest::new(peer, session, Event::Connect);
    n0_future::future::block_on(DynPolicy::decide(&*access.default_iroh_policy(), &request))
}

/// A private relay refuses a credential it cannot verify, and admits only a client without one to its public area.
#[test]
fn a_private_relay_never_takes_a_credential_for_none() {
    let keys = KeysFile::new();
    let public = [
        "--auth-public-subscribe",
        "demo",
        "--auth-own-paths",
        "everyone",
    ];
    let public_only = load(&public).expect("a public area");
    let keyed = load(&[&public[..], &["--auth-key", keys.arg()]].concat()).expect("keys");
    let chains =
        load(&[&public[..], &["--rcan-principal", &principal()]].concat()).expect("a principal");
    let other_kind = moq_net::setup::Token::OUT_OF_BAND + 1;
    let out_of_band = moq_net::setup::Token::OUT_OF_BAND;
    for (name, access) in [
        ("public only", &public_only),
        ("keyed", &keyed),
        ("chains", &chains),
    ] {
        let grant = anonymous_iroh(access).expect("a genuinely anonymous client");
        assert!(grant.allows_subscribe("demo/stage"), "{name}");
        for session in [
            SessionRequest::default().with_token("a.b.c"),
            SessionRequest::new("/?jwt=a.b.c"),
            SessionRequest::from_setup("/", Some((other_kind, b"a.b.c"))),
            SessionRequest::from_setup("/?jwt=a.b.c", Some((out_of_band, &[0xff, 0xfe]))),
        ] {
            let rejection = iroh_client(access, session.clone())
                .expect_err(&format!("{name}: {session:?} took for anonymous"));
            assert_eq!(
                rejection.code(),
                &SessionError::Unauthorized,
                "{name}: {rejection}"
            );
        }
    }
    // A chain on a relay that verifies only JWTs, and the other way round.
    let chain = "rcan2:x";
    let rejection =
        iroh_client(&keyed, SessionRequest::default().with_token(chain)).expect_err("no principal");
    assert!(rejection.reason().contains("no rcan chains"), "{rejection}");
    let rejection =
        iroh_client(&chains, SessionRequest::default().with_token("a.b.c")).expect_err("no key");
    assert!(rejection.reason().contains("no JWTs"), "{rejection}");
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
        text.contains("without a token: subscribe \"demo\", publish none"),
        "{text}"
    );
    // The key in full, since two short forms may read the same.
    assert!(
        text.contains(&format!("rcan chains from {key}@spaces/team")),
        "{text}"
    );
    assert!(!text.contains("own paths"), "{text}");
    assert!(text.contains("sessions of at most 24h"), "{text}");
    assert!(text.contains("pulls: rcan chains"), "{text}");
    assert!(private.warnings.is_empty(), "{:?}", private.warnings);

    for (who, line) in [
        (
            "tokens",
            "own paths: for chains from a principal without a root, and for JWTs",
        ),
        ("everyone", "own paths: for every token, and without one"),
    ] {
        let access = load(&["--auth-key", keys.arg(), "--auth-own-paths", who]).expect("private");
        let text = access.summary.join("\n");
        assert!(text.contains(line), "{text}");
    }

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

/// The startup line names the public area, a public area that reads everything or iroh paths warns, and a stray empty prefix is refused.
#[test]
fn a_public_area_is_named_and_a_wide_one_warns() {
    let key = principal();
    let area = |subscribe: &str| {
        load(&[
            "--rcan-principal",
            &key,
            "--auth-public-subscribe",
            subscribe,
            "--bind",
            "127.0.0.1:0",
        ])
    };
    let warned =
        |access: &Access, what: &str| access.warnings.iter().any(|warning| warning.contains(what));
    let demo = area("demo,talks").expect("a public area");
    let text = demo.summary.join("\n");
    assert!(
        text.contains("subscribe \"demo\", \"talks\", publish none"),
        "{text}"
    );
    assert!(demo.warnings.is_empty(), "{:?}", demo.warnings);
    let everything = area("").expect("everything, spelled out");
    let text = everything.summary.join("\n");
    assert!(text.contains("subscribe \"\","), "{text}");
    assert!(
        warned(&everything, "read every broadcast"),
        "{:?}",
        everything.warnings
    );
    let owned = area("live/someone").expect("an iroh path");
    assert!(
        warned(&owned, "under live/ or rooms/"),
        "{:?}",
        owned.warnings
    );
    for list in ["demo,", ",demo", "demo,,talks"] {
        let Err(Error::InvalidConfig { message, .. }) = area(list) else {
            panic!("{list:?} accepted");
        };
        assert!(message.contains("empty prefix"), "{message}");
    }
    let message = refused(&[
        "--auth-public-subscribe",
        "demo",
        "--auth-public-publish",
        "demo,",
    ]);
    assert!(
        message.contains("--auth-public-publish has an empty prefix"),
        "{message}"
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
    assert!(access.auth_server);
    assert!(
        access
            .warnings
            .iter()
            .any(|warning| warning.contains("--auth-url decides unidentified clients only"))
    );
}

#[test]
fn the_startup_lines_hide_the_auth_servers_secret() {
    let access = load(&[
        "--auth-url",
        "https://relay:hunter2@auth.example/check?key=q-secret#f-secret",
    ])
    .expect("private");
    let text = access.summary.join("\n");
    assert!(text.contains("https://auth.example/check"), "{text}");
    for secret in ["hunter2", "q-secret", "f-secret"] {
        assert!(!text.contains(secret), "{text}");
    }
}

/// With `--auth-url`, browsers still load the viewer and its pin over plain HTTP, which warns as it does without.
#[test]
fn an_auth_url_on_plain_http_warns() {
    let warns = |bind: &str| {
        load(&["--auth-url", "https://auth.example", "--bind", bind])
            .expect("private")
            .warnings
            .iter()
            .any(|warning| warning.contains("plain HTTP"))
    };
    assert!(warns("[::]:4443"));
    assert!(!warns("127.0.0.1:4443"));
}

/// With `--auth-url` the relay cannot cut the server's grants to own paths, and warns that the server must.
#[test]
fn an_auth_url_warns_that_the_server_keeps_own_paths() {
    let access = load(&[
        "--auth-url",
        "https://auth.example",
        "--bind",
        "127.0.0.1:0",
    ])
    .expect("private");
    assert!(
        access
            .warnings
            .iter()
            .any(|warning| warning.contains("--auth-url") && warning.contains("live/ or rooms/")),
        "{:?}",
        access.warnings
    );
}

/// `--auth-url` with a principal: the server decides browsers, and the principal's chains decide iroh clients.
#[test]
fn an_auth_url_with_a_principal_decides_iroh_clients_by_chain() {
    let team = iroh::SecretKey::generate();
    let access = load(&[
        "--auth-url",
        "https://auth.example",
        "--rcan-principal",
        &team.public().to_string(),
    ])
    .expect("private");
    assert!(access.auth_server);
    assert!(
        !access
            .warnings
            .iter()
            .any(|warning| warning.contains("decides unidentified clients only")),
        "{:?}",
        access.warnings
    );
    assert!(
        access
            .warnings
            .iter()
            .any(|warning| warning.contains("plain HTTP")),
        "{:?}",
        access.warnings
    );
    assert!(anonymous_iroh(&access).is_none(), "no public area");
    let device = iroh::SecretKey::generate();
    let chain = moq_ext_access::policy::Chain::issue(
        team.as_signing_key(),
        device.public().as_verifying_key(),
        &moq_ext_access::policy::MoqCapability::new()
            .with_subscribe("demo".parse::<Prefix>().expect("a prefix")),
        SystemTime::now() + Duration::from_secs(3600),
    )
    .to_token();
    let request = PeerRequest::new(
        device.public(),
        SessionRequest::default().with_token(chain),
        Event::Connect,
    );
    let grant =
        n0_future::future::block_on(DynPolicy::decide(&*access.default_iroh_policy(), &request))
            .expect("the principal's chain")
            .grant;
    assert!(grant.allows_subscribe("demo/stage"));
    assert!(!grant.allows_subscribe("live/someone/cam"));
}

/// A session's `--max-session` bound runs from its first admission, however late a token comes.
#[test]
fn the_session_bound_runs_from_the_first_admission() {
    let keys = KeysFile::new();
    let access = load(&["--auth-key", keys.arg(), "--max-session", "1h"]).expect("loads");
    let start = SystemTime::now() - Duration::from_secs(50 * 60);
    let fresh = SystemTime::now() + Duration::from_secs(3600);
    let (end, bounded) = access.session_end(Some(fresh), start);
    assert!(bounded, "a fresh token outlived the bound");
    assert_eq!(end, Some(start + Duration::from_secs(3600)));
    let soon = SystemTime::now() + Duration::from_secs(60);
    assert_eq!(access.session_end(Some(soon), start), (Some(soon), false));
    assert_eq!(access.session_end(None, start), (end, true));
}

/// The relay's own endpoint id is no principal: its secret key sits in the relay's data directory.
#[test]
fn the_relays_own_id_is_no_principal() {
    let relay = iroh::SecretKey::generate().public();
    let config = parse(&["--rcan-principal", &relay.to_string()]);
    match Access::load(&config, relay) {
        Err(Error::InvalidConfig { message, .. }) => {
            assert!(message.contains("own endpoint id"), "{message}");
        }
        Err(other) => panic!("not an access error: {other:#}"),
        Ok(_) => panic!("accepted the relay's own id as a principal"),
    }
    Access::load(&config, iroh::SecretKey::generate().public()).expect("another relay");
}

/// A key listed twice, with two roots, is refused rather than decided by the order of the flags.
#[test]
fn a_principal_listed_twice_is_refused() {
    let key = principal();
    let message = refused(&[
        "--rcan-principal",
        &format!("{key}@spaces/a"),
        "--rcan-principal",
        &format!("{key}@spaces/b"),
    ]);
    assert!(message.contains("more than once"), "{message}");
}

/// Returns the warnings of a relay with `args` and the `[moq]` table `moq`.
fn warnings_with_moq(args: &[&str], moq: &str) -> Vec<String> {
    let mut config = parse(args);
    config.moq = toml::from_str(moq).expect("moq settings");
    Access::load(&config, iroh::SecretKey::generate().public())
        .expect("valid access")
        .warnings
}

#[test]
fn an_internal_listener_beyond_loopback_warns() {
    let warns = |listen: &str| {
        warnings_with_moq(
            &["--auth-open"],
            &format!("[internal]\nlisten = \"{listen}\"\n"),
        )
        .iter()
        .any(|warning| warning.contains("internal listener"))
    };
    assert!(warns("0.0.0.0:9100"));
    // A private network address warns too: the listener takes requests from anyone who reaches it.
    assert!(warns("10.0.0.5:9100"));
    assert!(!warns("127.0.0.1:9100"));
}

/// Reports whether a relay with `args` and the `[moq]` table `moq` warns with a line that holds `needle`.
fn warns_with_moq(args: &[&str], moq: &str, needle: &str) -> bool {
    warnings_with_moq(args, moq)
        .iter()
        .any(|warning| warning.contains(needle))
}

/// Cluster peers publish at any path past the access settings, so an open relay warns too.
#[test]
fn cluster_peers_warn_on_any_relay() {
    let keys = KeysFile::new();
    let peers = "[cluster]\nconnect = [\"https://peer.example\"]\n";
    assert!(warns_with_moq(
        &["--auth-key", keys.arg()],
        peers,
        "cluster peers"
    ));
    assert!(!warns_with_moq(
        &["--auth-key", keys.arg()],
        "",
        "cluster peers"
    ));
    assert!(warns_with_moq(&["--auth-open"], peers, "cluster peers"));
}

/// Pinning the cluster peers' certificates warns that a renewal needs a new pin.
#[test]
fn a_pinned_peer_certificate_warns() {
    let pinned = "[connect.tls]\nfingerprint = [\"00ff\"]\n";
    assert!(warns_with_moq(&["--auth-open"], pinned, "fingerprint"));
    assert!(!warns_with_moq(&["--auth-open"], "", "fingerprint"));
}

/// Stats under a public subscribe prefix, or on an open relay, warn that anyone reads every session's path.
#[test]
fn stats_in_the_public_area_warn() {
    let stats = |prefix: &str| format!("[stats]\nenabled = true\nprefix = \"{prefix}\"\n");
    let public = ["--auth-public-subscribe", "demo"];
    assert!(warns_with_moq(&public, &stats("demo/stats"), "[moq.stats]"));
    assert!(!warns_with_moq(&public, &stats(".stats"), "[moq.stats]"));
    assert!(warns_with_moq(
        &["--auth-open"],
        &stats(".stats"),
        "[moq.stats]"
    ));
    let everything = ["--auth-public-subscribe", ""];
    assert!(warns_with_moq(&everything, &stats(".stats"), "[moq.stats]"));
}

#[test]
fn plain_http_next_to_a_certificate_warns_that_the_viewer_cannot_pin_it() {
    let keys = KeysFile::new();
    let tls = ["--tls-cert", "c.pem", "--tls-key", "k.pem"];
    let http_warning = |extra: &[&str]| {
        let args: Vec<&str> = ["--auth-key", keys.arg()]
            .iter()
            .chain(&tls)
            .chain(extra)
            .copied()
            .collect();
        load(&args)
            .expect("private")
            .warnings
            .into_iter()
            .find(|warning| warning.contains("plain HTTP"))
    };
    assert_eq!(http_warning(&[]), None);
    let warning = http_warning(&["--http-bind", "[::]:80"]).expect("a warning");
    assert!(!warning.contains("pass --tls-cert"), "{warning}");
    assert!(warning.contains("https://"), "{warning}");
}

/// A live session whose token expired keeps the public area at most, and a new one with that token is refused.
#[test]
fn an_expired_token_leaves_a_live_session_the_public_area_at_most() {
    let team = iroh::SecretKey::generate();
    let device = iroh::SecretKey::generate();
    let principal = team.public().to_string();
    let expired = moq_ext_access::policy::Chain::issue(
        team.as_signing_key(),
        device.public().as_verifying_key(),
        &moq_ext_access::policy::MoqCapability::all(),
        SystemTime::now() - Duration::from_secs(60),
    )
    .to_token();
    let decide = |access: &Access, event| {
        let session = SessionRequest::default().with_token(expired.clone());
        let request = PeerRequest::new(device.public(), session, event);
        n0_future::future::block_on(DynPolicy::decide(&*access.default_iroh_policy(), &request))
    };
    let with_area = load(&[
        "--rcan-principal",
        &principal,
        "--auth-public-subscribe",
        "demo",
    ])
    .expect("private");
    let rejection = decide(&with_area, Event::Connect).expect_err("an expired token");
    assert!(matches!(rejection.code(), SessionError::Expired));
    let live = decide(&with_area, Event::Reauthorize)
        .expect("the public area")
        .grant;
    assert!(live.allows_subscribe("demo/stage"));
    assert!(!live.allows_subscribe("private/stage"));
    assert!(live.publish.is_empty());
    // Without a public area the live session is refused too.
    let closed = load(&["--rcan-principal", &principal]).expect("private");
    decide(&closed, Event::Reauthorize).expect_err("no public area");
}

#[test]
fn cluster_peers_over_iroh_are_listed_and_warn() {
    let peer = iroh::SecretKey::generate().public();
    let mut config = parse(&["--auth-open"]);
    config.cluster.peers = vec![peer];
    let access = Access::load(&config, iroh::SecretKey::generate().public()).expect("valid access");
    assert!(
        access
            .summary()
            .iter()
            .any(|line| line.contains(&peer.to_string())),
        "{:?}",
        access.summary()
    );
    assert!(
        access
            .warnings
            .iter()
            .any(|warning| warning.contains("--cluster-peer")),
        "{:?}",
        access.warnings
    );
}
