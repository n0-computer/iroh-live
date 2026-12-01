//! The relay's access modes, and the policies it decides sessions with.
//!
//! The mode follows from the config: any `--auth-*` or `--rcan-*` flag makes
//! the relay private, and with none it is open. [`Config::policies`] checks
//! the config and builds what [`run`](crate::run) and the tests decide
//! sessions with.

use std::{sync::Arc, time::Duration};

use iroh::EndpointId;
use iroh_live_node::policy::DynPolicy;
use moq_auth::{Permissions, serve};
use moq_ext_access::policy::{Revocations, Verify};
use moq_net::{Prefix, Prefixes};
use n0_error::e;

use crate::{
    Config, Error, IrohTokens,
    iroh_sessions::{anonymous_policy, relay_policy},
    keys::KeyFile,
    revoked::RevocationFile,
};

/// Whether a relay admits sessions without a token to everything, or only to its public area.
///
/// The relay infers it from the other settings unless
/// [`Config::access`](crate::Config::access) names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AccessMode {
    /// Every session reads every broadcast.
    ///
    /// Browsers publish under [`ANON`](crate::ANON), and iroh clients
    /// publish at their own paths, the paths that name their endpoint id. The
    /// relay verifies no tokens.
    Open,
    /// Token holders get what their token grants.
    ///
    /// Sessions without a token get the `--auth-public*` prefixes, which may
    /// be nothing, and then the relay refuses them.
    Private,
}

/// The roots of the paths that name an iroh publisher, `live/<id>/...` and `rooms/<id>/...`.
///
/// Anonymous sessions must not publish beneath them, and a relay pulls
/// tickets only at paths beneath them.
const OWNED_ROOTS: [&str; 2] = ["live", "rooms"];

/// Reports whether `prefix` covers a path beneath one of the [`OWNED_ROOTS`].
///
/// A prefix covers such a path when it lies beneath a root, such as
/// `live/<id>`, or when a root lies beneath it, as with `live` or `""`.
fn reaches_owned(prefix: &Prefix) -> bool {
    OWNED_ROOTS.iter().any(|root| prefix.overlaps(root))
}

/// The policies a relay decides its sessions with, built by [`Config::policies`].
#[doc(hidden)]
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Policies {
    /// The mode, given or inferred.
    pub(crate) access: AccessMode,
    /// Decides browser sessions in [`admit`](crate::admit), or `None` when `--auth-url` does.
    pub browsers: Option<BrowserPolicy>,
    /// Decides iroh client sessions.
    pub(crate) iroh: Arc<dyn DynPolicy<EndpointId>>,
    /// Decides which iroh clients may pull without [open pulls](crate::pull::Pulls::with_open_pulls).
    pub(crate) pull_tokens: Option<Arc<dyn DynPolicy<EndpointId>>>,
    /// The relay's own token verifier, which learns the relay's endpoint id once it is bound.
    pub(crate) tokens: Option<IrohTokens>,
    /// The key file iroh clients' JWTs are verified with, watched for changes.
    pub(crate) key_file: Option<KeyFile>,
    /// The revoked chain links, watched for changes.
    pub(crate) revoked: Option<RevocationFile>,
    /// The longest a session admitted with a token lasts.
    pub(crate) max_session: Duration,
    /// The lines that describe the access at startup.
    pub(crate) summary: Vec<String>,
    /// What the operator should know about the access at startup.
    pub(crate) warnings: Vec<String>,
}

/// How [`admit`](crate::admit) decides a browser session.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct BrowserPolicy {
    /// moq-auth's reference policy, or `None` to give every session [`browser_grant`](crate::browser_grant).
    pub(crate) reference: Option<serve::Policy>,
    /// The same keys without a public rule, so only a token passes, with `--auth-key-pulls`. For pulls.
    pub(crate) tokens: Option<serve::Policy>,
    /// The longest a session admitted with a token lasts.
    pub(crate) max_session: Option<Duration>,
    /// Whether a token without an expiry is accepted.
    pub(crate) allow_unexpiring: bool,
    /// The longest a token may stay valid from the time it is presented.
    pub(crate) max_lifetime: Option<Duration>,
}

impl BrowserPolicy {
    /// Returns the policy of an open relay: every session gets [`browser_grant`](crate::browser_grant).
    #[must_use]
    pub fn open() -> Self {
        Self {
            reference: None,
            tokens: None,
            max_session: None,
            allow_unexpiring: false,
            max_lifetime: None,
        }
    }
}

impl Policies {
    /// Lets the relay's token verifier accept chains that a client addressed to `id`, the relay's endpoint id.
    pub(crate) fn set_relay_id(&self, id: EndpointId) {
        if let Some(tokens) = &self.tokens {
            tokens.set_relay_id(id);
        }
    }
}

impl Config {
    /// Returns the access mode: [`Config::access`](crate::Config::access), or the one the other settings imply.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::AccessConfig`] if the mode contradicts the other
    /// settings: [`AccessMode::Open`] with auth settings, or an
    /// [`iroh_policy`](crate::Config::iroh_policy) without auth settings and
    /// without an explicit mode.
    pub fn access_mode(&self) -> Result<AccessMode, Error> {
        let flags = self.auth_flags();
        match self.access {
            Some(AccessMode::Open) if !flags.is_empty() => Err(config_error(format!(
                "AccessMode::Open takes no auth settings, but {} is set; leave Config::access unset \
                 to make the relay private",
                flags.join(", ")
            ))),
            Some(access) => Ok(access),
            None if flags.is_empty() && self.iroh_policy.is_some() => Err(config_error(
                "Config::iroh_policy is set without auth settings, which would serve browsers \
                 every broadcast; set Config::access to AccessMode::Open to mean that, or to \
                 AccessMode::Private to refuse browsers without a token",
            )),
            None if flags.is_empty() => Ok(AccessMode::Open),
            None => Ok(AccessMode::Private),
        }
    }

    /// Returns the relay's token verifier for iroh clients, or `None` without a key or a principal.
    ///
    /// It verifies JWTs with [`auth_key`](Self::auth_key) and capability
    /// chains with [`rcan_principals`](Self::rcan_principals), and applies
    /// [`auth_own_paths`](Self::auth_own_paths),
    /// [`allow_unexpiring_tokens`](Self::allow_unexpiring_tokens),
    /// [`max_token_lifetime`](Self::max_token_lifetime),
    /// [`rcan_mount`](Self::rcan_mount) and
    /// [`rcan_revoked`](Self::rcan_revoked). Call
    /// [`IrohTokens::set_relay_id`] to accept chains that clients address to
    /// the relay. An embedder that sets [`iroh_policy`](Self::iroh_policy)
    /// composes it in:
    ///
    /// ```no_run
    /// # fn run() -> Result<(), iroh_live_relay::Error> {
    /// use std::sync::Arc;
    ///
    /// use iroh_live_relay::{Config, relay_policy};
    /// use moq_ext_access::policy::{Policy, Verify};
    ///
    /// let contacts = std::collections::BTreeSet::<iroh::EndpointId>::new();
    /// let mut config = Config::default();
    /// config.auth_key = Some("public.jwk".into());
    /// let tokens = config.iroh_tokens()?.expect("a key is set");
    /// config.iroh_policy = Some(Arc::new(
    ///     Verify::new(tokens)
    ///         .with_fallback(relay_policy().filter(move |r| contacts.contains(r.peer()))),
    /// ));
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Keys`] if the key file cannot be read, and with
    /// [`Error::AccessConfig`] if a principal's root or the mount is invalid,
    /// or the revocation file cannot be read.
    pub fn iroh_tokens(&self) -> Result<Option<IrohTokens>, Error> {
        let keys = self.auth_key.clone().map(KeyFile::load).transpose()?;
        let revoked = self
            .rcan_revoked
            .clone()
            .map(RevocationFile::load)
            .transpose()?;
        self.tokens_with(keys, revoked)
    }

    /// Returns the token verifier over `keys`, `revoked` and the principals, or `None` with neither.
    fn tokens_with(
        &self,
        keys: Option<KeyFile>,
        revoked: Option<RevocationFile>,
    ) -> Result<Option<IrohTokens>, Error> {
        if keys.is_none() && self.rcan_principals.is_empty() {
            return Ok(None);
        }
        let revoked = revoked.map(|file| Arc::new(file) as Arc<dyn Revocations>);
        IrohTokens::new(keys, revoked, self).map(Some)
    }

    /// Returns the mount of chain resources, or why it is no valid mount.
    pub(crate) fn checked_mount(&self) -> Result<String, Error> {
        match self.rcan_mount.parse::<Prefix>() {
            Ok(mount) if !mount.is_empty() => Ok(self.rcan_mount.clone()),
            Ok(_) => Err(config_error("--rcan-mount must not be empty")),
            Err(err) => Err(config_error(format!(
                "--rcan-mount `{}` is no valid path: {err}",
                self.rcan_mount
            ))),
        }
    }

    /// Checks the config and returns the policies the relay decides sessions with.
    ///
    /// [`run`](crate::run) calls it before it loads its identity or binds
    /// anything, so a mistake fails without touching the network.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::AccessConfig`] if the settings contradict each
    /// other or would admit no reader, and with [`Error::Keys`] if the key
    /// file cannot be read.
    #[doc(hidden)]
    pub fn policies(&self) -> Result<Policies, Error> {
        let access = self.access_mode()?;
        self.validate(access)?;
        let key_file = self.auth_key.clone().map(KeyFile::load).transpose()?;
        let revoked = self
            .rcan_revoked
            .clone()
            .map(RevocationFile::load)
            .transpose()?;
        // From the same read as the iroh verifier, so both start with one version of the file.
        let key_source = key_file.as_ref().map(KeyFile::source);
        let tokens = self.tokens_with(key_file.clone(), revoked.clone())?;
        let anonymous = self.anonymous();

        let browsers = match (self.auth_url.is_some(), access) {
            (true, _) => None,
            (false, AccessMode::Open) => Some(BrowserPolicy::open()),
            (false, AccessMode::Private) => {
                let mut reference = serve::Policy::default();
                reference.keys.clone_from(&key_source);
                reference.public = anonymous.clone();
                // A JWT makes the relay pull only with the operator's consent.
                let tokens = key_source
                    .clone()
                    .filter(|_| self.auth_key_pulls)
                    .map(|keys| {
                        let mut tokens = serve::Policy::default();
                        tokens.keys = Some(keys);
                        tokens
                    });
                Some(BrowserPolicy {
                    reference: Some(reference),
                    tokens,
                    max_session: Some(self.max_session),
                    allow_unexpiring: self.allow_unexpiring_tokens,
                    max_lifetime: Some(self.max_token_lifetime),
                })
            }
        };
        let iroh: Arc<dyn DynPolicy<EndpointId>> = match (&self.iroh_policy, access, &tokens) {
            (Some(policy), _, _) => policy.clone(),
            (None, AccessMode::Open, _) => Arc::new(relay_policy()),
            (None, AccessMode::Private, Some(tokens)) => Arc::new(
                Verify::new(tokens.clone())
                    .with_fallback(anonymous_policy(&anonymous, self.auth_public_own_paths)),
            ),
            (None, AccessMode::Private, None) => {
                anonymous_policy(&anonymous, self.auth_public_own_paths)
            }
        };
        // No fallback: a pull needs a token.
        let pull_tokens = tokens.as_ref().map(|tokens| {
            Arc::new(Verify::new(tokens.for_pulls())) as Arc<dyn DynPolicy<EndpointId>>
        });
        let (summary, warnings) = self.describe(access, tokens.is_some(), &anonymous);
        Ok(Policies {
            access,
            browsers,
            iroh,
            pull_tokens,
            tokens,
            key_file,
            revoked,
            max_session: self.max_session,
            summary,
            warnings,
        })
    }

    /// Returns the names of the auth settings this config sets, which make a relay private.
    fn auth_flags(&self) -> Vec<&'static str> {
        [
            ("--auth-key", self.auth_key.is_some()),
            ("--auth-url", self.auth_url.is_some()),
            ("--auth-public", !self.auth_public.is_empty()),
            (
                "--auth-public-publish",
                !self.auth_public_publish.is_empty(),
            ),
            (
                "--auth-public-subscribe",
                !self.auth_public_subscribe.is_empty(),
            ),
            ("--auth-public-own-paths", self.auth_public_own_paths),
            ("--auth-own-paths", self.auth_own_paths),
            ("--rcan-principal", !self.rcan_principals.is_empty()),
        ]
        .into_iter()
        .filter_map(|(flag, set)| set.then_some(flag))
        .collect()
    }

    /// Returns what a session without a token gets in private mode, rooted at `/`.
    fn anonymous(&self) -> Permissions {
        let publish: Prefixes = self
            .auth_public
            .iter()
            .chain(&self.auth_public_publish)
            .cloned()
            .collect();
        let subscribe: Prefixes = self
            .auth_public
            .iter()
            .chain(&self.auth_public_subscribe)
            .cloned()
            .collect();
        Permissions::new(publish, subscribe)
    }

    /// Reports whether something verifies tokens locally: a key file or a principal.
    fn verifies_tokens(&self) -> bool {
        self.auth_key.is_some() || !self.rcan_principals.is_empty()
    }

    /// Refuses settings that contradict each other or would admit no reader.
    fn validate(&self, access: AccessMode) -> Result<(), Error> {
        let publish = [
            ("--auth-public", &self.auth_public),
            ("--auth-public-publish", &self.auth_public_publish),
        ];
        for (flag, prefixes) in publish {
            if let Some(prefix) = prefixes.iter().find(|prefix| reaches_owned(prefix)) {
                return Err(config_error(format!(
                    "{flag} {prefix:?} lets sessions without a token publish at live/<id>/... \
                     or rooms/<id>/..., where viewers cannot tell them from the real \
                     publisher; use a prefix outside live/ and rooms/, such as demo, or \
                     --auth-public-subscribe for read-only access"
                )));
            }
        }
        for principal in &self.rcan_principals {
            principal.checked_root()?;
        }
        self.checked_mount()?;
        if self.max_token_lifetime.is_zero() {
            return Err(config_error(
                "--max-token-lifetime must be longer than zero; it bounds how long a token stays valid",
            ));
        }
        let chain_flags = [
            ("--rcan-revoked", self.rcan_revoked.is_some()),
            (
                "--rcan-mount",
                self.rcan_mount != moq_ext_access::policy::DEFAULT_MOUNT,
            ),
        ];
        for (flag, set) in chain_flags {
            if set && self.rcan_principals.is_empty() {
                return Err(config_error(format!(
                    "{flag} applies to rcan chains, but no --rcan-principal verifies them"
                )));
            }
        }
        if self.auth_key_pulls && self.auth_key.is_none() {
            return Err(config_error(
                "--auth-key-pulls applies to the JWTs of --auth-key, which is not set",
            ));
        }
        if self.max_session.is_zero() {
            // Every token session would get a GOAWAY on admission and redial at once.
            return Err(config_error(
                "--max-session must be longer than zero; it bounds how long a token session lasts",
            ));
        }
        if !self.verifies_tokens() {
            for (flag, set) in [
                ("--auth-own-paths", self.auth_own_paths),
                ("--allow-unexpiring-tokens", self.allow_unexpiring_tokens),
            ] {
                if set {
                    return Err(config_error(format!(
                        "{flag} applies to the tokens the relay verifies, but nothing verifies \
                         them; add --auth-key <PATH> or --rcan-principal <KEY>"
                    )));
                }
            }
        }
        let admits_a_reader = self.verifies_tokens()
            || self.auth_url.is_some()
            || self.iroh_policy.is_some()
            || !self.anonymous().subscribe.is_empty();
        if access == AccessMode::Private && !admits_a_reader {
            let why = if self.auth_public_own_paths {
                "--auth-public-own-paths admits publishers only"
            } else {
                "sessions without a token may read nothing"
            };
            return Err(config_error(format!(
                "this relay would refuse every reader: {why}; add --auth-key <PATH>, \
                 --rcan-principal <KEY> or --auth-public-subscribe <PREFIX>"
            )));
        }
        Ok(())
    }

    /// Returns the startup lines that describe the access, and the warnings.
    fn describe(
        &self,
        access: AccessMode,
        verifies_tokens: bool,
        anonymous: &Permissions,
    ) -> (Vec<String>, Vec<String>) {
        let mut lines = Vec::new();
        let mut warnings = Vec::new();
        let custom = "iroh clients: custom policy, not checked by the relay";
        match access {
            AccessMode::Open => {
                let from = match self.access {
                    Some(_) => "set in Config::access",
                    None => "no --auth-* or --rcan-* flag",
                };
                lines.push(format!("access: open ({from})"));
                lines.push(format!(
                    "  browsers: subscribe everything, publish under {}/",
                    crate::ANON
                ));
                if self.iroh_policy.is_some() {
                    lines.push(format!("  {custom}"));
                } else {
                    lines.push(
                        "  iroh clients: subscribe everything, publish at their own paths"
                            .to_owned(),
                    );
                }
                warnings.push(
                    "access is open: anyone who reaches the relay over WebTransport, or knows its \
                     endpoint id, reads every broadcast on it; pass --auth-key <PATH> to restrict it"
                        .to_owned(),
                );
            }
            AccessMode::Private => {
                let from = match self.access {
                    Some(_) => "set in Config::access".to_owned(),
                    None => format!("from {}", self.auth_flags().join(", ")),
                };
                lines.push(format!("access: private ({from})"));
                let browsers = describe(anonymous);
                let iroh = match (self.auth_public_own_paths, anonymous.is_empty()) {
                    (false, _) => browsers.clone(),
                    (true, true) => "read nothing, publish at their own paths".to_owned(),
                    (true, false) => format!("{browsers}, and publish at their own paths"),
                };
                match (&self.auth_url, &self.iroh_policy) {
                    (Some(url), _) => lines.push(format!(
                        "  browsers: decided by the auth server at {}",
                        without_credentials(url)
                    )),
                    (None, Some(_)) => {
                        lines.push(format!("  browsers without a token: {browsers}"));
                    }
                    (None, None) if browsers == iroh => lines.push(format!(
                        "  without a token: browsers and iroh clients {browsers}"
                    )),
                    (None, None) => {
                        lines.push(format!("  browsers without a token: {browsers}"));
                    }
                }
                if self.iroh_policy.is_some() {
                    lines.push(format!("  {custom}"));
                } else if self.auth_url.is_some() || browsers != iroh {
                    lines.push(format!("  iroh clients without a token: {iroh}"));
                }
                if let Some(path) = &self.auth_key {
                    let whom = match self.auth_url {
                        Some(_) => "for iroh clients",
                        None => "for browsers and iroh clients",
                    };
                    lines.push(format!("  JWTs: verified with {}, {whom}", path.display()));
                }
                if !self.rcan_principals.is_empty() {
                    let principals: Vec<String> = self
                        .rcan_principals
                        .iter()
                        .map(|principal| {
                            let root = principal.root().trim_matches('/');
                            let root = if root.is_empty() { "/" } else { root };
                            format!("{} at {root}", principal.key().fmt_short())
                        })
                        .collect();
                    lines.push(format!(
                        "  rcan chains: {} principal{} ({}), resources under {}/, iroh clients only",
                        principals.len(),
                        if principals.len() == 1 { "" } else { "s" },
                        principals.join(", "),
                        self.rcan_mount
                    ));
                    if let Some(path) = &self.rcan_revoked {
                        lines.push(format!("  revoked links: listed in {}", path.display()));
                    }
                }
                if verifies_tokens || self.auth_url.is_some() {
                    let own = if self.auth_own_paths {
                        ", and iroh clients also publish at their own paths"
                    } else {
                        ""
                    };
                    lines.push(format!(
                        "  with a token: the token's grant{own}, for at most {}; tokens valid for \
                         at most {}",
                        format_duration(self.max_session),
                        format_duration(self.max_token_lifetime)
                    ));
                }
                if self.auth_url.is_some() && !verifies_tokens && self.iroh_policy.is_none() {
                    warnings.push(
                        "iroh clients without a public prefix are refused, since --auth-url \
                         decides browsers only; add --auth-key <PATH> or --rcan-principal <KEY> \
                         to admit iroh publishers"
                            .to_owned(),
                    );
                }
                let http = self.http_bind.unwrap_or(self.bind);
                let browsers_admitted = self.auth_url.is_none()
                    && (self.auth_key.is_some() || !anonymous.subscribe.is_empty());
                if browsers_admitted && !http.ip().is_loopback() {
                    warnings.push(format!(
                        "the web viewer on {http} is plain HTTP, and so is the certificate pin it \
                         loads: a browser's token is only as safe as the network between it and \
                         the relay; put a TLS proxy in front, or use a trusted network"
                    ));
                }
            }
        }
        lines.push(format!(
            "  pulls: {}",
            self.describe_pulls(access, verifies_tokens)
        ));
        if self.open_pulls {
            let pullable =
                access == AccessMode::Open || anonymous.subscribe.iter().any(reaches_owned);
            if pullable {
                warnings.push(
                    "--open-pulls: sessions without a token may make the relay dial any iroh \
                     endpoint"
                        .to_owned(),
                );
            }
        }
        (lines, warnings)
    }

    /// Returns which sessions may pull a ticket, for the startup line.
    fn describe_pulls(&self, access: AccessMode, verifies_tokens: bool) -> String {
        let chains = !self.rcan_principals.is_empty();
        let jwts = self.auth_key.is_some() && self.auth_key_pulls;
        match (self.open_pulls, access, verifies_tokens) {
            (true, AccessMode::Open, _) => "any session".to_owned(),
            (true, AccessMode::Private, _) => {
                "sessions the relay admits to read the ticket's path".to_owned()
            }
            (false, _, true) if chains && jwts => "sessions with a chain that grants read and use \
                 on the ticket's path, or a JWT that reads it"
                .to_owned(),
            (false, _, true) if chains => {
                "sessions with a chain that grants read and use on the ticket's path".to_owned()
            }
            (false, _, true) if jwts => {
                "sessions with a JWT that reads the ticket's path".to_owned()
            }
            (false, _, true) => "none; JWTs pull only with --auth-key-pulls".to_owned(),
            (false, _, false) => "none; --open-pulls or a token verifier enables them".to_owned(),
        }
    }
}

/// Describes what `permissions` grant, as the startup line says it.
fn describe(permissions: &Permissions) -> String {
    let list = |prefixes: &Prefixes| {
        if prefixes.is_empty() {
            "nothing".to_owned()
        } else {
            prefixes
                .iter()
                .map(|prefix| match prefix.as_str() {
                    "" => "everything",
                    text => text,
                })
                .collect::<Vec<_>>()
                .join(", ")
        }
    };
    if permissions.is_empty() {
        return "refused".to_owned();
    }
    format!(
        "subscribe {}, publish {}",
        list(&permissions.subscribe),
        list(&permissions.publish)
    )
}

/// Returns `url` without its user name and password, for the startup line.
///
/// moq-relay sends the auth server's secret as the password of `--auth-url`,
/// and the startup line goes to stdout and the log.
fn without_credentials(url: &url::Url) -> url::Url {
    let mut url = url.clone();
    // Fails only for a URL that cannot hold credentials, which then has none.
    url.set_password(None).ok();
    url.set_username("").ok();
    url
}

/// Formats `duration` in whole hours, minutes or seconds, as `--max-session` takes it.
fn format_duration(duration: Duration) -> String {
    match duration.as_secs() {
        secs if secs > 0 && secs % 3600 == 0 => format!("{}h", secs / 3600),
        secs if secs > 0 && secs % 60 == 0 => format!("{}m", secs / 60),
        _ => humantime::format_duration(duration).to_string(),
    }
}

/// Returns an [`Error::AccessConfig`] with `message`.
fn config_error(message: impl Into<String>) -> Error {
    e!(Error::AccessConfig {
        message: message.into(),
    })
}

#[cfg(test)]
mod tests;
