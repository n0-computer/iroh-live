use clap::Parser;
use iroh_live_node::{
    SessionRequest,
    policy::{Event, Open, PeerRequest},
};
use moq_ext_access::policy::JwtVerifier;
use moq_net::SessionError;

use super::*;
use crate::iroh_sessions::leased_grant;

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
    key: moq_auth::Key,
}

impl KeysFile {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("keys.jwk");
        let key = moq_auth::Key::generate(moq_auth::Algorithm::HS256, None).expect("a key");
        key.to_file(&path).expect("writes the key");
        let path = path.to_str().expect("a UTF-8 temp path").to_owned();
        Self {
            _dir: dir,
            path,
            key,
        }
    }

    /// Signs a token rooted at `root` that publishes under `publish`, for an hour.
    fn token(&self, root: &str, publish: &str) -> String {
        let mut claims = moq_auth::Claims::default()
            .with_publish([publish.parse::<moq_auth::Prefix>().expect("a prefix")]);
        claims.root = root.to_owned();
        claims.expires = Some(
            (std::time::SystemTime::now() + Duration::from_secs(3600))
                .try_into()
                .expect("after 1970"),
        );
        self.key.sign(&claims).expect("signed")
    }

    /// Returns the key set that verifies this file's tokens.
    fn key_set(&self) -> moq_auth::KeySet {
        moq_auth::KeySet::new([Arc::new(self.key.clone())]).expect("one key")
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
        "--auth-open-pulls",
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
        &["--auth-open-pulls", "--max-session", "1h"],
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
}

#[test]
fn a_custom_iroh_policy_needs_a_private_relay() {
    let err = load(&["--auth-open"])
        .expect("open")
        .set_iroh_policy(Open(Grant::subscribe_only()))
        .expect_err("browsers would read everything");
    assert!(err.to_string().contains("private relay"), "{err}");
    load(&["--auth-public-subscribe", "demo"])
        .expect("private")
        .set_iroh_policy(Open(Grant::subscribe_only()))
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
fn the_token_bounds_must_be_longer_than_zero() {
    let keys = KeysFile::new();
    let key = principal();
    for short in ["0s", "1ns", "999ms"] {
        let message = refused(&["--auth-key", keys.arg(), "--max-session", short]);
        assert!(message.contains("--max-session"), "{short}: {message}");
    }
    load(&["--auth-key", keys.arg(), "--max-session", "1s"]).expect("a second");
    let message = refused(&["--rcan-principal", &key, "--max-token-lifetime", "0s"]);
    assert!(message.contains("--max-token-lifetime"), "{message}");
}

/// Decides an iroh client with no token under `access`.
fn anonymous_iroh(access: &Access) -> Option<iroh_live_node::Grant> {
    iroh_client(access, SessionRequest::default()).ok()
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

/// `--auth-own-paths everyone` adds publishing at a client's own paths, and no reading.
#[test]
fn an_anonymous_client_with_public_own_paths_reads_nothing() {
    let key = principal();
    let access =
        load(&["--rcan-principal", &key, "--auth-own-paths", "everyone"]).expect("private");
    let (peer, other) = (
        iroh::SecretKey::generate().public(),
        iroh::SecretKey::generate().public(),
    );
    let request = PeerRequest::new(peer, SessionRequest::default(), Event::Connect);
    let grant =
        n0_future::future::block_on(DynPolicy::decide(&*access.default_iroh_policy(), &request))
            .expect("an anonymous publisher is admitted");
    let own = format!("live/{peer}/cam");
    assert!(grant.allows_publish(&own), "{own}");
    assert!(!grant.allows_subscribe(&own), "{own}");
    // No list names a member's paths under every room, so a room needs a token.
    assert!(!grant.allows_publish(&format!("rooms/abc/{peer}/cam")));
    for foreign in [
        format!("live/{other}/cam"),
        format!("rooms/abc/{other}/cam"),
        "demo/cam".to_owned(),
    ] {
        assert!(!grant.allows_publish(&foreign), "{foreign}");
        assert!(!grant.allows_subscribe(&foreign), "{foreign}");
    }
    assert!(grant.subscribe.is_empty(), "{:?}", grant.subscribe);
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
fn the_startup_line_names_the_mode_and_the_warnings_follow() {
    let open = load(&["--auth-open"]).expect("open");
    assert!(open.summary.starts_with("access: open"));
    assert!(
        open.warnings
            .iter()
            .any(|warning| warning.contains("access is open"))
    );

    let keys = KeysFile::new();
    let local = load(&["--auth-key", keys.arg(), "--bind", "127.0.0.1:0"]).expect("private");
    assert_eq!(
        local.summary,
        "access: private; without a token, subscribe: none; publish: none"
    );
    assert!(local.warnings.is_empty(), "{:?}", local.warnings);
    let exposed = load(&["--auth-key", keys.arg()]).expect("private");
    assert!(
        exposed
            .warnings
            .iter()
            .any(|warning| warning.contains("plain HTTP")),
        "{:?}",
        exposed.warnings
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
    assert!(
        demo.summary
            .contains("subscribe: \"demo\", \"talks\"; publish: none"),
        "{}",
        demo.summary
    );
    assert!(demo.warnings.is_empty(), "{:?}", demo.warnings);
    let everything = area("").expect("everything, spelled out");
    assert!(
        everything.summary.contains("subscribe: \"\";"),
        "{}",
        everything.summary
    );
    assert!(
        warned(&everything, "read every broadcast"),
        "{:?}",
        everything.warnings
    );
    let owned = area("live/someone").expect("an iroh path");
    assert!(warned(&owned, "live/{peer}"), "{:?}", owned.warnings);
    for list in ["demo,", ",demo", "demo,,talks"] {
        let Err(Error::AccessConfig { message, .. }) = area(list) else {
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
            "--auth-open-pulls",
        ])
        .expect("private")
        .warnings
        .iter()
        .any(|warning| warning.contains("--auth-open-pulls"))
    };
    assert!(warns(""));
    // A ticket's name may span segments, so a prefix below `live/<id>/<name>` still reaches pulls.
    assert!(warns("live/someone/cams/hd"));
    assert!(!warns("demo"));
}

/// A principal's chains decide iroh clients.
#[test]
fn a_principal_decides_iroh_clients_by_chain() {
    let team = iroh::SecretKey::generate();
    let access = load(&["--rcan-principal", &team.public().to_string()]).expect("private");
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
            .expect("the principal's chain");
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
        Err(Error::AccessConfig { message, .. }) => {
            assert!(message.contains("own endpoint id"), "{message}");
        }
        Err(other) => panic!("not an access error: {other:#}"),
        Ok(_) => panic!("accepted the relay's own id as a principal"),
    }
    Access::load(&config, iroh::SecretKey::generate().public()).expect("another relay");
}

/// A public publish prefix may not reach a peer area the relay adds with `--peer-area`.
#[test]
fn a_public_publish_prefix_may_not_reach_a_declared_peer_area() {
    for prefix in ["studio", "studio/someone"] {
        let config = parse(&[
            "--peer-area",
            "studio/{peer}",
            "--auth-public-publish",
            prefix,
            "--auth-public-subscribe",
            "demo",
        ]);
        let message = match Access::load(&config, iroh::SecretKey::generate().public()) {
            Err(Error::AccessConfig { message, .. }) => message,
            Err(other) => panic!("not an access error: {other:#}"),
            Ok(_) => panic!("accepted a public prefix {prefix} in a peer area"),
        };
        assert!(message.contains("--auth-public-publish"), "{message}");
    }
}

/// An open relay refuses a peer area at or beneath `anon`, where unidentified clients publish.
#[test]
fn an_open_relay_refuses_a_peer_area_under_anon() {
    for area in ["anon/{peer}", "anon/{group}/{peer}", "anon/x/{peer}"] {
        let message = refused(&["--auth-open", "--peer-area", area]);
        assert!(message.contains("anon"), "{area}: {message}");
    }
    load(&[
        "--rcan-principal",
        &principal(),
        "--peer-area",
        "anon/{peer}",
    ])
    .expect("a private relay publishes nothing under anon without a token");
}

/// The relay refuses a peer area that overlaps another, where they would disagree on an owner.
#[test]
fn a_peer_area_may_not_overlap_another() {
    for area in ["live/eu/{peer}", "rooms/abc/{peer}", "rooms/{peer}"] {
        let Err(Error::AccessConfig { message, .. }) =
            parse(&["--auth-open", "--peer-area", area]).validate()
        else {
            panic!("accepted {area}, which overlaps a default area");
        };
        assert!(message.contains("--peer-area"), "{message}");
    }
    parse(&["--auth-open", "--peer-area", "fleet/{peer}"])
        .validate()
        .expect("a separate area");
}

/// The open mode and `--auth-own-paths` give a client its spot in each ungrouped area, and none in a group's area.
#[test]
fn the_open_and_own_paths_grants_keep_spots_in_ungrouped_areas_only() {
    let key = principal();
    let peer = iroh::SecretKey::generate().public();
    let other = iroh::SecretKey::generate().public();
    for args in [
        &["--auth-open", "--peer-area", "fleet/{peer}"][..],
        &[
            "--rcan-principal",
            &key,
            "--auth-own-paths",
            "everyone",
            "--peer-area",
            "fleet/{peer}",
        ][..],
    ] {
        let access = load(args).expect("valid");
        let request = PeerRequest::new(peer, SessionRequest::default(), Event::Connect);
        let grant = n0_future::future::block_on(DynPolicy::decide(
            &*access.default_iroh_policy(),
            &request,
        ))
        .expect("admitted");
        for own in [format!("live/{peer}/cam"), format!("fleet/{peer}/cam")] {
            assert!(grant.allows_publish(&own), "{args:?}: {own}");
        }
        for foreign in [
            format!("fleet/{other}/cam"),
            format!("rooms/abc/{peer}/cam"),
            "fleet/cam".to_owned(),
        ] {
            assert!(!grant.allows_publish(&foreign), "{args:?}: {foreign}");
        }
    }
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
    let live = decide(&with_area, Event::Reauthorize).expect("the public area");
    assert!(live.allows_subscribe("demo/stage"));
    assert!(!live.allows_subscribe("private/stage"));
    assert!(live.publish.is_empty());
    // Without a public area the live session is refused too.
    let closed = load(&["--rcan-principal", &principal]).expect("private");
    decide(&closed, Event::Reauthorize).expect_err("no public area");
}

/// An iroh client's JWT reaches a room only where the token names it, whatever path the client dials.
///
/// A token that publishes everything or all of `rooms` publishes above the
/// rooms peer area, so its session is refused wherever it dials. This holds
/// for the default policy and for a custom one built on `JwtVerifier`.
#[test]
fn a_jwt_dialed_at_a_room_reaches_it_only_where_the_token_names_it() {
    let keys = KeysFile::new();
    let access = load(&["--auth-key", keys.arg()]).expect("private");
    let custom: Arc<dyn DynPolicy<EndpointId>> =
        Arc::new(Verify::new(JwtVerifier::new(keys.key_set())));
    let peer = iroh::SecretKey::generate().public();
    let other = iroh::SecretKey::generate().public();
    let own = format!("rooms/abc/{peer}/cam");
    for (name, policy) in [
        ("default", access.default_iroh_policy()),
        ("custom", custom),
    ] {
        let leased = |token: &str, dialed: &str| {
            let session = SessionRequest::new(dialed).with_token(token);
            let request = PeerRequest::new(peer, session, Event::Connect);
            let decided = n0_future::future::block_on(DynPolicy::decide(&*policy, &request))?;
            leased_grant(&access, &decided, peer, None)
        };
        for (root, publish, dialed) in [
            ("", "rooms/abc", "/"),
            ("", "rooms/abc", "/rooms/abc"),
            ("rooms/abc", "", "/rooms/abc"),
            ("rooms", "abc", "/rooms/abc"),
        ] {
            let case = format!("{name}: root {root:?}, publish {publish:?}, dialed {dialed}");
            let grant = leased(&keys.token(root, publish), dialed).expect(&case);
            assert!(grant.publish.path.matches(&own), "{case}: {grant:?}");
            assert!(
                !grant
                    .publish
                    .path
                    .matches(&format!("rooms/abc/{other}/cam")),
                "{case}"
            );
        }
        for (root, publish, dialed) in [
            ("", "", "/rooms/abc"),
            ("", "rooms", "/rooms/abc"),
            ("", "", "/rooms"),
            ("rooms", "", "/rooms/abc"),
        ] {
            let case = format!("{name}: root {root:?}, publish {publish:?}, dialed {dialed}");
            let rejection = leased(&keys.token(root, publish), dialed).expect_err(&case);
            assert!(
                rejection.reason().contains("peer area"),
                "{case}: {rejection}"
            );
        }
        let case = format!("{name}: another room");
        let grant = leased(&keys.token("", "rooms/xyz"), "/rooms").expect(&case);
        assert!(
            !grant.publish.path.overlaps("rooms/abc"),
            "{case}: {grant:?}"
        );
    }
}
