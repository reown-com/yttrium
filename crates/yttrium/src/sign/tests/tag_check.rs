//! A relay-delivered request must come under its method's request tag.

use {
    crate::sign::{
        client_types::{Session, TagCheck},
        incoming::{HandleError, TagMismatch, check_request_tag, handle},
        protocol_types::{Metadata, ProtocolRpcId},
        relay::IncomingSessionMessage,
        storage::Storage,
        test_helpers::MySessionStore,
        utils::{
            serialize_and_encrypt_message_type0_envelope, topic_from_sym_key,
        },
    },
    relay_rpc::{
        domain::Topic,
        rpc::{Subscription, SubscriptionData},
    },
    serde_json::{Value, json},
    std::{collections::HashMap, sync::Arc},
};

const SYM_KEY: [u8; 32] = [7u8; 32];

fn session(topic: Topic) -> Session {
    Session {
        request_id: ProtocolRpcId::generate(),
        topic: topic.clone(),
        expiry: u64::MAX,
        relay_protocol: "irn".into(),
        relay_data: None,
        controller_key: None,
        session_sym_key: SYM_KEY,
        self_public_key: [1u8; 32],
        self_meta_data: Metadata {
            name: "".into(),
            description: "".into(),
            url: "".into(),
            icons: vec![],
            verify_url: None,
            redirect: None,
        },
        peer_public_key: None,
        peer_meta_data: None,
        session_namespaces: HashMap::new(),
        required_namespaces: HashMap::new(),
        optional_namespaces: HashMap::new(),
        session_properties: HashMap::new(),
        scoped_properties: HashMap::new(),
        is_acknowledged: true,
        pairing_topic: topic,
        transport_type: None,
    }
}

struct Wallet {
    storage: Arc<MySessionStore>,
    topic: Topic,
    events:
        tokio::sync::mpsc::UnboundedReceiver<(Topic, IncomingSessionMessage)>,
    events_tx:
        tokio::sync::mpsc::UnboundedSender<(Topic, IncomingSessionMessage)>,
    tag_check: TagCheck,
}

impl Wallet {
    fn new() -> Self {
        Self::with_tag_check(TagCheck::Enforce)
    }

    fn with_tag_check(tag_check: TagCheck) -> Self {
        let storage = Arc::new(MySessionStore::new());
        let topic = topic_from_sym_key(&SYM_KEY);
        storage.add_session(session(topic.clone())).unwrap();
        let (events_tx, events) = tokio::sync::mpsc::unbounded_channel();
        Self { storage, topic, events, events_tx, tag_check }
    }

    /// Hands the wallet `message` as the Relay delivers it, under `tag`
    /// (0: none).
    async fn deliver(
        &self,
        message: Value,
        tag: u32,
    ) -> Result<(), HandleError> {
        let encrypted =
            serialize_and_encrypt_message_type0_envelope(SYM_KEY, &message)
                .unwrap();
        let (priority_tx, _priority_rx) =
            tokio::sync::mpsc::unbounded_channel();
        handle(
            self.storage.clone(),
            reqwest::Client::new(),
            Subscription {
                id: "sub".to_string().into(),
                data: SubscriptionData {
                    topic: self.topic.clone(),
                    message: encrypted,
                    attestation: None,
                    published_at: 0,
                    tag,
                },
            },
            self.events_tx.clone(),
            priority_tx,
            None,
            self.tag_check,
        )
        .await
    }

    fn has_session(&self) -> bool {
        self.storage.get_session(self.topic.clone()).unwrap().is_some()
    }
}

fn request(id: u64, method: &str, params: Value) -> Value {
    json!({ "id": id, "jsonrpc": "2.0", "method": method, "params": params })
}

fn is_tag_mismatch(result: &Result<(), HandleError>) -> bool {
    matches!(result, Err(HandleError::Dropped(e)) if e.starts_with("tag_mismatch"))
}

#[test]
fn each_method_has_its_request_tag() {
    for (method, tag) in [
        ("wc_sessionPropose", 1100),
        ("wc_sessionSettle", 1102),
        ("wc_sessionUpdate", 1104),
        ("wc_sessionExtend", 1106),
        ("wc_sessionRequest", 1108),
        ("wc_sessionEvent", 1110),
        ("wc_sessionDelete", 1112),
        ("wc_sessionPing", 1114),
        ("wc_sessionAuthenticate", 1116),
    ] {
        assert_eq!(check_request_tag(method, tag), Ok(()));
        assert_eq!(
            check_request_tag(method, tag + 1),
            Err(TagMismatch {
                method: method.to_string(),
                tag: tag + 1,
                expected: tag,
            })
        );
        // A missing tag is a mismatch.
        assert!(check_request_tag(method, 0).is_err());
    }
    // Outside the table: left to the method dispatch.
    assert_eq!(check_request_tag("wc_somethingElse", 1108), Ok(()));
}

#[tokio::test]
async fn drops_a_session_request_under_another_tag_or_none() {
    let mut wallet = Wallet::new();
    let params = json!({
        "chainId": "eip155:1",
        "request": { "method": "personal_sign", "params": ["0x68", "0xabc"] }
    });
    for (id, tag) in [(1, 1109), (2, 1100), (3, 1101), (4, 1116), (5, 0)] {
        let result = wallet
            .deliver(request(id, "wc_sessionRequest", params.clone()), tag)
            .await;
        assert!(is_tag_mismatch(&result), "tag {tag}: {result:?}");
    }
    // Never handed to the wallet, never recorded.
    assert!(wallet.events.try_recv().is_err());
}

#[tokio::test]
async fn passes_a_request_under_its_tag() {
    let mut wallet = Wallet::new();
    let result =
        wallet.deliver(request(1, "wc_sessionPing", json!({})), 1114).await;
    assert!(result.is_ok(), "{result:?}");

    let result =
        wallet.deliver(request(2, "wc_sessionDelete", json!({})), 1113).await;
    assert!(is_tag_mismatch(&result), "{result:?}");
    assert!(wallet.has_session());

    let delete = request(
        3,
        "wc_sessionDelete",
        json!({ "code": 6000, "message": "User disconnected." }),
    );
    let result = wallet.deliver(delete, 1112).await;
    assert!(result.is_ok(), "{result:?}");
    assert!(!wallet.has_session());
    assert!(matches!(
        wallet.events.try_recv(),
        Ok((_, IncomingSessionMessage::Disconnect(..)))
    ));
}

#[tokio::test]
async fn lets_responses_through_under_any_tag() {
    let wallet = Wallet::new();
    for tag in [0, 1100, 1108, 1111] {
        let response = json!({ "id": 9, "jsonrpc": "2.0", "result": true });
        let result = wallet.deliver(response, tag).await;
        assert!(!is_tag_mismatch(&result), "tag {tag}: {result:?}");
    }
}

#[test]
fn tag_check_defaults_to_observe() {
    assert_eq!(TagCheck::default(), TagCheck::Observe);
    for (s, mode) in [
        ("off", TagCheck::Off),
        ("observe", TagCheck::Observe),
        ("enforce", TagCheck::Enforce),
    ] {
        assert_eq!(serde_json::from_value::<TagCheck>(json!(s)).unwrap(), mode);
    }
}

/// `observe` and `off` hand a request under another tag to the wallet as
/// usual.
#[tokio::test]
async fn observe_and_off_pass_a_request_under_another_tag() {
    for mode in [TagCheck::Observe, TagCheck::Off] {
        let mut wallet = Wallet::with_tag_check(mode);
        let delete = request(
            1,
            "wc_sessionDelete",
            json!({ "code": 6000, "message": "User disconnected." }),
        );
        let result = wallet.deliver(delete, 1113).await;
        assert!(result.is_ok(), "{mode:?}: {result:?}");
        assert!(!wallet.has_session(), "{mode:?}");
        assert!(
            matches!(
                wallet.events.try_recv(),
                Ok((_, IncomingSessionMessage::Disconnect(..)))
            ),
            "{mode:?}"
        );
    }
}
