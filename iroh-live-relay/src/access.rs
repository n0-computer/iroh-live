//! The relay's access modes, and the access state it decides sessions with.

use std::{
    sync::{Arc, RwLock},
    time::{Duration, SystemTime},
};

use iroh::EndpointId;
use iroh_live_node::{
    BroadcastTicket, DECIDE_TIMEOUT,
    policy::{DynPolicy, PeerRequest, Policy},
};
use moq_auth::{Permissions, serve};
use moq_ext_access::policy::{Revocations, Verify, decide_within};
use moq_net::{Prefix, Prefixes};
use n0_error::e;
use n0_future::task::AbortOnDropHandle;
use tokio::sync::watch;
use tracing::{debug, info};

use crate::{
    Config, Error, OwnPaths,
    iroh_sessions::{ANON, anonymous_policy, relay_policy},
    pull::{Client, PullGuard, Pulls},
    tokens::IrohTokens,
    watched::{KeyFile, RevocationFile},
};

/// Whether a relay admits sessions without a token to everything, or only to its public area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AccessMode {
    /// Every session reads every broadcast, and the relay verifies no tokens.
    ///
    /// Browsers publish under `anon/`, and iroh clients at their own paths.
    /// Only `--auth-open` selects it.
    Open,
    /// Token holders get what their token grants, others the `--auth-public-*` prefixes.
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

/// The access state of a [`Relay`](crate::Relay): its mode, token checks and watched files.
///
/// Each relay builds one from its [`Config`] and its endpoint id, and
/// [`Relay::access`](crate::Relay::access) returns it. It reads the JWT key
/// file and the revocation file once a second, and has the live iroh
/// sessions decided again when either changes. Clones are cheap and share
/// all of it.
#[derive(derive_more::Debug, Clone)]
pub struct Access {
    mode: AccessMode,
    /// How browser sessions are decided.
    pub(crate) browsers: Browsers,
    /// Decides iroh clients unless the relay got another policy.
    default_iroh: Arc<dyn DynPolicy<EndpointId>>,
    /// Decides iroh clients now: the default, or the one [`set_iroh_policy`](Self::set_iroh_policy) set.
    iroh: Arc<RwLock<Arc<dyn DynPolicy<EndpointId>>>>,
    /// Decides which iroh clients may pull without `--open-pulls`: those with an rcan chain that grants it.
    pull_tokens: Option<Arc<dyn DynPolicy<EndpointId>>>,
    /// Whether any session that may read a ticket's path may pull it.
    open_pulls: bool,
    /// The longest a session admitted with a token lasts.
    max_session: Duration,
    /// The longest a token may stay valid from the time it is presented, [`Duration::MAX`] for no bound.
    pub(crate) max_token_lifetime: Duration,
    key_file: Option<KeyFile>,
    revoked: Option<RevocationFile>,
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

/// How the relay decides browser sessions.
#[derive(Debug, Clone)]
pub(crate) enum Browsers {
    /// Every session gets [`browser_grant`](crate::iroh_sessions::browser_grant).
    Open,
    /// moq-auth's reference policy decides, with the relay's keys and public prefixes.
    Reference(Box<serve::Policy>),
    /// The `--auth-url` server decides, inside moq-relay.
    AuthServer,
}

impl Access {
    /// Returns the access mode.
    #[must_use]
    pub fn mode(&self) -> AccessMode {
        self.mode
    }

    /// Returns the relay's default policy for iroh clients.
    ///
    /// A client with a token gets what the token grants, and one without a
    /// token gets the public prefixes on a private relay. On an open relay
    /// it is [`relay_policy`].
    #[must_use]
    pub fn default_iroh_policy(&self) -> Arc<dyn DynPolicy<EndpointId>> {
        self.default_iroh.clone()
    }

    /// Replaces the policy that decides iroh client sessions, and decides the live sessions again.
    ///
    /// The relay starts with the [`default_iroh_policy`](Self::default_iroh_policy).
    /// Compose the new policy from it to keep the relay's token checks. The
    /// relay's tokens still decide pulls.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidConfig`] on an open relay, which serves
    /// browsers every broadcast whatever the policy.
    pub fn set_iroh_policy(&self, policy: impl Policy<EndpointId>) -> Result<(), Error> {
        if self.mode == AccessMode::Open {
            return Err(config_error(
                "a custom iroh policy needs a private relay, since an open one serves browsers \
                 every broadcast; replace --auth-open with a private setting, such as a public prefix",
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
    /// Fails if the settings are missing, contradict each other or would
    /// admit no reader, or a file cannot be read.
    pub(crate) fn load(config: &Config, relay_id: EndpointId) -> Result<Self, Error> {
        config.validate()?;
        // Its secret key sits in the relay's data directory, so whoever reads
        // that, from a backup or a shared volume, could mint any chain.
        if config
            .auth
            .rcan
            .principals
            .iter()
            .any(|principal| *principal.key() == relay_id)
        {
            return Err(config_error(
                "an --rcan-principal is the relay's own endpoint id, whose secret key sits in the \
                 relay's data directory; use a key kept apart from any node",
            ));
        }
        let mode = config.mode();
        let key_file = config.auth.key.as_deref().map(KeyFile::load).transpose()?;
        let revoked = config
            .auth
            .rcan
            .revoked
            .as_deref()
            .map(RevocationFile::load)
            .transpose()?;
        // A private relay verifies every token, so one it has no key or
        // principal for is refused, never taken for no token at all.
        let tokens = (mode == AccessMode::Private).then(|| {
            let revoked = revoked
                .clone()
                .map(|file| Arc::new(file) as Arc<dyn Revocations>);
            IrohTokens::new(key_file.clone(), revoked, config)
        });
        let anonymous = config.anonymous();
        let browsers = match (config.auth.url.is_some(), mode) {
            (true, _) => Browsers::AuthServer,
            (false, AccessMode::Open) => Browsers::Open,
            (false, AccessMode::Private) => {
                // No keys: the policy refuses a well-formed JWT as `NoKeys`,
                // and the relay verifies it with its own key file, which
                // iroh clients use too.
                let mut reference = serve::Policy::default();
                reference.public = anonymous.clone();
                Browsers::Reference(Box::new(reference))
            }
        };
        let anonymous_iroh = match mode {
            AccessMode::Open => Arc::new(relay_policy()),
            AccessMode::Private => {
                anonymous_policy(&anonymous, config.auth.own_paths == OwnPaths::Everyone)
            }
        };
        let default_iroh: Arc<dyn DynPolicy<EndpointId>> = match &tokens {
            Some(tokens) => Arc::new(Verify::new(tokens.clone()).with_fallback(anonymous_iroh)),
            None => anonymous_iroh,
        };
        // No fallback: a pull needs a chain, since a JWT never pulls.
        let pull_tokens = tokens
            .filter(|_| !config.auth.rcan.principals.is_empty())
            .map(|tokens| {
                Arc::new(Verify::new(tokens.for_pulls())) as Arc<dyn DynPolicy<EndpointId>>
            });
        let (summary, warnings) = config.describe(mode, &anonymous);
        Ok(Self {
            mode,
            browsers,
            iroh: Arc::new(RwLock::new(default_iroh.clone())),
            default_iroh,
            pull_tokens,
            open_pulls: config.open_pulls,
            max_session: config.auth.max_session,
            max_token_lifetime: config.auth.max_token_lifetime,
            key_file,
            revoked,
            summary,
            warnings,
            changes: Arc::new(watch::Sender::new(0)),
            file_check: None,
        })
    }

    /// Reads the key file and the revocation file once a second, and counts their changes.
    ///
    /// Must run within a tokio runtime.
    pub(crate) fn check_files(&mut self) {
        if self.key_file.is_none() && self.revoked.is_none() {
            return;
        }
        let (keys, revoked, changes) = (
            self.key_file.clone(),
            self.revoked.clone(),
            self.changes.clone(),
        );
        let task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(FILE_CHECK);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                // `|`, not `||`: both files are read on every tick.
                let changed = keys.as_ref().is_some_and(KeyFile::refresh)
                    | revoked.as_ref().is_some_and(RevocationFile::refresh);
                if changed {
                    changes.send_modify(|count| *count += 1);
                }
            }
        });
        self.file_check = Some(Arc::new(AbortOnDropHandle::new(task)));
    }

    /// Returns the JWT key file, if the relay verifies JWTs.
    pub(crate) fn key_file(&self) -> Option<&KeyFile> {
        self.key_file.as_ref()
    }

    /// Returns a receiver that sees a new value whenever the live sessions should be decided again.
    pub(crate) fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// Returns the policy that decides iroh client sessions now.
    pub(crate) fn iroh_policy(&self) -> Arc<dyn DynPolicy<EndpointId>> {
        self.iroh.read().expect("poisoned").clone()
    }

    /// Returns when a session admitted with a token now reaches `--max-session`.
    ///
    /// A bound past the clock's range is no bound, `None`.
    pub(crate) fn session_bound(&self) -> Option<SystemTime> {
        SystemTime::now().checked_add(self.max_session)
    }

    /// Returns when a session first admitted at `start` ends on a token that `expires`, and whether `--max-session` ends it first.
    pub(crate) fn session_end(
        &self,
        expires: Option<SystemTime>,
        start: SystemTime,
    ) -> (Option<SystemTime>, bool) {
        session_end(expires, start.checked_add(self.max_session))
    }

    /// Starts the pull of `ticket` for a session that named it as `name`, if the session may pull.
    ///
    /// A session pulls only if it reads the ticket's path. With
    /// `--open-pulls` that is enough. Without, the relay's pull policy must
    /// also accept `request` at the ticket's path, which takes an rcan chain.
    /// So a session policy that narrows what a chain reads also keeps it
    /// from pulling. A browser has no request to pass, since a JWT never
    /// pulls. Returns `None` for a session that reads the path but may not
    /// pull: it reads what the publisher pushed there.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::PullDenied`] for a session that may not read the
    /// path, and as [`Pulls::start`] does.
    pub(crate) async fn start_pull(
        &self,
        pulls: &Pulls,
        client: Client,
        name: &str,
        ticket: &BroadcastTicket,
        reads_ticket: bool,
        request: Option<&PeerRequest>,
    ) -> Result<Option<PullGuard>, Error> {
        if !reads_ticket {
            return Err(e!(Error::PullDenied {
                path: ticket.path().clone()
            }));
        }
        let may_pull = if self.open_pulls {
            true
        } else if let (Some(policy), Some(request)) = (&self.pull_tokens, request) {
            decide_within(&**policy, request, DECIDE_TIMEOUT)
                .await
                .is_ok_and(|auth| auth.grant.allows_subscribe(ticket.path().as_str()))
        } else {
            false
        };
        if !may_pull {
            debug!(path = %ticket.path(), "serving the ticket's path without a pull");
            return Ok(None);
        }
        pulls.start(client, name, ticket).map(Some)
    }
}

impl Config {
    /// Returns the access mode the settings select: open with `--auth-open`, private without.
    ///
    /// [`validate`](Self::validate) refuses settings that select neither.
    fn mode(&self) -> AccessMode {
        if self.auth.open {
            AccessMode::Open
        } else {
            AccessMode::Private
        }
    }

    /// Reports whether any setting of a private relay is set.
    fn has_private_setting(&self) -> bool {
        let auth = &self.auth;
        auth.key.is_some()
            || auth.url.is_some()
            || auth.own_paths != OwnPaths::None
            || !auth.public.publish.is_empty()
            || !auth.public.subscribe.is_empty()
            || !auth.rcan.principals.is_empty()
    }

    /// Returns what a session without a token gets in private mode, rooted at `/`.
    fn anonymous(&self) -> Permissions {
        let public = &self.auth.public;
        Permissions::new(
            public.publish.iter().cloned().collect::<Prefixes>(),
            public.subscribe.iter().cloned().collect::<Prefixes>(),
        )
    }

    /// Reports whether something verifies tokens locally: a key file or a principal.
    fn verifies_tokens(&self) -> bool {
        self.auth.key.is_some() || !self.auth.rcan.principals.is_empty()
    }

    /// Checks the settings as [`Relay::bind`](crate::Relay::bind) does, without reading any file.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidConfig`] for access settings that are
    /// missing, contradict each other or would admit no reader, and for
    /// listener or TLS settings that contradict each other.
    pub fn validate(&self) -> Result<(), Error> {
        if self.tls_cert.is_some() != self.tls_key.is_some() {
            return Err(config_error("--tls-cert and --tls-key go together"));
        }
        if self.https_bind.is_some() && self.tls_cert.is_none() {
            return Err(config_error("--https-bind needs --tls-cert and --tls-key"));
        }
        // moq-relay reports a verified client certificate to whoever decides,
        // and only an auth server reads it: `admit` would let a client in
        // without one, as though the CA were not there.
        let moq = &self.moq;
        let client_ca = !(moq.listen.tls.root.is_empty()
            && moq.web.https.root.is_empty()
            && moq.cluster.listen.root.is_empty());
        if client_ca && self.auth.url.is_none() {
            return Err(config_error(
                "moq.listen.tls.root, moq.web.https.root and moq.cluster.listen.root verify \
                 client certificates, which only an --auth-url server weighs; remove them, or \
                 decide sessions with --auth-url",
            ));
        }
        let auth = &self.auth;
        match (auth.open, self.has_private_setting()) {
            (false, false) => {
                return Err(config_error(
                    "no access setting, so nobody could read from this relay; pass --auth-key \
                     <PATH> or --rcan-principal <KEY> for token holders, --auth-public-subscribe \
                     <PREFIX> for everyone under a prefix, or --auth-open to let anyone who \
                     reaches the relay read every broadcast",
                ));
            }
            (true, true) => {
                return Err(config_error(
                    "--auth-open contradicts the other --auth-* and --rcan-* settings, which make \
                     the relay private; pass one or the other",
                ));
            }
            _ => {}
        }
        if auth.url.is_some()
            && !(auth.public.publish.is_empty() && auth.public.subscribe.is_empty())
        {
            return Err(config_error(
                "--auth-url conflicts with the --auth-public-* prefixes, as in moq-relay; pass one \
                 or the other",
            ));
        }
        for (flag, prefixes) in [
            ("--auth-public-publish", &auth.public.publish),
            ("--auth-public-subscribe", &auth.public.subscribe),
        ] {
            // A trailing comma or an empty variable in a list adds `""`, which
            // covers every path: refused unless it stands alone.
            if prefixes.len() > 1 && prefixes.iter().any(Prefix::is_empty) {
                return Err(config_error(format!(
                    "{flag} has an empty prefix next to others; an empty prefix covers every \
                     path, so pass it alone as {flag} '' if that is meant"
                )));
            }
        }
        if let Some(prefix) = auth
            .public
            .publish
            .iter()
            .find(|prefix| reaches_owned(prefix))
        {
            return Err(config_error(format!(
                "--auth-public-publish {prefix:?} lets sessions without a token publish at \
                 live/<id>/... or rooms/<id>/..., where viewers cannot tell them from the real \
                 publisher; use a prefix outside live/ and rooms/, such as demo"
            )));
        }
        if auth.max_token_lifetime.is_zero() {
            return Err(config_error(
                "--max-token-lifetime must be longer than zero; it bounds how long a token stays valid",
            ));
        }
        if auth.max_session < Duration::from_secs(1) {
            // Every token session would get a GOAWAY on admission and redial at once.
            return Err(config_error(
                "--max-session must be at least a second; it bounds how long a token session lasts",
            ));
        }
        // Two roots for one key would leave the flag order to decide a chain.
        for (index, principal) in auth.rcan.principals.iter().enumerate() {
            if auth.rcan.principals[..index]
                .iter()
                .any(|earlier| earlier.key() == principal.key())
            {
                return Err(config_error(format!(
                    "--rcan-principal {} is listed more than once; give each key one root, \
                     or use a key per root",
                    principal.key()
                )));
            }
        }
        if auth.rcan.revoked.is_some() && auth.rcan.principals.is_empty() {
            return Err(config_error(
                "--rcan-revoked applies to rcan chains, but no --rcan-principal verifies them",
            ));
        }
        if auth.own_paths == OwnPaths::Tokens && !self.verifies_tokens() {
            return Err(config_error(
                "--auth-own-paths tokens applies to the tokens the relay verifies, but nothing \
                 verifies them; add --auth-key <PATH> or --rcan-principal <KEY>",
            ));
        }
        let admits_a_reader =
            self.verifies_tokens() || auth.url.is_some() || !auth.public.subscribe.is_empty();
        if self.mode() == AccessMode::Private && !admits_a_reader {
            return Err(config_error(
                "this relay would refuse every reader; add --auth-key <PATH>, \
                 --rcan-principal <KEY> or --auth-public-subscribe <PREFIX>",
            ));
        }
        Ok(())
    }

    /// Returns the startup lines that describe the access, and the warnings.
    fn describe(&self, mode: AccessMode, anonymous: &Permissions) -> (Vec<String>, Vec<String>) {
        let auth = &self.auth;
        let mut lines = Vec::new();
        let mut warnings = Vec::new();
        if mode == AccessMode::Open {
            lines.push(format!(
                "access: open; every session reads everything, browsers publish under {ANON}/ \
                 and iroh clients at their own paths"
            ));
            warnings.push(
                "access is open: anyone who reaches the relay reads every broadcast on it; replace \
                 --auth-open with --auth-key <PATH> or --rcan-principal <KEY> to restrict it"
                    .to_owned(),
            );
        } else {
            lines.push("access: private".to_owned());
            let mut anonymous = if anonymous.is_empty() {
                "refused".to_owned()
            } else {
                format!(
                    "subscribe {}, publish {}",
                    list(&auth.public.subscribe),
                    list(&auth.public.publish)
                )
            };
            if auth.own_paths == OwnPaths::Everyone {
                anonymous.push_str(", and iroh clients publish at their own paths");
            }
            match &auth.url {
                Some(url) => lines.push(format!(
                    "  without a token: browsers as {} decides, iroh clients {anonymous}",
                    without_credentials(url)
                )),
                None => lines.push(format!("  without a token: {anonymous}")),
            }
            let mut verifiers = Vec::new();
            if let Some(path) = &auth.key {
                verifiers.push(format!("JWTs checked with {}", path.display()));
            }
            if !auth.rcan.principals.is_empty() {
                // In full: a short form of two keys may read the same.
                let principals: Vec<String> = auth
                    .rcan
                    .principals
                    .iter()
                    .map(ToString::to_string)
                    .collect();
                verifiers.push(format!("rcan chains from {}", principals.join(", ")));
            }
            if !verifiers.is_empty() {
                let lifetime = match auth.max_token_lifetime {
                    Duration::MAX => "any lifetime".to_owned(),
                    max => format!("a lifetime of at most {}", format_duration(max)),
                };
                lines.push(format!(
                    "  tokens: {}; {lifetime}, sessions of at most {}",
                    verifiers.join(", "),
                    format_duration(auth.max_session)
                ));
                match auth.own_paths {
                    OwnPaths::None => {}
                    OwnPaths::Tokens => lines.push(
                        "  own paths: for chains from a principal without a root, and for JWTs \
                         that publish somewhere and may grant every path"
                            .to_owned(),
                    ),
                    OwnPaths::Everyone => {
                        lines.push("  own paths: for every token, and without one".to_owned())
                    }
                }
            }
            if let Some(prefix) = auth
                .public
                .subscribe
                .iter()
                .find(|prefix| prefix.is_empty())
            {
                warnings.push(format!(
                    "--auth-public-subscribe {prefix:?} lets sessions without a token read every \
                     broadcast on this private relay; name the prefixes they may read instead"
                ));
            } else if let Some(prefix) = auth
                .public
                .subscribe
                .iter()
                .find(|prefix| reaches_owned(prefix))
            {
                warnings.push(format!(
                    "--auth-public-subscribe {prefix:?} lets sessions without a token read iroh \
                     publishers' broadcasts under live/ or rooms/"
                ));
            }
            if auth.url.is_some() && !self.verifies_tokens() {
                warnings.push(
                    "--auth-url decides browsers only, so iroh clients without a public prefix \
                     are refused; add --auth-key <PATH> or --rcan-principal <KEY> to admit them"
                        .to_owned(),
                );
            }
            // With a certificate the viewer is on HTTPS, and plain HTTP only on request.
            let http = match self.tls_cert {
                Some(_) => self.http_bind,
                None => Some(self.http_bind.unwrap_or(self.bind)),
            };
            let browsers_admitted =
                auth.url.is_none() && (auth.key.is_some() || !auth.public.subscribe.is_empty());
            if let Some(http) = http.filter(|http| browsers_admitted && !http.ip().is_loopback()) {
                warnings.push(match self.tls_cert {
                    // Browsers pin only certificates valid for two weeks at most.
                    Some(_) => format!(
                        "the web viewer on {http} is plain HTTP, and its page cannot pin the \
                         --tls-cert certificate, so it cannot connect; send browsers to the \
                         https:// viewer, and leave out --http-bind unless something else needs it"
                    ),
                    None => format!(
                        "the web viewer on {http} is plain HTTP, and so is the certificate pin it \
                         loads: a browser's token is only as safe as the network; pass \
                         --tls-cert and --tls-key, put a TLS proxy in front, or use a trusted \
                         network"
                    ),
                });
            }
        }
        warnings.extend(self.moq_warnings(mode));
        let pulls = if self.open_pulls {
            "any session that may read the ticket's path"
        } else if !auth.rcan.principals.is_empty() {
            "rcan chains that grant read and use on the ticket's path"
        } else {
            "none; see --open-pulls"
        };
        lines.push(format!("  pulls: {pulls}"));
        if !self.cluster.peers.is_empty() {
            let peers: Vec<_> = self.cluster.peers.iter().map(ToString::to_string).collect();
            lines.push(format!("  cluster peers over iroh: {}", peers.join(", ")));
            warnings.push(
                "the --cluster-peer relays read every broadcast on this relay, and publish at \
                 any path, whatever the access settings; list only relays you trust as much as \
                 this one"
                    .to_owned(),
            );
        }
        let anonymous_pulls =
            mode == AccessMode::Open || auth.public.subscribe.iter().any(reaches_owned);
        if self.open_pulls && anonymous_pulls {
            warnings.push(
                "--open-pulls: sessions without a token may make the relay dial any iroh endpoint"
                    .to_owned(),
            );
        }
        (lines, warnings)
    }
}

impl Config {
    /// Returns the warnings about the `[moq]` settings that reach past the access settings.
    fn moq_warnings(&self, mode: AccessMode) -> Vec<String> {
        let moq = &self.moq;
        let mut warnings = Vec::new();
        // A dialed peer is offered the whole origin, as moq-relay clusters do.
        if !moq.cluster.connect.is_empty() || moq.cluster.api.url.is_some() {
            warnings.push(
                "the cluster peers in [moq.cluster] read every broadcast on this relay, and \
                 publish at any path, past its access settings; list only relays you trust as \
                 much as this one"
                    .to_owned(),
            );
        }
        if !moq.connect.tls.fingerprint.is_empty() {
            warnings.push(
                "moq.connect.tls.fingerprint trusts the cluster peers by their certificate's \
                 hash instead of a CA, so a peer's renewed certificate fails until the list \
                 names it too"
                    .to_owned(),
            );
        }
        if moq.stats.enabled {
            let stats = moq.stats.prefix.trim_matches('/');
            let public = match mode {
                AccessMode::Open => Some("every session of this open relay".to_owned()),
                AccessMode::Private => self
                    .auth
                    .public
                    .subscribe
                    .iter()
                    .find(|prefix| prefix.overlaps(stats))
                    .map(|prefix| format!("--auth-public-subscribe {prefix:?}")),
            };
            if let Some(public) = public {
                warnings.push(format!(
                    "[moq.stats] publishes every session's path under {stats}/, which {public} \
                     reads; move moq.stats.prefix out of the public area"
                ));
            }
        }
        if let Some(internal) = moq.internal.listen.filter(|addr| !addr.ip().is_loopback()) {
            warnings.push(format!(
                "moq-relay's internal listener on {internal} asks for no credential: it lists \
                 every session with its address and path, and POST /sessions/revalidate has the \
                 relay decide its sessions again; bind it to loopback, or keep it behind a \
                 firewall"
            ));
        }
        warnings
    }
}

/// Returns `url` without its user name, password, query and fragment, for the startup line.
///
/// moq-relay sends the auth server's secret as the password of `--auth-url`,
/// a service may take one in the query or the fragment, and the startup line
/// goes to stdout and the log.
fn without_credentials(url: &url::Url) -> url::Url {
    let mut url = url.clone();
    // Fails only for a URL that cannot hold credentials, which then has none.
    url.set_password(None).ok();
    url.set_username("").ok();
    url.set_query(None);
    url.set_fragment(None);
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

/// Returns when a session whose authorization `expires` ends under `bound`, and whether the bound ends it first.
///
/// `None` is no expiry, and no bound.
pub(crate) fn session_end(
    expires: Option<SystemTime>,
    bound: Option<SystemTime>,
) -> (Option<SystemTime>, bool) {
    match bound {
        Some(bound) if expires.is_none_or(|expires| bound < expires) => (Some(bound), true),
        _ => (expires, false),
    }
}

/// Returns `prefixes` for the startup line: quoted, `""` for every path, or `none`.
fn list(prefixes: &[Prefix]) -> String {
    if prefixes.is_empty() {
        return "none".to_owned();
    }
    prefixes
        .iter()
        .map(|prefix| format!("{:?}", prefix.as_str()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Returns an [`Error::InvalidConfig`] with `message`.
fn config_error(message: impl Into<String>) -> Error {
    e!(Error::InvalidConfig {
        message: message.into(),
    })
}

#[cfg(test)]
mod tests;
