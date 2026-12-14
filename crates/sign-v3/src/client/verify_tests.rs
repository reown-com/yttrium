//! Verify v4 App Signatures through the client, against an in-memory Relay:
//! the app signs exactly the bytes it sends, and the wallet checks them.

use {
    crate::{
        AppSignatureError, AppSignatureRequest, AppSigner, Listener,
        MemoryStorage, Namespace, Namespaces, ProposalParams, RpcRequest,
        SignClient, SignConfig, SignEvent, TagCheck,
        protocol::{
            encoding::{b64u, from_b64u},
            statement,
            types::{DappIntent, Metadata, Mode, PeerRequirement},
            verify::{decode_claims, hash_b64u},
        },
        transport::{
            HttpClient, HttpError, HttpRequest, HttpResponse, StreamResponse,
        },
    },
    serde_json::{Value, json},
    std::{
        sync::{Arc, Mutex},
        time::Duration,
    },
};

const CONNECTION_ID: &str = "09178356979748733185";

/// Records every call; answers create with a connection and fetch with
/// whatever the test set.
#[derive(Default)]
struct FakeRelay {
    calls: Mutex<Vec<(String, String, Value)>>,
    fetch: Mutex<Value>,
}

impl FakeRelay {
    fn bodies(&self, method: &str, path: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, p, _)| m == method && p == path)
            .map(|(_, _, b)| b.clone())
            .collect()
    }

    async fn wait_for(&self, method: &str, path: &str, n: usize) -> Value {
        for _ in 0..200 {
            if let Some(b) = self.bodies(method, path).get(n - 1) {
                return b.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no {method} {path} #{n}");
    }
}

#[async_trait::async_trait]
impl HttpClient for FakeRelay {
    async fn request(
        &self,
        req: HttpRequest,
    ) -> Result<HttpResponse, HttpError> {
        let path = req
            .url
            .trim_start_matches("https://relay.test")
            .split('?')
            .next()
            .unwrap()
            .to_string();
        let body = req
            .body
            .as_deref()
            .and_then(|b| serde_json::from_slice(b).ok())
            .unwrap_or(Value::Null);
        self.calls.lock().unwrap().push((
            req.method.into(),
            path.clone(),
            body,
        ));
        let res = match (req.method, path.as_str()) {
            ("POST", "/v3/connections") => json!({
                "connectionId": CONNECTION_ID,
                "expiresAt": crate::rt::now_ms() / 1000 + 300,
            }),
            ("GET", _) => self.fetch.lock().unwrap().clone(),
            _ => {
                return Ok(HttpResponse {
                    status: 204,
                    retry_after_s: None,
                    body: vec![],
                });
            }
        };
        Ok(HttpResponse {
            status: 200,
            retry_after_s: None,
            body: serde_json::to_vec(&res).unwrap(),
        })
    }

    async fn stream(
        &self,
        _: HttpRequest,
    ) -> Result<StreamResponse, HttpError> {
        Err(HttpError::Network("no poll in tests".into()))
    }
}

/// Stands in for the app's backend: signs `sub` over the request string as
/// given.
#[derive(Default)]
struct TestSigner {
    seen: Mutex<Vec<AppSignatureRequest>>,
    fail: bool,
}

fn jwt(sub: &str) -> String {
    jwt_by("app.example", sub)
}

/// Signed by the app key the test statements list.
fn jwt_by(iss: &str, sub: &str) -> String {
    statement::testing::app_jwt(
        &json!({ "iss": iss, "sub": sub, "exp": 4102444800u64 }),
    )
}

fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// WalletConnect's statement for `domain`, by the test statement key the
/// test clients trust: Business verified as "App" by "App Inc.".
fn statement_for(domain: &str) -> String {
    statement::testing::statement(domain, now_s())
}

/// The `name`, `url` and `icons` a wallet sees in an app's metadata.
fn identity(m: &Metadata) -> (&str, &str, Vec<&str>) {
    (&m.name, &m.url, m.icons.iter().map(String::as_str).collect())
}

/// What a valid test statement for `app.example` shows.
fn shown_by_statement() -> (&'static str, &'static str, Vec<&'static str>) {
    ("App", "https://app.example", vec!["https://i"])
}

/// No verified identity: empty, never the app's claim.
fn no_identity() -> (&'static str, &'static str, Vec<&'static str>) {
    ("", "", vec![])
}

#[async_trait::async_trait]
impl AppSigner for TestSigner {
    async fn sign_request(
        &self,
        request: AppSignatureRequest,
    ) -> Result<String, AppSignatureError> {
        self.seen.lock().unwrap().push(request.clone());
        if self.fail {
            return Err(AppSignatureError::Failed {
                message: "denylisted".into(),
            });
        }
        Ok(jwt(&hash_b64u(request.request.as_bytes())))
    }
}

#[derive(Default)]
struct Events(Mutex<Vec<SignEvent>>);

impl Listener for Events {
    fn on_event(&self, event: SignEvent) {
        self.0.lock().unwrap().push(event);
    }
}

impl Events {
    fn requests(&self) -> Vec<RpcRequest> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                SignEvent::SessionRequest { request, .. } => {
                    Some(request.clone())
                }
                _ => None,
            })
            .collect()
    }

    fn mismatches(&self) -> Vec<(Option<i64>, Option<String>)> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                SignEvent::AppSignatureMismatch { id, method, .. } => {
                    Some((*id, method.clone()))
                }
                _ => None,
            })
            .collect()
    }
}

async fn client(relay: &Arc<FakeRelay>, events: Arc<Events>) -> SignClient {
    client_with(relay, events, TagCheck::default()).await
}

async fn client_with(
    relay: &Arc<FakeRelay>,
    events: Arc<Events>,
    tag_check: TagCheck,
) -> SignClient {
    let cfg = SignConfig {
        hosts: vec!["https://relay.test".into()],
        audience: None,
        project_id: "p".into(),
        metadata: Metadata {
            name: "Self-asserted name".into(),
            description: String::new(),
            url: "https://self-asserted.example".into(),
            icons: vec!["https://self-asserted.example/i.png".into()],
            redirect: Some(crate::Redirect {
                native: Some("app://".into()),
                ..Default::default()
            }),
            organization_name: Some("Self-asserted Inc.".into()),
        },
        versions: vec![],
        require_dapp: None,
        storage_prefix: "t:".into(),
        first_line_timeout_ms: None,
        statement_keys: Some(crate::protocol::statement::testing::trusted()),
        tag_check,
    };
    SignClient::init_with_http(
        cfg,
        Arc::new(MemoryStorage::default()),
        events,
        relay.clone(),
    )
    .await
    .unwrap()
}

fn params() -> ProposalParams {
    ProposalParams {
        required_namespaces: Namespaces::from([(
            "eip155".into(),
            Namespace {
                chains: Some(vec!["eip155:1".into()]),
                accounts: None,
                methods: vec!["personal_sign".into()],
                events: vec![],
            },
        )]),
        ..Default::default()
    }
}

/// `appMetadata` as the Relay delivers it: the JWT, verbatim, inside.
fn with_signature(
    app_signature: &Value,
    mut relay_app_metadata: Value,
) -> Value {
    if !app_signature.is_null() {
        if relay_app_metadata.is_null() {
            relay_app_metadata = json!({});
        }
        relay_app_metadata["appSignature"] = app_signature.clone();
    }
    relay_app_metadata
}

fn fetched(
    create: &Value,
    app_signature: Value,
    relay_app_metadata: Value,
) -> Value {
    json!({
        "bindingProof": create["bindingProof"],
        "proposal": create["proposal"],
        "versions": [3],
        "sealable": true,
        "appMetadata": with_signature(&app_signature, relay_app_metadata),
    })
}

#[tokio::test]
async fn the_proposal_is_signed_and_the_wallet_checks_it() {
    let relay = Arc::new(FakeRelay::default());
    let app = client(&relay, Default::default()).await;
    let signer = Arc::new(TestSigner::default());
    app.set_app_signer(Some(signer.clone()));
    let uri = app.connect(params(), None).await.unwrap().uri;

    let create = relay.bodies("POST", "/v3/connections").remove(0);
    let payload =
        from_b64u(create["proposal"]["payload"].as_str().unwrap()).unwrap();
    let seen = signer.seen.lock().unwrap().clone();
    // The callback got exactly the proposal's payload bytes, unsealed.
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].request.as_bytes(), payload.as_slice());
    // No connectionId yet: `cnx` is the bindingPub the request carries.
    assert_eq!(seen[0].cnx, create["bindingPub"].as_str().unwrap());
    let app_signature = create["appSignature"].clone();
    let claims = decode_claims(app_signature.as_str().unwrap()).unwrap();
    assert_eq!(claims.sub, hash_b64u(&payload));

    // An older Relay's plain fields say otherwise: only the statement counts.
    let origin = json!({ "origin": "https://bank.example", "name": "Bank", "statement": statement_for("app.example") });
    *relay.fetch.lock().unwrap() =
        fetched(&create, app_signature.clone(), origin.clone());
    let wallet = client(&relay, Default::default()).await;
    let p = wallet.pair(uri.clone()).await.unwrap();
    assert_eq!(identity(&p.metadata), shown_by_statement());
    // The verify context, filled from the statement.
    assert_eq!(
        p.verify_context,
        crate::VerifyContext {
            origin: Some("https://app.example".into()),
            validation: crate::VerifyValidation::Valid,
            is_scam: false,
            is_similar_to: None,
            organization_name: Some("App Inc.".into()),
        }
    );
    // The organization's reviewed name, beside the verified identity.
    assert_eq!(p.metadata.organization_name.as_deref(), Some("App Inc."));
    // The app's own description and redirect stay.
    assert_eq!(
        p.metadata.redirect.as_ref().and_then(|r| r.native.as_deref()),
        Some("app://")
    );

    // The Relay altered the statement's name: no identity, and an event.
    let mut parts: Vec<String> =
        statement_for("app.example").split('.').map(str::to_string).collect();
    let mut claims: Value =
        serde_json::from_slice(&from_b64u(&parts[1]).unwrap()).unwrap();
    claims["name"] = json!("Bank");
    parts[1] = b64u(claims.to_string().as_bytes());
    *relay.fetch.lock().unwrap() = fetched(
        &create,
        app_signature.clone(),
        json!({ "origin": "https://app.example", "name": "Bank", "isVerified": true, "statement": parts.join(".") }),
    );
    let events = Arc::new(Events::default());
    let wallet = client(&relay, events.clone()).await;
    let p = wallet.pair(uri.clone()).await.unwrap();
    assert_eq!(identity(&p.metadata), no_identity());
    assert!(events.0.lock().unwrap().iter().any(|e| matches!(
        e,
        SignEvent::AppStatementInvalid { reason, domain, method, .. }
            if reason == "statement_bad_signature"
                && domain.as_deref() == Some("app.example")
                && method.as_deref() == Some("wc_sessionCreate")
    )));
    // The app's own name, url and icons never reach the wallet.
    let shown = serde_json::to_string(&p).unwrap();
    assert!(!shown.contains("self-asserted"), "{shown}");
    assert_eq!(
        p.metadata.redirect.and_then(|r| r.native).as_deref(),
        Some("app://")
    );

    // A signature for another proposal: dropped, the app told with a
    // rejection, and the wallet with an error and an event.
    let other = json!(jwt(&hash_b64u(b"another proposal")));
    *relay.fetch.lock().unwrap() = fetched(&create, other, origin);
    let events = Arc::new(Events::default());
    let wallet = client(&relay, events.clone()).await;
    let e = wallet.pair(uri.clone()).await.unwrap_err();
    assert_eq!(e.code(), "app_signature_mismatch");
    assert_eq!(events.mismatches().len(), 1);
    assert!(
        !events
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, SignEvent::SessionProposal { .. }))
    );
    let rejection = relay
        .bodies("PUT", &format!("/v3/connections/{CONNECTION_ID}/rejection"))
        .remove(0);
    let payload =
        from_b64u(rejection["rejection"]["payload"].as_str().unwrap()).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&payload).unwrap(),
        json!({ "connectionId": CONNECTION_ID })
    );

    // Unsigned: no identity, whatever else an older Relay sent.
    *relay.fetch.lock().unwrap() = fetched(
        &create,
        Value::Null,
        json!({ "origin": "https://app.example", "isScam": true, "isSimilarTo": "bank.example" }),
    );
    let wallet = client(&relay, Default::default()).await;
    let p = wallet.pair(uri).await.unwrap();
    assert_eq!(identity(&p.metadata), no_identity());
    // Only the Relay's screening, in the verify context.
    assert_eq!(
        p.verify_context,
        crate::VerifyContext {
            origin: None,
            validation: crate::VerifyValidation::Unknown,
            is_scam: true,
            is_similar_to: Some("bank.example".into()),
            organization_name: None,
        }
    );
    assert_eq!(p.metadata.organization_name, None);
    assert_eq!(
        serde_json::to_value(&p).unwrap()["verifyContext"],
        json!({ "validation": "UNKNOWN", "isScam": true, "isSimilarTo": "bank.example" })
    );
}

#[tokio::test]
async fn a_failing_callback_fails_the_call_and_sends_nothing() {
    let relay = Arc::new(FakeRelay::default());
    let app = client(&relay, Default::default()).await;
    app.set_app_signer(Some(Arc::new(TestSigner {
        fail: true,
        ..Default::default()
    })));
    let e = app.connect(params(), None).await.unwrap_err();
    assert_eq!(e.code(), "app_signature_failed");
    assert!(relay.bodies("POST", "/v3/connections").is_empty());

    // Without a callback, nothing is signed.
    app.set_app_signer(None);
    app.connect(params(), None).await.unwrap();
    assert!(
        relay.bodies("POST", "/v3/connections")[0]
            .get("appSignature")
            .is_none()
    );
}

#[tokio::test]
async fn sealed_requests_carry_sub_and_the_wallet_checks_it() {
    requests_carry_sub_and_the_wallet_checks_it(Mode::Sealed).await;
}

/// Monitored: the Relay checks `sub` before delivery, and the wallet checks
/// it again rather than trusting the Relay.
#[tokio::test]
async fn monitored_requests_carry_sub_and_the_wallet_checks_it() {
    requests_carry_sub_and_the_wallet_checks_it(Mode::Monitored).await;
}

async fn requests_carry_sub_and_the_wallet_checks_it(mode: Mode) {
    let relay = Arc::new(FakeRelay::default());
    let app_events = Arc::new(Events::default());
    let app = client(&relay, app_events.clone()).await;
    let signer = Arc::new(TestSigner::default());
    app.set_app_signer(Some(signer.clone()));
    let intent = DappIntent { own: mode, peer: PeerRequirement::None };
    let uri = app.connect(params(), Some(intent)).await.unwrap().uri;
    let create = relay.bodies("POST", "/v3/connections").remove(0);
    *relay.fetch.lock().unwrap() =
        fetched(&create, create["appSignature"].clone(), Value::Null);

    let wallet_events = Arc::new(Events::default());
    let wallet = client(&relay, wallet_events.clone()).await;
    let p = wallet.pair(uri).await.unwrap();
    let mut accounts = params().required_namespaces;
    accounts.get_mut("eip155").unwrap().accounts =
        Some(vec!["eip155:1:0xabc".into()]);
    wallet.approve(p.id, accounts, None).await.unwrap();
    let accept = relay
        .bodies("PUT", &format!("/v3/connections/{CONNECTION_ID}/acceptance"))
        .remove(0);
    app.inner
        .handle_events(vec![json!({
            "type": "connection.established",
            "connectionId": CONNECTION_ID,
            "binding": accept["binding"],
        })])
        .await
        .unwrap();
    assert!(
        app_events
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, SignEvent::SessionConnect { .. }))
    );

    let path = format!("/v3/connections/{CONNECTION_ID}/messages");
    let send = |params: &str| {
        let app = app.clone();
        let request = RpcRequest {
            method: "personal_sign".into(),
            params: params.into(),
        };
        tokio::spawn(async move {
            let _ = app
                .request(CONNECTION_ID.into(), "eip155:1".into(), request, None)
                .await;
        });
    };
    send(r#"["0x68656c6c6f","0xabc"]"#);
    let first = relay.wait_for("POST", &path, 1).await;
    let payload =
        from_b64u(first["message"]["payload"].as_str().unwrap()).unwrap();
    let seen = signer.seen.lock().unwrap()[1].clone();
    assert_eq!(seen.cnx, CONNECTION_ID);
    if mode == Mode::Sealed {
        // Sealed: the callback got the plaintext, which is not what was
        // sent, and nothing about the ciphertext.
        assert_ne!(seen.request.as_bytes(), payload.as_slice());
    } else {
        // Monitored: the callback got exactly the payload bytes sent.
        assert_eq!(seen.request.as_bytes(), payload.as_slice());
    }
    let claims =
        decode_claims(first["appSignature"].as_str().unwrap()).unwrap();
    assert_eq!(claims.sub, hash_b64u(seen.request.as_bytes()));

    let deliver = |body: &Value, app_signature: &Value| {
        json!({
            "type": "message.received",
            "connectionId": CONNECTION_ID,
            "message": body["message"],
            "appMetadata": with_signature(
                app_signature,
                json!({ "statement": statement_for("app.example") }),
            ),
        })
    };
    wallet
        .inner
        .handle_events(vec![deliver(&first, &first["appSignature"])])
        .await
        .unwrap();
    // The second request arrives with the first one's signature.
    send(r#"["0x6279","0xabc"]"#);
    let second = relay.wait_for("POST", &path, 2).await;
    wallet
        .inner
        .handle_events(vec![deliver(&second, &first["appSignature"])])
        .await
        .unwrap();

    // Only the first request reaches the wallet.
    let got = wallet_events.requests();
    assert_eq!(got.len(), 1);
    // The second is dropped, reported, and answered with an error.
    let second_rpc: Value =
        serde_json::from_str(&signer.seen.lock().unwrap()[2].request).unwrap();
    let second_id = second_rpc["id"].as_i64();
    assert_eq!(
        wallet_events.mismatches(),
        vec![(second_id, Some("wc_sessionRequest".into()))]
    );
    let reply = relay.wait_for("POST", &path, 3).await;
    let reply: Value = serde_json::from_slice(
        &from_b64u(reply["message"]["payload"].as_str().unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(reply["id"].as_i64(), second_id);
    assert_eq!(
        reply["error"],
        json!({ "code": -32600, "message": "app_signature_mismatch" })
    );

    // The wallet's session shows the proposal's identity (none: it came
    // without a statement), and none of the app's own.
    let session = wallet.sessions().await.remove(0);
    assert_eq!(identity(&session.peer_metadata), no_identity());
    assert_eq!(
        session.peer_metadata.redirect.and_then(|r| r.native).as_deref(),
        Some("app://")
    );
    // The app sees the wallet's metadata as the wallet sent it.
    let app_session = app.sessions().await.remove(0);
    assert_eq!(app_session.peer_metadata.name, "Self-asserted name");
}

#[tokio::test]
async fn a_retry_after_the_jwt_expired_asks_the_callback_again() {
    use crate::{
        client::state::Outbox,
        protocol::{types::WireMessage, verify::is_expired},
    };
    let relay = Arc::new(FakeRelay::default());
    let app = client(&relay, Default::default()).await;
    let signer = Arc::new(TestSigner::default());
    app.set_app_signer(Some(signer.clone()));
    // Stored before `cnx` existed: signed again for its connection.
    let request = AppSignatureRequest {
        request:
            r#"{"id":1,"jsonrpc":"2.0","method":"wc_sessionPing","params":{}}"#
                .into(),
        cnx: String::new(),
    };
    let resigned =
        AppSignatureRequest { cnx: CONNECTION_ID.into(), ..request.clone() };
    let now = crate::rt::now_ms() / 1000;
    let signed = |exp: u64| {
        format!(
            "{}.{}.{}",
            b64u(b"{}"),
            b64u(json!({ "sub": hash_b64u(request.request.as_bytes()), "exp": exp }).to_string().as_bytes()),
            b64u(b"sig")
        )
    };
    let out = |seq: u64, jwt: String| Outbox {
        conn: CONNECTION_ID.into(),
        seq,
        message: WireMessage {
            plain: "p".into(),
            payload: "x".into(),
            sig: "s".into(),
        },
        ttl: 300,
        app_signature: Some(jwt),
        app_signature_request: Some(request.clone()),
    };
    let path = format!("/v3/connections/{CONNECTION_ID}/messages");
    let expired = signed(now - 1);
    let fresh = signed(now + 120);
    assert!(is_expired(&expired, now));
    assert!(!is_expired(&fresh, now));
    // A crash left two unacknowledged sends: one whose JWT has expired since.
    app.inner
        .store
        .put(&format!("out/{CONNECTION_ID}/1"), &out(1, expired.clone()))
        .await
        .unwrap();
    app.inner
        .store
        .put(&format!("out/{CONNECTION_ID}/2"), &out(2, fresh.clone()))
        .await
        .unwrap();
    app.inner.flush_outbox().await;

    let sent: Vec<String> = relay
        .bodies("POST", &path)
        .iter()
        .map(|b| b["appSignature"].as_str().unwrap().to_string())
        .collect();
    // The expired one was signed again, for the same request, and never sent.
    assert_eq!(signer.seen.lock().unwrap().clone(), vec![resigned]);
    assert!(!sent.contains(&expired));
    assert_eq!(sent.len(), 2);
    assert!(sent.contains(&fresh));
    assert!(!is_expired(&sent[0], now));
    assert!(app.inner.store.keys("out/").await.unwrap().is_empty());

    // Without a callback to sign again, the expired send is dropped, unsent.
    app.set_app_signer(None);
    app.inner
        .store
        .put(&format!("out/{CONNECTION_ID}/3"), &out(3, expired.clone()))
        .await
        .unwrap();
    app.inner.flush_outbox().await;
    assert_eq!(relay.bodies("POST", &path).len(), 2);
    assert!(app.inner.store.keys("out/").await.unwrap().is_empty());
}

/// A connected app and wallet: the app signs the proposal when
/// `signed_proposal`, and every message after.
struct Connected {
    relay: Arc<FakeRelay>,
    app: SignClient,
    signer: Arc<TestSigner>,
    wallet: SignClient,
    events: Arc<Events>,
}

impl Connected {
    async fn new(signed_proposal: bool) -> Self {
        Self::with_tag_check(signed_proposal, TagCheck::default()).await
    }

    /// The wallet with `tag_check`.
    async fn with_tag_check(
        signed_proposal: bool,
        tag_check: TagCheck,
    ) -> Self {
        let relay = Arc::new(FakeRelay::default());
        let app = client(&relay, Default::default()).await;
        let signer = Arc::new(TestSigner::default());
        if signed_proposal {
            app.set_app_signer(Some(signer.clone()));
        }
        let uri = app.connect(params(), None).await.unwrap().uri;
        app.set_app_signer(Some(signer.clone()));
        let create = relay.bodies("POST", "/v3/connections").remove(0);
        *relay.fetch.lock().unwrap() = fetched(
            &create,
            create.get("appSignature").cloned().unwrap_or(Value::Null),
            json!({}),
        );
        let events = Arc::new(Events::default());
        let wallet = client_with(&relay, events.clone(), tag_check).await;
        let p = wallet.pair(uri).await.unwrap();
        let mut accounts = params().required_namespaces;
        accounts.get_mut("eip155").unwrap().accounts =
            Some(vec!["eip155:1:0xabc".into()]);
        wallet.approve(p.id, accounts, None).await.unwrap();
        let accept = relay
            .bodies(
                "PUT",
                &format!("/v3/connections/{CONNECTION_ID}/acceptance"),
            )
            .remove(0);
        app.inner
            .handle_events(vec![json!({
                "type": "connection.established",
                "connectionId": CONNECTION_ID,
                "binding": accept["binding"],
            })])
            .await
            .unwrap();
        Self { relay, app, signer, wallet, events }
    }

    fn path() -> String {
        format!("/v3/connections/{CONNECTION_ID}/messages")
    }

    /// The app sends request #`n` (counting this connection's messages);
    /// the wallet gets it signed by `iss`, or unsigned. Returns its id.
    async fn request(&self, n: usize, iss: Option<&str>) -> i64 {
        let app = self.app.clone();
        tokio::spawn(async move {
            let request = RpcRequest {
                method: "personal_sign".into(),
                params: format!(r#"["0x{n:02x}","0xabc"]"#),
            };
            let _ = app
                .request(CONNECTION_ID.into(), "eip155:1".into(), request, None)
                .await;
        });
        let sent = self.relay.wait_for("POST", &Self::path(), n).await;
        let signed = self.signer.seen.lock().unwrap().last().unwrap().clone();
        let rpc: Value = serde_json::from_str(&signed.request).unwrap();
        let app_signature = iss.map_or(Value::Null, |iss| {
            json!(jwt_by(iss, &hash_b64u(signed.request.as_bytes())))
        });
        // A signed request comes with WalletConnect's statement for its
        // domain.
        let relay_md = iss.map_or(
            json!({}),
            |iss| json!({ "statement": statement_for(iss) }),
        );
        self.wallet
            .inner
            .handle_events(vec![json!({
                "type": "message.received",
                "connectionId": CONNECTION_ID,
                "message": sent["message"],
                "appMetadata": with_signature(&app_signature, relay_md),
            })])
            .await
            .unwrap();
        rpc["id"].as_i64().unwrap()
    }

    /// The ids of the requests the wallet was shown.
    fn shown(&self) -> Vec<i64> {
        self.events
            .0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                SignEvent::SessionRequest { id, .. } => Some(*id),
                _ => None,
            })
            .collect()
    }

    fn pin(&self) -> Option<String> {
        let st = self.wallet.inner.state.try_lock().unwrap();
        st.conns[CONNECTION_ID].rec.app_domain.clone()
    }

    /// The pin as stored, so it survives a restart.
    async fn stored_pin(&self) -> Option<String> {
        let rec: Option<crate::client::state::ConnRecord> = self
            .wallet
            .inner
            .store
            .get(&format!("conn/{CONNECTION_ID}"))
            .await
            .unwrap();
        rec.unwrap().app_domain
    }

    /// The wallet's error reply to the request it got as message #`n`.
    async fn reply(&self, n: usize) -> Value {
        let reply = self.relay.wait_for("POST", &Self::path(), n).await;
        serde_json::from_slice(
            &from_b64u(reply["message"]["payload"].as_str().unwrap()).unwrap(),
        )
        .unwrap()
    }
}

#[tokio::test]
async fn a_signed_proposal_pins_the_session_to_its_domain() {
    let c = Connected::new(true).await;
    assert_eq!(c.pin().as_deref(), Some("app.example"));
    assert_eq!(c.stored_pin().await.as_deref(), Some("app.example"));

    let ok = c.request(1, Some("app.example")).await;
    assert_eq!(c.shown(), vec![ok]);

    // Unsigned: dropped, reported, answered with an error.
    let unsigned = c.request(2, None).await;
    assert_eq!(c.shown(), vec![ok]);
    let reply = c.reply(3).await;
    assert_eq!(reply["id"].as_i64(), Some(unsigned));
    assert_eq!(
        reply["error"],
        json!({ "code": -32600, "message": "app_signature_required" })
    );
    assert!(c.events.0.lock().unwrap().iter().any(|e| matches!(
        e,
        SignEvent::AppSignatureRequired { topic, id, method, domain }
            if topic == CONNECTION_ID
                && *id == Some(unsigned)
                && method.as_deref() == Some("wc_sessionRequest")
                && domain == "app.example"
    )));

    // Signed by another domain: dropped too.
    let other = c.request(4, Some("evil.example")).await;
    assert_eq!(c.shown(), vec![ok]);
    let reply = c.reply(5).await;
    assert_eq!(reply["id"].as_i64(), Some(other));
    assert_eq!(
        reply["error"],
        json!({ "code": -32600, "message": "app_signature_domain_changed" })
    );
    assert!(c.events.0.lock().unwrap().iter().any(|e| matches!(
        e,
        SignEvent::AppSignatureDomainChanged { topic, id, method, domain, signed_by }
            if topic == CONNECTION_ID
                && *id == Some(other)
                && method.as_deref() == Some("wc_sessionRequest")
                && domain == "app.example"
                && signed_by == "evil.example"
    )));
    assert_eq!(c.pin().as_deref(), Some("app.example"));
}

#[tokio::test]
async fn an_unsigned_session_is_pinned_by_its_first_signed_request() {
    let c = Connected::new(false).await;
    assert_eq!(c.pin(), None);
    let session = c.wallet.sessions().await.remove(0);
    assert_eq!(identity(&session.peer_metadata), no_identity());

    // Before any signature: unsigned requests are shown, unverified.
    let first = c.request(1, None).await;
    assert_eq!(c.shown(), vec![first]);
    assert_eq!(c.pin(), None);

    // The first signed request pins the session, persisted.
    let signed = c.request(2, Some("app.example")).await;
    assert_eq!(c.shown(), vec![first, signed]);
    assert_eq!(c.pin().as_deref(), Some("app.example"));
    assert_eq!(c.stored_pin().await.as_deref(), Some("app.example"));
    // The session now shows the identity of the request that pinned it.
    let session = c.wallet.sessions().await.remove(0);
    assert_eq!(identity(&session.peer_metadata), shown_by_statement());

    // From then on, unsigned or another domain is dropped.
    c.request(3, None).await;
    let reply = c.reply(4).await;
    assert_eq!(reply["error"]["message"], "app_signature_required");
    c.request(5, Some("evil.example")).await;
    let reply = c.reply(6).await;
    assert_eq!(reply["error"]["message"], "app_signature_domain_changed");
    let again = c.request(7, Some("app.example")).await;
    assert_eq!(c.shown(), vec![first, signed, again]);
}

impl Connected {
    /// The app sends `rpc` under `tag` as message #`n`; the wallet gets it
    /// unsigned. Returns its id.
    async fn send_under(&self, n: usize, tag: u32, rpc: Value) -> i64 {
        let app = self.app.clone();
        let id = rpc["id"].as_i64().unwrap();
        tokio::spawn(async move {
            let _ = app.inner.send_request(CONNECTION_ID, tag, rpc, 300).await;
        });
        let sent = self.relay.wait_for("POST", &Self::path(), n).await;
        self.wallet
            .inner
            .handle_events(vec![json!({
                "type": "message.received",
                "connectionId": CONNECTION_ID,
                "message": sent["message"],
            })])
            .await
            .unwrap();
        id
    }

    fn tag_mismatches(&self) -> Vec<(Option<i64>, Option<String>, u32, u32)> {
        self.events
            .0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                SignEvent::TagMismatch {
                    topic,
                    id,
                    method,
                    tag,
                    expected_tag,
                    reason,
                } => {
                    assert_eq!(topic, CONNECTION_ID);
                    assert_eq!(reason, "tag_mismatch");
                    Some((*id, method.clone(), *tag, *expected_tag))
                }
                _ => None,
            })
            .collect()
    }
}

#[tokio::test]
async fn a_request_under_another_methods_tag_is_dropped() {
    use crate::protocol::types::tags;
    let c = Connected::with_tag_check(false, TagCheck::Enforce).await;
    let session_request = |id: i64| {
        json!({ "id": id, "jsonrpc": "2.0", "method": "wc_sessionRequest", "params": {
            "chainId": "eip155:1",
            "request": { "method": "personal_sign", "params": ["0x68", "0xabc"] },
        } })
    };

    // Under its own tag: shown.
    let ok = c.send_under(1, tags::REQUEST, session_request(101)).await;
    assert_eq!(c.shown(), vec![ok]);
    assert!(c.tag_mismatches().is_empty());

    // A wc_sessionRequest sent as an event: dropped, reported, answered.
    let event = c.send_under(2, tags::EVENT, session_request(102)).await;
    assert_eq!(c.shown(), vec![ok]);
    let reply = c.reply(3).await;
    assert_eq!(reply["id"].as_i64(), Some(event));
    assert_eq!(
        reply["error"],
        json!({ "code": -32600, "message": "tag_mismatch" })
    );
    assert_eq!(
        c.tag_mismatches(),
        vec![(
            Some(event),
            Some("wc_sessionRequest".into()),
            tags::EVENT,
            tags::REQUEST
        )]
    );

    // A ping sent as a request: dropped too.
    let ping = json!({ "id": 103, "jsonrpc": "2.0", "method": "wc_sessionPing", "params": {} });
    c.send_under(4, tags::REQUEST, ping).await;
    let reply = c.reply(5).await;
    assert_eq!(reply["error"]["message"], "tag_mismatch");
    assert_eq!(c.tag_mismatches().len(), 2);
    assert!(
        !c.events
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, SignEvent::SessionPing { id: 103, .. }))
    );

    // Responses aren't checked: one under any tag reaches the app's call.
    let app = c.app.clone();
    let call = tokio::spawn(async move {
        app.inner
            .send_request(
                CONNECTION_ID,
                tags::REQUEST,
                session_request(104),
                300,
            )
            .await
    });
    c.relay.wait_for("POST", &Connected::path(), 6).await;
    let response = json!({ "id": 104, "jsonrpc": "2.0", "result": "0xsig" });
    c.wallet
        .inner
        .send(CONNECTION_ID, tags::EVENT, response, 300)
        .await
        .unwrap();
    let sent = c.relay.wait_for("POST", &Connected::path(), 7).await;
    c.app
        .inner
        .handle_events(vec![json!({
            "type": "message.received",
            "connectionId": CONNECTION_ID,
            "message": sent["message"],
        })])
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), call)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.unwrap(), json!("0xsig"));
}

fn session_request_rpc(id: i64) -> Value {
    json!({ "id": id, "jsonrpc": "2.0", "method": "wc_sessionRequest", "params": {
        "chainId": "eip155:1",
        "request": { "method": "personal_sign", "params": ["0x68", "0xabc"] },
    } })
}

#[test]
fn tag_check_defaults_to_observe() {
    assert_eq!(TagCheck::default(), TagCheck::Observe);
    let cfg: SignConfig = serde_json::from_value(json!({
        "hosts": ["https://relay.test"],
        "projectId": "p",
        "metadata": { "name": "", "description": "", "url": "", "icons": [] },
    }))
    .unwrap();
    assert_eq!(cfg.tag_check, TagCheck::Observe);
    for (s, mode) in [
        ("off", TagCheck::Off),
        ("observe", TagCheck::Observe),
        ("enforce", TagCheck::Enforce),
    ] {
        assert_eq!(serde_json::from_value::<TagCheck>(json!(s)).unwrap(), mode);
        assert_eq!(serde_json::to_value(mode).unwrap(), json!(s));
    }
}

#[tokio::test]
async fn observe_reports_a_tag_mismatch_and_shows_the_request() {
    use crate::protocol::types::tags;
    let c = Connected::new(false).await;
    // A wc_sessionRequest sent as an event: reported, still shown, not
    // answered with an error.
    let event = c.send_under(1, tags::EVENT, session_request_rpc(201)).await;
    assert_eq!(c.shown(), vec![event]);
    assert_eq!(
        c.tag_mismatches(),
        vec![(
            Some(event),
            Some("wc_sessionRequest".into()),
            tags::EVENT,
            tags::REQUEST
        )]
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(c.relay.bodies("POST", &Connected::path()).len(), 1);
}

#[tokio::test]
async fn off_skips_the_tag_check() {
    use crate::protocol::types::tags;
    let c = Connected::with_tag_check(false, TagCheck::Off).await;
    let event = c.send_under(1, tags::EVENT, session_request_rpc(301)).await;
    assert_eq!(c.shown(), vec![event]);
    assert!(c.tag_mismatches().is_empty());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(c.relay.bodies("POST", &Connected::path()).len(), 1);
}
