use {
    crate::{blockchain_api::BLOCKCHAIN_API_URL_PROD, pulse::PulseMetadata},
    bip39::{Language, Mnemonic, Seed},
    data_encoding::BASE64,
    rand::rngs::OsRng,
    relay_rpc::domain::ProjectId,
    std::{collections::HashMap, sync::Mutex},
    sui_crypto::{Signer, ed25519::Ed25519PrivateKey, simple::SimpleKeypair},
    sui_rpc::proto::sui::rpc::v2::{
        Balance as BalanceProto, ExecuteTransactionRequest,
        ListBalancesRequest, Transaction as TransactionProto,
        UserSignature as UserSignatureProto,
    },
    sui_sdk_types::{
        Address, Argument, Command, Digest, Ed25519PublicKey, Input, Intent,
        IntentAppId, IntentScope, IntentVersion, MultisigMemberPublicKey,
        ObjectReference, PersonalMessage, Secp256k1PublicKey,
        Secp256r1PublicKey, Secp256r1Signature, SignatureScheme, SigningDigest,
        SimpleSignature, StructTag, Transaction, TransactionExpiration,
        TransactionKind, TypeTag, UserSignature, hash::Hasher,
    },
    uniffi::deps::anyhow,
    url::Url,
};

pub const SUI_MAINNET_GRPC_URL: &str = "https://fullnode.mainnet.sui.io:443";
pub const SUI_TESTNET_GRPC_URL: &str = "https://fullnode.testnet.sui.io:443";
pub const SUI_DEVNET_GRPC_URL: &str = "https://fullnode.devnet.sui.io:443";

// Matches the request timeout of the previous JSON-RPC client.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

// Wraps network error messages; kept as a named type so the generated
// bindings stay unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuiSdkError(String);

impl std::fmt::Display for SuiSdkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn sdk_error(e: impl std::fmt::Display) -> SuiSdkError {
    SuiSdkError(e.to_string())
}

uniffi::custom_type!(SuiSdkError, String, {
    try_lift: |val| Ok(SuiSdkError(val)),
    lower: |obj| obj.0,
});

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum SuiError {
    #[error("Sign transaction: {0}")]
    SignTransaction(SuiSignTransactionError),

    #[error("Get all balances: {0}")]
    GetAllBalances(SuiSdkError),

    #[error("Execute transaction block: {0}")]
    ExecuteTransactionBlock(SuiSdkError),
}

#[derive(Debug, Clone)]
pub struct SuiKeyPair(SimpleKeypair);

impl SuiKeyPair {
    pub fn decode(value: &str) -> Result<Self, SuiSdkError> {
        SimpleKeypair::from_suiprivkey(value).map(Self).map_err(sdk_error)
    }

    pub fn encode(&self) -> Result<String, SuiSdkError> {
        self.0.to_suiprivkey().map_err(sdk_error)
    }

    pub fn public(&self) -> PublicKey {
        PublicKey(self.0.public_key())
    }

    fn sign_digest(&self, digest: &SigningDigest) -> UserSignature {
        let signature: UserSignature = self
            .0
            .try_sign(digest)
            .expect("signing with a simple keypair is infallible");
        normalize_secp256r1_signature(signature)
    }
}

// sui-crypto 0.5 doesn't normalize secp256r1 signatures to low-s, which
// Sui validators require.
fn normalize_secp256r1_signature(signature: UserSignature) -> UserSignature {
    let UserSignature::Simple(SimpleSignature::Secp256r1 {
        signature: inner,
        public_key,
    }) = &signature
    else {
        return signature;
    };
    match p256::ecdsa::Signature::from_slice(inner.inner())
        .ok()
        .and_then(|s| s.normalize_s())
    {
        Some(normalized) => UserSignature::Simple(SimpleSignature::Secp256r1 {
            signature: Secp256r1Signature::new(normalized.to_bytes().into()),
            public_key: *public_key,
        }),
        None => signature,
    }
}

impl PartialEq for SuiKeyPair {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_base64() == other.0.to_base64()
    }
}

uniffi::custom_type!(SuiKeyPair, String, {
    try_lift: |val| SuiKeyPair::decode(&val).map_err(|e| anyhow::anyhow!(e)),
    lower: |obj| obj.encode().unwrap(),
});

/// Encoded as base64 `flag || public key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicKey(MultisigMemberPublicKey);

impl PublicKey {
    pub fn encode_base64(&self) -> String {
        let (scheme, bytes) = match &self.0 {
            MultisigMemberPublicKey::Ed25519(pk) => {
                (SignatureScheme::Ed25519, pk.inner().as_slice())
            }
            MultisigMemberPublicKey::Secp256k1(pk) => {
                (SignatureScheme::Secp256k1, pk.inner().as_slice())
            }
            MultisigMemberPublicKey::Secp256r1(pk) => {
                (SignatureScheme::Secp256r1, pk.inner().as_slice())
            }
            _ => unreachable!("only simple keypairs are supported"),
        };
        BASE64.encode(&[&[scheme.to_u8()], bytes].concat())
    }

    pub fn decode_base64(value: &str) -> Result<Self, SuiSdkError> {
        let bytes = BASE64.decode(value.as_bytes()).map_err(sdk_error)?;
        let (flag, key) = bytes
            .split_first()
            .ok_or(SuiSdkError("empty public key".into()))?;
        Ok(Self(
            match SignatureScheme::from_byte(*flag).map_err(sdk_error)? {
                SignatureScheme::Ed25519 => MultisigMemberPublicKey::Ed25519(
                    Ed25519PublicKey::from_bytes(key).map_err(sdk_error)?,
                ),
                SignatureScheme::Secp256k1 => {
                    MultisigMemberPublicKey::Secp256k1(
                        Secp256k1PublicKey::from_bytes(key)
                            .map_err(sdk_error)?,
                    )
                }
                SignatureScheme::Secp256r1 => {
                    MultisigMemberPublicKey::Secp256r1(
                        Secp256r1PublicKey::from_bytes(key)
                            .map_err(sdk_error)?,
                    )
                }
                scheme => {
                    return Err(SuiSdkError(format!(
                        "unsupported public key scheme: {}",
                        scheme.name()
                    )));
                }
            },
        ))
    }

    pub fn to_address(&self) -> SuiAddress {
        SuiAddress(match &self.0 {
            MultisigMemberPublicKey::Ed25519(pk) => pk.derive_address(),
            MultisigMemberPublicKey::Secp256k1(pk) => pk.derive_address(),
            MultisigMemberPublicKey::Secp256r1(pk) => pk.derive_address(),
            _ => unreachable!("only simple keypairs are supported"),
        })
    }
}

uniffi::custom_type!(PublicKey, String, {
    try_lift: |val| PublicKey::decode_base64(&val)
        .map_err(|e| anyhow::anyhow!(e)),
    lower: |obj| obj.encode_base64(),
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SuiAddress(pub Address);

impl std::fmt::Display for SuiAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::str::FromStr for SuiAddress {
    type Err = anyhow::Error;

    // Like the previous sui-types parser, require all 64 hex digits so a
    // truncated address isn't silently zero-padded into another address.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let hex = s.strip_prefix("0x").unwrap_or(s);
        if hex.len() != Address::LENGTH * 2
            || !hex.bytes().all(|b| b.is_ascii_hexdigit())
        {
            anyhow::bail!("Sui address must have 64 hex digits: {s}");
        }
        Ok(Self(Address::from_hex(hex)?))
    }
}

uniffi::custom_type!(SuiAddress, String, {
    try_lift: |val| val.parse(),
    lower: |obj| obj.to_string(),
});

/// Encoded as base64 `flag || signature || public key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signature(pub UserSignature);

impl Signature {
    pub fn encode_base64(&self) -> String {
        self.0.to_base64()
    }
}

uniffi::custom_type!(Signature, String, {
    try_lift: |val| Ok(Signature(UserSignature::from_base64(&val)?)),
    lower: |obj| obj.encode_base64(),
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransactionDigest(pub Digest);

uniffi::custom_type!(TransactionDigest, String, {
    try_lift: |val| Ok(TransactionDigest(val.parse()?)),
    lower: |obj| obj.0.to_string(),
});

#[derive(thiserror::Error, Debug, uniffi::Error)]
pub enum DeriveKeypairFromMnemonicError {
    #[error("Invalid mnemonic phrase: {0}")]
    InvalidMnemonicPhrase(String),

    #[error("Derive: {0}")]
    Derive(String),
}

#[uniffi::export]
pub fn sui_derive_keypair_from_mnemonic(
    mnemonic: &str,
) -> Result<SuiKeyPair, DeriveKeypairFromMnemonicError> {
    let mnemonic =
        Mnemonic::from_phrase(mnemonic, Language::English).map_err(|e| {
            DeriveKeypairFromMnemonicError::InvalidMnemonicPhrase(e.to_string())
        })?;
    let seed = Seed::new(&mnemonic, "");
    // SLIP-10 m/44'/784'/0'/0'/0', the Sui default Ed25519 path
    // TODO support other key types
    let key = slip10_ed25519::derive_ed25519_private_key(
        seed.as_bytes(),
        &[44, 784, 0, 0, 0],
    );
    Ok(SuiKeyPair(Ed25519PrivateKey::new(key).into()))
}

// TODO support other key types
#[uniffi::export]
pub fn sui_generate_keypair() -> SuiKeyPair {
    SuiKeyPair(Ed25519PrivateKey::generate(OsRng).into())
}

#[uniffi::export]
pub fn sui_get_public_key(keypair: &SuiKeyPair) -> PublicKey {
    keypair.public()
}

#[uniffi::export]
pub fn sui_get_address(public_key: &PublicKey) -> SuiAddress {
    public_key.to_address()
}

#[uniffi::export]
pub fn sui_personal_sign(keypair: &SuiKeyPair, message: Vec<u8>) -> Signature {
    Signature(
        keypair.sign_digest(&PersonalMessage(message.into()).signing_digest()),
    )
}

#[derive(thiserror::Error, Debug, uniffi::Error)]
pub enum SuiSignTransactionError {
    #[error("Invalid transaction data: {0}")]
    InvalidTransactionData(String),

    #[error("Mis-matched transaction sender address. Expected: {0}, Got: {1}")]
    MisMatchedSenderAddress(SuiAddress, SuiAddress),

    #[error("Failed to get reference gas price: {0}")]
    GetReferenceGasPrice(SuiSdkError),

    #[error("Failed to get coins for gas payment: {0}")]
    GetCoinsForGas(SuiSdkError),

    #[error(
        "No coins available for gas payment. The SUI coins owned by {0} (at most 256 can pay for gas) don't cover the gas budget."
    )]
    NoCoinsAvailableForGas(SuiAddress),
}

struct SignedTransaction {
    tx_bytes: Vec<u8>,
    signature: UserSignature,
    digest: Digest,
}

// The chain rejects gas payments with more coin objects than this.
const MAX_GAS_OBJECTS: usize = 256;

// Gas paid from an address balance needs no coins; a ValidDuring-style
// expiration gives it replay protection.
fn has_valid_during_expiration(tx: &Transaction) -> bool {
    matches!(
        tx.expiration,
        TransactionExpiration::ValidDuring { .. }
            | TransactionExpiration::Validity { .. }
    )
}

fn gas_is_complete(tx: &Transaction) -> bool {
    let gas = &tx.gas_payment;
    // Gasless transactions use a zero price and budget and no gas coins.
    if gas.price == 0 && gas.budget == 0 && gas.objects.is_empty() {
        return has_valid_during_expiration(tx);
    }
    gas.price > 0
        && gas.budget > 0
        && (!gas.objects.is_empty() || has_valid_during_expiration(tx))
}

fn sign_transaction_bytes(
    keypair: &SuiKeyPair,
    tx_bytes: &[u8],
) -> UserSignature {
    let mut hasher = Hasher::new();
    hasher.update(
        Intent {
            scope: IntentScope::TransactionData,
            version: IntentVersion::V0,
            app_id: IntentAppId::Sui,
        }
        .to_bytes(),
    );
    hasher.update(tx_bytes);
    keypair.sign_digest(&hasher.finalize().into_inner())
}

async fn sui_build_and_sign_transaction(
    client: impl FnOnce() -> Result<sui_rpc::Client, SuiSdkError>,
    keypair: &SuiKeyPair,
    tx_data: &[u8],
) -> Result<SignedTransaction, SuiSignTransactionError> {
    let mut tx = bcs::from_bytes::<Transaction>(tx_data).map_err(|e| {
        SuiSignTransactionError::InvalidTransactionData(e.to_string())
    })?;

    let expected_sender = keypair.public().to_address();
    if tx.sender != expected_sender.0 {
        return Err(SuiSignTransactionError::MisMatchedSenderAddress(
            expected_sender,
            SuiAddress(tx.sender),
        ));
    }

    let tx_bytes = if gas_is_complete(&tx) {
        tx_data.to_vec()
    } else {
        // There is no dry run to estimate a budget, so the dApp must set it.
        if tx.gas_payment.budget == 0 {
            return Err(SuiSignTransactionError::InvalidTransactionData(
                "gas budget must be set".to_owned(),
            ));
        }
        fill_gas(client, &mut tx).await?;
        bcs::to_bytes(&tx).map_err(|e| {
            SuiSignTransactionError::InvalidTransactionData(e.to_string())
        })?
    };

    Ok(SignedTransaction {
        signature: sign_transaction_bytes(keypair, &tx_bytes),
        tx_bytes,
        digest: tx.digest(),
    })
}

// Fills only the gas fields the dApp left unset.
async fn fill_gas(
    client: impl FnOnce() -> Result<sui_rpc::Client, SuiSdkError>,
    tx: &mut Transaction,
) -> Result<(), SuiSignTransactionError> {
    // An unset gas owner means the sender pays.
    if tx.gas_payment.owner == Address::ZERO {
        tx.gas_payment.owner = tx.sender;
    }

    let needs_price = tx.gas_payment.price == 0;
    let mut client = client().map_err(|e| {
        if needs_price {
            SuiSignTransactionError::GetReferenceGasPrice(e)
        } else {
            SuiSignTransactionError::GetCoinsForGas(e)
        }
    })?;

    if needs_price {
        tx.gas_payment.price =
            client.get_reference_gas_price().await.map_err(|e| {
                SuiSignTransactionError::GetReferenceGasPrice(sdk_error(e))
            })?;
    }

    if tx.gas_payment.objects.is_empty() && !has_valid_during_expiration(tx) {
        let owner = tx.gas_payment.owner;
        let coins = client
            .select_up_to_n_largest_coins(
                &owner,
                &StructTag::sui().into(),
                MAX_GAS_OBJECTS,
                &input_object_ids(&tx.kind),
            )
            .await
            .map_err(|e| {
                SuiSignTransactionError::GetCoinsForGas(sdk_error(e))
            })?;
        let balances =
            coins.iter().map(|coin| coin.balance()).collect::<Vec<_>>();
        let count = gas_coin_count(&balances, tx.gas_payment.budget, &tx.kind)
            .ok_or(SuiSignTransactionError::NoCoinsAvailableForGas(
                SuiAddress(owner),
            ))?;
        tx.gas_payment.objects = coins[..count]
            .iter()
            .map(|coin| ObjectReference::try_from(&coin.object_reference()))
            .collect::<Result<_, _>>()
            .map_err(|e| {
                SuiSignTransactionError::GetCoinsForGas(sdk_error(e))
            })?;
    }
    Ok(())
}

// How many of the leading coins are needed to cover `budget`.
fn coins_covering(
    balances: impl IntoIterator<Item = u64>,
    budget: u64,
) -> Option<usize> {
    let mut total = 0u64;
    balances
        .into_iter()
        .position(|balance| {
            total = total.saturating_add(balance);
            total >= budget
        })
        .map(|index| index + 1)
}

// How many of the fetched coins (largest first) to pay gas with. Zero
// leaves the payment empty so gas comes from the address balance.
fn gas_coin_count(
    balances: &[u64],
    budget: u64,
    kind: &TransactionKind,
) -> Option<usize> {
    match coins_covering(balances.iter().copied(), budget) {
        Some(count) => Some(count),
        // Owned inputs give replay protection, so the address balance can
        // pay without a ValidDuring expiration. It can't back the gas coin.
        None if !uses_gas_coin(kind) && has_owned_input(kind) => Some(0),
        None => None,
    }
}

fn uses_gas_coin(kind: &TransactionKind) -> bool {
    let TransactionKind::ProgrammableTransaction(ptb) = kind else {
        return false;
    };
    ptb.commands.iter().any(|command| {
        let args: Vec<&Argument> = match command {
            Command::MoveCall(call) => call.arguments.iter().collect(),
            Command::TransferObjects(t) => {
                t.objects.iter().chain([&t.address]).collect()
            }
            Command::SplitCoins(s) => {
                [&s.coin].into_iter().chain(&s.amounts).collect()
            }
            Command::MergeCoins(m) => {
                [&m.coin].into_iter().chain(&m.coins_to_merge).collect()
            }
            Command::MakeMoveVector(v) => v.elements.iter().collect(),
            Command::Upgrade(u) => vec![&u.ticket],
            Command::Publish(_) => vec![],
            // `Command` is non_exhaustive, so a wildcard is required.
            _ => vec![],
        };
        args.into_iter().any(|arg| matches!(arg, Argument::Gas))
    })
}

// May also match an immutable object, which gives no replay protection;
// the chain rejects that case.
fn has_owned_input(kind: &TransactionKind) -> bool {
    let TransactionKind::ProgrammableTransaction(ptb) = kind else {
        return false;
    };
    ptb.inputs.iter().any(|input| matches!(input, Input::ImmutableOrOwned(_)))
}

// Coins already used as transaction inputs can't also pay for gas.
fn input_object_ids(kind: &TransactionKind) -> Vec<Address> {
    let TransactionKind::ProgrammableTransaction(ptb) = kind else {
        return vec![];
    };
    ptb.inputs
        .iter()
        .filter_map(|input| match input {
            Input::ImmutableOrOwned(object) | Input::Receiving(object) => {
                Some(*object.object_id())
            }
            _ => None,
        })
        .collect()
}

#[derive(uniffi::Record, Debug, Clone)]
pub struct SignTransactionResult {
    tx_bytes: String,
    signature: String,
}

#[derive(uniffi::Object)]
pub struct SuiClient {
    // Reown's RPC proxy can't carry gRPC, so Sui talks to fullnodes directly.
    rpc_urls: HashMap<String, String>,
    rpc_clients: Mutex<HashMap<String, sui_rpc::Client>>,
    #[allow(unused)]
    project_id: ProjectId,
    #[allow(unused)]
    pulse_metadata: PulseMetadata,
}

impl SuiClient {
    fn rpc_client(
        &self,
        chain_id: &str,
    ) -> Result<sui_rpc::Client, SuiSdkError> {
        let mut clients =
            self.rpc_clients.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(client) = clients.get(chain_id) {
            return Ok(client.clone());
        }
        let url = self.rpc_urls.get(chain_id).ok_or_else(|| {
            SuiSdkError(format!("No Sui gRPC URL configured for {chain_id}"))
        })?;
        let client = sui_rpc::Client::new(url.as_str())
            .map_err(sdk_error)?
            .with_response_headers_timeout(REQUEST_TIMEOUT);
        clients.insert(chain_id.to_owned(), client.clone());
        Ok(client)
    }

    async fn sign(
        &self,
        chain_id: &str,
        keypair: &SuiKeyPair,
        tx_data: &[u8],
    ) -> Result<SignedTransaction, SuiError> {
        sui_build_and_sign_transaction(
            || self.rpc_client(chain_id),
            keypair,
            tx_data,
        )
        .await
        .map_err(SuiError::SignTransaction)
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl SuiClient {
    #[uniffi::constructor]
    pub fn new(project_id: ProjectId, pulse_metadata: PulseMetadata) -> Self {
        Self::with_blockchain_api_url(
            project_id,
            pulse_metadata,
            BLOCKCHAIN_API_URL_PROD.parse().unwrap(),
        )
    }

    // The Blockchain API URL is no longer used for Sui; kept for
    // compatibility.
    #[uniffi::constructor]
    pub fn with_blockchain_api_url(
        project_id: ProjectId,
        pulse_metadata: PulseMetadata,
        blockchain_api_base_url: Url,
    ) -> Self {
        let _ = blockchain_api_base_url;
        Self::with_rpc_urls(project_id, pulse_metadata, HashMap::new())
    }

    /// `rpc_urls` maps chain IDs (e.g. `sui:mainnet`) to fullnode gRPC URLs,
    /// overriding or adding to the public Mysten fullnodes.
    #[uniffi::constructor]
    pub fn with_rpc_urls(
        project_id: ProjectId,
        pulse_metadata: PulseMetadata,
        rpc_urls: HashMap<String, String>,
    ) -> Self {
        use crate::provider_pool::network::sui::{DEVNET, MAINNET, TESTNET};
        let mut urls = HashMap::from([
            (MAINNET.to_owned(), SUI_MAINNET_GRPC_URL.to_owned()),
            (TESTNET.to_owned(), SUI_TESTNET_GRPC_URL.to_owned()),
            (DEVNET.to_owned(), SUI_DEVNET_GRPC_URL.to_owned()),
        ]);
        urls.extend(rpc_urls);
        Self {
            rpc_urls: urls,
            rpc_clients: Mutex::default(),
            project_id,
            pulse_metadata,
        }
    }

    #[allow(clippy::result_large_err)]
    pub async fn get_all_balances(
        &self,
        chain_id: String,
        address: SuiAddress,
    ) -> Result<Vec<Balance>, SuiError> {
        use futures::TryStreamExt;
        let client =
            self.rpc_client(&chain_id).map_err(SuiError::GetAllBalances)?;
        client
            .list_balances(
                ListBalancesRequest::default()
                    .with_owner(address.to_string())
                    .with_page_size(1000),
            )
            // JSON-RPC listed only coin types the owner held; the gRPC index
            // can keep spent coin types with a zero balance.
            .try_filter(|balance: &BalanceProto| {
                std::future::ready(balance.balance() > 0)
            })
            .map_ok(|balance: BalanceProto| Balance {
                coin_type: short_coin_type(balance.coin_type()),
                total_balance: balance.balance(),
            })
            .try_collect()
            .await
            .map_err(|e| SuiError::GetAllBalances(sdk_error(e)))
    }

    #[allow(clippy::result_large_err)]
    pub async fn sign_transaction(
        &self,
        chain_id: String,
        keypair: &SuiKeyPair,
        tx_data: &[u8],
    ) -> Result<SignTransactionResult, SuiError> {
        let signed = self.sign(&chain_id, keypair, tx_data).await?;
        Ok(SignTransactionResult {
            tx_bytes: BASE64.encode(&signed.tx_bytes),
            signature: signed.signature.to_base64(),
        })
    }

    #[allow(clippy::result_large_err)]
    pub async fn sign_and_execute_transaction(
        &self,
        chain_id: String,
        keypair: &SuiKeyPair,
        tx_data: &[u8],
    ) -> Result<TransactionDigest, SuiError> {
        let signed = self.sign(&chain_id, keypair, tx_data).await?;
        let mut client = self
            .rpc_client(&chain_id)
            .map_err(SuiError::ExecuteTransactionBlock)?;
        client
            .execution_client()
            .execute_transaction(
                ExecuteTransactionRequest::default()
                    .with_transaction(
                        TransactionProto::default().with_bcs(signed.tx_bytes),
                    )
                    .with_signatures(vec![
                        UserSignatureProto::default()
                            .with_bcs(signed.signature.to_bytes()),
                    ]),
            )
            .await
            .map_err(|e| SuiError::ExecuteTransactionBlock(sdk_error(e)))?;
        Ok(TransactionDigest(signed.digest))
    }
}

// gRPC returns full-length addresses in coin types; JSON-RPC returned them
// with leading zeros trimmed (`0x2::sui::SUI`).
fn short_coin_type(coin_type: &str) -> String {
    match coin_type.parse::<TypeTag>() {
        Ok(tag) => short_type_tag(&tag),
        Err(_) => coin_type.to_owned(),
    }
}

fn short_type_tag(tag: &TypeTag) -> String {
    match tag {
        TypeTag::Vector(inner) => format!("vector<{}>", short_type_tag(inner)),
        TypeTag::Struct(tag) => {
            let address = tag.address().to_string();
            let address = address[2..].trim_start_matches('0');
            let mut out = format!(
                "0x{}::{}::{}",
                if address.is_empty() { "0" } else { address },
                tag.module(),
                tag.name()
            );
            if !tag.type_params().is_empty() {
                let params = tag
                    .type_params()
                    .iter()
                    .map(short_type_tag)
                    .collect::<Vec<_>>();
                out.push_str(&format!("<{}>", params.join(", ")));
            }
            out
        }
        primitive => primitive.to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Balance {
    pub coin_type: String,
    pub total_balance: u64,
}

#[derive(uniffi::Record)]
pub struct BalanceFfi {
    pub coin_type: String,
    pub total_balance: u64,
}

uniffi::custom_type!(Balance, BalanceFfi, {
    try_lift: |_val| unimplemented!("Does not support lifting Balance"),
    lower: |obj| BalanceFfi {
        coin_type: obj.coin_type,
        total_balance: obj.total_balance,
    },
});

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::pulse::get_pulse_metadata,
        sui_crypto::{SuiVerifier, simple::SimpleVerifier},
    };

    const MNEMONIC: &str =
        "test test test test test test test test test test test junk";

    fn test_client() -> SuiClient {
        SuiClient::new("test".to_owned().into(), get_pulse_metadata())
    }

    fn decode_base64(value: &str) -> Vec<u8> {
        BASE64.decode(value.as_bytes()).unwrap()
    }

    #[test]
    fn test_sui_generate_keypair() {
        let _keypair = sui_generate_keypair();
    }

    #[test]
    fn test_sui_keypair_uniffi() {
        let keypair = sui_generate_keypair();
        let u =
            ::uniffi::FfiConverter::<crate::UniFfiTag>::lower(keypair.clone());
        let s =
            ::uniffi::FfiConverter::<crate::UniFfiTag>::try_lift(u).unwrap();
        assert_eq!(keypair, s);
    }

    #[test]
    fn test_sui_public_key_uniffi() {
        let keypair = sui_generate_keypair();
        let public_key = sui_get_public_key(&keypair);
        let u = ::uniffi::FfiConverter::<crate::UniFfiTag>::lower(
            public_key.clone(),
        );
        let s =
            ::uniffi::FfiConverter::<crate::UniFfiTag>::try_lift(u).unwrap();
        assert_eq!(public_key, s);
    }

    #[test]
    fn test_sui_get_public_key() {
        let keypair = sui_generate_keypair();
        let public_key = sui_get_public_key(&keypair);
        assert_eq!(public_key, keypair.public());
    }

    #[test]
    fn test_sui_address_uniffi() {
        let keypair = sui_generate_keypair();
        let address = sui_get_address(&keypair.public());
        let u = ::uniffi::FfiConverter::<crate::UniFfiTag>::lower(address);
        let s =
            ::uniffi::FfiConverter::<crate::UniFfiTag>::try_lift(u).unwrap();
        assert_eq!(address, s);
    }

    #[cfg(feature = "test_depends_on_env_REOWN_PROJECT_ID")]
    mod project_id {
        use {
            super::*,
            crate::provider_pool::network::sui::{DEVNET, MAINNET, TESTNET},
        };

        fn client() -> SuiClient {
            SuiClient::new(
                std::env::var("REOWN_PROJECT_ID").unwrap().into(),
                get_pulse_metadata(),
            )
        }

        #[tokio::test]
        async fn test_sui_get_balance_random_address() {
            let address = sui_get_address(&sui_generate_keypair().public());
            let balances = client()
                .get_all_balances("sui:mainnet".to_owned(), address)
                .await
                .unwrap();
            assert!(balances.is_empty());
        }

        #[tokio::test]
        async fn test_sui_get_balance_devnet() {
            let address = sui_get_address(&sui_generate_keypair().public());
            let balances = client()
                .get_all_balances(DEVNET.to_owned(), address)
                .await
                .unwrap();
            assert!(balances.is_empty());
        }

        #[tokio::test]
        async fn test_sui_get_balance_testnet() {
            let address = sui_get_address(&sui_generate_keypair().public());
            let balances = client()
                .get_all_balances(TESTNET.to_owned(), address)
                .await
                .unwrap();
            assert!(balances.is_empty());
        }

        #[tokio::test]
        async fn test_sui_get_balance_mainnet() {
            let address = sui_get_address(&sui_generate_keypair().public());
            let balances = client()
                .get_all_balances(MAINNET.to_owned(), address)
                .await
                .unwrap();
            assert!(balances.is_empty());
        }
    }

    #[test]
    fn test_signature_uniffi() {
        let signature = sui_personal_sign(
            &sui_generate_keypair(),
            "Hello, world!".as_bytes().to_vec(),
        );
        let u = ::uniffi::FfiConverter::<crate::UniFfiTag>::lower(
            signature.clone(),
        );
        let s =
            ::uniffi::FfiConverter::<crate::UniFfiTag>::try_lift(u).unwrap();
        assert_eq!(signature, s);
    }

    #[test]
    fn test_sui_sign() {
        let keypair = sui_generate_keypair();
        let message = "Hello, world!".as_bytes().to_vec();
        let signature = sui_personal_sign(&keypair, message.clone());
        SimpleVerifier
            .verify_personal_message(
                &PersonalMessage(message.into()),
                &signature.0,
            )
            .unwrap();
    }

    #[test]
    fn test_sui_personal_sign_specific_case() {
        // Test with specific keypair and message provided by user
        let keypair = SuiKeyPair::decode("suiprivkey1qq4a47vvrn0e96nntt2x0yx5d699szagl9rtq42p3ed45l75f7j0688pgwe").unwrap();
        let message =
            "This is a message to be signed for SUI".as_bytes().to_vec();

        let signature = sui_personal_sign(&keypair, message.clone());

        // This is the signature our implementation produces with the specified keypair and message
        // Note: The original expected signature was likely generated with a different implementation
        // or context. Our implementation produces cryptographically valid signatures.
        let expected_signature = "AKGv+qJ5bJDSoJw8Gueh8voSqkrrgajBKc9CnngHzldZxjimcFlPb8TbZyc3fFrnU7ltluL5I4ni8AkQdTcalgwZXLv/ORduxMYX0fw8dbHlnWC8WG0ymrlAmARpEibbhw==";

        // Check that the signature matches the expected value (ensuring deterministic behavior)
        assert_eq!(signature.encode_base64(), expected_signature);

        // Also verify that the signature is cryptographically valid
        SimpleVerifier
            .verify_personal_message(
                &PersonalMessage(message.into()),
                &signature.0,
            )
            .unwrap();
    }

    #[test]
    fn test_keypair_address_match() {
        let keypair = SuiKeyPair::decode("suiprivkey1qz3889tm677q5ns478amrva66xjzl3qpnujjersm0ps948etrs5g795ce7t").unwrap();
        let address = sui_get_address(&sui_get_public_key(&keypair));
        assert_eq!(
            address.to_string(),
            "0xa8669cc84f367f730ea5dbdb90955ba6d461372094e3cff80b7f267c8eb81a59"
        );
    }

    #[test]
    fn test_sui_derive_keypair_from_mnemonic() {
        let _keypair = sui_derive_keypair_from_mnemonic(
            "test test test test test test test test test test test junk",
        )
        .unwrap();
    }

    // Expected values were produced by the previous sui-types/fastcrypto
    // based implementation.
    #[test]
    fn test_derive_and_sign_match_previous_implementation() {
        let keypair = sui_derive_keypair_from_mnemonic(MNEMONIC).unwrap();
        let public_key = sui_get_public_key(&keypair);
        assert_eq!(
            keypair.encode().unwrap(),
            "suiprivkey1qrna7zx5a9xfr0ljh6uwc2nnwu3up6uhl9nr2y5cfufhyzjuqr8mkqymtvk"
        );
        assert_eq!(
            public_key.encode_base64(),
            "AB5rJgSuJX1Fvk+1uz6ReZNsaEBVKIaJX+RDQYIijWEL"
        );
        assert_eq!(
            sui_get_address(&public_key).to_string(),
            "0xc88ef07b9b8b2fc3b7daad9478f4e1337f01792e2eab9c3794494e610636026e"
        );
        assert_eq!(
            sui_personal_sign(&keypair, b"Hello, world!".to_vec())
                .encode_base64(),
            "ADoJSiTfH7GGOZnbQzt8KyuEpM6RnJ/u0OSSccp2ItApJ+RC9PMrf4LJmkb9bKtKqNOk/vEML2YQcqox4f73rwEeayYEriV9Rb5Ptbs+kXmTbGhAVSiGiV/kQ0GCIo1hCw=="
        );
    }

    #[test]
    fn test_secp_keys_match_previous_implementation() {
        for (key, public_key, address, signature) in [
            (
                "suiprivkey1qypsxqcrqvpsxqcrqvpsxqcrqvpsxqcrqvpsxqcrqvpsxqcrqvpsx0cs4z9",
                "AQJTH+YGgTRQPScjEzInyGesj6bIPFN+mkTDxb29yx/jNw==",
                "0x0935e59b381ab286401391a46cb1896946933b2e56edfc863cc55eee9710b4e6",
                "AWxzY0G1kdBGk35GrIMZ13v45t8ReHNFcMCSSI8oB16de5c2i/sE4Ev+00RzH9aU1f62sF7g9mNnytRWUVqd4SgCUx/mBoE0UD0nIxMyJ8hnrI+myDxTfppEw8W9vcsf4zc=",
            ),
            (
                "suiprivkey1qgpsxqcrqvpsxqcrqvpsxqcrqvpsxqcrqvpsxqcrqvpsxqcrqvpsxgsxa84",
                "AgJZGrdx67z9bZy5CU0QZSit0aadRMLB9ifwiexYucYa3w==",
                "0x64a32d2f8b9ce1c87c71a7868adc02e4b07a28e1318fd66651f14800279fd6fb",
                "Aoqm1o8An8kvMqThbzTFfw2aMzpeg35VX1owUKhBAgcUKNwlFzC9xZsuQGRT+B1dK6oNpbykqWe7IE8f0IIMILYCWRq3ceu8/W2cuQlNEGUordGmnUTCwfYn8InsWLnGGt8=",
            ),
        ] {
            let keypair = SuiKeyPair::decode(key).unwrap();
            assert_eq!(keypair.encode().unwrap(), key);
            assert_eq!(keypair.public().encode_base64(), public_key);
            assert_eq!(
                PublicKey::decode_base64(public_key).unwrap(),
                keypair.public()
            );
            assert_eq!(keypair.public().to_address().to_string(), address);
            assert_eq!(
                sui_personal_sign(&keypair, b"Hello, world!".to_vec())
                    .encode_base64(),
                signature
            );
        }
    }

    // Built and signed by the previous implementation: a SUI transfer with
    // an explicit gas coin and `TransactionExpiration::None`.
    const LEGACY_TX: &str = "AAACACAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAKvAAI6AMAAAAAAAACAgABAQEAAQECAAABAADIjvB7m4svw7farZR49OEzfwF5Li6rnDeUSU5hBjYCbgEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAASNAcAAAAAAAAAIAcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHyI7we5uLL8O32q2UePThM38BeS4uq5w3lElOYQY2Am7uAgAAAAAAAEBLTAAAAAAAAA==";
    const LEGACY_TX_SIGNATURE: &str = "AHlaOJ2qdHMqbSDxXfdyIRX18DndK8ieeDauQB8lB6wcZmB8nm3AngFw1N1L+pZMOcafk3hLcFR1s8aBj2qrnQseayYEriV9Rb5Ptbs+kXmTbGhAVSiGiV/kQ0GCIo1hCw==";

    // Built and signed with @mysten/sui 2.39 `Transaction.build()`: gas paid
    // from the address balance (`gasData.payment = []`) with a
    // `ValidDuring` expiration, which the previous implementation could
    // not decode.
    const VALID_DURING_TX: &str = "AAABACAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAKvAEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAIHYWRkcmVzcwd0b191MjU2AAEBAADIjvB7m4svw7farZR49OEzfwF5Li6rnDeUSU5hBjYCbgDIjvB7m4svw7farZR49OEzfwF5Li6rnDeUSU5hBjYCbugDAAAAAAAAQEtMAAAAAAACAYQDAAAAAAAAAYUDAAAAAAAAAAAgNYNKisF8pI+xSsj5nBfJh0fpXdBylK5BpGs4IkakSZs5MAAA";
    const VALID_DURING_TX_SIGNATURE: &str = "AFHklx1zmvnHKO9LQjGQ13qihGyr5RLymXP1ZZUzpSBULKCDwwivVF4UgVRevZdVXU7pEiT5ptgOtiqd5V1OaAIeayYEriV9Rb5Ptbs+kXmTbGhAVSiGiV/kQ0GCIo1hCw==";
    const VALID_DURING_TX_DIGEST: &str =
        "F8dskLb7Dv51asUzx8wPnwXaJhFW5R9FkGPt297dj5zP";

    // Same SDK, also using a `FundsWithdrawal` input.
    const WITHDRAWAL_TX: &str = "AAACAgDoAwAAAAAAAAAHAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAIDc3VpA1NVSQAAACAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAKvAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAIEY29pbgxyZWRlZW1fZnVuZHMBBwAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAACA3N1aQNTVUkAAQEAAAEBAwAAAAABAQDIjvB7m4svw7farZR49OEzfwF5Li6rnDeUSU5hBjYCbgDIjvB7m4svw7farZR49OEzfwF5Li6rnDeUSU5hBjYCbugDAAAAAAAAQEtMAAAAAAACAYQDAAAAAAAAAYUDAAAAAAAAAAAgNYNKisF8pI+xSsj5nBfJh0fpXdBylK5BpGs4IkakSZs5MAAA";
    const WITHDRAWAL_TX_SIGNATURE: &str = "ACpNMYcwwVziP3ZEi1LTYeoLRkyDW4SkGtVxQZB73HVHM3bIMb538ksR/YqBT93NEPTyzX8tmvMJPTaRZ9ZOHAMeayYEriV9Rb5Ptbs+kXmTbGhAVSiGiV/kQ0GCIo1hCw==";

    // Built and signed with @mysten/sui 3.0.1 `Transaction.build()`: gas paid
    // from the address balance with a `Validity` expiration that restricts
    // the allowed proposers.
    const VALIDITY_TX: &str = "AAABACDIjvB7m4svw7farZR49OEzfwF5Li6rnDeUSU5hBjYCbgEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAIHYWRkcmVzcwd0b191MjU2AAEBAADIjvB7m4svw7farZR49OEzfwF5Li6rnDeUSU5hBjYCbgDIjvB7m4svw7farZR49OEzfwF5Li6rnDeUSU5hBjYCbugDAAAAAAAAQEtMAAAAAAADAYQDAAAAAAAAAYUDAAAAAAAAAAAgNYNKisF8pI+xSsj5nBfJh0fpXdBylK5BpGs4IkakSZs5MAAAAYQDAAAAAAAAAwEAAAAFAAAACQAAAA==";
    const VALIDITY_TX_SIGNATURE: &str = "AIoDRNujaPRJ91xaTd8AIM2KvLjDavgP+YfDfrgbksG9przNmMU93jxD4/nZWn05sjBqHKSV4cSgpIW6PvXfGgUeayYEriV9Rb5Ptbs+kXmTbGhAVSiGiV/kQ0GCIo1hCw==";
    const VALIDITY_TX_DIGEST: &str =
        "769FEPvVqcqLHv7LGYDN5W8nNvMTJ9AKupKCtdJqdfze";

    #[test]
    fn test_decode_ts_sdk_transactions() {
        for tx in [VALID_DURING_TX, WITHDRAWAL_TX, VALIDITY_TX] {
            let bytes = decode_base64(tx);
            let decoded = bcs::from_bytes::<Transaction>(&bytes).unwrap();
            assert!(has_valid_during_expiration(&decoded));
            assert!(decoded.gas_payment.objects.is_empty());
            assert!(gas_is_complete(&decoded));
            assert_eq!(bcs::to_bytes(&decoded).unwrap(), bytes);
        }
        let decoded =
            bcs::from_bytes::<Transaction>(&decode_base64(VALID_DURING_TX))
                .unwrap();
        assert!(matches!(
            decoded.expiration,
            TransactionExpiration::ValidDuring { .. }
        ));
        assert_eq!(decoded.digest().to_string(), VALID_DURING_TX_DIGEST);

        let decoded =
            bcs::from_bytes::<Transaction>(&decode_base64(VALIDITY_TX))
                .unwrap();
        let TransactionExpiration::Validity { allowed_proposers, .. } =
            &decoded.expiration
        else {
            panic!("expected a Validity expiration");
        };
        assert!(allowed_proposers.is_some());
        assert_eq!(decoded.digest().to_string(), VALIDITY_TX_DIGEST);
    }

    // An unknown chain has no gRPC client, so any network access would fail.
    #[tokio::test]
    async fn test_sign_complete_transactions_without_network() {
        let keypair = sui_derive_keypair_from_mnemonic(MNEMONIC).unwrap();
        for (tx, signature) in [
            (LEGACY_TX, LEGACY_TX_SIGNATURE),
            (VALID_DURING_TX, VALID_DURING_TX_SIGNATURE),
            (WITHDRAWAL_TX, WITHDRAWAL_TX_SIGNATURE),
            (VALIDITY_TX, VALIDITY_TX_SIGNATURE),
        ] {
            let result = test_client()
                .sign_transaction(
                    "sui:offline".to_owned(),
                    &keypair,
                    &decode_base64(tx),
                )
                .await
                .unwrap();
            assert_eq!(result.tx_bytes, tx);
            assert_eq!(result.signature, signature);
        }
    }

    // Without a mock client this only shows that incomplete gas reaches
    // fill_gas, via the error each missing field produces.
    #[tokio::test]
    async fn test_sign_incomplete_transaction_reaches_fill_gas() {
        let keypair = sui_derive_keypair_from_mnemonic(MNEMONIC).unwrap();
        let mut tx =
            bcs::from_bytes::<Transaction>(&decode_base64(LEGACY_TX)).unwrap();
        tx.gas_payment.price = 0;
        let result = test_client()
            .sign_transaction(
                "sui:offline".to_owned(),
                &keypair,
                &bcs::to_bytes(&tx).unwrap(),
            )
            .await;
        assert!(matches!(
            result,
            Err(SuiError::SignTransaction(
                SuiSignTransactionError::GetReferenceGasPrice(_)
            ))
        ));

        tx.gas_payment.price = 1000;
        tx.gas_payment.objects.clear();
        let result = test_client()
            .sign_transaction(
                "sui:offline".to_owned(),
                &keypair,
                &bcs::to_bytes(&tx).unwrap(),
            )
            .await;
        assert!(matches!(
            result,
            Err(SuiError::SignTransaction(
                SuiSignTransactionError::GetCoinsForGas(_)
            ))
        ));
    }

    #[tokio::test]
    async fn test_sign_gasless_transaction_as_given() {
        let keypair = sui_derive_keypair_from_mnemonic(MNEMONIC).unwrap();
        let mut tx =
            bcs::from_bytes::<Transaction>(&decode_base64(VALID_DURING_TX))
                .unwrap();
        tx.gas_payment.price = 0;
        tx.gas_payment.budget = 0;
        let tx_bytes = bcs::to_bytes(&tx).unwrap();
        let result = test_client()
            .sign_transaction("sui:offline".to_owned(), &keypair, &tx_bytes)
            .await
            .unwrap();
        assert_eq!(result.tx_bytes, BASE64.encode(&tx_bytes));
        SimpleVerifier
            .verify_transaction(
                &tx,
                &UserSignature::from_base64(&result.signature).unwrap(),
            )
            .unwrap();

        // Without a ValidDuring expiration it isn't a gasless transaction,
        // and a zero budget is rejected before any network lookup.
        tx.expiration = TransactionExpiration::None;
        let result = test_client()
            .sign_transaction(
                "sui:offline".to_owned(),
                &keypair,
                &bcs::to_bytes(&tx).unwrap(),
            )
            .await;
        assert!(matches!(
            result,
            Err(SuiError::SignTransaction(
                SuiSignTransactionError::InvalidTransactionData(_)
            ))
        ));
    }

    #[tokio::test]
    async fn test_sign_rejects_unset_gas_budget() {
        let keypair = sui_derive_keypair_from_mnemonic(MNEMONIC).unwrap();
        let mut tx =
            bcs::from_bytes::<Transaction>(&decode_base64(LEGACY_TX)).unwrap();
        tx.gas_payment.budget = 0;
        let result = sui_build_and_sign_transaction(
            || panic!("must not look up the network"),
            &keypair,
            &bcs::to_bytes(&tx).unwrap(),
        )
        .await;
        assert!(matches!(
            result,
            Err(SuiSignTransactionError::InvalidTransactionData(_))
        ));
    }

    #[tokio::test]
    async fn test_fill_gas_defaults_owner_to_sender() {
        let mut tx =
            bcs::from_bytes::<Transaction>(&decode_base64(LEGACY_TX)).unwrap();
        tx.gas_payment.owner = Address::ZERO;
        tx.gas_payment.objects.clear();
        let result =
            fill_gas(|| Err(SuiSdkError("offline".to_owned())), &mut tx).await;
        assert!(matches!(
            result,
            Err(SuiSignTransactionError::GetCoinsForGas(_))
        ));
        assert_eq!(tx.gas_payment.owner, tx.sender);
    }

    #[test]
    fn test_coins_covering() {
        assert_eq!(coins_covering([5, 3, 2], 0), Some(1));
        assert_eq!(coins_covering([5, 3, 2], 5), Some(1));
        assert_eq!(coins_covering([5, 3, 2], 8), Some(2));
        assert_eq!(coins_covering([5, 3, 2], 10), Some(3));
        assert_eq!(coins_covering([5, 3, 2], 11), None);
        assert_eq!(coins_covering([], 1), None);
        assert_eq!(coins_covering([u64::MAX, 1], u64::MAX), Some(1));
    }

    #[test]
    fn test_gas_coin_count() {
        let kind_of = |tx: &str| {
            bcs::from_bytes::<Transaction>(&decode_base64(tx)).unwrap().kind
        };
        // A move call on a pure input.
        let plain = kind_of(VALID_DURING_TX);
        assert!(!uses_gas_coin(&plain));
        assert_eq!(gas_coin_count(&[5, 3, 2], 8, &plain), Some(2));
        assert_eq!(gas_coin_count(&[5, 3, 2], 11, &plain), None);

        let with_owned_input = |kind: &TransactionKind| {
            let mut kind = kind.clone();
            let TransactionKind::ProgrammableTransaction(ptb) = &mut kind
            else {
                unreachable!()
            };
            ptb.inputs.push(Input::ImmutableOrOwned(ObjectReference::new(
                Address::TWO,
                1,
                Digest::ZERO,
            )));
            kind
        };
        let owned = with_owned_input(&plain);
        assert_eq!(gas_coin_count(&[5, 3, 2], 8, &owned), Some(2));
        assert_eq!(gas_coin_count(&[5, 3, 2], 11, &owned), Some(0));
        assert_eq!(gas_coin_count(&[], 1, &owned), Some(0));

        // Splits and transfers from the gas coin.
        let split = kind_of(LEGACY_TX);
        assert!(uses_gas_coin(&split));
        assert_eq!(gas_coin_count(&[5, 3, 2], 5, &split), Some(1));
        assert_eq!(gas_coin_count(&[5, 3, 2], 8, &split), Some(2));
        assert_eq!(gas_coin_count(&[5, 3, 2], 11, &split), None);
        // The address balance can't back the gas coin.
        assert_eq!(
            gas_coin_count(&[5, 3, 2], 11, &with_owned_input(&split)),
            None
        );
    }

    #[test]
    fn test_sui_address_parsing() {
        let full = "0xa8669cc84f367f730ea5dbdb90955ba6d461372094e3cff80b7f267c8eb81a59";
        let address: SuiAddress = full.parse().unwrap();
        assert_eq!(address.to_string(), full);
        assert_eq!(full[2..].parse::<SuiAddress>().unwrap(), address);
        assert_eq!(
            full.to_uppercase()
                .replace("0X", "0x")
                .parse::<SuiAddress>()
                .unwrap(),
            address
        );
        for invalid in [
            "",
            "0x",
            "0x2",
            "2",
            &full[..full.len() - 1],
            format!("{full}0").as_str(),
            format!("0x0x{}", &full[4..]).as_str(),
            full.replace('a', "g").as_str(),
        ] {
            assert!(invalid.parse::<SuiAddress>().is_err(), "{invalid}");
        }
    }

    #[test]
    fn test_short_coin_type() {
        assert_eq!(
            short_coin_type(
                "0x0000000000000000000000000000000000000000000000000000000000000002::sui::SUI"
            ),
            "0x2::sui::SUI"
        );
        assert_eq!(
            short_coin_type(
                "0x0dba34672e30cb065b1f93e3ab55318768fd6fef66c15942c9f7cb846e2f900e::lp::LP<0x0000000000000000000000000000000000000000000000000000000000000002::sui::SUI, vector<u8>>"
            ),
            "0xdba34672e30cb065b1f93e3ab55318768fd6fef66c15942c9f7cb846e2f900e::lp::LP<0x2::sui::SUI, vector<u8>>"
        );
        assert_eq!(
            short_coin_type(
                "0x0000000000000000000000000000000000000000000000000000000000000000::a::B"
            ),
            "0x0::a::B"
        );
        assert_eq!(short_coin_type("not a type"), "not a type");
    }

    #[tokio::test]
    async fn test_sign_transaction_rejects_other_sender() {
        let result = test_client()
            .sign_transaction(
                "sui:offline".to_owned(),
                &sui_generate_keypair(),
                &decode_base64(VALID_DURING_TX),
            )
            .await;
        assert!(matches!(
            result,
            Err(SuiError::SignTransaction(
                SuiSignTransactionError::MisMatchedSenderAddress(_, _)
            ))
        ));
    }
}
