//! The relay's access modes, and the access state it decides sessions with.

use std::{
    sync::{Arc, RwLock},
    time::Duration,
};

use iroh::EndpointId;
use iroh_live_node::policy::{DynPolicy, Policy};
use moq_auth::{Permissions, serve};
use moq_ext_access::policy::{Revocations, Verify};
use moq_net::{Prefix, Prefixes};
use n0_error::e;
use n0_future::task::AbortOnDropHandle;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::{
    Config, Error, IrohTokens,
    iroh_sessions::{anonymous_policy, relay_policy},
    keys::KeyFile,
    revoked::RevocationFile,
};

/// Whether a relay admits sessions without a token to everything, or only to its public area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AccessMode {
    /// Every session reads every broadcast, and verifies no tokens.
    ///
    /// Browsers publish under [`ANON`](crate::ANON), and iroh clients at
    /// their own paths.
    Open,
    /// Token holders get what their token grants, others the `--auth-public*` prefixes.
    Private,
}

/// How often the relay checks its JWT key file and its revocation file for changes.
const FILE_CHECK: Duration = Duration::from_secs(1);

/// The roots of the paths that name an iroh publisher, `live/<id>/...` and `rooms/<id>/...`.
const OWNED_ROOTS: [&str; 2] = ["live", "rooms"];

/// Reports whether `prefix` covers a path beneath one of the [`OWNED_ROOTS`].
fn reaches_owned(prefix: &Prefix) -> bool {
    OWNED_ROOTS.iter().any(|root| prefix.overlaps(root))
}

/// The access state of a [`Relay`](crate::Relay): its mode, token verifier and watched files.
///
/// Each relay builds one, from its [`Config`] and its endpoint id, and
/// [`Relay::access`](crate::Relay::access) returns it. It owns the JWT key
/// file and the revocation file, reads both again once a second, and has
/// the live iroh sessions decided again when either changes. Clones are
/// cheap and share all of it.
#[derive(derive_more::Debug, Clone)]
pub struct Access {
    mode: AccessMode,
    /// Whether [`Config::access`] set the mode, rather than the other settings.
    mode_is_explicit: bool,
    /// Decides browser sessions in [`admit`](crate::admit), or `None` when `--auth-url` does.
    pub(crate) browsers: Option<BrowserPolicy>,
    /// The relay's token verifier for iroh clients.
    tokens: Option<IrohTokens>,
    /// Decides iroh clients without a token.
    anonymous: Arc<dyn DynPolicy<EndpointId>>,
    /// Decides iroh clients unless the relay got another policy.
    default_iroh: Arc<dyn DynPolicy<EndpointId>>,
    /// Decides iroh clients now: the default, or the one [`set_iroh_policy`](Self::set_iroh_policy) set.
    iroh: Arc<RwLock<Arc<dyn DynPolicy<EndpointId>>>>,
    /// Decides which iroh clients may pull without [open pulls](crate::pull::Pulls::with_open_pulls).
    pub(crate) pull_tokens: Option<Arc<dyn DynPolicy<EndpointId>>>,
    /// The key file iroh clients' JWTs are verified with.
    key_file: Option<KeyFile>,
    /// The revoked chain links.
    revoked: Option<RevocationFile>,
    /// The longest a session admitted with a token lasts.
    pub(crate) max_session: Duration,
    /// The startup lines that describe the access.
    summary: Vec<String>,
    /// What the operator should know about the access at startup.
    warnings: Vec<String>,
    /// Counts the changes that decide the live sessions again.
    changes: Arc<watch::Sender<u64>>,
    /// Reads the files once a second while any clone lives.
    #[debug(skip)]
    file_check: Option<Arc<AbortOnDropHandle<()>>>,
}

/// How [`admit`](crate::admit) decides a browser session.
#[derive(Debug, Clone)]
pub(crate) struct BrowserPolicy {
    /// moq-auth's reference policy, or `None` to give every session [`browser_grant`](crate::browser_grant).
    pub(crate) reference: Option<serve::Policy>,
    /// Decides pulls with `--auth-key-pulls`: the same keys without a public rule, so only a token passes.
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
    fn open() -> Self {
        Self {
            reference: None,
            tokens: None,
            max_session: None,
            allow_unexpiring: false,
            max_lifetime: None,
        }
    }
}

impl Access {
    /// Returns the access mode.
    #[must_use]
    pub fn mode(&self) -> AccessMode {
        self.mode
    }

    /// Returns the relay's token verifier for iroh clients, or `None` without a key file or a principal.
    ///
    /// Every clone shares the relay's key file and revocations.
    #[must_use]
    pub fn tokens(&self) -> Option<IrohTokens> {
        self.tokens.clone()
    }

    /// Returns the policy for iroh clients without a token.
    ///
    /// On an open relay it is [`relay_policy`], and on a private one it
    /// grants the `--auth-public*` prefixes, or refuses.
    #[must_use]
    pub fn anonymous_policy(&self) -> Arc<dyn DynPolicy<EndpointId>> {
        self.anonymous.clone()
    }

    /// Returns the relay's default policy for iroh clients.
    ///
    /// A client with a token gets what [`tokens`](Self::tokens) verifies, and
    /// one without a token gets the [`anonymous_policy`](Self::anonymous_policy).
    #[must_use]
    pub fn default_iroh_policy(&self) -> Arc<dyn DynPolicy<EndpointId>> {
        self.default_iroh.clone()
    }

    /// Replaces the policy that decides iroh client sessions, and decides the live sessions again.
    ///
    /// The relay starts with the [`default_iroh_policy`](Self::default_iroh_policy).
    /// Compose the new policy from this access state to keep the relay's
    /// token checks, since its verifier is the one the relay keeps current.
    /// The policy must refuse the clients it should. The relay's tokens still
    /// decide pulls.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::AccessConfig`] on a relay that is open because its
    /// config has no auth settings, unless [`Config::access`] says
    /// [`AccessMode::Open`]. Browsers would read every broadcast there,
    /// whatever the policy.
    pub fn set_iroh_policy(&self, policy: impl Policy<EndpointId>) -> Result<(), Error> {
        if self.mode == AccessMode::Open && !self.mode_is_explicit {
            return Err(config_error(
                "a custom iroh policy on a relay without auth settings would serve browsers every \
                 broadcast; set Config::access to AccessMode::Open to mean that, or to \
                 AccessMode::Private to refuse browsers without a token",
            ));
        }
        info!("the relay decides iroh clients with a custom policy");
        *self.iroh.write().expect("poisoned") = Arc::new(policy);
        self.reauthorize_all();
        Ok(())
    }

    /// Decides every live iroh session again, with the relay's current policy.
    ///
    /// Call it when the state a policy reads changes, such as a set of
    /// contacts. A session the policy now refuses closes, and one whose grant
    /// changed is asked to reconnect.
    pub fn reauthorize_all(&self) {
        self.changes.send_modify(|count| *count += 1);
    }

    /// Reads the key file and the revocation file now, and decides the live iroh sessions again.
    ///
    /// The relay does this once a second on its own. Call it to apply a
    /// change at once, such as on SIGHUP.
    pub fn reload(&self) {
        if let Some(keys) = &self.key_file {
            keys.refresh();
        }
        if let Some(revoked) = &self.revoked {
            revoked.refresh();
        }
        self.reauthorize_all();
    }

    /// Returns the startup lines that describe the access.
    #[must_use]
    pub fn summary(&self) -> &[String] {
        &self.summary
    }

    /// Returns what the operator should know about the access, such as that it is open.
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Checks `config`, reads its files, and builds the access state of the relay at `relay_id`.
    ///
    /// It does not check the files for changes, see [`check_files`](Self::check_files).
    ///
    /// # Errors
    ///
    /// Fails if the settings contradict each other or would admit no reader,
    /// or a file cannot be read.
    pub(crate) fn load(config: &Config, relay_id: EndpointId) -> Result<Self, Error> {
        let access = config.checked_access()?;
        let key_file = config.auth.key.clone().map(KeyFile::load).transpose()?;
        let revoked = config
            .auth
            .rcan
            .revoked
            .clone()
            .map(RevocationFile::load)
            .transpose()?;
        // From the same read as the iroh verifier, so both start with one version of the file.
        let key_source = key_file.as_ref().map(KeyFile::source);
        let tokens = if config.verifies_tokens() {
            let revoked = revoked
                .clone()
                .map(|file| Arc::new(file) as Arc<dyn Revocations>);
            Some(IrohTokens::new(
                key_file.clone(),
                revoked,
                config,
                relay_id,
            )?)
        } else {
            None
        };
        let anonymous = config.anonymous();

        let browsers = match (config.auth.url.is_some(), access) {
            (true, _) => None,
            (false, AccessMode::Open) => Some(BrowserPolicy::open()),
            (false, AccessMode::Private) => {
                let mut reference = serve::Policy::default();
                reference.keys.clone_from(&key_source);
                reference.public = anonymous.clone();
                // A JWT makes the relay pull only with the operator's consent.
                let tokens = key_source
                    .clone()
                    .filter(|_| config.auth.key_pulls)
                    .map(|keys| {
                        let mut tokens = serve::Policy::default();
                        tokens.keys = Some(keys);
                        tokens
                    });
                Some(BrowserPolicy {
                    reference: Some(reference),
                    tokens,
                    max_session: Some(config.auth.max_session),
                    allow_unexpiring: config.auth.allow_unexpiring_tokens,
                    max_lifetime: Some(config.auth.max_token_lifetime),
                })
            }
        };
        let anonymous_iroh = match access {
            AccessMode::Open => Arc::new(relay_policy()),
            AccessMode::Private => anonymous_policy(&anonymous, config.auth.public.own_paths),
        };
        let default_iroh: Arc<dyn DynPolicy<EndpointId>> = match &tokens {
            Some(tokens) => {
                Arc::new(Verify::new(tokens.clone()).with_fallback(anonymous_iroh.clone()))
            }
            None => anonymous_iroh.clone(),
        };
        // No fallback: a pull needs a token.
        let pull_tokens = tokens.as_ref().map(|tokens| {
            Arc::new(Verify::new(tokens.for_pulls())) as Arc<dyn DynPolicy<EndpointId>>
        });
        let (summary, warnings) = config.describe(access, &anonymous, relay_id);
        Ok(Self {
            mode: access,
            mode_is_explicit: config.access.is_some(),
            browsers,
            tokens,
            anonymous: anonymous_iroh,
            iroh: Arc::new(RwLock::new(default_iroh.clone())),
            default_iroh,
            pull_tokens,
            key_file,
            revoked,
            max_session: config.auth.max_session,
            summary,
            warnings,
            changes: Arc::new(watch::Sender::new(0)),
            file_check: None,
        })
    }

    /// Reads the key file and the revocation file once a second, and counts their changes.
    ///
    /// Without a tokio runtime it warns and checks nothing.
    pub(crate) fn check_files(&mut self) {
        if self.key_file.is_none() && self.revoked.is_none() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            warn!(
                "no tokio runtime: the key file is read again only when a token arrives, and the \
                 revocation file never"
            );
            return;
        };
        let (keys, revoked, changes) = (
            self.key_file.clone(),
            self.revoked.clone(),
            self.changes.clone(),
        );
        let task = runtime.spawn(async move {
            // A key change the verifier notices between two checks reaches
            // the sessions at the next check.
            let mut key_changes = keys.as_ref().map(KeyFile::changes);
            let mut revoked_changes = revoked.as_ref().map(RevocationFile::changes);
            let mut interval = tokio::time::interval(FILE_CHECK);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                if let Some(keys) = &keys {
                    keys.refresh();
                }
                if let Some(revoked) = &revoked {
                    revoked.refresh();
                }
                let mut changed = false;
                for receiver in [key_changes.as_mut(), revoked_changes.as_mut()]
                    .into_iter()
                    .flatten()
                {
                    if receiver.has_changed().unwrap_or(false) {
                        receiver.mark_unchanged();
                        changed = true;
                    }
                }
                if changed {
                    changes.send_modify(|count| *count += 1);
                }
            }
        });
        self.file_check = Some(Arc::new(AbortOnDropHandle::new(task)));
    }

    /// Returns a receiver that sees a new value whenever the live sessions should be decided again.
    pub(crate) fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// Returns the policy that decides iroh client sessions now.
    pub(crate) fn iroh_policy(&self) -> Arc<dyn DynPolicy<EndpointId>> {
        self.iroh.read().expect("poisoned").clone()
    }
}

impl Config {
    /// Returns the access mode: [`Config::access`](crate::Config::access), or the one the other settings imply.
    ///
    /// Any auth setting implies [`AccessMode::Private`], and none
    /// [`AccessMode::Open`].
    ///
    /// # Errors
    ///
    /// Fails if the mode contradicts the other settings, such as
    /// [`AccessMode::Open`] with auth settings.
    pub fn access_mode(&self) -> Result<AccessMode, Error> {
        let flags = self.auth_flags();
        match self.access {
            Some(AccessMode::Open) if !flags.is_empty() => Err(config_error(format!(
                "AccessMode::Open takes no auth settings, but {} is set; leave Config::access unset \
                 to make the relay private",
                flags.join(", ")
            ))),
            Some(access) => Ok(access),
            None if flags.is_empty() => Ok(AccessMode::Open),
            None => Ok(AccessMode::Private),
        }
    }

    /// Returns the mount of chain resources, or why it is no valid mount.
    pub(crate) fn checked_mount(&self) -> Result<String, Error> {
        match self.auth.rcan.mount.parse::<Prefix>() {
            Ok(mount) if !mount.is_empty() => Ok(self.auth.rcan.mount.clone()),
            Ok(_) => Err(config_error("--rcan-mount must not be empty")),
            Err(err) => Err(config_error(format!(
                "--rcan-mount `{}` is no valid path: {err}",
                self.auth.rcan.mount
            ))),
        }
    }

    /// Returns the access mode, after refusing settings that contradict each other or would admit no reader.
    pub(crate) fn checked_access(&self) -> Result<AccessMode, Error> {
        let access = self.access_mode()?;
        self.validate(access)?;
        Ok(access)
    }

    /// Returns the names of the auth settings this config sets, which make a relay private.
    fn auth_flags(&self) -> Vec<&'static str> {
        [
            ("--auth-key", self.auth.key.is_some()),
            ("--auth-url", self.auth.url.is_some()),
            (
                "--auth-public",
                !self.auth.public.publish_and_subscribe.is_empty(),
            ),
            (
                "--auth-public-publish",
                !self.auth.public.publish.is_empty(),
            ),
            (
                "--auth-public-subscribe",
                !self.auth.public.subscribe.is_empty(),
            ),
            ("--auth-public-own-paths", self.auth.public.own_paths),
            ("--auth-own-paths", self.auth.own_paths),
            ("--rcan-principal", !self.auth.rcan.principals.is_empty()),
        ]
        .into_iter()
        .filter_map(|(flag, set)| set.then_some(flag))
        .collect()
    }

    /// Returns what a session without a token gets in private mode, rooted at `/`.
    fn anonymous(&self) -> Permissions {
        let publish: Prefixes = self
            .auth
            .public
            .publish_and_subscribe
            .iter()
            .chain(&self.auth.public.publish)
            .cloned()
            .collect();
        let subscribe: Prefixes = self
            .auth
            .public
            .publish_and_subscribe
            .iter()
            .chain(&self.auth.public.subscribe)
            .cloned()
            .collect();
        Permissions::new(publish, subscribe)
    }

    /// Reports whether something verifies tokens locally: a key file or a principal.
    fn verifies_tokens(&self) -> bool {
        self.auth.key.is_some() || !self.auth.rcan.principals.is_empty()
    }

    /// Refuses settings that contradict each other or would admit no reader.
    fn validate(&self, access: AccessMode) -> Result<(), Error> {
        let publish = [
            ("--auth-public", &self.auth.public.publish_and_subscribe),
            ("--auth-public-publish", &self.auth.public.publish),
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
        self.checked_mount()?;
        if self.auth.max_token_lifetime.is_zero() {
            return Err(config_error(
                "--max-token-lifetime must be longer than zero; it bounds how long a token stays valid",
            ));
        }
        let chain_flags = [
            ("--rcan-revoked", self.auth.rcan.revoked.is_some()),
            (
                "--rcan-mount",
                self.auth.rcan.mount != moq_ext_access::policy::DEFAULT_MOUNT,
            ),
        ];
        for (flag, set) in chain_flags {
            if set && self.auth.rcan.principals.is_empty() {
                return Err(config_error(format!(
                    "{flag} applies to rcan chains, but no --rcan-principal verifies them"
                )));
            }
        }
        if self.auth.key_pulls && self.auth.key.is_none() {
            return Err(config_error(
                "--auth-key-pulls applies to the JWTs of --auth-key, which is not set",
            ));
        }
        if self.auth.max_session.is_zero() {
            // Every token session would get a GOAWAY on admission and redial at once.
            return Err(config_error(
                "--max-session must be longer than zero; it bounds how long a token session lasts",
            ));
        }
        if !self.verifies_tokens() {
            for (flag, set) in [
                ("--auth-own-paths", self.auth.own_paths),
                (
                    "--allow-unexpiring-tokens",
                    self.auth.allow_unexpiring_tokens,
                ),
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
            || self.auth.url.is_some()
            || !self.anonymous().subscribe.is_empty();
        // A private mode set in code may wait for a custom iroh policy.
        if access == AccessMode::Private && self.access.is_none() && !admits_a_reader {
            let why = if self.auth.public.own_paths {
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

    /// Returns the startup lines that describe the access of the relay at `relay_id`, and the warnings.
    fn describe(
        &self,
        access: AccessMode,
        anonymous: &Permissions,
        relay_id: EndpointId,
    ) -> (Vec<String>, Vec<String>) {
        let verifies_tokens = self.verifies_tokens();
        let mut lines = Vec::new();
        let mut warnings = Vec::new();
        if self
            .auth
            .rcan
            .principals
            .iter()
            .any(|principal| principal.key() == relay_id)
        {
            warnings.push(
                "an --rcan-principal is the relay's own endpoint id, whose secret key sits in the \
                 relay's data directory; use a key kept apart from any node"
                    .to_owned(),
            );
        }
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
                lines.push(
                    "  iroh clients: subscribe everything, publish at their own paths".to_owned(),
                );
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
                let iroh = match (self.auth.public.own_paths, anonymous.is_empty()) {
                    (false, _) => browsers.clone(),
                    (true, true) => "read nothing, publish at their own paths".to_owned(),
                    (true, false) => format!("{browsers}, and publish at their own paths"),
                };
                match &self.auth.url {
                    Some(url) => lines.push(format!(
                        "  browsers: decided by the auth server at {}",
                        without_credentials(url)
                    )),
                    None if browsers == iroh => lines.push(format!(
                        "  without a token: browsers and iroh clients {browsers}"
                    )),
                    None => lines.push(format!("  browsers without a token: {browsers}")),
                }
                if self.auth.url.is_some() || browsers != iroh {
                    lines.push(format!("  iroh clients without a token: {iroh}"));
                }
                if let Some(path) = &self.auth.key {
                    let whom = match self.auth.url {
                        Some(_) => "for iroh clients",
                        None => "for browsers and iroh clients",
                    };
                    lines.push(format!("  JWTs: verified with {}, {whom}", path.display()));
                }
                if !self.auth.rcan.principals.is_empty() {
                    let principals: Vec<String> = self
                        .auth
                        .rcan
                        .principals
                        .iter()
                        .map(|principal| {
                            let root = principal.root().as_str();
                            let root = if root.is_empty() { "/" } else { root };
                            format!("{} at {root}", principal.key().fmt_short())
                        })
                        .collect();
                    lines.push(format!(
                        "  rcan chains: {} principal{} ({}), resources under {}/, iroh clients only",
                        principals.len(),
                        if principals.len() == 1 { "" } else { "s" },
                        principals.join(", "),
                        self.auth.rcan.mount
                    ));
                    if let Some(path) = &self.auth.rcan.revoked {
                        lines.push(format!("  revoked links: listed in {}", path.display()));
                    }
                }
                if verifies_tokens || self.auth.url.is_some() {
                    let own = if self.auth.own_paths {
                        ", and iroh clients also publish at their own paths"
                    } else {
                        ""
                    };
                    lines.push(format!(
                        "  with a token: the token's grant{own}, for at most {}; tokens valid for \
                         at most {}",
                        format_duration(self.auth.max_session),
                        format_duration(self.auth.max_token_lifetime)
                    ));
                }
                if self.auth.url.is_some() && !verifies_tokens {
                    warnings.push(
                        "iroh clients without a public prefix are refused, since --auth-url \
                         decides browsers only; add --auth-key <PATH> or --rcan-principal <KEY> \
                         to admit iroh publishers"
                            .to_owned(),
                    );
                }
                let http = self.http_bind.unwrap_or(self.bind);
                let browsers_admitted = self.auth.url.is_none()
                    && (self.auth.key.is_some() || !anonymous.subscribe.is_empty());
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
        let chains = !self.auth.rcan.principals.is_empty();
        let jwts = self.auth.key.is_some() && self.auth.key_pulls;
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
