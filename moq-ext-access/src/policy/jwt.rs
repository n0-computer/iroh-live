//! A token verifier for JWTs, the tokens moq-relay reads.

use std::{fmt, sync::Arc, time::SystemTime};

use moq_auth::KeySet;

use super::{Authorization, Decision, PeerRequest, Rejection, TokenVerifier};
use crate::{Grant, PeerId};

/// A [`TokenVerifier`] of JWTs, which checks them with a moq-auth [`KeySet`] as moq-relay does.
///
/// A valid token admits the peer with the publish and subscribe prefixes its
/// claims grant at the requested path, and its `exp` claim becomes the
/// authorization's expiry. A token whose root does not overlap the requested
/// path is a rejection.
///
/// A token that caps a rate, publishing or receiving, is a rejection too. A
/// node does not enforce such caps, and dropping one would grant more than
/// the token states. moq-auth refuses an unknown claim for the same reason.
///
/// A JWT is a bearer token: whoever holds it may use it. When the peer has
/// an iroh key, prefer a capability chain bound to that key, which a thief
/// cannot use.
///
/// # Examples
///
/// ```
/// use moq_ext_access::policy::{JwtVerifier, Verify};
///
/// let keys = moq_auth::KeySet::default();
/// let policy = Verify::new(JwtVerifier::new(keys));
/// # drop(policy);
/// ```
#[derive(Clone)]
pub struct JwtVerifier {
    keys: Arc<KeySet>,
}

impl fmt::Debug for JwtVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JwtVerifier")
            .field("keys", &self.keys.keys.len())
            .finish()
    }
}

impl JwtVerifier {
    /// Creates a verifier that accepts tokens signed by a key in `keys`.
    #[must_use]
    pub fn new(keys: KeySet) -> Self {
        Self {
            keys: Arc::new(keys),
        }
    }

    /// Verifies `token` and returns what it grants at `path`, as moq-relay reads it.
    ///
    /// The grant's prefixes are relative to `path`, it carries the token's
    /// rate caps, and it expires with the token.
    ///
    /// # Errors
    ///
    /// Fails with the moq-auth error if no key verifies the token, the token
    /// expired, or its root does not overlap `path`.
    pub fn verify_grant(
        &self,
        token: &str,
        path: &str,
    ) -> Result<moq_auth::Grant, moq_auth::Error> {
        self.verify_claims(token, path).map(|(grant, _)| grant)
    }

    /// Verifies `token` as [`TokenVerifier::verify`] does, and reports whether it is unbounded.
    ///
    /// A token is unbounded when the key that signed it has no scope and its
    /// claims are rooted at `/`, so that its signer may grant every path.
    /// The root alone does not tell, since the signer chooses it: a key
    /// scoped to `demo` signs a token rooted at `/` that grants `demo/room`.
    /// A node that adds rights beyond a token's claims can keep them to
    /// unbounded tokens.
    ///
    /// # Errors
    ///
    /// Fails as [`TokenVerifier::verify`] does.
    pub fn verify_unbounded<P: PeerId>(
        &self,
        token: &str,
        request: &PeerRequest<P>,
    ) -> Result<(Authorization, bool), Rejection> {
        let path = request.path();
        let (grant, root) = self.verify_claims(token, path).map_err(rejection)?;
        let authorization = authorization(grant, path)?;
        let unbounded = root.trim_matches('/').is_empty() && self.unscoped_signer(token);
        Ok((authorization, unbounded))
    }

    /// Reports whether the key that verifies `token` has no scope.
    fn unscoped_signer(&self, token: &str) -> bool {
        self.keys
            .keys
            .iter()
            .find(|key| key.verify(token).is_ok())
            .is_some_and(|key| key.scope.is_none())
    }

    /// Verifies `token`, and returns its grant at `path` with the root its claims name.
    fn verify_claims(
        &self,
        token: &str,
        path: &str,
    ) -> Result<(moq_auth::Grant, String), moq_auth::Error> {
        let claims = self.keys.verify(token)?;
        let permissions = claims.authorize(path)?;
        let mut grant = moq_auth::Grant::new(permissions.publish, permissions.subscribe);
        grant.publish.rate = claims.publish.rate;
        grant.subscribe.rate = claims.subscribe.rate;
        grant.expires = claims.expires;
        Ok((grant, claims.root))
    }
}

impl<P: PeerId> TokenVerifier<P> for JwtVerifier {
    fn verify(&self, token: &str, request: &PeerRequest<P>) -> Decision {
        self.verify_unbounded(token, request)
            .map(|(authorization, _)| authorization)
    }
}

/// Returns the authorization of `grant`, a token's grant at `path`.
fn authorization(grant: moq_auth::Grant, path: &str) -> Decision {
    if grant.publish.rate.is_some() || grant.subscribe.rate.is_some() {
        return Err(Rejection::new(
            "the token caps a rate, which this node cannot enforce",
        ));
    }
    // The prefixes are relative to the requested path, and a grant names
    // absolute paths.
    let absolute = |prefixes: moq_auth::Prefixes| {
        prefixes
            .rooted(path)
            .map_err(|err| Rejection::new(format!("invalid token path: {err}")))
    };
    Ok(Authorization {
        grant: Grant {
            subscribe: absolute(grant.subscribe.path)?,
            publish: absolute(grant.publish.path)?,
        },
        expires: grant.expires.map(SystemTime::from),
    })
}

/// Returns the rejection for a token moq-auth refuses.
fn rejection(err: moq_auth::Error) -> Rejection {
    let code = match err {
        moq_auth::Error::TokenExpired => moq_net::Error::Expired,
        _ => moq_net::Error::Unauthorized,
    };
    Rejection::new(format!("invalid token: {err}")).with_code(code)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use moq_auth::{Algorithm, Claims, Key};

    use super::*;
    use crate::{SessionRequest, policy::Event};

    fn keys() -> KeySet {
        let key = Key::generate(Algorithm::HS256, None).expect("a key");
        KeySet {
            keys: vec![Arc::new(key)],
        }
    }

    /// Returns claims under `spaces/alice` that let the holder publish under `bob/`.
    fn claims() -> Claims {
        Claims::default()
            .with_root("spaces/alice")
            .with_publish(["bob".parse().expect("a prefix")])
            .with_subscribe([moq_auth::Prefix::all()])
    }

    fn sign(keys: &KeySet, claims: &Claims) -> String {
        keys.sign(claims).expect("signed")
    }

    fn request(path: &str) -> PeerRequest<String> {
        PeerRequest::new("bob".to_owned(), SessionRequest::new(path), Event::Connect)
    }

    fn verify(verifier: &JwtVerifier, token: &str, path: &str) -> Decision {
        TokenVerifier::<String>::verify(verifier, token, &request(path))
    }

    #[test]
    fn a_valid_token_admits_with_its_prefixes() {
        let keys = keys();
        let verifier = JwtVerifier::new(keys.clone());
        let token = sign(&keys, &claims());
        for path in ["/spaces/alice", "/", "/spaces/alice/bob"] {
            let grant = verify(&verifier, &token, path).expect("admitted").grant;
            assert!(grant.allows_publish("spaces/alice/bob/cam"), "at {path}");
            assert!(!grant.allows_publish("spaces/alice/carol/cam"), "at {path}");
            assert!(grant.allows_subscribe("spaces/alice/bob/cam"), "at {path}");
            assert!(!grant.allows_subscribe("spaces/eve/cam"), "at {path}");
        }
    }

    #[test]
    fn a_token_for_another_root_rejects() {
        let keys = keys();
        let verifier = JwtVerifier::new(keys.clone());
        let token = sign(&keys, &claims());
        let rejection = verify(&verifier, &token, "/spaces/eve").expect_err("rejected");
        assert!(matches!(rejection.code(), moq_net::Error::Unauthorized));
    }

    #[test]
    fn an_expired_token_rejects() {
        let keys = keys();
        let verifier = JwtVerifier::new(keys.clone());
        let mut claims = claims();
        claims.expires = Some(
            (SystemTime::now() - Duration::from_secs(60))
                .try_into()
                .expect("after 1970"),
        );
        let rejection = verify(&verifier, &sign(&keys, &claims), "/").expect_err("rejected");
        assert!(
            matches!(rejection.code(), moq_net::Error::Expired),
            "{rejection}"
        );
    }

    #[test]
    fn a_token_signed_by_another_key_rejects() {
        let verifier = JwtVerifier::new(keys());
        let token = sign(&keys(), &claims());
        let rejection = verify(&verifier, &token, "/").expect_err("rejected");
        assert!(matches!(rejection.code(), moq_net::Error::Unauthorized));
    }

    #[test]
    fn the_exp_claim_becomes_the_expiry() {
        let keys = keys();
        let verifier = JwtVerifier::new(keys.clone());
        let expires = SystemTime::now() + Duration::from_secs(3600);
        let mut claims = claims();
        claims.expires = Some(expires.try_into().expect("after 1970"));
        let authorization = verify(&verifier, &sign(&keys, &claims), "/").expect("admitted");
        let got = authorization.expires.expect("an expiry");
        // `exp` has whole seconds on the wire.
        let gap = got
            .duration_since(expires)
            .unwrap_or_else(|err| err.duration());
        assert!(gap < Duration::from_secs(1), "{got:?} vs {expires:?}");
        let no_exp = verify(&verifier, &sign(&keys, &self::claims()), "/").expect("admitted");
        assert_eq!(no_exp.expires, None);
    }

    #[test]
    fn a_malformed_token_rejects_as_unauthorized() {
        let verifier = JwtVerifier::new(keys());
        for token in ["", "not-a-jwt", "a.b.c", "rcan1:aaaa"] {
            let rejection = verify(&verifier, token, "/").expect_err(token);
            assert!(
                matches!(rejection.code(), moq_net::Error::Unauthorized),
                "{token}: {rejection}"
            );
            assert!(
                rejection.reason().starts_with("invalid token"),
                "{rejection}"
            );
        }
    }

    /// A cap the node cannot enforce is refused rather than dropped, as moq-auth refuses an unknown claim.
    #[test]
    fn a_token_with_a_rate_cap_rejects() {
        let keys = keys();
        let verifier = JwtVerifier::new(keys.clone());
        let rate = moq_auth::Rate::from_bps(1_000_000).expect("a rate");
        for claims in [
            claims().with_publish_rate(rate),
            claims().with_subscribe_rate(rate),
        ] {
            let token = sign(&keys, &claims);
            let rejection = verify(&verifier, &token, "/").expect_err("rejected");
            assert!(matches!(rejection.code(), moq_net::Error::Unauthorized));
            assert!(rejection.reason().contains("rate"), "{rejection}");
            let grant = verifier.verify_grant(&token, "/").expect("verified");
            assert_eq!(
                grant.publish.rate.or(grant.subscribe.rate),
                Some(rate),
                "verify_grant reports the cap"
            );
        }
    }

    #[test]
    fn verify_grant_keeps_the_patterns_relative_to_the_path() {
        let keys = keys();
        let verifier = JwtVerifier::new(keys.clone());
        let token = sign(&keys, &claims());
        let grant = verifier
            .verify_grant(&token, "spaces/alice")
            .expect("admitted");
        assert!(grant.publish.path.matches("bob/cam"));
        assert!(!grant.publish.path.matches("spaces/alice/bob/cam"));
        assert_eq!(grant.expires, None);
        verifier
            .verify_grant(&token, "spaces/eve")
            .expect_err("another root");
        verifier
            .verify_grant("garbage", "spaces/alice")
            .expect_err("not a token");
    }

    /// Signs a token whose claims are `payload`, a JSON object, as written.
    ///
    /// Returns the token and a key set that verifies it. moq-auth only signs
    /// claims it would read back, so a token spelled as an earlier release
    /// wrote it is signed here with an Ed25519 key.
    #[cfg(feature = "rcan")]
    fn sign_raw(payload: &str) -> (KeySet, String) {
        use data_encoding::BASE64URL_NOPAD;
        use ed25519_dalek::{Signer, SigningKey};
        use moq_auth::{EllipticCurve, Jwk, KeyMaterial};

        let signer = SigningKey::from_bytes(&[7; 32]);
        let material = KeyMaterial::OKP {
            curve: EllipticCurve::Ed25519,
            x: signer.verifying_key().to_bytes().to_vec(),
            d: Some(signer.to_bytes().to_vec()),
        };
        let key = Jwk::new(Algorithm::EdDSA, material)
            .import()
            .expect("a key");
        let header = BASE64URL_NOPAD.encode(br#"{"alg":"EdDSA","typ":"JWT"}"#);
        let body = BASE64URL_NOPAD.encode(payload.as_bytes());
        let signed = format!("{header}.{body}");
        let signature = BASE64URL_NOPAD.encode(&signer.sign(signed.as_bytes()).to_bytes());
        let keys = KeySet {
            keys: vec![Arc::new(key)],
        };
        (keys, format!("{signed}.{signature}"))
    }

    #[cfg(feature = "rcan")]
    #[test]
    fn a_subtree_claim_grants_its_subtree_and_another_wildcard_rejects() {
        let (keys, token) = sign_raw(r#"{"root":"spaces/alice","publish":["bob/**"]}"#);
        let grant = verify(&JwtVerifier::new(keys), &token, "/spaces/alice")
            .expect("admitted")
            .grant;
        assert!(grant.allows_publish("spaces/alice/bob"));
        assert!(grant.allows_publish("spaces/alice/bob/cam"));
        assert!(!grant.allows_publish("spaces/alice/bobby"));

        let (keys, token) = sign_raw(r#"{"root":"spaces/alice","publish":["*/cam"]}"#);
        let rejection =
            verify(&JwtVerifier::new(keys), &token, "/spaces/alice").expect_err("rejected");
        assert!(
            matches!(rejection.code(), moq_net::Error::Unauthorized),
            "{rejection}"
        );
    }
}
