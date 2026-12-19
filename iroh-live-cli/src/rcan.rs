//! `irl rcan`: mints and delegates rcan capability chains.
//!
//! A relay with `--rcan-principal <KEY>` admits iroh clients that present a
//! chain the key issued. The library side is [`Chain`].

use std::{
    io::{Read, Write},
    path::Path,
    time::{Duration, SystemTime},
};

use iroh_live::{
    PeerArea,
    node::policy::{Chain, ChainError, MoqCapability},
};
use moq_net::Prefixes;
use n0_error::{Result, anyerr};

use crate::{
    args::{RcanCommand, RcanDelegateArgs, RcanGrantArgs, RcanMintArgs},
    keys,
};

/// Runs an `irl rcan` subcommand.
pub(crate) fn run(command: &RcanCommand) -> Result {
    match command {
        RcanCommand::Mint(args) => {
            let key = keys::stored_secret_key(&args.key)?;
            output(&mint(&key, args)?, &args.grant)
        }
        RcanCommand::Delegate(args) => {
            let key = keys::stored_secret_key(&args.key)?;
            output(&delegate(&key, args)?, &args.grant)
        }
    }
}

/// Prints the token of `chain`, or writes its binary form to `--out`.
///
/// A file is new, readable by this user only, and never overwritten.
fn output(chain: &Chain, grant: &RcanGrantArgs) -> Result {
    match &grant.out {
        Some(path) => write_new(path, &chain.to_bytes()),
        None => {
            println!("{}", chain.to_token());
            Ok(())
        }
    }
}

/// Writes `bytes` to a new file at `path`, readable by this user only.
fn write_new(path: &Path, bytes: &[u8]) -> Result {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path).map_err(|err| match err.kind() {
        std::io::ErrorKind::AlreadyExists => anyerr!(
            "{} exists; remove it first, or write the chain elsewhere",
            path.display()
        ),
        _ => anyerr!("failed to create {}: {err}", path.display()),
    })?;
    file.write_all(bytes)
        .map_err(|err| anyerr!("failed to write {}: {err}", path.display()))
}

/// Returns the time `ttl` from now.
fn expiry_after(ttl: Duration) -> Result<SystemTime> {
    SystemTime::now()
        .checked_add(ttl)
        .ok_or_else(|| anyerr!("--ttl {} is too long", humantime::format_duration(ttl)))
}

/// Returns the capability of `--all`: subscribe under every path, and publish under `live`.
///
/// A publish grant of every path lies above the peer areas, which nodes and
/// iroh-live-relay refuse, so `--all` publishes only in the home area, where
/// each holder publishes at its own spot.
fn everything_but_publish() -> MoqCapability {
    let live = PeerArea::default().prefix().clone();
    MoqCapability::new()
        .with_subscribe(Prefixes::all())
        .with_publish(live)
}

/// Returns the chain `args` describe, issued with the principal's `key`.
fn mint(key: &iroh::SecretKey, args: &RcanMintArgs) -> Result<Chain> {
    let capability = match args.all {
        true if args.grant.pull => everything_but_publish().with_pull(Prefixes::all()),
        true => everything_but_publish(),
        false => capability(&args.grant)?,
    };
    if capability.subscribe.is_empty() && capability.publish.is_empty() {
        return Err(anyerr!(
            "a new chain grants nothing without --subscribe, --subscribe-all, --publish or --all"
        ));
    }
    Ok(Chain::issue(
        key.as_signing_key(),
        args.to.as_verifying_key(),
        &capability,
        expiry_after(args.grant.ttl)?,
    ))
}

/// Returns the chain `args` name with a new link, signed with the holder's `key`.
fn delegate(key: &iroh::SecretKey, args: &RcanDelegateArgs) -> Result<Chain> {
    let chain = read_chain(&args.chain)?;
    let grant = &args.grant;
    let expires = expiry_after(grant.ttl)?;
    let to = args.to.as_verifying_key();
    let narrowed = !grant.subscribe.is_empty() || grant.subscribe_all || !grant.publish.is_empty();
    let delegated = if narrowed {
        chain.delegate(key.as_signing_key(), to, Some(&capability(grant)?), expires)
    } else if grant.pull {
        return Err(anyerr!(
            "--pull narrows a chain only together with --subscribe; without them the new link \
             passes on the chain's whole grant, pulls included"
        ));
    } else {
        chain.delegate(key.as_signing_key(), to, None, expires)
    };
    delegated.map_err(|err| anyerr!("cannot delegate the chain: {err}"))
}

/// Returns the capability `grant` names, with `--pull` granting pulls under its subscribe prefixes.
///
/// Refuses `--pull` without a subscribe prefix.
fn capability(grant: &RcanGrantArgs) -> Result<MoqCapability> {
    let subscribe: Prefixes = match grant.subscribe_all {
        true => Prefixes::all(),
        false => grant.subscribe.iter().cloned().collect(),
    };
    let pull = match grant.pull {
        true if subscribe.is_empty() => {
            return Err(anyerr!(
                "--pull grants pulls under the --subscribe prefixes, and there are none"
            ));
        }
        true => subscribe.clone(),
        false => Prefixes::new(),
    };
    Ok(MoqCapability::new()
        .with_subscribe(subscribe)
        .with_publish(grant.publish.iter().cloned().collect::<Prefixes>())
        .with_pull(pull))
}

/// Returns the token in the file at `path`, or `-` for standard input.
///
/// A binary chain file, as `irl rcan mint --out` writes it, yields the
/// chain's token; any other file holds the token as text.
pub(crate) fn read_token_file(path: &Path) -> Result<String> {
    let bytes = read_input(path)?;
    if is_binary(&bytes) {
        let chain = Chain::from_bytes(&bytes)
            .map_err(|err| anyerr!("{} holds no capability chain: {err}", path.display()))?;
        return Ok(chain.to_token());
    }
    String::from_utf8(bytes)
        .map_err(|_| anyerr!("{} holds neither a token nor a chain", path.display()))
}

/// Reads a chain from `path`, or from standard input for `-`, in its token or binary form.
fn read_chain(path: &Path) -> Result<Chain> {
    read_token_file(path)?
        .trim()
        .parse()
        .map_err(|err: ChainError| anyerr!("{} holds no capability chain: {err}", path.display()))
}

/// Reads the file at `path`, or standard input for `-`.
fn read_input(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if path == Path::new("-") {
        std::io::stdin()
            .read_to_end(&mut bytes)
            .map_err(|err| anyerr!("failed to read standard input: {err}"))?;
    } else {
        bytes = std::fs::read(path)
            .map_err(|err| anyerr!("failed to read {}: {err}", path.display()))?;
    }
    Ok(bytes)
}

/// Reports whether `bytes` are a chain's binary form rather than text.
///
/// The binary form starts with its link count, a byte from 1 to 8, which no
/// token starts with.
fn is_binary(bytes: &[u8]) -> bool {
    bytes
        .first()
        .is_some_and(|first| first.is_ascii_control() && !first.is_ascii_whitespace())
}

#[cfg(test)]
mod tests {
    use iroh::PublicKey;
    use iroh_live::node::policy::{Purpose, RcanVerifier};
    use moq_net::Prefix;

    use super::*;

    /// Writes `bytes` to a file in `dir` and returns its path.
    fn chain_file(dir: &Path, name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).expect("writes the chain");
        path
    }

    fn grant() -> RcanGrantArgs {
        RcanGrantArgs {
            subscribe: Vec::new(),
            subscribe_all: false,
            publish: Vec::new(),
            pull: false,
            ttl: Duration::from_secs(3600),
            out: None,
        }
    }

    fn mint_args(to: PublicKey) -> RcanMintArgs {
        RcanMintArgs {
            key: "unused".to_owned(),
            to,
            all: false,
            grant: grant(),
        }
    }

    fn delegate_args(to: PublicKey, chain: std::path::PathBuf) -> RcanDelegateArgs {
        RcanDelegateArgs {
            key: "unused".to_owned(),
            chain,
            to,
            grant: grant(),
        }
    }

    /// Mints a membership, delegates it to a device, and checks what a relay grants the device.
    #[test]
    fn mint_and_delegate_make_a_chain_a_relay_admits() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let (team, alice, device) = (
            iroh::SecretKey::generate(),
            iroh::SecretKey::generate(),
            iroh::SecretKey::generate(),
        );

        let mut issue = mint_args(alice.public());
        issue.grant.subscribe_all = true;
        let issued = mint(&team, &issue).expect("minted");
        // The binary form, as `--out` writes it.
        let issued_path = chain_file(dir.path(), "alice.chain", &issued.to_bytes());

        let mut pass_on = delegate_args(device.public(), issued_path.clone());
        pass_on.grant.ttl = Duration::from_secs(600);
        let delegated = delegate(&alice, &pass_on).expect("delegated");
        assert_eq!(delegated.link_count(), 2);

        let verifier = RcanVerifier::new(team.public().as_verifying_key());
        let grant = verifier
            .verify_chain(&delegated, &device.public(), Purpose::Session)
            .expect("admitted");
        assert!(grant.allows_subscribe("live/someone/cam"));
        assert!(grant.publish.is_empty());
        let expires = grant.expires.expect("an expiry");
        assert!(expires <= SystemTime::now() + Duration::from_secs(601));
        // The token form reads as well as the binary one.
        let token_path = chain_file(dir.path(), "device.rcan", delegated.to_token().as_bytes());
        assert_eq!(read_chain(&token_path).expect("a token"), delegated);

        // Narrowing to something the chain does not cover is refused.
        let mut widen = delegate_args(device.public(), issued_path.clone());
        widen.grant.publish = vec!["live".parse().expect("a prefix")];
        let err = delegate(&alice, &widen).expect_err("wider");
        assert!(err.to_string().contains("wider"), "{err}");

        // Another key cannot delegate alice's chain.
        let foreign = delegate_args(device.public(), issued_path);
        delegate(&team, &foreign).expect_err("not the holder");

        mint(&team, &mint_args(alice.public())).expect_err("grants nothing");
    }

    /// A chain with an endless TTL is refused.
    #[test]
    fn an_endless_ttl_is_refused() {
        let (team, alice) = (iroh::SecretKey::generate(), iroh::SecretKey::generate());
        let mut endless = mint_args(alice.public());
        endless.all = true;
        endless.grant.ttl = Duration::MAX;
        mint(&team, &endless).expect_err("past the clock's range");
    }

    /// `--pull` adds the `use` verb on the subscribe prefixes, and a narrowed link without it drops it.
    #[test]
    fn pull_grants_pulls_under_the_subscribe_prefixes() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let (team, alice, device) = (
            iroh::SecretKey::generate(),
            iroh::SecretKey::generate(),
            iroh::SecretKey::generate(),
        );
        let mut issue = mint_args(alice.public());
        issue.grant.subscribe = vec!["live".parse().expect("a prefix")];
        issue.grant.pull = true;
        let issued = mint(&team, &issue).expect("minted");
        assert_eq!(
            issued.capability().pull,
            Prefixes::from("live".parse::<Prefix>().expect("a prefix"))
        );
        let path = chain_file(dir.path(), "alice.rcan", issued.to_token().as_bytes());

        let mut reader = delegate_args(device.public(), path.clone());
        reader.grant.subscribe = vec!["live/alice".parse().expect("a prefix")];
        let narrowed = delegate(&alice, &reader).expect("narrower");
        assert!(narrowed.capability().pull.is_empty());

        let mut pull_only = delegate_args(device.public(), path);
        pull_only.grant.pull = true;
        let err = delegate(&alice, &pull_only).expect_err("--pull alone");
        assert!(err.to_string().contains("--pull"), "{err}");
    }

    /// `--pull` without a subscribe prefix grants no pull, so it is refused.
    #[test]
    fn pull_without_subscribe_is_refused() {
        let (team, alice) = (iroh::SecretKey::generate(), iroh::SecretKey::generate());
        let mut issue = mint_args(alice.public());
        issue.grant.publish = vec!["live/alice".parse().expect("a prefix")];
        issue.grant.pull = true;
        let err = mint(&team, &issue).expect_err("a pull under no prefix");
        assert!(err.to_string().contains("--pull"), "{err}");
        issue.grant.subscribe_all = true;
        let chain = mint(&team, &issue).expect("pulls everywhere");
        assert_eq!(chain.capability().pull, Prefixes::all());
    }

    /// `--out` writes a new file, readable by this user only, and never overwrites one.
    #[test]
    fn a_chain_file_is_new_and_private() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("alice.chain");
        write_new(&path, b"first").expect("a new file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let err = write_new(&path, b"second").expect_err("an existing file");
        assert!(err.to_string().contains("exists"), "{err}");
        assert_eq!(std::fs::read(&path).expect("reads"), b"first");
    }

    /// `--all` grants reading every path and publishing in `live`, and a binary chain file reads as the chain's token.
    #[test]
    fn all_grants_reading_everything_and_publishing_live() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let (team, alice) = (iroh::SecretKey::generate(), iroh::SecretKey::generate());
        let mut issue = mint_args(alice.public());
        issue.all = true;
        let chain = mint(&team, &issue).expect("minted");
        let live: Prefix = "live".parse().expect("a prefix");
        assert_eq!(
            chain.capability().grant(),
            iroh_live::node::Grant::publish_under(live)
        );
        let path = chain_file(dir.path(), "alice.rcan", &chain.to_bytes());
        assert_eq!(read_token_file(&path).expect("a token"), chain.to_token());
    }
}
