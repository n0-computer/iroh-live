//! The relay's access modes, and the access state it decides sessions with.

use std::{
    sync::{Arc, RwLock, atomic::AtomicBool},
    time::{Duration, SystemTime},
};

use iroh::EndpointId;
use iroh_live_node::{
    Grant, PeerAreas,
    policy::{DynPolicy, Policy},
};
use moq_ext_access::policy::Verify;
use moq_net::{Prefix, Prefixes};
use n0_error::e;
use n0_future::task::AbortOnDropHandle;
use tokio::sync::watch;
use tracing::info;

use crate::{
    Config, Error, OwnPathsFor,
    admission::{ANON, Anonymous, identified_policy},
    tokens::IrohTokens,
    watched::KeyFile,
};

/// Whether a relay admits sessions without a token to everything, or only to its public area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AccessMode {
    /// Every session reads every broadcast, and the relay verifies no tokens.
    ///
    /// Unidentified clients publish under `anon/`, identified clients at their
    /// spots in `live`. Selected by `--auth-open`.
    Open,
    /// Token holders get what their token grants, others the `--auth-public-*` prefixes.
    Private,
}

/// How often the relay checks its JWT key file for changes.
const FILE_CHECK: Duration = Duration::from_secs(1);

/// The access state of a [`Relay`](crate::Relay): its mode, token checks and watched files.
///
/// Returned by [`Relay::access`](crate::Relay::access). A change of the JWT
/// key file rechecks the live iroh sessions. Clones share the state.
#[derive(derive_more::Debug, Clone)]
pub struct Access {
    mode: AccessMode,
    /// The relay's peer areas, from [`AuthConfig::peer_areas`](crate::AuthConfig::peer_areas).
    areas: PeerAreas,
    /// What a session without a credential gets.
    pub(crate) anonymous: Anonymous,
    /// Decides iroh clients unless the relay got another policy.
    default_iroh: Arc<dyn DynPolicy<EndpointId>>,
    /// Decides iroh clients now, as set by [`set_iroh_policy`](Self::set_iroh_policy).
    iroh: Arc<RwLock<Arc<dyn DynPolicy<EndpointId>>>>,
    /// Decides which iroh clients may pull without `--auth-open-pulls`.
    pub(crate) pull_tokens: Option<Arc<dyn DynPolicy<EndpointId>>>,
    /// Whether any session that may read a ticket's path may pull it.
    pub(crate) open_pulls: bool,
    /// The longest a session admitted with a token lasts.
    max_session: Duration,
    /// The longest a token may stay valid once presented, [`Duration::MAX`] for no bound.
    pub(crate) max_token_lifetime: Duration,
    key_file: Option<KeyFile>,
    /// The startup line that names the access mode.
    summary: String,
    /// What the operator should know about the access at startup.
    warnings: Vec<String>,
    /// Counts the changes that recheck the live sessions.
    changes: Arc<watch::Sender<u64>>,
    /// Set once a grant above a peer area has warned.
    pub(crate) warned_grant_above_area: Arc<AtomicBool>,
    /// Reads the files once a second while any clone lives.
    #[debug(skip)]
    file_check: Option<Arc<AbortOnDropHandle<()>>>,
}

impl Access {
    /// Returns the access mode.
    #[must_use]
    pub fn mode(&self) -> AccessMode {
        self.mode
    }

    /// Returns the relay's peer areas.
    pub(crate) fn areas(&self) -> &PeerAreas {
        &self.areas
    }

    /// Returns the relay's default policy for iroh clients.
    ///
    /// A token gets what it grants, no token the public prefixes. On an open
    /// relay every client reads everything and publishes at its spots in the
    /// peer areas without groups, such as `live/<id>`.
    #[must_use]
    pub fn default_iroh_policy(&self) -> Arc<dyn DynPolicy<EndpointId>> {
        self.default_iroh.clone()
    }

    /// Replaces the iroh client policy and rechecks the live sessions.
    ///
    /// Build on [`default_iroh_policy`](Self::default_iroh_policy) to keep the
    /// token checks. Pulls are still decided by the relay's tokens.
    ///
    /// A client publishes in a room only where the decided grant names the
    /// room, so a policy that builds a grant from the dialed path lets a
    /// client publish in every room it dials.
    /// [`JwtVerifier`](moq_ext_access::policy::JwtVerifier) grants what a
    /// token names, whatever path the client dialed.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::AccessConfig`] on an open relay, where a policy
    /// would not restrict unidentified clients.
    pub fn set_iroh_policy(&self, policy: impl Policy<EndpointId>) -> Result<(), Error> {
        if self.mode == AccessMode::Open {
            return Err(config_error(
                "a custom iroh policy needs a private relay, since an open one serves unidentified \
                 clients every broadcast; replace --auth-open with a private setting, such as a public prefix",
            ));
        }
        info!("the relay decides iroh clients with a custom policy");
        *self.iroh.write().expect("poisoned") = Arc::new(policy);
        self.reauthorize_all();
        Ok(())
    }

    /// Rechecks every live iroh session with the current policy.
    ///
    /// Call it when state the policy reads changes. Refused sessions close,
    /// and sessions whose grant changed are asked to reconnect.
    pub fn reauthorize_all(&self) {
        self.changes.send_modify(|count| *count += 1);
    }

    /// Returns the startup line that names the access mode.
    #[must_use]
    pub fn summary(&self) -> &str {
        &self.summary
    }

    /// Returns the access warnings for the operator.
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Checks `config`, reads its files, and builds the access state of the relay at `relay_id`.
    ///
    /// Call [`check_files`](Self::check_files) to watch the files for changes.
    ///
    /// # Errors
    ///
    /// Fails if the settings are missing, contradict each other or would
    /// admit no reader, or a file cannot be read.
    pub(crate) fn load(config: &Config, relay_id: EndpointId) -> Result<Self, Error> {
        config.validate()?;
        // Its secret key sits in the data directory, so a backup could mint
        // any chain.
        if config.auth.rcan_principals.contains(&relay_id) {
            return Err(config_error(
                "an --rcan-principal is the relay's own endpoint id, whose secret key sits in the \
                 relay's data directory; use a key kept apart from any node",
            ));
        }
        let mode = config.mode();
        let areas = config.auth.peer_areas()?;
        let key_file = config.auth.key.as_deref().map(KeyFile::load).transpose()?;
        // A token without a matching key or principal is refused, never
        // taken for no token.
        let tokens = (mode == AccessMode::Private)
            .then(|| IrohTokens::new(key_file.clone(), config, &areas));
        let anonymous = Anonymous::new(
            mode == AccessMode::Open,
            config.anonymous(),
            config.auth.own_paths == OwnPathsFor::Everyone,
            areas.clone(),
        );
        let default_iroh = identified_policy(anonymous.clone(), tokens.clone());
        // No fallback: a pull needs a chain, since a JWT never pulls.
        let pull_tokens = tokens
            .filter(|_| !config.auth.rcan_principals.is_empty())
            .map(|tokens| {
                Arc::new(Verify::new(tokens.for_pulls())) as Arc<dyn DynPolicy<EndpointId>>
            });
        let (summary, warnings) = config.describe(mode, &areas);
        Ok(Self {
            mode,
            areas,
            anonymous,
            iroh: Arc::new(RwLock::new(default_iroh.clone())),
            default_iroh,
            pull_tokens,
            open_pulls: config.auth.open_pulls,
            max_session: config.auth.max_session,
            max_token_lifetime: config.auth.max_token_lifetime,
            key_file,
            summary,
            warnings,
            changes: Arc::new(watch::Sender::new(0)),
            warned_grant_above_area: Arc::default(),
            file_check: None,
        })
    }

    /// Reads the key file once a second, and counts its changes.
    ///
    /// Must run within a tokio runtime.
    pub(crate) fn check_files(&mut self) {
        let Some(keys) = self.key_file.clone() else {
            return;
        };
        let changes = self.changes.clone();
        let task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(FILE_CHECK);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                let refresh = keys.clone();
                // Reading the file blocks, so it runs off the runtime's workers.
                let changed = tokio::task::spawn_blocking(move || refresh.refresh())
                    .await
                    .unwrap_or(false);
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

    /// Returns a receiver that changes whenever the live sessions should be rechecked.
    pub(crate) fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// Returns the policy that decides iroh client sessions now.
    pub(crate) fn iroh_policy(&self) -> Arc<dyn DynPolicy<EndpointId>> {
        self.iroh.read().expect("poisoned").clone()
    }

    /// Returns when a session admitted at `start` with a token expiring at `expires` ends.
    ///
    /// The flag is whether `--max-session` ends it first. `None` is no
    /// expiry, as is a bound past the clock's range.
    pub(crate) fn session_end(
        &self,
        expires: Option<SystemTime>,
        start: SystemTime,
    ) -> (Option<SystemTime>, bool) {
        match start.checked_add(self.max_session) {
            Some(bound) if expires.is_none_or(|expires| bound < expires) => (Some(bound), true),
            _ => (expires, false),
        }
    }
}

impl Config {
    /// Returns the access mode the settings select: open with `--auth-open`, private without.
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
            || auth.own_paths != OwnPathsFor::None
            || !auth.public_publish.is_empty()
            || !auth.public_subscribe.is_empty()
            || !auth.rcan_principals.is_empty()
    }

    /// Returns what a session without a token gets in private mode, rooted at `/`.
    fn anonymous(&self) -> Grant {
        let auth = &self.auth;
        Grant {
            subscribe: auth.public_subscribe.iter().cloned().collect(),
            publish: auth.public_publish.iter().cloned().collect(),
            expires: None,
        }
    }

    /// Reports whether something verifies tokens locally: a key file or a principal.
    fn verifies_tokens(&self) -> bool {
        self.auth.key.is_some() || !self.auth.rcan_principals.is_empty()
    }

    /// Checks the access settings without reading any file.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::AccessConfig`] for settings that are missing,
    /// contradict each other or would admit no reader.
    pub fn validate(&self) -> Result<(), Error> {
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
        for (flag, prefixes) in [
            ("--auth-public-publish", &auth.public_publish),
            ("--auth-public-subscribe", &auth.public_subscribe),
        ] {
            // A stray comma adds `""`, which covers every path: refused
            // unless it stands alone.
            if prefixes.len() > 1 && prefixes.iter().any(Prefix::is_empty) {
                return Err(config_error(format!(
                    "{flag} has an empty prefix next to others; an empty prefix covers every \
                     path, so pass it alone as {flag} '' if that is meant"
                )));
            }
        }
        let areas = auth.peer_areas()?;
        // A session without a token has no spot, so a public prefix keeps
        // nothing in a peer area, and one above a peer area is refused.
        let outside = |prefix: &Prefix| {
            areas
                .cut_publish(None, &Prefixes::from(prefix.clone()))
                .is_ok_and(|kept| kept.matches(prefix.as_str()))
        };
        if let Some(prefix) = auth.public_publish.iter().find(|prefix| !outside(prefix)) {
            return Err(config_error(format!(
                "--auth-public-publish {prefix:?} lets sessions without a token publish in or \
                 above a peer area, {}, where only iroh publishers publish, at their spots, and \
                 viewers cannot tell them from the real publisher; use a prefix outside them, \
                 such as demo",
                declarations(&areas),
            )));
        }
        // On an open relay unidentified clients publish under `anon`.
        let anon: Prefix = ANON.parse().expect("a valid prefix");
        if self.mode() == AccessMode::Open && !outside(&anon) {
            return Err(config_error(format!(
                "--peer-area must lie outside {ANON}/, where unidentified clients publish on an \
                 open relay; a peer area there would leave them nothing to publish or refuse them"
            )));
        }
        if auth.max_token_lifetime.is_zero() {
            return Err(config_error(
                "--max-token-lifetime must be longer than zero; it bounds how long a token stays valid",
            ));
        }
        if auth.max_session < Duration::from_secs(1) {
            // Otherwise every token session would get a GOAWAY on admission.
            return Err(config_error(
                "--max-session must be at least a second; it bounds how long a token session lasts",
            ));
        }
        let admits_a_reader = self.verifies_tokens() || !auth.public_subscribe.is_empty();
        if self.mode() == AccessMode::Private && !admits_a_reader {
            return Err(config_error(
                "this relay would refuse every reader; add --auth-key <PATH>, \
                 --rcan-principal <KEY> or --auth-public-subscribe <PREFIX>",
            ));
        }
        Ok(())
    }

    /// Returns the startup line that names the access mode, and the warnings.
    fn describe(&self, mode: AccessMode, areas: &PeerAreas) -> (String, Vec<String>) {
        let auth = &self.auth;
        let summary;
        let mut warnings = Vec::new();
        if mode == AccessMode::Open {
            summary = format!(
                "access: open; every session reads everything, unidentified clients publish \
                 under {ANON}/ and identified (iroh) clients at their spots in the peer areas \
                 without groups, such as live/<id>/"
            );
            warnings.push(
                "access is open: anyone who reaches the relay reads every broadcast on it; replace \
                 --auth-open with --auth-key <PATH> or --rcan-principal <KEY> to restrict it"
                    .to_owned(),
            );
        } else {
            summary = format!(
                "access: private; without a token, subscribe: {}; publish: {}",
                list(&auth.public_subscribe),
                list(&auth.public_publish)
            );
            if let Some(prefix) = auth
                .public_subscribe
                .iter()
                .find(|prefix| prefix.is_empty())
            {
                warnings.push(format!(
                    "--auth-public-subscribe {prefix:?} lets sessions without a token read every \
                     broadcast on this private relay; name the prefixes they may read instead"
                ));
            } else if let Some(prefix) = auth
                .public_subscribe
                .iter()
                .find(|prefix| in_a_peer_area(areas, prefix))
            {
                warnings.push(format!(
                    "--auth-public-subscribe {prefix:?} lets sessions without a token read iroh \
                     publishers' broadcasts in {}",
                    declarations(areas),
                ));
            }
            let http = self.http_bind.unwrap_or(self.bind);
            // Browsers still load the page and the pin over this listener.
            let unidentified_admitted = auth.key.is_some() || !auth.public_subscribe.is_empty();
            if unidentified_admitted && !http.ip().is_loopback() {
                warnings.push(format!(
                    "the web viewer on {http} is plain HTTP, and so is the certificate pin it \
                     loads: a browser's token is only as safe as the network; put a TLS proxy in \
                     front, or use a trusted network"
                ));
            }
        }
        let anonymous_pulls = mode == AccessMode::Open
            || auth
                .public_subscribe
                .iter()
                .any(|prefix| in_a_peer_area(areas, prefix));
        if auth.open_pulls && anonymous_pulls {
            warnings.push(
                "--auth-open-pulls: sessions without a token may make the relay dial any iroh endpoint"
                    .to_owned(),
            );
        }
        (summary, warnings)
    }
}

/// Reports whether `prefix` lies in or above a peer area of `areas`.
fn in_a_peer_area(areas: &PeerAreas, prefix: &Prefix) -> bool {
    areas
        .iter()
        .any(|area| area.prefix().overlaps(prefix.as_str()))
}

/// Returns the patterns of `areas` for a message, as in `live/{peer} or rooms/{group}/{peer}`.
fn declarations(areas: &PeerAreas) -> String {
    areas
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" or ")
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

/// Returns an [`Error::AccessConfig`] with `message`.
fn config_error(message: impl Into<String>) -> Error {
    e!(Error::AccessConfig {
        message: message.into(),
    })
}

#[cfg(test)]
mod tests;
