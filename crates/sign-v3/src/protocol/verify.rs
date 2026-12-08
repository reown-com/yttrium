//! Verify v4 App Signatures.
//!
//! The app's backend signs each outgoing message as a JWT, the
//! `appSignature`, which the app sends next to the message. The Relay
//! verifies it against the app's domain and hands the wallet `appMetadata`,
//! with the JWT verbatim as `appMetadata.appSignature` and WalletConnect's
//! signed identity statement as `appMetadata.statement`. The wallet checks
//! that the JWT is bound to the message it got (`sub`), and takes the app's
//! identity only from the statement, once the statement and the JWT's
//! signature check out ([`super::statement`]). With a statement, the Relay
//! sends nothing else; without one, only its scam warnings (`isScam`,
//! `isSimilarTo`, when flagged), which are all the wallet reads besides.
//!
//! What the claims cover:
//! - `sub`: base64url, no padding, of SHA-256 over the plaintext JSON-RPC
//!   bytes. They are the bytes the SDK serializes the JSON-RPC object to,
//!   before any sealing: for a monitored message, exactly the base64url
//!   decoded `payload`; for a sealed one, the bytes the payload decrypts to.
//! - `cnx`: the connection the signature is for, see
//!   [`crate::host::AppSignatureRequest::cnx`]. The Relay checks it; the wallet
//!   doesn't need to, as it only ever gets a signature the Relay accepted for
//!   this connection.
//! - `iss`: the app's domain. The wallet pins a session to the first domain
//!   that signs on it ([`check_pinned_domain`]).
//!
//! No claim covers the ciphertext: the app's backend couldn't check one, and
//! `sub` already binds the signature to the content. Other claims, such as a
//! `cth` older POC clients sent, are ignored.

use {
    super::{
        encoding::{b64u, from_b64u},
        ijson,
        statement::{self, StatementInvalid},
    },
    serde::{Deserialize, Serialize},
    serde_json::Value,
    sha2::{Digest, Sha256},
};

/// base64url (no padding) SHA-256, the encoding of `sub`.
pub fn hash_b64u(bytes: &[u8]) -> String {
    b64u(&Sha256::digest(bytes))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSignatureClaims {
    pub sub: String,
    pub exp: Option<u64>,
    /// The app's domain, as the Relay verified it.
    pub iss: Option<String>,
}

/// Decodes the JWT's claims without checking its signature: the Relay did.
pub fn decode_claims(jwt: &str) -> Option<AppSignatureClaims> {
    let mut parts = jwt.split('.');
    let (Some(_), Some(claims), Some(_), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let v = ijson::value(&from_b64u(claims.trim_end_matches('=')).ok()?)?;
    Some(AppSignatureClaims {
        sub: v.get("sub")?.as_str()?.into(),
        exp: v.get("exp").and_then(Value::as_u64),
        iss: v.get("iss").and_then(Value::as_str).map(str::to_string),
    })
}

/// How long before its `exp` the app treats its own JWT as expired, so it
/// isn't sent just as it lapses.
pub const EXPIRY_MARGIN_S: u64 = 10;

/// App side, before a retry: is this JWT expired, or about to be? Only the
/// sender looks at `exp`. The wallet never does: a request's expiry is its
/// own `deadline`.
pub fn is_expired(jwt: &str, now_s: u64) -> bool {
    decode_claims(jwt)
        .and_then(|c| c.exp)
        .is_some_and(|exp| exp <= now_s + EXPIRY_MARGIN_S)
}

/// What the Relay says about the app: with a statement, the app's JWT and
/// the statement only; without, only its scam warnings, when flagged. Any
/// other field (older Relays sent `origin`, `name`, `icon`,
/// `organizationName` and `isVerified` too) is ignored: the identity comes
/// only from the statement.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppMetadata {
    /// The app's JWT, verbatim. Kept out of `AppVerification`: the wallet
    /// only needs what it proves.
    pub app_signature: Option<String>,
    /// Absent unless flagged.
    pub is_scam: Option<bool>,
    /// Absent unless flagged.
    pub is_similar_to: Option<String>,
    /// WalletConnect's identity statement, verbatim.
    pub statement: Option<String>,
}

impl AppMetadata {
    /// Field by field, so one odd field doesn't lose the others.
    pub fn from_value(v: &Value) -> Option<Self> {
        if !v.is_object() {
            return None;
        }
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let b = |k: &str| v.get(k).and_then(Value::as_bool);
        Some(Self {
            app_signature: s("appSignature"),
            is_scam: b("isScam"),
            is_similar_to: s("isSimilarTo"),
            statement: s("statement"),
        })
    }
}

/// What the wallet shows about the app: the identity comes from
/// WalletConnect's statement in the Relay's `appMetadata`, after the SDK
/// checked the statement, the app's signature, and that the signature is for
/// this message; the scam warnings from it or from the Relay. Never from the
/// app's own metadata. The wallet shows what's present.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
#[serde(rename_all = "camelCase")]
pub struct AppVerification {
    /// The domain the Relay verified the signature for, e.g.
    /// `app.uniswap.org`. Always the ASCII form (punycode for an
    /// internationalised name, e.g. `app.xn--uniswp-7nf.org`), never Unicode,
    /// so look-alike characters can't pass for another domain.
    ///
    /// Display rule: show this ASCII form, never a Unicode rendering of it.
    /// Never truncate `registrable_domain`, and emphasise it (e.g. bold)
    /// within `domain`: it's the part that says who controls the domain.
    /// Truncate only the labels to its left, if anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// `domain`'s registrable domain (eTLD+1), e.g. `uniswap.org` for
    /// `app.uniswap.org`, or `alice.github.io`: the identity statement's
    /// `registrableDomain`, which WalletConnect computes from the Public
    /// Suffix List (private suffixes included). ASCII, like `domain`. Absent
    /// without a valid statement, when the statement has none (an IP address,
    /// a bare public suffix), or when it isn't `domain` or a parent of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registrable_domain: Option<String>,
    /// Only when WalletConnect reviewed the app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Only when WalletConnect reviewed the app; hosted by WalletConnect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// The business WalletConnect reviewed behind the app, only with
    /// `is_verified` (Business verified). Show "`name` · by
    /// `organization_name` ✓".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization_name: Option<String>,
    #[serde(default)]
    pub is_verified: bool,
    #[serde(default)]
    pub is_scam: bool,
    /// A domain this app looks like.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_similar_to: Option<String>,
}

/// The JSON-RPC error code a wallet answers a request it dropped for its App
/// Signature with: `{ code: -32600, message }`, `message` being
/// `app_signature_mismatch`, `app_signature_required` or
/// `app_signature_domain_changed`.
pub const APP_SIGNATURE_MISMATCH_CODE: i64 = -32600;

/// The app's signature is not for this message: `sub` differs, or the JWT
/// doesn't decode. The message is dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("app_signature_mismatch")]
pub struct AppSignatureMismatch;

/// Is the JWT bound to this plaintext: is `sub` its hash?
pub fn is_bound(jwt: &str, plaintext: &[u8]) -> bool {
    decode_claims(jwt).is_some_and(|c| c.sub == hash_b64u(plaintext))
}

/// The domain a received message's App Signature is for: its `iss`. `None`
/// when unsigned. The Relay only delivers a signature it accepted, so `iss`
/// is a domain it verified; call it after [`app_verification`] checked `sub`.
pub fn signed_domain(app_metadata: Option<&Value>) -> Option<String> {
    let md = app_metadata.and_then(AppMetadata::from_value)?;
    decode_claims(md.app_signature.as_deref()?)?.iss
}

/// Why the wallet dropped a request on a session pinned to a domain.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PinnedDomainError {
    /// Unsigned, on a session pinned to `pinned`:
    /// `app_signature_required`.
    #[error("app_signature_required")]
    Required { pinned: String },
    /// Signed by `signed_by`, on a session pinned to `pinned`:
    /// `app_signature_domain_changed`.
    #[error("app_signature_domain_changed")]
    DomainChanged { pinned: String, signed_by: String },
}

impl PinnedDomainError {
    /// The error code: the JSON-RPC error's `message`, and the event's type.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Required { .. } => "app_signature_required",
            Self::DomainChanged { .. } => "app_signature_domain_changed",
        }
    }
}

/// Wallet side: a session stays signed. It is pinned to the first domain that
/// signs on it: the proposal's `iss` if it was signed, else the `iss` of the
/// first accepted signed request. Once pinned, a request that is unsigned, or
/// signed for another domain, is refused. Before, an unsigned request passes
/// (shown as unverified). `signed_by` is the request's [`signed_domain`].
/// `Ok(true)` when this request pinned the session: persist `pinned`.
pub fn check_pinned_domain(
    pinned: &mut Option<String>,
    signed_by: Option<&str>,
) -> Result<bool, PinnedDomainError> {
    match (pinned.as_deref(), signed_by) {
        (None, None) => Ok(false),
        (None, Some(domain)) => {
            *pinned = Some(domain.to_string());
            Ok(true)
        }
        (Some(pin), None) => {
            Err(PinnedDomainError::Required { pinned: pin.to_string() })
        }
        (Some(pin), Some(domain)) if pin == domain => Ok(false),
        (Some(pin), Some(domain)) => Err(PinnedDomainError::DomainChanged {
            pinned: pin.to_string(),
            signed_by: domain.to_string(),
        }),
    }
}

/// The hostname of an origin (or bare host), lowercase, in its ASCII form:
/// `https://App.Example.com:443` → `app.example.com`, and an internationalised
/// name as punycode (UTS #46), never Unicode. `None` without a valid hostname.
pub fn ascii_domain(origin: &str) -> Option<String> {
    let rest = origin.split_once("://").map_or(origin, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = match authority.strip_prefix('[') {
        // IPv6: `[::1]:443` → `::1`.
        Some(v6) => return v6.split(']').next().map(str::to_ascii_lowercase),
        None => authority.split(':').next().unwrap_or_default(),
    };
    idna::domain_to_ascii(host).ok().filter(|h| !h.is_empty())
}

/// The registrable domain a statement names for the ASCII hostname
/// `domain`, in its ASCII form: `None` unless it is `domain` or a parent of
/// it, so a wallet never emphasises something `domain` doesn't end with.
pub fn registrable_domain(domain: &str, claimed: &str) -> Option<String> {
    let claimed = ascii_domain(claimed)?;
    let within = domain == claimed
        || domain
            .strip_suffix(&claimed)
            .is_some_and(|rest| rest.ends_with('.'));
    within.then_some(claimed)
}

/// The verification of one received message or proposal. `plaintext` is the
/// JSON-RPC bytes after decoding or decrypting. With the verification, why
/// the statement didn't establish the app's identity, when it was signed but
/// shows as unverified.
///
/// Unsigned: no identity, only the Relay's scam warnings. Signed for another
/// message (`sub`): [`AppSignatureMismatch`]. Signed, with a statement that
/// checks out and a JWT one of its keys signed: the identity from the
/// statement. Signed otherwise (no statement, an invalid or expired one, or
/// the JWT signed by a key it doesn't list): no identity, only the warnings.
/// Warnings only ever take trust away, so the Relay's and the statement's
/// are both kept.
pub fn app_verification(
    app_metadata: Option<&Value>,
    plaintext: &[u8],
    ctx: &statement::Context<'_>,
) -> Result<(AppVerification, Option<StatementInvalid>), AppSignatureMismatch> {
    let md = app_metadata.and_then(AppMetadata::from_value).unwrap_or_default();
    let screening = AppVerification {
        is_scam: md.is_scam.unwrap_or(false),
        is_similar_to: md.is_similar_to.clone(),
        ..Default::default()
    };
    let Some(jwt) = md.app_signature.as_deref() else {
        // Unsigned: no identity, only the warnings.
        return Ok((screening, None));
    };
    if !is_bound(jwt, plaintext) {
        return Err(AppSignatureMismatch);
    }
    let checked = (|| {
        let iss = decode_claims(jwt)
            .and_then(|c| c.iss)
            .ok_or(StatementInvalid::Malformed)?;
        let st = md.statement.as_deref().ok_or(StatementInvalid::Missing)?;
        let st = statement::verify_statement(st, &iss, ctx)?;
        statement::verify_app_jwt(jwt, &st)?;
        Ok(st)
    })();
    let st = match checked {
        Ok(st) => st,
        Err(invalid) => return Ok((screening, Some(invalid))),
    };
    let domain = ascii_domain(&st.domain);
    let is_verified = st.is_verified();
    Ok((
        AppVerification {
            registrable_domain: domain
                .as_deref()
                .zip(st.registrable_domain.as_deref())
                .and_then(|(d, r)| registrable_domain(d, r)),
            domain,
            name: st.name,
            icon: st.icon,
            // A business name stands for Business verified: never without it.
            organization_name: st.organization_name.filter(|_| is_verified),
            is_verified,
            is_scam: st.is_scam || screening.is_scam,
            is_similar_to: st.is_similar_to.or(screening.is_similar_to),
        },
        None,
    ))
}

#[cfg(test)]
mod tests {
    use {super::*, serde_json::json};

    fn jwt(claims: Value) -> String {
        format!(
            "{}.{}.{}",
            b64u(br#"{"alg":"ES384","typ":"JWT"}"#),
            b64u(claims.to_string().as_bytes()),
            b64u(b"not checked")
        )
    }

    const RPC: &[u8] = br#"{"id":1,"jsonrpc":"2.0","method":"wc_sessionRequest","params":{"chainId":"eip155:1","request":{"method":"personal_sign","params":["0x68656c6c6f","0xabc"]}}}"#;

    #[test]
    fn hashes_are_base64url_sha256_without_padding() {
        // SHA-256("abc"), RFC 6234.
        assert_eq!(
            hash_b64u(b"abc"),
            b64u(
                &hex::decode(
                    "ba7816bf8f01cfea414140de5dae2223\
                     b00361a396177a9cb410ff61f20015ad"
                )
                .unwrap()
            )
        );
        assert_eq!(
            hash_b64u(b"abc"),
            "ungWv48Bz-pBQUDeXa4iI7ADYaOWF3qctBD_YfIAFa0"
        );
        assert!(!hash_b64u(RPC).contains('='));
    }

    #[test]
    fn decodes_claims_without_checking_the_signature() {
        let c = decode_claims(&jwt(
            json!({ "iss": "app.example", "sub": "s", "cth": "c", "exp": 1 }),
        ))
        .unwrap();
        assert_eq!(c.sub, "s");
        assert!(decode_claims("a.b").is_none());
        assert!(decode_claims("a.b.c.d").is_none());
        assert!(decode_claims(&jwt(json!({ "iss": "x" }))).is_none());
        // Any `cth`, even a mistyped one, is ignored.
        assert!(decode_claims(&jwt(json!({ "sub": "s", "cth": 1 }))).is_some());
    }

    /// `appMetadata` as the Relay delivers it, with the JWT inside.
    fn signed(sig: &str, mut md: Value) -> Value {
        md["appSignature"] = sig.into();
        md
    }

    use crate::protocol::statement::{
        StatementJwk, TrustedStatementKeys,
        testing::{self, app_jwt, statement, statement_with},
    };

    const NOW: u64 = 1_800_000_000;
    const DOMAIN: &str = "app.example.com";

    fn keys() -> TrustedStatementKeys {
        TrustedStatementKeys::from_config(Some(&testing::trusted()))
    }

    /// The verification at [`NOW`], with the test statement key trusted.
    fn check(
        md: &Value,
        plaintext: &[u8],
    ) -> Result<(AppVerification, Option<StatementInvalid>), AppSignatureMismatch>
    {
        let keys = keys();
        let ctx = statement::Context { keys: &keys, now_s: NOW };
        app_verification(Some(md), plaintext, &ctx)
    }

    /// A signed request from [`DOMAIN`] by the app key, bound to `RPC`.
    fn good_sig() -> String {
        app_jwt(&json!({ "iss": DOMAIN, "sub": hash_b64u(RPC) }))
    }

    fn business_verified() -> AppVerification {
        AppVerification {
            domain: Some(DOMAIN.into()),
            registrable_domain: Some("example.com".into()),
            name: Some("App".into()),
            icon: Some("https://i".into()),
            organization_name: Some("App Inc.".into()),
            is_verified: true,
            ..Default::default()
        }
    }

    #[test]
    fn app_metadata_with_only_the_signature_and_statement() {
        // What the Relay sends now: no plain identity fields.
        let md =
            signed(&good_sig(), json!({ "statement": statement(DOMAIN, NOW) }));
        let parsed = AppMetadata::from_value(&md).unwrap();
        assert_eq!(
            parsed,
            AppMetadata {
                app_signature: Some(good_sig()),
                statement: Some(statement(DOMAIN, NOW)),
                ..Default::default()
            }
        );
        assert_eq!(check(&md, RPC).unwrap(), (business_verified(), None));
        // Unsigned and flagged: only the warnings.
        let md = json!({ "isScam": true, "isSimilarTo": "bank.example" });
        assert_eq!(check(&md, RPC).unwrap(), (default_with_warnings(), None));
    }

    #[test]
    fn the_identity_comes_from_the_statement_only() {
        // An older Relay's plain fields say something else: ignored.
        let md = signed(
            &good_sig(),
            json!({ "origin": "https://bank.example", "name": "Bank", "isVerified": false, "statement": statement(DOMAIN, NOW) }),
        );
        assert_eq!(check(&md, RPC).unwrap(), (business_verified(), None));

        // Not Business verified: the domain only.
        let mut c = testing::claims(DOMAIN, NOW);
        c["isVerified"] = json!(false);
        c.as_object_mut().unwrap().remove("name");
        c.as_object_mut().unwrap().remove("icon");
        // A business name without Business verified isn't shown.
        let md =
            signed(&good_sig(), json!({ "statement": statement_with(&c) }));
        assert_eq!(
            check(&md, RPC).unwrap().0,
            AppVerification {
                domain: Some(DOMAIN.into()),
                registrable_domain: Some("example.com".into()),
                ..Default::default()
            }
        );
    }

    #[test]
    fn warnings_from_either_are_kept() {
        let mut c = testing::claims(DOMAIN, NOW);
        c["isScam"] = json!(true);
        let md =
            signed(&good_sig(), json!({ "statement": statement_with(&c) }));
        assert!(check(&md, RPC).unwrap().0.is_scam);
        // The Relay's only reduce trust, so they count too.
        let md = signed(
            &good_sig(),
            json!({ "isScam": true, "isSimilarTo": "app.exarnple.com", "statement": statement(DOMAIN, NOW) }),
        );
        let (v, invalid) = check(&md, RPC).unwrap();
        assert_eq!(invalid, None);
        assert!(v.is_scam && v.is_verified);
        assert_eq!(v.is_similar_to.as_deref(), Some("app.exarnple.com"));
    }

    /// The default wallet view, with the Relay's warnings.
    fn default_with_warnings() -> AppVerification {
        AppVerification {
            is_scam: true,
            is_similar_to: Some("bank.example".into()),
            ..Default::default()
        }
    }

    #[test]
    fn without_a_valid_statement_the_app_is_unverified() {
        let relay = |st: Option<String>| {
            let mut md = json!({ "origin": "https://app.example.com", "name": "App", "isVerified": true, "isScam": true, "isSimilarTo": "bank.example" });
            if let Some(st) = st {
                md["statement"] = st.into();
            }
            signed(&good_sig(), md)
        };
        let reason = |st| {
            let (v, invalid) = check(&relay(st), RPC).unwrap();
            assert_eq!(v, default_with_warnings());
            invalid.unwrap()
        };
        assert_eq!(reason(None), StatementInvalid::Missing);
        assert_eq!(reason(Some("garbage".into())), StatementInvalid::Malformed);
        // A tampered field.
        let jws = statement(DOMAIN, NOW);
        let mut parts: Vec<String> =
            jws.split('.').map(str::to_string).collect();
        let mut c = testing::claims(DOMAIN, NOW);
        c["name"] = json!("Bank");
        parts[1] = b64u(c.to_string().as_bytes());
        assert_eq!(
            reason(Some(parts.join("."))),
            StatementInvalid::BadSignature
        );
        // Expired.
        assert_eq!(
            reason(Some(statement(DOMAIN, NOW - 600 - 60))),
            StatementInvalid::Expired
        );
        // For another domain than the JWT's `iss`.
        assert_eq!(
            reason(Some(statement("other.example.com", NOW))),
            StatementInvalid::DomainMismatch
        );
        // The app's JWT signed by a key the statement doesn't list: `sub` is
        // still checked, and passes, but there's no identity.
        let other = testing::sign(
            &testing::key(0x33),
            json!({
                "alg": "ES384",
                "kid": testing::jwk_thumbprint(&testing::jwk(&testing::key(0x33))),
            }),
            &json!({ "iss": DOMAIN, "sub": hash_b64u(RPC) }),
        );
        let md = json!({ "appSignature": other, "statement": statement(DOMAIN, NOW), "isScam": true, "isSimilarTo": "bank.example" });
        assert_eq!(
            check(&md, RPC).unwrap(),
            (default_with_warnings(), Some(StatementInvalid::AppKeyMismatch))
        );
        // Signed by a key the wallet doesn't trust.
        let keys = TrustedStatementKeys::from_config(Some(
            &std::collections::HashMap::<String, StatementJwk>::new(),
        ));
        let ctx = statement::Context { keys: &keys, now_s: NOW };
        assert_eq!(
            app_verification(
                Some(&relay(Some(statement(DOMAIN, NOW)))),
                RPC,
                &ctx
            )
            .unwrap()
            .1,
            Some(StatementInvalid::UnknownKey)
        );
    }

    #[test]
    fn the_domain_is_ascii() {
        // A Cyrillic look-alike of uniswap.org comes out as punycode.
        assert_eq!(
            ascii_domain("https://app.unisw\u{430}p.org").as_deref(),
            Some("app.xn--uniswp-7nf.org")
        );
        assert_eq!(
            ascii_domain("https://app.xn--uniswp-7nf.org"),
            ascii_domain("https://app.unisw\u{430}p.org")
        );
        assert_eq!(
            ascii_domain("https://Swap.App.Uniswap.ORG:8443/x").as_deref(),
            Some("swap.app.uniswap.org")
        );
        assert_eq!(
            ascii_domain("https://192.168.0.1").as_deref(),
            Some("192.168.0.1")
        );
        assert_eq!(ascii_domain("https://[::1]:443").as_deref(), Some("::1"));
        // A bare host.
        assert_eq!(
            ascii_domain("app.example.com").as_deref(),
            Some("app.example.com")
        );
    }

    #[test]
    fn the_registrable_domain_comes_from_the_statement() {
        let with = |domain: &str, registrable: Option<&str>| {
            let mut c = testing::claims(domain, NOW);
            match registrable {
                Some(r) => c["registrableDomain"] = json!(r),
                None => {
                    c.as_object_mut().unwrap().remove("registrableDomain");
                }
            }
            let sig = app_jwt(&json!({ "iss": domain, "sub": hash_b64u(RPC) }));
            let md = signed(&sig, json!({ "statement": statement_with(&c) }));
            let v = check(&md, RPC).unwrap().0;
            (v.domain, v.registrable_domain)
        };
        let some = |d: &str, r: &str| (Some(d.into()), Some(r.into()));
        assert_eq!(
            with(DOMAIN, Some("example.com")),
            some(DOMAIN, "example.com")
        );
        // Taken as signed: the SDK has no Public Suffix List of its own.
        assert_eq!(
            with("shop.example.co.uk", Some("example.co.uk")),
            some("shop.example.co.uk", "example.co.uk")
        );
        assert_eq!(
            with("alice.github.io", Some("alice.github.io")),
            some("alice.github.io", "alice.github.io")
        );
        assert_eq!(
            with("app.xn--uniswp-7nf.org", Some("xn--uniswp-7nf.org")),
            some("app.xn--uniswp-7nf.org", "xn--uniswp-7nf.org")
        );
        // In its ASCII form, even if the claim isn't.
        assert_eq!(
            with("app.xn--uniswp-7nf.org", Some("unisw\u{430}p.org")),
            some("app.xn--uniswp-7nf.org", "xn--uniswp-7nf.org")
        );
        // Absent: none (an IP address, a bare suffix, an older statement).
        assert_eq!(with(DOMAIN, None), (Some(DOMAIN.into()), None));
        // Not the domain or a parent of it: dropped.
        assert_eq!(
            with(DOMAIN, Some("other.com")),
            (Some(DOMAIN.into()), None)
        );
        assert_eq!(
            with(DOMAIN, Some("ample.com")),
            (Some(DOMAIN.into()), None)
        );
        // Without a valid statement: none, like the rest of the identity.
        let sig = app_jwt(&json!({ "iss": DOMAIN, "sub": hash_b64u(RPC) }));
        let md = signed(&sig, json!({ "origin": "https://app.example.com" }));
        assert_eq!(check(&md, RPC).unwrap().0.registrable_domain, None);
    }

    #[test]
    fn the_wallet_never_checks_the_apps_exp() {
        // Long expired: the wallet only checks what the JWT is bound to.
        let sig =
            app_jwt(&json!({ "iss": DOMAIN, "sub": hash_b64u(RPC), "exp": 1 }));
        let md = signed(&sig, json!({ "statement": statement(DOMAIN, NOW) }));
        assert_eq!(check(&md, RPC).unwrap().0.domain.as_deref(), Some(DOMAIN));
        assert!(is_expired(&sig, 1_000));
        let fresh = jwt(json!({ "sub": "s", "exp": 2_000 }));
        assert!(!is_expired(&fresh, 1_000));
        assert!(is_expired(&fresh, 1_995));
        assert!(!is_expired(&jwt(json!({ "sub": "s" })), 1_000));
    }

    #[test]
    fn unsigned_requests_keep_only_screening() {
        let md = json!({ "origin": "https://evil.example", "name": "Bank", "icon": "i", "isVerified": true, "isScam": true, "isSimilarTo": "bank.example", "statement": statement(DOMAIN, NOW) });
        assert_eq!(check(&md, RPC).unwrap(), (default_with_warnings(), None));
        let keys = keys();
        let ctx = statement::Context { keys: &keys, now_s: NOW };
        assert_eq!(
            app_verification(None, RPC, &ctx).unwrap(),
            (AppVerification::default(), None)
        );
    }

    #[test]
    fn a_mismatched_sub_is_an_error() {
        let md = json!({ "statement": statement(DOMAIN, NOW) });
        let other = app_jwt(
            &json!({ "iss": DOMAIN, "sub": hash_b64u(b"another request") }),
        );
        assert_eq!(
            check(&signed(&other, md.clone()), RPC),
            Err(AppSignatureMismatch)
        );
        // One byte of difference: a re-serialized request doesn't match.
        let respaced =
            String::from_utf8(RPC.to_vec()).unwrap().replacen(":", ": ", 1);
        let sig = app_jwt(
            &json!({ "iss": DOMAIN, "sub": hash_b64u(respaced.as_bytes()) }),
        );
        assert_eq!(
            check(&signed(&sig, md.clone()), RPC),
            Err(AppSignatureMismatch)
        );
        for garbage in ["", "x", "a.b.c", "a.!!!.c"] {
            assert_eq!(
                check(&signed(garbage, md.clone()), RPC),
                Err(AppSignatureMismatch)
            );
        }
    }

    #[test]
    fn a_cth_is_ignored() {
        // Older POC clients sent a `cth` over the ciphertext: whatever it
        // covers, only `sub` decides.
        let md = json!({ "statement": statement(DOMAIN, NOW) });
        for cth in [hash_b64u(b"opaque ciphertext"), hash_b64u(b"other")] {
            let sig = app_jwt(
                &json!({ "iss": DOMAIN, "sub": hash_b64u(RPC), "cth": cth }),
            );
            assert_eq!(
                check(&signed(&sig, md.clone()), RPC)
                    .unwrap()
                    .0
                    .domain
                    .as_deref(),
                Some(DOMAIN)
            );
        }
    }

    #[test]
    fn signed_domain_is_the_iss() {
        let sig = jwt(json!({ "iss": "app.example", "sub": hash_b64u(RPC) }));
        assert_eq!(
            signed_domain(Some(&signed(&sig, json!({})))).as_deref(),
            Some("app.example")
        );
        assert_eq!(
            signed_domain(Some(&json!({ "origin": "https://a" }))),
            None
        );
        assert_eq!(signed_domain(None), None);
        let no_iss = jwt(json!({ "sub": hash_b64u(RPC) }));
        assert_eq!(signed_domain(Some(&signed(&no_iss, json!({})))), None);
    }

    #[test]
    fn a_session_is_pinned_to_the_first_signing_domain() {
        // Unpinned: unsigned passes and pins nothing.
        let mut pin = None;
        assert_eq!(check_pinned_domain(&mut pin, None), Ok(false));
        assert_eq!(pin, None);
        // The first signed request pins.
        assert_eq!(
            check_pinned_domain(&mut pin, Some("app.example")),
            Ok(true)
        );
        assert_eq!(pin.as_deref(), Some("app.example"));
        // Same domain: passes, nothing new to persist.
        assert_eq!(
            check_pinned_domain(&mut pin, Some("app.example")),
            Ok(false)
        );
        // Unsigned once pinned: required.
        let e = check_pinned_domain(&mut pin, None).unwrap_err();
        assert_eq!(
            e,
            PinnedDomainError::Required { pinned: "app.example".into() }
        );
        assert_eq!(e.code(), "app_signature_required");
        // Another domain: refused, and the pin stays.
        let e =
            check_pinned_domain(&mut pin, Some("evil.example")).unwrap_err();
        assert_eq!(
            e,
            PinnedDomainError::DomainChanged {
                pinned: "app.example".into(),
                signed_by: "evil.example".into()
            }
        );
        assert_eq!(e.code(), "app_signature_domain_changed");
        assert_eq!(pin.as_deref(), Some("app.example"));
    }

    #[test]
    fn serializes_as_the_wallet_ui_shape() {
        let v = AppVerification {
            domain: Some("app.example.com".into()),
            registrable_domain: Some("example.com".into()),
            name: Some("App".into()),
            organization_name: Some("Example Inc.".into()),
            is_verified: true,
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&v).unwrap(),
            json!({ "domain": "app.example.com", "registrableDomain": "example.com", "name": "App", "organizationName": "Example Inc.", "isVerified": true, "isScam": false })
        );
        assert_eq!(
            serde_json::to_value(AppVerification::default()).unwrap(),
            json!({ "isVerified": false, "isScam": false })
        );
    }
}
