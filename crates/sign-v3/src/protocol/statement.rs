//! Verify v4 identity statements: what WalletConnect vouches for about an
//! app's domain, signed by WalletConnect's organization service, so a wallet
//! needn't trust the Relay for the app's identity.
//!
//! The Relay forwards the statement verbatim as `appMetadata.statement` next
//! to the app's JWT. A compact JWS, ES384 (ECDSA P-384, SHA-384) or
//! ML-DSA-44 (FIPS 204, post-quantum), header `typ`
//! `wc-verify-statement+jwt` and `kid`, with claims `domain`, `jwks` (the
//! keys the app's organization may sign with, each with `kid` its RFC 7638
//! thumbprint), `isVerified`, `name`, `organizationName`, `icon`,
//! `registrableDomain`, `iconHash`, `isScam`, `isSimilarTo`,
//! `requireSignatures`, `iat` and `exp` (`iat` + 10 minutes). WalletConnect
//! signs no statement for a blocked domain.
//!
//! The wallet trusts it when it is signed by a key in its trusted list
//! ([`TrustedStatementKeys`]), hasn't expired (with [`CLOCK_SKEW_S`] of
//! slack), is for the domain the app's JWT names (`iss`), and each of its
//! `jwks` has its thumbprint as `kid`. Then the app's JWT itself must verify
//! against the statement's key its `kid` names by thumbprint: a JWT without
//! `kid`, or whose `kid` is no listed key's thumbprint, is rejected.

use {
    super::{
        encoding::{b64u, from_b64u},
        ijson,
    },
    ml_dsa::{EncodedVerifyingKey, MlDsa44},
    p384::ecdsa::signature::Verifier as _,
    serde::{Deserialize, Serialize},
    serde_json::Value,
    sha2::{Digest, Sha256},
    std::collections::{BTreeMap, HashMap},
};

/// A JWS `alg` of a statement and of the app's JWT: ECDSA on P-384 with
/// SHA-384, a raw 96-byte `r‖s`, by an EC P-384 key.
pub const ES384: &str = "ES384";

/// The other JWS `alg` (RFC 9964): FIPS 204 pure ML-DSA-44, empty context,
/// a raw 2420-byte signature, by an AKP key. Any other `alg`, ES256
/// included, is rejected.
pub const ML_DSA_44: &str = "ML-DSA-44";

/// The JWK `crv` of an EC key.
pub const CRV: &str = "P-384";

/// The JWK `kty` of an ML-DSA key (RFC 9964).
pub const AKP: &str = "AKP";

const ES384_SIG_LEN: usize = 96;
const ML_DSA_44_SIG_LEN: usize = 2420;
const ML_DSA_44_PUB_LEN: usize = 1312;

/// The JWS `typ` of a statement.
pub const STATEMENT_TYP: &str = "wc-verify-statement+jwt";

/// How long after its `exp` a statement is still accepted, in seconds.
pub const CLOCK_SKEW_S: u64 = 60;

/// WalletConnect's statement signing keys, by `kid`: `(kid, JWK)`, each an
/// EC P-384 or AKP ML-DSA-44 public key as JSON. Empty until WalletConnect's production signing key exists;
/// until then every statement is untrusted (the app shows as unverified)
/// unless the client config's `statement_keys` sets the list, as local
/// development and tests do.
pub const BUILT_IN_STATEMENT_KEYS: &[(&str, &str)] = &[];

/// A public key as a JWK: a trusted statement key in the config. Either EC
/// (`crv` P-384, `x`, `y`) or AKP (`alg` ML-DSA-44, `pub`). Other members
/// (`kid`, `use`) are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct StatementJwk {
    pub kty: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crv: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<String>,
    /// AKP: the base64url public key, the JWK's `pub`.
    #[serde(default, rename = "pub", skip_serializing_if = "Option::is_none")]
    pub public_key: Option<String>,
}

impl StatementJwk {
    fn member(&self, k: &str) -> Option<&str> {
        match k {
            "kty" => Some(&self.kty),
            "alg" => self.alg.as_deref(),
            "crv" => self.crv.as_deref(),
            "x" => self.x.as_deref(),
            "y" => self.y.as_deref(),
            "pub" => self.public_key.as_deref(),
            _ => None,
        }
    }
}

/// A Verify v4 public key: one `alg`, one key type.
#[derive(Clone)]
pub enum PublicKey {
    Es384(p384::ecdsa::VerifyingKey),
    MlDsa44(Box<ml_dsa::VerifyingKey<MlDsa44>>),
}

impl std::fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Es384(_) => "PublicKey::Es384",
            Self::MlDsa44(_) => "PublicKey::MlDsa44",
        })
    }
}

impl PublicKey {
    /// The key a JWK names, from its members: EC P-384 (an `alg`, if any,
    /// ES384) or AKP ML-DSA-44. `None` for anything else.
    pub fn from_jwk<'a>(m: impl Fn(&str) -> Option<&'a str>) -> Option<Self> {
        match m("kty")? {
            "EC" => {
                if m("crv")? != CRV || m("alg").is_some_and(|a| a != ES384) {
                    return None;
                }
                let coordinate = |c: &str| -> Option<[u8; 48]> {
                    from_b64u(m(c)?).ok()?.try_into().ok()
                };
                let point = p384::EncodedPoint::from_affine_coordinates(
                    &coordinate("x")?.into(),
                    &coordinate("y")?.into(),
                    false,
                );
                p384::ecdsa::VerifyingKey::from_encoded_point(&point)
                    .ok()
                    .map(Self::Es384)
            }
            AKP if m("alg")? == ML_DSA_44 => {
                let bytes = from_b64u(m("pub")?).ok()?;
                if bytes.len() != ML_DSA_44_PUB_LEN {
                    return None;
                }
                let enc = EncodedVerifyingKey::<MlDsa44>::try_from(&bytes[..])
                    .ok()?;
                Some(Self::MlDsa44(Box::new(ml_dsa::VerifyingKey::decode(
                    &enc,
                ))))
            }
            _ => None,
        }
    }

    /// Whether `signature` by this key, under the JWS `alg`, is valid for
    /// `input`. A key of another algorithm than `alg` never verifies.
    pub fn verify(&self, alg: &str, input: &[u8], signature: &[u8]) -> bool {
        match (self, alg) {
            (Self::Es384(key), ES384) => {
                p384::ecdsa::Signature::from_slice(signature)
                    .is_ok_and(|sig| key.verify(input, &sig).is_ok())
            }
            (Self::MlDsa44(key), ML_DSA_44) => {
                ml_dsa::Signature::<MlDsa44>::try_from(signature)
                    .is_ok_and(|sig| key.verify_with_context(input, &[], &sig))
            }
            _ => false,
        }
    }
}

/// The statement keys a wallet trusts, by `kid`.
#[derive(Debug, Clone, Default)]
pub struct TrustedStatementKeys(BTreeMap<String, PublicKey>);

impl TrustedStatementKeys {
    /// [`BUILT_IN_STATEMENT_KEYS`].
    pub fn built_in() -> Self {
        Self(
            BUILT_IN_STATEMENT_KEYS
                .iter()
                .filter_map(|(kid, jwk)| {
                    let jwk: StatementJwk = serde_json::from_str(jwk).ok()?;
                    Some((
                        kid.to_string(),
                        PublicKey::from_jwk(|k| jwk.member(k))?,
                    ))
                })
                .collect(),
        )
    }

    /// The config's list when set (it replaces the built-in one), else the
    /// built-in one. A key that isn't a P-384 or ML-DSA-44 key is left out.
    pub fn from_config(keys: Option<&HashMap<String, StatementJwk>>) -> Self {
        match keys {
            None => Self::built_in(),
            Some(keys) => Self(
                keys.iter()
                    .filter_map(|(kid, k)| {
                        let key = PublicKey::from_jwk(|m| k.member(m));
                        if key.is_none() {
                            log::warn!(
                                "statement key {kid} isn't a P-384 or ML-DSA-44 key: ignored"
                            );
                        }
                        Some((kid.clone(), key?))
                    })
                    .collect(),
            ),
        }
    }

    fn get(&self, kid: &str) -> Option<&PublicKey> {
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
    /// Not a compact JWS, wrong `alg` or `typ`, a claim missing or
    /// mistyped, or a JWK in `jwks` whose `kid` isn't its thumbprint.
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
    /// The app's JWT isn't signed by the key the statement lists under the
    /// thumbprint its `kid` names, or has no `kid`.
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
    /// Business verified: the statement's `isVerified`.
    pub is_verified: bool,
    pub name: Option<String>,
    pub organization_name: Option<String>,
    pub icon: Option<String>,
    pub is_scam: bool,
    pub is_similar_to: Option<String>,
    /// The app's keys, by RFC 7638 thumbprint (each JWK's `kid`).
    jwks: Vec<(String, PublicKey)>,
}

impl Statement {
    /// Business verified.
    pub fn is_verified(&self) -> bool {
        self.is_verified
    }
}

/// What a statement is checked against.
#[derive(Debug, Clone, Copy)]
pub struct Context<'a> {
    pub keys: &'a TrustedStatementKeys,
    /// Unix seconds.
    pub now_s: u64,
}

/// RFC 7638 thumbprint of a JWK: base64url SHA-256 of its required members
/// in lexicographic order, compact. EC: `crv`, `kty`, `x`, `y`; AKP (RFC
/// 9964): `alg`, `kty`, `pub`. `None` for another `kty` or a member
/// missing.
pub fn thumbprint<'a>(m: impl Fn(&str) -> Option<&'a str>) -> Option<String> {
    // The keys are written in lexicographic order, whatever serde_json's
    // map keeps.
    let canonical = match m("kty")? {
        "EC" => format!(
            r#"{{"crv":{},"kty":"EC","x":{},"y":{}}}"#,
            Value::from(m("crv")?),
            Value::from(m("x")?),
            Value::from(m("y")?),
        ),
        AKP => format!(
            r#"{{"alg":{},"kty":"AKP","pub":{}}}"#,
            Value::from(m("alg")?),
            Value::from(m("pub")?),
        ),
        _ => return None,
    };
    Some(b64u(&Sha256::digest(canonical.as_bytes())))
}

/// A compact JWS's header, claims, signing input, `alg` and signature.
/// `None` unless it has three parts, JSON header and claims (I-JSON), and
/// an `alg` of [`ES384`] or [`ML_DSA_44`] with a signature of its length.
/// Any other `alg`, ES256 included, is rejected.
fn split(jws: &str) -> Option<(Value, Value, &str, &'static str, Vec<u8>)> {
    let mut parts = jws.split('.');
    let (Some(h), Some(c), Some(s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let header = ijson::value(&from_b64u(h).ok()?)?;
    let claims = ijson::value(&from_b64u(c).ok()?)?;
    let signature = from_b64u(s).ok()?;
    let signing_input = &jws[..h.len() + 1 + c.len()];
    let alg = match header.get("alg")?.as_str()? {
        ES384 if signature.len() == ES384_SIG_LEN => ES384,
        ML_DSA_44 if signature.len() == ML_DSA_44_SIG_LEN => ML_DSA_44,
        _ => return None,
    };
    Some((header, claims, signing_input, alg, signature))
}

/// Checks `jws` for the app JWT's `iss`, in `ctx`.
pub fn verify_statement(
    jws: &str,
    iss: &str,
    ctx: &Context<'_>,
) -> Result<Statement, StatementInvalid> {
    use StatementInvalid::*;
    let (header, claims, signing_input, alg, signature) =
        split(jws).ok_or(Malformed)?;
    if header.get("typ").and_then(Value::as_str) != Some(STATEMENT_TYP) {
        return Err(Malformed);
    }
    let kid = header.get("kid").and_then(Value::as_str).ok_or(Malformed)?;
    let key = ctx.keys.get(kid).ok_or(UnknownKey)?;
    if !key.verify(alg, signing_input.as_bytes(), &signature) {
        return Err(BadSignature);
    }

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
    let mut jwks = Vec::new();
    for jwk in claims.get("jwks").and_then(Value::as_array).ok_or(Malformed)? {
        if !jwk.is_object() {
            return Err(Malformed);
        }
        let m = |k: &str| jwk.get(k).and_then(Value::as_str);
        // A key of a type with no thumbprint here can't be used anyway.
        let Some(thumbprint) = thumbprint(m) else {
            continue;
        };
        // Every key's `kid` is its thumbprint, recomputed, never trusted:
        // otherwise the whole statement is rejected.
        if m("kid") != Some(thumbprint.as_str()) {
            return Err(Malformed);
        }
        if let Some(key) = PublicKey::from_jwk(m) {
            jwks.push((thumbprint, key));
        }
    }
    Ok(Statement {
        domain,
        registrable_domain: opt("registrableDomain")?,
        is_verified: claims
            .get("isVerified")
            .and_then(Value::as_bool)
            .ok_or(Malformed)?,
        name: opt("name")?,
        organization_name: opt("organizationName")?,
        icon: opt("icon")?,
        is_scam: flag("isScam")?,
        is_similar_to: opt("isSimilarTo")?,
        jwks,
    })
}

/// Checks that the app's JWT is signed by the statement's key its `kid`
/// names: `kid` must be the RFC 7638 thumbprint of a listed key, and only
/// that key is tried. No `kid`, or one naming no listed key by thumbprint
/// (the app's own name for the key included), is rejected.
pub fn verify_app_jwt(
    jwt: &str,
    statement: &Statement,
) -> Result<(), StatementInvalid> {
    let (header, _, signing_input, alg, signature) =
        split(jwt).ok_or(StatementInvalid::AppKeyMismatch)?;
    let kid = header
        .get("kid")
        .and_then(Value::as_str)
        .ok_or(StatementInvalid::AppKeyMismatch)?;
    let signed =
        statement.jwks.iter().filter(|(t, _)| t == kid).any(|(_, key)| {
            key.verify(alg, signing_input.as_bytes(), &signature)
        });
    signed.then_some(()).ok_or(StatementInvalid::AppKeyMismatch)
}

#[cfg(test)]
pub(crate) mod testing {
    //! Statements and app JWTs signed with test keys.

    use {
        super::*,
        p384::ecdsa::{Signature, SigningKey, signature::Signer as _},
        serde_json::json,
    };

    /// An ML-DSA-44 signing key.
    pub type MlDsaKey = ml_dsa::SigningKey<MlDsa44>;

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
            alg: None,
            crv: Some(CRV.into()),
            x: Some(b64u(p.x().unwrap())),
            y: Some(b64u(p.y().unwrap())),
            public_key: None,
        }
    }

    pub fn mldsa_key(seed: u8) -> MlDsaKey {
        MlDsaKey::from_seed(&[seed; 32].into())
    }

    pub fn mldsa_jwk(key: &MlDsaKey) -> StatementJwk {
        StatementJwk {
            kty: AKP.into(),
            alg: Some(ML_DSA_44.into()),
            crv: None,
            x: None,
            y: None,
            public_key: Some(b64u(
                &ml_dsa::Keypair::verifying_key(key).encode(),
            )),
        }
    }

    /// The JWK as JSON, with a `kid`.
    pub fn jwk_json_kid(k: &StatementJwk, kid: &str) -> Value {
        let mut v = serde_json::to_value(k).unwrap();
        v["kid"] = json!(kid);
        v
    }

    /// The JWK as a statement lists it: `kid` its thumbprint.
    pub fn jwk_json(k: &StatementJwk) -> Value {
        jwk_json_kid(k, &jwk_thumbprint(k))
    }

    pub fn jwk_thumbprint(k: &StatementJwk) -> String {
        thumbprint(|m| k.member(m)).unwrap()
    }

    /// The app key's thumbprint: its `kid` in statements and app JWTs.
    pub fn app_kid() -> String {
        jwk_thumbprint(&jwk(&app_key()))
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

    /// Signs ML-DSA-44 (pure, empty context); `header` should say so.
    pub fn sign_mldsa(key: &MlDsaKey, header: Value, claims: &Value) -> String {
        let input = format!(
            "{}.{}",
            b64u(header.to_string().as_bytes()),
            b64u(claims.to_string().as_bytes())
        );
        let sig = key
            .expanded_key()
            .sign_deterministic(input.as_bytes(), &[])
            .unwrap();
        format!("{input}.{}", b64u(&sig.encode()))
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
            "jwks": [jwk_json(&k)],
            "isVerified": true,
            "name": "App",
            "organizationName": "App Inc.",
            "icon": "https://i",
            "isScam": false,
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
        sign(&app_key(), json!({ "alg": "ES384", "kid": app_kid() }), claims)
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{testing::*, *},
        p384::ecdsa::SigningKey,
        serde_json::json,
    };

    const NOW: u64 = 1_800_000_000;
    const DOMAIN: &str = "app.example.com";

    fn ctx(keys: &TrustedStatementKeys) -> Context<'_> {
        Context { keys, now_s: NOW }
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
        assert!(s.is_verified() && !s.is_scam);
        let jwt = app_jwt(&json!({ "iss": DOMAIN, "sub": "s" }));
        assert_eq!(verify_app_jwt(&jwt, &s), Ok(()));
        // Not Business verified.
        let mut c = claims(DOMAIN, NOW);
        c["isVerified"] = json!(false);
        let s =
            verify_statement(&statement_with(&c), DOMAIN, &ctx(&keys)).unwrap();
        assert!(!s.is_verified());
    }

    #[test]
    fn is_verified_must_be_a_boolean() {
        let keys = trusted_keys();
        for bad in
            [None, Some(json!("verified")), Some(json!(1)), Some(Value::Null)]
        {
            let mut c = claims(DOMAIN, NOW);
            match bad {
                None => {
                    c.as_object_mut().unwrap().remove("isVerified");
                }
                Some(v) => c["isVerified"] = v,
            }
            assert_eq!(
                verify_statement(&statement_with(&c), DOMAIN, &ctx(&keys))
                    .unwrap_err(),
                StatementInvalid::Malformed
            );
        }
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
    fn another_domain() {
        let keys = trusted_keys();
        let jws = statement(DOMAIN, NOW);
        assert_eq!(
            verify_statement(&jws, "evil.example.com", &ctx(&keys))
                .unwrap_err(),
            StatementInvalid::DomainMismatch
        );
    }

    #[test]
    fn an_app_jwt_by_a_key_not_in_the_statement() {
        let keys = trusted_keys();
        let s = verify_statement(&statement(DOMAIN, NOW), DOMAIN, &ctx(&keys))
            .unwrap();
        let claims = json!({ "iss": DOMAIN, "sub": "s" });
        let k = key(0x33);
        let other = sign(
            &k,
            json!({ "alg": "ES384", "kid": jwk_thumbprint(&jwk(&k)) }),
            &claims,
        );
        assert_eq!(
            verify_app_jwt(&other, &s),
            Err(StatementInvalid::AppKeyMismatch)
        );
    }

    #[test]
    fn a_jwk_whose_kid_is_not_its_thumbprint_rejects_the_statement() {
        let keys = trusted_keys();
        let k = jwk(&app_key());
        let other = jwk(&key(0x33));
        for bad in [
            // A made-up kid.
            jwk_json_kid(&k, "app-1"),
            // Another key's thumbprint.
            jwk_json_kid(&k, &jwk_thumbprint(&other)),
            // No kid.
            serde_json::to_value(&k).unwrap(),
        ] {
            let mut c = claims(DOMAIN, NOW);
            // Next to a good one: the whole statement is rejected.
            c["jwks"] = json!([jwk_json(&other), bad]);
            assert_eq!(
                verify_statement(&statement_with(&c), DOMAIN, &ctx(&keys))
                    .unwrap_err(),
                StatementInvalid::Malformed
            );
        }
        // An AKP key's thumbprint covers its `alg` too.
        let pq = mldsa_jwk(&mldsa_key(0xa2));
        let mut c = claims(DOMAIN, NOW);
        c["jwks"] = json!([jwk_json_kid(&pq, &jwk_thumbprint(&k))]);
        assert_eq!(
            verify_statement(&statement_with(&c), DOMAIN, &ctx(&keys))
                .unwrap_err(),
            StatementInvalid::Malformed
        );
        // A `keys` claim, as older statements had, is ignored.
        let mut c = claims(DOMAIN, NOW);
        c["keys"] = json!(["not-its-thumbprint"]);
        let s =
            verify_statement(&statement_with(&c), DOMAIN, &ctx(&keys)).unwrap();
        let jwt = app_jwt(&json!({ "iss": DOMAIN, "sub": "s" }));
        assert_eq!(verify_app_jwt(&jwt, &s), Ok(()));
    }

    #[test]
    fn the_app_jwt_kid_must_be_a_listed_thumbprint() {
        let keys = trusted_keys();
        let (a, b) = (jwk(&app_key()), jwk(&key(0x33)));
        let mut c = claims(DOMAIN, NOW);
        c["jwks"] = json!([jwk_json(&b), jwk_json(&a)]);
        let s =
            verify_statement(&statement_with(&c), DOMAIN, &ctx(&keys)).unwrap();
        let claims = json!({ "iss": DOMAIN, "sub": "s" });
        let by = |key: &SigningKey, kid: Option<String>| {
            let header = match kid {
                Some(kid) => json!({ "alg": "ES384", "kid": kid }),
                None => json!({ "alg": "ES384" }),
            };
            verify_app_jwt(&sign(key, header, &claims), &s)
        };
        let mismatch = Err(StatementInvalid::AppKeyMismatch);
        // Its own thumbprint: accepted.
        assert_eq!(by(&app_key(), Some(jwk_thumbprint(&a))), Ok(()));
        // No kid, or the app's own kid for a listed key: rejected.
        assert_eq!(by(&app_key(), None), mismatch);
        assert_eq!(by(&app_key(), Some("app-1".into())), mismatch);
        // The other listed key's thumbprint: only that key is tried.
        assert_eq!(by(&app_key(), Some(jwk_thumbprint(&b))), mismatch);
        // The thumbprint of a key the statement doesn't list, signed by it.
        let unlisted = key(0x44);
        assert_eq!(
            by(&unlisted, Some(jwk_thumbprint(&jwk(&unlisted)))),
            mismatch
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
        let p256_jwk =
            StatementJwk { crv: Some("P-256".into()), ..jwk(&key(0x51)) };
        let config = HashMap::from([(STATEMENT_KID.to_string(), p256_jwk)]);
        let only_p256 = TrustedStatementKeys::from_config(Some(&config));
        assert_eq!(
            verify_statement(&statement(DOMAIN, NOW), DOMAIN, &ctx(&only_p256))
                .unwrap_err(),
            StatementInvalid::UnknownKey
        );
        // A P-256 app key in the statement isn't used.
        let mut c = claims(DOMAIN, NOW);
        let k = StatementJwk { crv: Some("P-256".into()), ..jwk(&app_key()) };
        c["jwks"] = json!([jwk_json(&k)]);
        let s =
            verify_statement(&statement_with(&c), DOMAIN, &ctx(&keys)).unwrap();
        assert_eq!(
            verify_app_jwt(&app_jwt(&json!({ "iss": DOMAIN, "sub": "s" })), &s),
            Err(StatementInvalid::AppKeyMismatch)
        );
    }

    #[test]
    fn thumbprints_follow_rfc_7638() {
        // RFC 7638: base64url SHA-256 of the required members in
        // lexicographic order, compact. EC: crv, kty, x, y.
        let k = jwk(&app_key());
        let (x, y) = (k.x.clone().unwrap(), k.y.clone().unwrap());
        assert_eq!(x.len(), 64);
        assert_eq!(
            jwk_thumbprint(&k),
            b64u(&Sha256::digest(
                format!(r#"{{"crv":"P-384","kty":"EC","x":"{x}","y":"{y}"}}"#)
                    .as_bytes()
            ))
        );
        // AKP (RFC 9964): alg, kty, pub.
        let k = mldsa_jwk(&mldsa_key(0xa2));
        let public = k.public_key.clone().unwrap();
        assert_eq!(
            jwk_thumbprint(&k),
            b64u(&Sha256::digest(
                format!(
                    r#"{{"alg":"ML-DSA-44","kty":"AKP","pub":"{public}"}}"#
                )
                .as_bytes()
            ))
        );
    }

    /// The shared ML-DSA-44 fixture (Node 24's crypto): an AKP JWK and a JWT
    /// it signed.
    fn fixture() -> (StatementJwk, String) {
        let f: Value = serde_json::from_str(include_str!(
            "../../tests/data/mldsa44-fixture.json"
        ))
        .unwrap();
        (
            serde_json::from_value(f["public_jwk"].clone()).unwrap(),
            f["jws"].as_str().unwrap().to_string(),
        )
    }

    #[test]
    fn ml_dsa_44_known_answer() {
        let (jwk, jws) = fixture();
        let key = PublicKey::from_jwk(|m| jwk.member(m)).unwrap();
        let (_, fixture_claims, input, alg, sig) = split(&jws).unwrap();
        assert_eq!(alg, ML_DSA_44);
        assert_eq!(fixture_claims["iss"], "example.com");
        assert!(key.verify(alg, input.as_bytes(), &sig));
        // One byte changed: in the signature, then in the signed input.
        let mut bad = sig.clone();
        bad[100] ^= 1;
        assert!(!key.verify(alg, input.as_bytes(), &bad));
        let mut bad = input.as_bytes().to_vec();
        bad[input.len() - 2] ^= 1;
        assert!(!key.verify(alg, &bad, &sig));
        // Not under another alg.
        assert!(!key.verify(ES384, input.as_bytes(), &sig));

        // As the app's JWT, with the fixture key in a statement.
        let keys = trusted_keys();
        let mut c = claims(DOMAIN, NOW);
        c["jwks"] = json!([jwk_json(&jwk)]);
        let s =
            verify_statement(&statement_with(&c), DOMAIN, &ctx(&keys)).unwrap();
        assert_eq!(verify_app_jwt(&jws, &s), Ok(()));
        let mut parts: Vec<String> =
            jws.split('.').map(str::to_string).collect();
        let mut sig = from_b64u(&parts[2]).unwrap();
        sig[0] ^= 1;
        parts[2] = b64u(&sig);
        assert_eq!(
            verify_app_jwt(&parts.join("."), &s),
            Err(StatementInvalid::AppKeyMismatch)
        );
    }

    #[test]
    fn an_ml_dsa_44_statement_and_app_key() {
        // WalletConnect signs the statement with ML-DSA-44.
        let st_key = mldsa_key(0x52);
        let config = HashMap::from([
            (STATEMENT_KID.to_string(), jwk(&statement_key())),
            ("pq-1".to_string(), mldsa_jwk(&st_key)),
        ]);
        let keys = TrustedStatementKeys::from_config(Some(&config));
        // Listing an ES384 and an ML-DSA-44 app key.
        let app_pq = mldsa_key(0xa2);
        let mut c = claims(DOMAIN, NOW);
        let (ec, pq) = (jwk(&app_key()), mldsa_jwk(&app_pq));
        c["jwks"] = json!([jwk_json(&ec), jwk_json(&pq)]);
        let st = sign_mldsa(
            &st_key,
            json!({ "alg": ML_DSA_44, "typ": STATEMENT_TYP, "kid": "pq-1" }),
            &c,
        );
        let s = verify_statement(&st, DOMAIN, &ctx(&keys)).unwrap();
        let claims = json!({ "iss": DOMAIN, "sub": "s" });
        // Either app key.
        assert_eq!(verify_app_jwt(&app_jwt(&claims), &s), Ok(()));
        let pq_jwt = sign_mldsa(
            &app_pq,
            json!({ "alg": ML_DSA_44, "kid": jwk_thumbprint(&pq) }),
            &claims,
        );
        assert_eq!(verify_app_jwt(&pq_jwt, &s), Ok(()));
        // Without a kid, or under a kid of the app's own: rejected.
        let pq_no_kid =
            sign_mldsa(&app_pq, json!({ "alg": ML_DSA_44 }), &claims);
        assert_eq!(
            verify_app_jwt(&pq_no_kid, &s),
            Err(StatementInvalid::AppKeyMismatch)
        );
        let pq_own_kid = sign_mldsa(
            &app_pq,
            json!({ "alg": ML_DSA_44, "kid": "pq-app-1" }),
            &claims,
        );
        assert_eq!(
            verify_app_jwt(&pq_own_kid, &s),
            Err(StatementInvalid::AppKeyMismatch)
        );
        // The ML-DSA JWT naming the EC key's kid.
        let wrong_kid = sign_mldsa(
            &app_pq,
            json!({ "alg": ML_DSA_44, "kid": jwk_thumbprint(&ec) }),
            &claims,
        );
        assert_eq!(
            verify_app_jwt(&wrong_kid, &s),
            Err(StatementInvalid::AppKeyMismatch)
        );
        // An ML-DSA-44 statement under the ES384 key's kid: the key's alg
        // must match the header's.
        let mixed = sign_mldsa(
            &st_key,
            json!({ "alg": ML_DSA_44, "typ": STATEMENT_TYP, "kid": STATEMENT_KID }),
            &c,
        );
        assert_eq!(
            verify_statement(&mixed, DOMAIN, &ctx(&keys)).unwrap_err(),
            StatementInvalid::BadSignature
        );
        // Tampered.
        let mut parts: Vec<String> =
            st.split('.').map(str::to_string).collect();
        let mut tampered = c.clone();
        tampered["name"] = json!("Bank");
        parts[1] = b64u(tampered.to_string().as_bytes());
        assert_eq!(
            verify_statement(&parts.join("."), DOMAIN, &ctx(&keys))
                .unwrap_err(),
            StatementInvalid::BadSignature
        );
        // An ML-DSA signature labelled ES384: wrong length, malformed.
        let relabelled = sign_mldsa(
            &st_key,
            json!({ "alg": ES384, "typ": STATEMENT_TYP, "kid": "pq-1" }),
            &c,
        );
        assert_eq!(
            verify_statement(&relabelled, DOMAIN, &ctx(&keys)).unwrap_err(),
            StatementInvalid::Malformed
        );
    }

    #[test]
    fn jwks_that_are_not_ml_dsa_44_or_p_384() {
        let bad = [
            // AKP of another parameter set, or without an alg.
            StatementJwk {
                alg: Some("ML-DSA-65".into()),
                ..mldsa_jwk(&mldsa_key(1))
            },
            StatementJwk { alg: None, ..mldsa_jwk(&mldsa_key(1)) },
            // A public key of the wrong length.
            StatementJwk {
                public_key: Some(b64u(&[0; 1311])),
                ..mldsa_jwk(&mldsa_key(1))
            },
            // EC labelled with another alg.
            StatementJwk { alg: Some(ML_DSA_44.into()), ..jwk(&key(1)) },
            StatementJwk { alg: Some("ES256".into()), ..jwk(&key(1)) },
        ];
        for k in bad {
            assert!(PublicKey::from_jwk(|m| k.member(m)).is_none(), "{k:?}");
        }
        let ok = StatementJwk { alg: Some(ES384.into()), ..jwk(&key(1)) };
        assert!(PublicKey::from_jwk(|m| ok.member(m)).is_some());
    }
}
