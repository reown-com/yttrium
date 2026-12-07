//! Verify v4 identity statements: what WalletConnect vouches for about an
//! app's domain, signed by WalletConnect's organization service, so a wallet
//! needn't trust the Relay for the app's identity.
//!
//! The Relay forwards the statement verbatim as `appMetadata.statement` next
//! to the app's JWT. A compact JWS, ES384 (ECDSA P-384, SHA-384), header `typ`
//! `wc-verify-statement+jwt` and `kid`, with claims `domain`, `projectId`,
//! `keys` (RFC 7638 thumbprints of the keys the app's organization may sign
//! with), `jwks` (those keys), `tier`, `name`, `organizationName`, `icon`,
//! `registrableDomain`, `iconHash`, `isScam`, `isSimilarTo`, `blocked`, `requireSignatures`, `iat`
//! and `exp` (`iat` + 10 minutes).
//!
//! The wallet trusts it when it is signed by a key in its trusted list
//! ([`TrustedStatementKeys`]), hasn't expired (with [`CLOCK_SKEW_S`] of
//! slack), is for the domain the app's JWT names (`iss`), and, when the SDK
//! knows the app's project, for that project. Then the app's JWT itself must
//! verify against one of the statement's keys whose thumbprint it lists.

use {
    super::{
        encoding::{b64u, from_b64u},
        ijson,
    },
    p384::ecdsa::{Signature, VerifyingKey, signature::Verifier as _},
    serde::{Deserialize, Serialize},
    serde_json::Value,
    sha2::{Digest, Sha256},
    std::collections::{BTreeMap, HashMap},
};

/// The JWS `alg` of a statement and of the app's JWT: ECDSA on P-384 with
/// SHA-384. There is no other; ES256 is rejected.
pub const ALG: &str = "ES384";

/// The JWK `crv` of a statement key and of an app key.
pub const CRV: &str = "P-384";

/// The JWS `typ` of a statement.
pub const STATEMENT_TYP: &str = "wc-verify-statement+jwt";

/// How long after its `exp` a statement is still accepted, in seconds.
pub const CLOCK_SKEW_S: u64 = 60;

/// WalletConnect's statement signing keys, by `kid`: `(kid, x, y)` of P-384
/// public keys. Empty until WalletConnect's production signing key exists;
/// until then every statement is untrusted (the app shows as unverified)
/// unless the client config's `statement_keys` sets the list, as local
/// development and tests do.
pub const BUILT_IN_STATEMENT_KEYS: &[(&str, &str, &str)] = &[];

/// A P-384 public key as a JWK: a trusted statement key in the config.
/// Other members (`kid`, `alg`, `use`) are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct StatementJwk {
    pub kty: String,
    pub crv: String,
    pub x: String,
    pub y: String,
}

/// The statement keys a wallet trusts, by `kid`.
#[derive(Debug, Clone, Default)]
pub struct TrustedStatementKeys(BTreeMap<String, VerifyingKey>);

impl TrustedStatementKeys {
    /// [`BUILT_IN_STATEMENT_KEYS`].
    pub fn built_in() -> Self {
        Self(
            BUILT_IN_STATEMENT_KEYS
                .iter()
                .filter_map(|(kid, x, y)| {
                    Some((kid.to_string(), verifying_key("EC", CRV, x, y)?))
                })
                .collect(),
        )
    }

    /// The config's list when set (it replaces the built-in one), else the
    /// built-in one. A key that isn't a P-384 point is left out.
    pub fn from_config(keys: Option<&HashMap<String, StatementJwk>>) -> Self {
        match keys {
            None => Self::built_in(),
            Some(keys) => Self(
                keys.iter()
                    .filter_map(|(kid, k)| {
                        let key = verifying_key(&k.kty, &k.crv, &k.x, &k.y);
                        if key.is_none() {
                            log::warn!(
                                "statement key {kid} isn't a P-384 key: ignored"
                            );
                        }
                        Some((kid.clone(), key?))
                    })
                    .collect(),
            ),
        }
    }

    fn get(&self, kid: &str) -> Option<&VerifyingKey> {
        self.0.get(kid)
    }
}

/// Why a statement didn't establish the app's identity. The wallet then
/// shows the app as unverified (Default), keeping only the Relay's scam
/// warnings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StatementInvalid {
    /// Signed, but the Relay sent no statement.
    #[error("statement_missing")]
    Missing,
    /// Not a compact JWS, wrong `alg` or `typ`, or a claim missing or
    /// mistyped.
    #[error("statement_malformed")]
    Malformed,
    /// Its `kid` isn't a trusted statement key.
    #[error("statement_unknown_key")]
    UnknownKey,
    /// Its signature doesn't verify: tampered with, or signed by another key.
    #[error("statement_bad_signature")]
    BadSignature,
    /// `exp` passed more than [`CLOCK_SKEW_S`] ago.
    #[error("statement_expired")]
    Expired,
    /// Its `domain` isn't the app JWT's `iss`.
    #[error("statement_domain_mismatch")]
    DomainMismatch,
    /// Its `projectId` isn't the app's project.
    #[error("statement_project_mismatch")]
    ProjectMismatch,
    /// The domain is blocked.
    #[error("statement_domain_blocked")]
    Blocked,
    /// The app's JWT isn't signed by a key the statement lists.
    #[error("statement_app_key_mismatch")]
    AppKeyMismatch,
}

impl StatementInvalid {
    /// The reason, as the event's `reason`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Missing => "statement_missing",
            Self::Malformed => "statement_malformed",
            Self::UnknownKey => "statement_unknown_key",
            Self::BadSignature => "statement_bad_signature",
            Self::Expired => "statement_expired",
            Self::DomainMismatch => "statement_domain_mismatch",
            Self::ProjectMismatch => "statement_project_mismatch",
            Self::Blocked => "statement_domain_blocked",
            Self::AppKeyMismatch => "statement_app_key_mismatch",
        }
    }
}

/// A statement that checked out.
#[derive(Debug, Clone)]
pub struct Statement {
    pub domain: String,
    /// `domain`'s registrable domain (eTLD+1), as WalletConnect computed it
    /// from the Public Suffix List. `None` when the statement has none.
    pub registrable_domain: Option<String>,
    pub project_id: String,
    pub tier: String,
    pub name: Option<String>,
    pub organization_name: Option<String>,
    pub icon: Option<String>,
    pub is_scam: bool,
    pub is_similar_to: Option<String>,
    pub blocked: bool,
    /// The app's keys: `kid` (if any) and key, each listed in `keys`.
    jwks: Vec<(Option<String>, VerifyingKey)>,
}

impl Statement {
    /// Business verified.
    pub fn is_verified(&self) -> bool {
        self.tier == "verified"
    }
}

/// What a statement is checked against.
#[derive(Debug, Clone, Copy)]
pub struct Context<'a> {
    pub keys: &'a TrustedStatementKeys,
    /// Unix seconds.
    pub now_s: u64,
    /// The app's project, when the SDK knows it.
    pub project_id: Option<&'a str>,
}

/// A P-384 public key from JWK members.
pub fn verifying_key(
    kty: &str,
    crv: &str,
    x: &str,
    y: &str,
) -> Option<VerifyingKey> {
    if kty != "EC" || crv != CRV {
        return None;
    }
    let coordinate =
        |c: &str| -> Option<[u8; 48]> { from_b64u(c).ok()?.try_into().ok() };
    let point = p384::EncodedPoint::from_affine_coordinates(
        &coordinate(x)?.into(),
        &coordinate(y)?.into(),
        false,
    );
    VerifyingKey::from_encoded_point(&point).ok()
}

/// RFC 7638 thumbprint of an EC JWK: base64url SHA-256 of its required
/// members in lexicographic order.
pub fn thumbprint(crv: &str, kty: &str, x: &str, y: &str) -> String {
    let canonical =
        serde_json::json!({ "crv": crv, "kty": kty, "x": x, "y": y });
    // serde_json's map is ordered: crv, kty, x, y, and compact.
    b64u(&Sha256::digest(canonical.to_string().as_bytes()))
}

/// A compact JWS's header, claims and signing input. `None` unless it has
/// three parts, JSON header and claims (I-JSON) and an [`ALG`] `r‖s` (96
/// bytes). Any other `alg`, ES256 included, is rejected.
fn split(jws: &str) -> Option<(Value, Value, &str, Signature)> {
    let mut parts = jws.split('.');
    let (Some(h), Some(c), Some(s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let header = ijson::value(&from_b64u(h).ok()?)?;
    let claims = ijson::value(&from_b64u(c).ok()?)?;
    let signature = Signature::from_slice(&from_b64u(s).ok()?).ok()?;
    let signing_input = &jws[..h.len() + 1 + c.len()];
    (header.get("alg")?.as_str()? == ALG).then_some((
        header,
        claims,
        signing_input,
        signature,
    ))
}

/// Checks `jws` for the app JWT's `iss`, in `ctx`.
pub fn verify_statement(
    jws: &str,
    iss: &str,
    ctx: &Context<'_>,
) -> Result<Statement, StatementInvalid> {
    use StatementInvalid::*;
    let (header, claims, signing_input, signature) =
        split(jws).ok_or(Malformed)?;
    if header.get("typ").and_then(Value::as_str) != Some(STATEMENT_TYP) {
        return Err(Malformed);
    }
    let kid = header.get("kid").and_then(Value::as_str).ok_or(Malformed)?;
    let key = ctx.keys.get(kid).ok_or(UnknownKey)?;
    key.verify(signing_input.as_bytes(), &signature)
        .map_err(|_| BadSignature)?;

    let s = |k: &str| claims.get(k).and_then(Value::as_str);
    let opt = |k: &str| match claims.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(v)) => Ok(Some(v.clone())),
        Some(_) => Err(Malformed),
    };
    let flag = |k: &str| match claims.get(k) {
        None => Ok(false),
        Some(v) => v.as_bool().ok_or(Malformed),
    };
    let exp = claims.get("exp").and_then(Value::as_u64).ok_or(Malformed)?;
    if exp + CLOCK_SKEW_S <= ctx.now_s {
        return Err(Expired);
    }
    let domain = s("domain").ok_or(Malformed)?.to_string();
    if domain != iss {
        return Err(DomainMismatch);
    }
    let project_id = s("projectId").ok_or(Malformed)?.to_string();
    if ctx.project_id.is_some_and(|p| !p.eq_ignore_ascii_case(&project_id)) {
        return Err(ProjectMismatch);
    }
    let keys: Vec<&str> = claims
        .get("keys")
        .and_then(Value::as_array)
        .ok_or(Malformed)?
        .iter()
        .map(|k| k.as_str().ok_or(Malformed))
        .collect::<Result<_, _>>()?;
    let mut jwks = Vec::new();
    for jwk in claims.get("jwks").and_then(Value::as_array).ok_or(Malformed)? {
        let m = |k: &str| jwk.get(k).and_then(Value::as_str).ok_or(Malformed);
        let (kty, crv, x, y) = (m("kty")?, m("crv")?, m("x")?, m("y")?);
        // Only a key whose thumbprint the statement lists.
        if !keys.contains(&thumbprint(crv, kty, x, y).as_str()) {
            continue;
        }
        if let Some(key) = verifying_key(kty, crv, x, y) {
            let kid =
                jwk.get("kid").and_then(Value::as_str).map(str::to_string);
            jwks.push((kid, key));
        }
    }
    Ok(Statement {
        domain,
        registrable_domain: opt("registrableDomain")?,
        project_id,
        tier: s("tier").ok_or(Malformed)?.to_string(),
        name: opt("name")?,
        organization_name: opt("organizationName")?,
        icon: opt("icon")?,
        is_scam: flag("isScam")?,
        is_similar_to: opt("isSimilarTo")?,
        blocked: flag("blocked")?,
        jwks,
    })
}

/// Checks that the app's JWT is signed by one of the statement's keys (the
/// one its `kid` names, if it names one).
pub fn verify_app_jwt(
    jwt: &str,
    statement: &Statement,
) -> Result<(), StatementInvalid> {
    let (header, _, signing_input, signature) =
        split(jwt).ok_or(StatementInvalid::AppKeyMismatch)?;
    let kid = header.get("kid").and_then(Value::as_str);
    let signed = statement
        .jwks
        .iter()
        .filter(|(k, _)| match (kid, k) {
            (Some(kid), Some(k)) => kid == k,
            _ => true,
        })
        .any(|(_, key)| {
            key.verify(signing_input.as_bytes(), &signature).is_ok()
        });
    signed.then_some(()).ok_or(StatementInvalid::AppKeyMismatch)
}

#[cfg(test)]
pub(crate) mod testing {
    //! Statements and app JWTs signed with test keys.

    use {
        super::*,
        p384::ecdsa::{SigningKey, signature::Signer as _},
        serde_json::json,
    };

    pub const STATEMENT_KID: &str = "test-statement-1";

    pub fn key(seed: u8) -> SigningKey {
        SigningKey::from_slice(&[seed; 48]).unwrap()
    }

    /// The WalletConnect test statement key.
    pub fn statement_key() -> SigningKey {
        key(0x51)
    }

    /// The app's key.
    pub fn app_key() -> SigningKey {
        key(0xa1)
    }

    pub fn jwk(key: &SigningKey) -> StatementJwk {
        let p = key.verifying_key().to_encoded_point(false);
        StatementJwk {
            kty: "EC".into(),
            crv: CRV.into(),
            x: b64u(p.x().unwrap()),
            y: b64u(p.y().unwrap()),
        }
    }

    /// The config's trusted list: the test statement key.
    pub fn trusted() -> HashMap<String, StatementJwk> {
        HashMap::from([(STATEMENT_KID.to_string(), jwk(&statement_key()))])
    }

    pub fn sign(key: &SigningKey, header: Value, claims: &Value) -> String {
        let input = format!(
            "{}.{}",
            b64u(header.to_string().as_bytes()),
            b64u(claims.to_string().as_bytes())
        );
        let sig: Signature = key.sign(input.as_bytes());
        format!("{input}.{}", b64u(&sig.to_bytes()))
    }

    /// The claims of a valid statement for `domain`, listing the app key,
    /// Business verified as "App" by "App Inc.".
    pub fn claims(domain: &str, now_s: u64) -> Value {
        let k = jwk(&app_key());
        // The last two labels: right for the test domains, which have no
        // multi-label public suffix.
        let labels: Vec<&str> = domain.split('.').collect();
        let registrable = labels[labels.len().saturating_sub(2)..].join(".");
        json!({
            "domain": domain,
            "registrableDomain": registrable,
            "projectId": "c0ffee",
            "keys": [thumbprint(&k.crv, &k.kty, &k.x, &k.y)],
            "jwks": [{ "kty": k.kty, "crv": k.crv, "x": k.x, "y": k.y, "kid": "app-1" }],
            "tier": "verified",
            "name": "App",
            "organizationName": "App Inc.",
            "icon": "https://i",
            "isScam": false,
            "blocked": false,
            "requireSignatures": false,
            "iat": now_s,
            "exp": now_s + 600,
        })
    }

    pub fn statement_with(claims: &Value) -> String {
        sign(
            &statement_key(),
            json!({ "alg": "ES384", "typ": STATEMENT_TYP, "kid": STATEMENT_KID }),
            claims,
        )
    }

    pub fn statement(domain: &str, now_s: u64) -> String {
        statement_with(&claims(domain, now_s))
    }

    /// An app JWT by the app key.
    pub fn app_jwt(claims: &Value) -> String {
        sign(&app_key(), json!({ "alg": "ES384", "kid": "app-1" }), claims)
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{testing::*, *},
        serde_json::json,
    };

    const NOW: u64 = 1_800_000_000;
    const DOMAIN: &str = "app.example.com";

    fn ctx(keys: &TrustedStatementKeys) -> Context<'_> {
        Context { keys, now_s: NOW, project_id: None }
    }

    fn trusted_keys() -> TrustedStatementKeys {
        TrustedStatementKeys::from_config(Some(&trusted()))
    }

    #[test]
    fn a_valid_statement() {
        let keys = trusted_keys();
        let s = verify_statement(&statement(DOMAIN, NOW), DOMAIN, &ctx(&keys))
            .unwrap();
        assert_eq!(s.domain, DOMAIN);
        assert_eq!(s.name.as_deref(), Some("App"));
        assert_eq!(s.organization_name.as_deref(), Some("App Inc."));
        assert!(s.is_verified() && !s.is_scam && !s.blocked);
        let jwt = app_jwt(&json!({ "iss": DOMAIN, "sub": "s" }));
        assert_eq!(verify_app_jwt(&jwt, &s), Ok(()));
        // The project, when known, case-insensitively.
        let with_project = Context { project_id: Some("C0FFEE"), ..ctx(&keys) };
        assert!(
            verify_statement(&statement(DOMAIN, NOW), DOMAIN, &with_project)
                .is_ok()
        );
    }

    #[test]
    fn a_tampered_field_breaks_the_signature() {
        let keys = trusted_keys();
        let jws = statement(DOMAIN, NOW);
        let mut parts: Vec<String> =
            jws.split('.').map(str::to_string).collect();
        let mut claims = claims(DOMAIN, NOW);
        claims["name"] = json!("Bank");
        parts[1] = b64u(claims.to_string().as_bytes());
        assert_eq!(
            verify_statement(&parts.join("."), DOMAIN, &ctx(&keys))
                .unwrap_err(),
            StatementInvalid::BadSignature
        );
    }

    #[test]
    fn a_key_it_does_not_trust() {
        // Signed by another key under the trusted kid.
        let forged = sign(
            &key(0x77),
            json!({ "alg": "ES384", "typ": STATEMENT_TYP, "kid": STATEMENT_KID }),
            &claims(DOMAIN, NOW),
        );
        let keys = trusted_keys();
        assert_eq!(
            verify_statement(&forged, DOMAIN, &ctx(&keys)).unwrap_err(),
            StatementInvalid::BadSignature
        );
        // Under an unknown kid.
        let unknown = sign(
            &key(0x77),
            json!({ "alg": "ES384", "typ": STATEMENT_TYP, "kid": "other" }),
            &claims(DOMAIN, NOW),
        );
        assert_eq!(
            verify_statement(&unknown, DOMAIN, &ctx(&keys)).unwrap_err(),
            StatementInvalid::UnknownKey
        );
        // The built-in list doesn't have the test key.
        let built_in = TrustedStatementKeys::built_in();
        assert_eq!(
            verify_statement(&statement(DOMAIN, NOW), DOMAIN, &ctx(&built_in))
                .unwrap_err(),
            StatementInvalid::UnknownKey
        );
    }

    #[test]
    fn an_expired_statement() {
        let keys = trusted_keys();
        let jws = statement(DOMAIN, NOW - 600);
        // exp = NOW: within the skew.
        assert!(verify_statement(&jws, DOMAIN, &ctx(&keys)).is_ok());
        let late = Context { now_s: NOW + CLOCK_SKEW_S, ..ctx(&keys) };
        assert_eq!(
            verify_statement(&jws, DOMAIN, &late).unwrap_err(),
            StatementInvalid::Expired
        );
    }

    #[test]
    fn another_domain_or_project() {
        let keys = trusted_keys();
        let jws = statement(DOMAIN, NOW);
        assert_eq!(
            verify_statement(&jws, "evil.example.com", &ctx(&keys))
                .unwrap_err(),
            StatementInvalid::DomainMismatch
        );
        let other = Context { project_id: Some("beef"), ..ctx(&keys) };
        assert_eq!(
            verify_statement(&jws, DOMAIN, &other).unwrap_err(),
            StatementInvalid::ProjectMismatch
        );
    }

    #[test]
    fn an_app_jwt_by_a_key_not_in_the_statement() {
        let keys = trusted_keys();
        let s = verify_statement(&statement(DOMAIN, NOW), DOMAIN, &ctx(&keys))
            .unwrap();
        let claims = json!({ "iss": DOMAIN, "sub": "s" });
        let other = sign(&key(0x33), json!({ "alg": "ES384" }), &claims);
        assert_eq!(
            verify_app_jwt(&other, &s),
            Err(StatementInvalid::AppKeyMismatch)
        );
        // A JWK in `jwks` whose thumbprint `keys` doesn't list isn't used.
        let mut c = testing::claims(DOMAIN, NOW);
        c["keys"] = json!(["not-its-thumbprint"]);
        let s =
            verify_statement(&statement_with(&c), DOMAIN, &ctx(&keys)).unwrap();
        assert_eq!(
            verify_app_jwt(&app_jwt(&claims), &s),
            Err(StatementInvalid::AppKeyMismatch)
        );
    }

    #[test]
    fn malformed_statements() {
        let keys = trusted_keys();
        for bad in ["", "a.b", "a.b.c", "a.b.c.d"] {
            assert_eq!(
                verify_statement(bad, DOMAIN, &ctx(&keys)).unwrap_err(),
                StatementInvalid::Malformed
            );
        }
        // Another typ.
        let jwt = sign(
            &statement_key(),
            json!({ "alg": "ES384", "typ": "JWT", "kid": STATEMENT_KID }),
            &claims(DOMAIN, NOW),
        );
        assert_eq!(
            verify_statement(&jwt, DOMAIN, &ctx(&keys)).unwrap_err(),
            StatementInvalid::Malformed
        );
    }

    #[test]
    fn es256_is_rejected() {
        use p256::ecdsa::{
            Signature as P256Signature, SigningKey as P256SigningKey,
            signature::Signer as _,
        };
        let keys = trusted_keys();
        let es256 = |header: Value, claims: &Value| {
            let input = format!(
                "{}.{}",
                b64u(header.to_string().as_bytes()),
                b64u(claims.to_string().as_bytes())
            );
            let k = P256SigningKey::from_slice(&[0x51; 32]).unwrap();
            let sig: P256Signature = k.sign(input.as_bytes());
            format!("{input}.{}", b64u(&sig.to_bytes()))
        };
        // A statement signed ES256 by a P-256 key.
        let st = es256(
            json!({ "alg": "ES256", "typ": STATEMENT_TYP, "kid": STATEMENT_KID }),
            &claims(DOMAIN, NOW),
        );
        assert_eq!(
            verify_statement(&st, DOMAIN, &ctx(&keys)).unwrap_err(),
            StatementInvalid::Malformed
        );
        // A valid ES384 signature under an `alg` other than ES384.
        for alg in ["ES256", "ES512", "none"] {
            let st = sign(
                &statement_key(),
                json!({ "alg": alg, "typ": STATEMENT_TYP, "kid": STATEMENT_KID }),
                &claims(DOMAIN, NOW),
            );
            assert_eq!(
                verify_statement(&st, DOMAIN, &ctx(&keys)).unwrap_err(),
                StatementInvalid::Malformed
            );
        }
        // The app's JWT signed ES256.
        let s = verify_statement(&statement(DOMAIN, NOW), DOMAIN, &ctx(&keys))
            .unwrap();
        let jwt = es256(
            json!({ "alg": "ES256", "kid": "app-1" }),
            &json!({ "iss": DOMAIN, "sub": "s" }),
        );
        assert_eq!(
            verify_app_jwt(&jwt, &s),
            Err(StatementInvalid::AppKeyMismatch)
        );
        // A P-256 statement key in the config is left out.
        let p256_jwk = StatementJwk { crv: "P-256".into(), ..jwk(&key(0x51)) };
        let config = HashMap::from([(STATEMENT_KID.to_string(), p256_jwk)]);
        let only_p256 = TrustedStatementKeys::from_config(Some(&config));
        assert_eq!(
            verify_statement(&statement(DOMAIN, NOW), DOMAIN, &ctx(&only_p256))
                .unwrap_err(),
            StatementInvalid::UnknownKey
        );
        // A P-256 app key in the statement isn't used.
        let mut c = claims(DOMAIN, NOW);
        let k = StatementJwk { crv: "P-256".into(), ..jwk(&app_key()) };
        c["keys"] = json!([thumbprint(&k.crv, &k.kty, &k.x, &k.y)]);
        c["jwks"] = json!([{ "kty": k.kty, "crv": k.crv, "x": k.x, "y": k.y, "kid": "app-1" }]);
        let s =
            verify_statement(&statement_with(&c), DOMAIN, &ctx(&keys)).unwrap();
        assert_eq!(
            verify_app_jwt(&app_jwt(&json!({ "iss": DOMAIN, "sub": "s" })), &s),
            Err(StatementInvalid::AppKeyMismatch)
        );
    }

    #[test]
    fn thumbprints_follow_rfc_7638() {
        // RFC 7638: base64url SHA-256 of the required members (crv, kty, x,
        // y) in lexicographic order, compact. The organization service
        // computes the same for a P-384 key.
        let k = jwk(&app_key());
        assert_eq!(k.x.len(), 64);
        assert_eq!(
            thumbprint(&k.crv, &k.kty, &k.x, &k.y),
            b64u(&Sha256::digest(
                format!(
                    r#"{{"crv":"P-384","kty":"EC","x":"{}","y":"{}"}}"#,
                    k.x, k.y
                )
                .as_bytes()
            ))
        );
    }
}
