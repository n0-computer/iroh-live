//! `irl rcan`: mints, delegates, inspects and revokes rcan capability chains.
//!
//! A relay with `--rcan-principal <KEY>` admits iroh clients that present a
//! chain the key issued. The library side is [`Chain`].

use std::{
    io::{Read, Write},
    path::Path,
    time::{Duration, SystemTime},
};

use iroh::{EndpointId, PublicKey};
use iroh_live::node::policy::{
    Chain, ChainError, MoqCapability, Principal, Purpose, RcanVerifier,
};
use moq_net::Prefixes;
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
///
/// Describes the chain on stderr first: its holder, what it grants and when
/// it expires. A file is new, readable by this user only, and never
/// overwritten.
fn output(chain: &Chain, grant: &RcanGrantArgs) -> Result {
    check_decodes(chain)?;
    eprint!("{}", describe(chain, grant.ttl, SystemTime::now()));
    match &grant.out {
        Some(path) => write_new(path, &chain.to_bytes()),
        None => {
            println!("{}", chain.to_token());
            Ok(())
        }
    }
}

/// Returns what `chain` grants to whom and until when, for a link valid for `ttl` from `now`.
fn describe(chain: &Chain, ttl: Duration, now: SystemTime) -> String {
    let holder = iroh::PublicKey::from_bytes(chain.holder().as_bytes())
        .map_or_else(|_| "an invalid key".to_owned(), |key| key.to_string());
    let capability = chain.capability();
    let prefixes = |prefixes: &Prefixes| {
        if prefixes.is_empty() {
            return "nothing".to_owned();
        }
        prefixes
            .iter()
            .map(|prefix| match prefix.as_str() {
                "" => "every path".to_owned(),
                prefix => format!("{prefix:?}"),
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut text = format!(
        "holder: {holder}\nsubscribe: {}\npublish: {}\npull: {}\n",
        prefixes(&capability.subscribe),
        prefixes(&capability.publish),
        prefixes(&capability.pull),
    );
    match chain.expires() {
        Some(expires) => {
            let left = expires.duration_since(now).unwrap_or_default();
            let left = Duration::from_secs(left.as_secs());
            text += &format!(
                "expires: {} (in {})\n",
                humantime::format_rfc3339_seconds(expires),
                humantime::format_duration(left),
            );
            if left + Duration::from_secs(1) < ttl {
                text += "note: the chain expires before the new link would, so it is valid for less than --ttl\n";
            }
        }
        None => text += "expires: never\n",
    }
    text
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
    let capability = match args.all {
        true if args.grant.pull => MoqCapability::all().with_pull(Prefixes::all()),
        true => MoqCapability::all(),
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
        warn_dropped(&chain.capability(), grant);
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

/// Notes on stderr each right of `held` that a narrowed link from `grant` drops.
fn warn_dropped(held: &MoqCapability, grant: &RcanGrantArgs) {
    if !held.subscribe.is_empty() && grant.subscribe.is_empty() && !grant.subscribe_all {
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
///
/// Refuses `--pull` without a subscribe prefix, which would grant no pull.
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

/// Returns the description of the chain `args` names, and of the grant a relay computes.
fn inspect(args: &RcanInspectArgs) -> Result<String> {
    let chain = read_chain(&args.chain)?;
    let mut out = String::new();
    let mut ignored = Vec::new();
    for (index, link) in chain.describe().iter().enumerate() {
        let issuer = public_key(link.issuer.as_bytes())?;
        let audience = public_key(link.audience.as_bytes())?;
        let expires = link.expires.map_or_else(|| "never".to_owned(), expiry);
        out.push_str(&format!(
            "link {}: {issuer} -> {audience}, until {expires}\n",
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
    let capability = chain.capability();
    out.push_str(&format!(
        "grant under moq/: subscribe {}, publish {}, pull {}\n",
        prefixes(&capability.subscribe),
        prefixes(&capability.publish),
        prefixes(&capability.pull)
    ));
    ignored.sort();
    ignored.dedup();
    if !ignored.is_empty() {
        out.push_str(&format!(
            "not a moq grant, ignored: {}\n",
            ignored.join(", ")
        ));
    }
    let Some(principal) = &args.principal else {
        return Ok(out);
    };
    let principal: Principal<PublicKey> =
        principal.parse().map_err(|err| anyerr!("--{err}"))?;
    let peer: EndpointId = match args.peer {
        Some(peer) => peer,
        None => public_key(chain.holder().as_bytes())?,
    };
    let verifier = RcanVerifier::new(principal.key().as_verifying_key())
        .with_root(principal.root().clone());
    match verifier.verify_chain(&chain, &peer, Purpose::Session) {
        Ok(authorization) => {
            let pulls = verifier
                .verify_chain(&chain, &peer, Purpose::Pull)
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
                escaped(&rejection.to_string())
            ));
        }
    }
    out.push_str(NOT_CHECKED);
    Ok(out)
}

/// What `inspect --principal` leaves out of a relay's decision, as its last line says.
const NOT_CHECKED: &str =
    "not checked: the relay's --max-token-lifetime, --rcan-revoked and own paths\n";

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

/// Formats `prefixes` as a comma-separated list, with "everything" for the empty prefix.
fn prefixes(prefixes: &Prefixes) -> String {
    if prefixes.is_empty() {
        return "nothing".to_owned();
    }
    prefixes
        .iter()
        .map(|prefix| match prefix.as_str() {
            "" => "everything".to_owned(),
            text => escaped(text),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Returns `text` with its control and format characters escaped, as `\n` or `\u{202e}`.
///
/// A chain comes from anyone, so its prefixes must not add lines to the
/// output or reorder it on a terminal.
fn escaped(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '"' | '\'' | '\\' => out.push(c),
            c => out.extend(c.escape_debug()),
        }
    }
    out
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
        let authorization = verifier
            .verify_chain(&delegated, &device.public(), Purpose::Session)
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
        })
        .expect("shown");
        assert!(shown.contains("link 2"), "{shown}");
        assert!(shown.contains("read:moq/"), "{shown}");
        assert!(shown.contains("admits"), "{shown}");

        mint(&team, &mint_args(alice.public())).expect_err("grants nothing");
    }

    /// A prefix with control or format characters cannot forge a line of the output, or reorder it.
    #[test]
    fn inspect_escapes_the_prefixes() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let (team, alice) = (iroh::SecretKey::generate(), iroh::SecretKey::generate());
        let mut issue = mint_args(alice.public());
        let forged = "x\nlink 9: forged\u{202e}cba\u{200b}/y";
        issue.grant.subscribe = vec![forged.parse().expect("a prefix")];
        issue.grant.pull = true;
        let chain = mint(&team, &issue).expect("minted");
        let shown = inspect(&RcanInspectArgs {
            chain: chain_file(dir.path(), "forged.rcan", &chain.to_bytes()),
            principal: Some(team.public().to_string()),
            peer: None,
        })
        .expect("shown");
        assert!(!shown.contains("\nlink 9"), "{shown}");
        assert!(
            !shown.contains('\u{202e}') && !shown.contains('\u{200b}'),
            "{shown}"
        );
        assert!(shown.contains("\\u{202e}"), "{shown}");
        assert!(shown.contains("not checked: "), "{shown}");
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

    /// The description names the holder, the grant and the expiry, and a link that outlives its chain.
    #[test]
    fn the_chain_is_described_on_stderr() {
        let (team, alice) = (iroh::SecretKey::generate(), iroh::SecretKey::generate());
        let mut issue = mint_args(alice.public());
        issue.grant.subscribe = vec!["live".parse().expect("a prefix")];
        let chain = mint(&team, &issue).expect("minted");
        let text = describe(&chain, Duration::from_secs(3600), SystemTime::now());
        assert!(text.contains(&alice.public().to_string()), "{text}");
        assert!(text.contains("subscribe: \"live\""), "{text}");
        assert!(text.contains("publish: nothing"), "{text}");
        assert!(text.contains("expires: "), "{text}");
        assert!(!text.contains("note:"), "{text}");
        let longer = describe(&chain, Duration::from_secs(7200), SystemTime::now());
        assert!(
            longer.contains("note: the chain expires before"),
            "{longer}"
        );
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

    /// `--all` grants every path, `revoke` prints a link as the relay's file lists it, and a binary chain file reads as the chain's token.
    #[test]
    fn all_grants_everything_and_revoke_prints_a_link() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let (team, alice) = (iroh::SecretKey::generate(), iroh::SecretKey::generate());
        let mut issue = mint_args(alice.public());
        issue.all = true;
        let chain = mint(&team, &issue).expect("minted");
        assert_eq!(
            chain.capability().grant(),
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
