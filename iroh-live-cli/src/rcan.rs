//! `irl rcan`: mints, delegates, inspects and revokes rcan capability chains.
//!
//! A relay with `--rcan-principal <KEY>` admits iroh clients that present a
//! chain the key issued. `irl rcan mint` issues one with the principal's
//! stored key, `irl rcan delegate` passes one on with the key its last link
//! names, and both print the token or write the binary chain file. The
//! library side is [`Chain`].

use std::{
    io::Read,
    path::Path,
    time::{Duration, SystemTime},
};

use iroh::{EndpointId, PublicKey};
use iroh_live::node::policy::{Chain, ChainError, MoqCapability, RcanVerifier};
use moq_net::{Prefix, Prefixes};
use n0_error::{Result, anyerr};

use crate::{
    args::{
        RcanCommand, RcanDelegateArgs, RcanGrantArgs, RcanInspectArgs, RcanMintArgs, RcanRevokeArgs,
    },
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
        RcanCommand::Inspect(args) => {
            print!("{}", inspect(args)?);
            Ok(())
        }
        RcanCommand::Revoke(args) => {
            println!("{}", revoke(args)?);
            eprintln!(
                "note: append the line above to the relay's --rcan-revoked file; it refuses every \
                 chain that holds the link"
            );
            Ok(())
        }
    }
}

/// Prints the token of `chain`, or writes its binary form to `--out`.
fn output(chain: &Chain, grant: &RcanGrantArgs) -> Result {
    check_decodes(chain)?;
    match &grant.out {
        Some(path) => std::fs::write(path, chain.to_bytes())
            .map_err(|err| anyerr!("failed to write {}: {err}", path.display())),
        None => {
            println!("{}", chain.to_token());
            Ok(())
        }
    }
}

/// Refuses a chain that no verifier decodes, such as one with more prefixes than a link holds.
fn check_decodes(chain: &Chain) -> Result {
    Chain::from_bytes(&chain.to_bytes())
        .map(drop)
        .map_err(|err| anyerr!("the chain would not decode, so no relay accepts it: {err}"))
}

/// Returns the time `ttl` from now.
fn expiry_after(ttl: Duration) -> Result<SystemTime> {
    SystemTime::now()
        .checked_add(ttl)
        .ok_or_else(|| anyerr!("--ttl {} is too long", humantime::format_duration(ttl)))
}

/// Returns the chain `args` describe, issued with the principal's `key`.
fn mint(key: &iroh::SecretKey, args: &RcanMintArgs) -> Result<Chain> {
    let mut capability = capability(&args.grant);
    if args.all {
        capability = MoqCapability::all();
        if args.grant.pull {
            capability = capability.with_pull(Prefixes::all());
        }
    }
    if capability.subscribe.is_empty() && capability.publish.is_empty() {
        return Err(anyerr!(
            "a new chain grants nothing without --subscribe, --publish or --all"
        ));
    }
    Ok(Chain::issue(
        key.as_signing_key(),
        args.to.as_verifying_key(),
        &capability,
        &args.grant.mount,
        expiry_after(args.grant.ttl)?,
    ))
}

/// Returns the chain `args` name with a new link, signed with the holder's `key`.
fn delegate(key: &iroh::SecretKey, args: &RcanDelegateArgs) -> Result<Chain> {
    let chain = read_chain(&args.chain)?;
    let grant = &args.grant;
    let expires = expiry_after(grant.ttl)?;
    let to = args.to.as_verifying_key();
    let narrowed = !grant.subscribe.is_empty() || !grant.publish.is_empty();
    let delegated = if narrowed {
        warn_dropped(&chain.capability(&grant.mount), grant);
        chain.delegate_narrowed(
            key.as_signing_key(),
            to,
            &capability(grant),
            &grant.mount,
            expires,
        )
    } else if grant.pull {
        return Err(anyerr!(
            "--pull narrows a chain only together with --subscribe; without them the new link \
             passes on the chain's whole grant, pulls included"
        ));
    } else {
        chain.delegate(key.as_signing_key(), to, expires)
    };
    delegated.map_err(|err| anyerr!("cannot delegate the chain: {err}"))
}

/// Notes on stderr each right of `held` that a narrowed link from `grant` drops.
fn warn_dropped(held: &MoqCapability, grant: &RcanGrantArgs) {
    if !held.subscribe.is_empty() && grant.subscribe.is_empty() {
        eprintln!("note: the new link grants no --subscribe, so its holder reads nothing");
    }
    if !held.publish.is_empty() && grant.publish.is_empty() {
        eprintln!("note: the new link grants no --publish, so its holder publishes nothing");
    }
    if !held.pull.is_empty() && !grant.pull {
        eprintln!("note: the new link grants no --pull, so its holder has no ticket pulled");
    }
}

/// Returns the capability with the prefixes `grant` names, and pulls under its subscribe prefixes with `--pull`.
fn capability(grant: &RcanGrantArgs) -> MoqCapability {
    let subscribe: Prefixes = grant.subscribe.iter().cloned().collect();
    let pull = if grant.pull {
        subscribe.clone()
    } else {
        Prefixes::new()
    };
    MoqCapability::new()
        .with_subscribe(subscribe)
        .with_publish(grant.publish.iter().cloned().collect::<Prefixes>())
        .with_pull(pull)
}

/// Returns the description of the chain `args` names, and of the grant a relay computes.
fn inspect(args: &RcanInspectArgs) -> Result<String> {
    let chain = read_chain(&args.chain)?;
    let mount = &args.mount;
    let mut out = String::new();
    let mut ignored = Vec::new();
    for (index, link) in chain.describe(mount).iter().enumerate() {
        let issuer = public_key(link.issuer.as_bytes())?;
        let audience = public_key(link.audience.as_bytes())?;
        let expires = link.expires.map_or_else(|| "never".to_owned(), expiry);
        let auto = if link.auto { ", auto-delegation" } else { "" };
        out.push_str(&format!(
            "link {}: {issuer} -> {audience}, until {expires}{auto}\n",
            index + 1
        ));
        let grants = link.grants.iter().chain(&link.foreign).cloned();
        let grants: Vec<String> = grants.collect();
        let grants = if grants.is_empty() {
            "nothing".to_owned()
        } else {
            grants.join(", ")
        };
        out.push_str(&format!("  {grants}\n"));
        ignored.extend(link.foreign.iter().cloned());
    }
    let capability = chain.capability(mount);
    out.push_str(&format!(
        "grant under {mount}/: subscribe {}, publish {}, pull {}\n",
        prefixes(&capability.subscribe),
        prefixes(&capability.publish),
        prefixes(&capability.pull)
    ));
    ignored.sort();
    ignored.dedup();
    if !ignored.is_empty() {
        out.push_str(&format!(
            "not a moq grant under {mount}/, ignored: {}\n",
            ignored.join(", ")
        ));
    }
    let Some(principal) = &args.principal else {
        return Ok(out);
    };
    let (key, root) = principal.split_once('@').unwrap_or((principal, ""));
    let key: PublicKey = key.parse().map_err(|err| {
        anyerr!("--principal {principal:?}: the key is not an endpoint id: {err}")
    })?;
    let peer: EndpointId = match args.peer {
        Some(peer) => peer,
        None => public_key(chain.holder().as_bytes())?,
    };
    let root = principal_root(principal, root)?;
    let verifier = RcanVerifier::new(key.as_verifying_key())
        .with_root(root)
        .with_mount(mount.clone());
    match verifier.verify_chain(&chain, &peer) {
        Ok(authorization) => {
            let pulls = verifier
                .verify_pull(&chain, &peer)
                .map(|pull| pull.grant.subscribe)
                .unwrap_or_default();
            out.push_str(&format!(
                "a relay with --rcan-principal {principal} admits {}:\n  subscribe {}, publish {}, pull {}\n  until {}\n",
                peer.fmt_short(),
                prefixes(&authorization.grant.subscribe),
                prefixes(&authorization.grant.publish),
                prefixes(&pulls),
                authorization.expires.map_or_else(|| "never".to_owned(), expiry),
            ));
        }
        Err(rejection) => {
            out.push_str(&format!(
                "a relay with --rcan-principal {principal} refuses {}: {}\n",
                peer.fmt_short(),
                rejection
            ));
        }
    }
    Ok(out)
}

/// Returns the line that revokes the link of the chain `args` names.
fn revoke(args: &RcanRevokeArgs) -> Result<String> {
    let chain = read_chain(&args.chain)?;
    args.link
        .checked_sub(1)
        .and_then(|index| chain.link_string(index))
        .ok_or_else(|| {
            anyerr!(
                "--link {} is not a link of the chain, which has links 1 to {}",
                args.link,
                chain.link_count()
            )
        })
}

/// Returns the ed25519 key with these bytes as an iroh public key.
fn public_key(key: &[u8; 32]) -> Result<PublicKey> {
    PublicKey::from_bytes(key).map_err(|err| anyerr!("{err}"))
}

/// Returns the root of `--principal`, refused where the relay refuses `--rcan-principal`.
///
/// Keeps to the relay's checks, so `irl rcan inspect` does not report a
/// grant from a principal the relay would refuse to start with.
fn principal_root(principal: &str, root: &str) -> Result<Prefix> {
    let root = root.trim_matches('/');
    let why = if root.contains('*') {
        Some("a root is a literal path, without * or **".to_owned())
    } else if root.contains('\\') {
        Some("a root holds no `\\`".to_owned())
    } else if !root.is_empty() {
        moq_net::Path::new(root)
            .err()
            .map(|err| format!("the root is not a valid path: {err}"))
    } else {
        None
    };
    if let Some(why) = why {
        return Err(anyerr!("--principal {principal:?}: {why}"));
    }
    root.parse()
        .map_err(|err| anyerr!("--principal {principal:?}: {err}"))
}

/// Returns the token in the file at `path`, or `-` for standard input.
///
/// A file in a chain's binary form, as `irl rcan mint --out` writes it,
/// yields the chain's token. Any other file holds the token as text.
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
    let bytes = read_input(path)?;
    let chain = if is_binary(&bytes) {
        Chain::from_bytes(&bytes)
    } else {
        String::from_utf8_lossy(&bytes).trim().parse()
    };
    chain.map_err(|err: ChainError| anyerr!("{} holds no capability chain: {err}", path.display()))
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

/// Formats `prefixes` as a comma-separated list, or "nothing".
///
/// The empty prefix, which covers every path, reads as "everything".
fn prefixes(prefixes: &Prefixes) -> String {
    if prefixes.is_empty() {
        return "nothing".to_owned();
    }
    prefixes
        .iter()
        .map(|prefix| match prefix.as_str() {
            "" => "everything",
            text => text,
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Formats an expiry as a UTC time, and how far from now it is.
fn expiry(at: SystemTime) -> String {
    let when = humantime::format_rfc3339_seconds(at);
    match at.duration_since(SystemTime::now()) {
        Ok(left) => format!(
            "{when} (in {})",
            humantime::format_duration(Duration::from_secs(left.as_secs()))
        ),
        Err(_) => format!("{when} (expired)"),
    }
}

#[cfg(test)]
mod tests {
    use iroh_live::node::policy::DEFAULT_MOUNT;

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
            publish: Vec::new(),
            pull: false,
            mount: DEFAULT_MOUNT.to_owned(),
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

    /// A principal root the relay refuses is refused by `inspect` too.
    #[test]
    fn a_principal_root_the_relay_refuses_is_refused() {
        assert_eq!(
            principal_root("k", "/spaces/alice/").unwrap().as_str(),
            "spaces/alice"
        );
        assert_eq!(principal_root("k", "").unwrap(), Prefix::all());
        let err = principal_root("k@spaces/*", "spaces/*").unwrap_err();
        assert!(
            err.to_string().contains("literal path"),
            "unexpected: {err}"
        );
        assert!(principal_root("k", "a\\b").is_err());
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
        issue.grant.subscribe = vec![Prefix::all()];
        let issued = mint(&team, &issue).expect("minted");
        // The binary form, as `--out` writes it.
        let issued_path = chain_file(dir.path(), "alice.chain", &issued.to_bytes());

        let mut pass_on = delegate_args(device.public(), issued_path.clone());
        pass_on.grant.ttl = Duration::from_secs(600);
        let delegated = delegate(&alice, &pass_on).expect("delegated");
        assert_eq!(delegated.link_count(), 2);

        let verifier = RcanVerifier::new(team.public().as_verifying_key());
        let authorization = verifier
            .verify_chain(&delegated, &device.public())
            .expect("admitted");
        assert!(authorization.grant.allows_subscribe("live/someone/cam"));
        assert!(authorization.grant.publish.is_empty());
        let expires = authorization.expires.expect("an expiry");
        assert!(expires <= SystemTime::now() + Duration::from_secs(601));

        // Narrowing to something the chain does not cover is refused.
        let mut widen = delegate_args(device.public(), issued_path.clone());
        widen.grant.publish = vec!["live".parse().expect("a prefix")];
        let err = delegate(&alice, &widen).expect_err("wider");
        assert!(err.to_string().contains("wider"), "{err}");

        // Another key cannot delegate alice's chain.
        let foreign = delegate_args(device.public(), issued_path);
        delegate(&team, &foreign).expect_err("not the holder");

        // The token form reads as well as the binary one.
        let shown = inspect(&RcanInspectArgs {
            chain: chain_file(dir.path(), "device.rcan", delegated.to_token().as_bytes()),
            principal: Some(team.public().to_string()),
            peer: None,
            mount: DEFAULT_MOUNT.to_owned(),
        })
        .expect("shown");
        assert!(shown.contains("link 2"), "{shown}");
        assert!(shown.contains("read:moq/"), "{shown}");
        assert!(shown.contains("admits"), "{shown}");

        mint(&team, &mint_args(alice.public())).expect_err("grants nothing");
    }

    /// A chain with more prefixes than a link holds, or an endless TTL, is refused, not written.
    #[test]
    fn a_chain_no_relay_decodes_is_refused() {
        let (team, alice) = (iroh::SecretKey::generate(), iroh::SecretKey::generate());
        let mut issue = mint_args(alice.public());
        issue.grant.subscribe = (0..40)
            .map(|n| format!("live/{n}").parse().expect("a prefix"))
            .collect();
        let chain = mint(&team, &issue).expect("minted");
        let err = output(&chain, &issue.grant).expect_err("too many boundaries");
        assert!(err.to_string().contains("would not decode"), "{err}");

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
            issued.capability(DEFAULT_MOUNT).pull,
            Prefixes::from("live".parse::<Prefix>().expect("a prefix"))
        );
        let path = chain_file(dir.path(), "alice.rcan", issued.to_token().as_bytes());

        let mut reader = delegate_args(device.public(), path.clone());
        reader.grant.subscribe = vec!["live/alice".parse().expect("a prefix")];
        let narrowed = delegate(&alice, &reader).expect("narrower");
        assert!(narrowed.capability(DEFAULT_MOUNT).pull.is_empty());

        let mut pull_only = delegate_args(device.public(), path);
        pull_only.grant.pull = true;
        let err = delegate(&alice, &pull_only).expect_err("--pull alone");
        assert!(err.to_string().contains("--pull"), "{err}");
    }

    /// `--all` grants every path, and `revoke` prints a link as the relay's file lists it.
    #[test]
    fn all_grants_everything_and_revoke_prints_a_link() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let (team, alice) = (iroh::SecretKey::generate(), iroh::SecretKey::generate());
        let mut issue = mint_args(alice.public());
        issue.all = true;
        let chain = mint(&team, &issue).expect("minted");
        assert_eq!(
            chain.capability(DEFAULT_MOUNT).grant(),
            iroh_live::node::Grant::everything()
        );
        let path = chain_file(dir.path(), "alice.rcan", &chain.to_bytes());
        let line = revoke(&RcanRevokeArgs {
            chain: path.clone(),
            link: 1,
        })
        .expect("a link");
        assert_eq!(Some(line), chain.link_string(0));
        for link in [0, 2] {
            revoke(&RcanRevokeArgs {
                chain: path.clone(),
                link,
            })
            .expect_err("no such link");
        }
        assert_eq!(read_token_file(&path).expect("a token"), chain.to_token());
    }
}
